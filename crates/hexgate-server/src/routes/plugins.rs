//! Plugin catalog, dynamic form options, instance CRUD, live connectivity testing,
//! universal auth/OAuth/QR flows (115 Cookie QR, Open115 PKCE QR, Guangya Device Code,
//! Cloud189 PC QR, Alipan OAuth QR), instance actions (including all 11 Dian115 actions),
//! diagnostics, and static-embedded packages & UI-bridge compatibility endpoints.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, PRAGMA, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use dashmap::DashMap;
use hexgate_core::config::{
    BULLET_SECRET_SENTINEL, CLEAR_SECRET_SENTINEL, PluginInstanceConfig, is_embedded_core_builtin,
    is_secret_mask_sentinel, normalize_plugin_id, restore_secret_keep_empty,
};
use hexgate_core::{HexError, HexgateConfig, StorageDriver};
use hexgate_drivers::guangyapan::{DEFAULT_GUANGYA_ACCOUNT_BASE, GUANGYA_CLIENT_ID};
use hexgate_drivers::pan123::DEFAULT_PAN123_API;
use hexgate_drivers::{
    ALIPAN_AUTH_FLOW_ID, ALIPAN_AUTH_FLOW_KIND, AlipanConfig, AlipanDriver, AlipanQrPoll,
    AlipanQrSession, CLOUD189_AUTH_FLOW_ID, CLOUD189_AUTH_FLOW_KIND, Cloud189Config,
    Cloud189Driver, Cloud189QrPoll, Cloud189QrSession, GUANGYA_AUTH_FLOW_ID,
    GUANGYA_AUTH_FLOW_KIND, GuangyaConfig, GuangyaDeviceAuthPoll, GuangyaDeviceCode, GuangyaDriver,
    LocalFsDriver, OpenListConfig, OpenListDriver, Pan123Config, Pan123Driver, WebDavConfig,
    WebDavDriver,
};
use hexgate_p115::open_api::{DEFAULT_OPEN_CLIENT_ID, OPEN_PASSPORT_BASE};
use hexgate_p115::{Credential, Driver115, OpenDeviceCodeSession, Pan115Client, QRCodeSession};
use hexgate_sources::downloaders::DownloaderClient;
use hexgate_sources::ptcatalog;
use hexgate_sources::tg_index::preset_channel_groups;
use hexgate_sources::tg_mtproto::{MtprotoManager, TgQrAuthStartParams};
use hexgate_sources::{
    AnimeRssConfig, AnimeRssSource, AnimeSite, Dian115Config, Dian115Source, PanSouConfig,
    PanSouSource, PtSource, PtSourceConfig, QBittorrentClient, ResourceSource, TransmissionClient,
};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::auth::AdminAuth;
use crate::pluginhost::{
    ExternalPluginSnapshot, InspectUrlRequest, InstallBytesOptions, InstallError,
    InstallUrlRequest, MAX_UPLOAD_BYTES,
};
use crate::routes::{api_err, api_ok};
use crate::state::{AppState, PluginOAuthPendingState};

const PLUGIN_OAUTH_STATE_TTL: Duration = Duration::from_secs(10 * 60);
const COOKIE_QR_META_TTL: Duration = Duration::from_secs(15 * 60);
const OPEN115_AUTH_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const PLUGIN_AUTH_SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_PLUGIN_AUTH_SESSIONS: usize = 256;
const OAUTH_CALLBACK_RESULT_TTL: Duration = Duration::from_secs(15 * 60);
const PLUGIN_UI_TICKET_TTL: Duration = Duration::from_secs(60);
const MAX_ACTIVE_UI_TICKETS: usize = 512;
const PLUGIN_SECRET_MASK: &str = BULLET_SECRET_SENTINEL;
const DEFAULT_HEXGATE_PLUGIN_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/index.json";
const HEXGATE_EDITION_TAG: &str = "lux-hexgate";
const PLUGIN_SANDBOX_CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'none'; frame-ancestors 'self'; form-action 'none'; base-uri 'none'";

fn configured_hexgate_plugin_registry_url() -> Option<String> {
    match std::env::var("HEXGATE_PLUGIN_REGISTRY_URL") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off" | "none" | "disabled"
                )
            {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Err(_) => {
            if cfg!(test) {
                None
            } else {
                Some(DEFAULT_HEXGATE_PLUGIN_REGISTRY_URL.to_owned())
            }
        }
    }
}

// =============================================================================
// In-Memory Auth / OAuth / UI-Ticket Registries
// =============================================================================

#[derive(Clone)]
struct GuangyaAuthEntry {
    cfg: GuangyaConfig,
    code: GuangyaDeviceCode,
    created_at: Instant,
}

#[derive(Clone)]
struct Cloud189AuthEntry {
    cfg: Cloud189Config,
    session: Cloud189QrSession,
    created_at: Instant,
}

#[derive(Clone)]
struct AlipanAuthEntry {
    cfg: AlipanConfig,
    session: AlipanQrSession,
    created_at: Instant,
}

#[derive(Clone)]
struct Open115AuthEntry {
    client_id: String,
    session: OpenDeviceCodeSession,
    created_at: Instant,
}

#[derive(Clone)]
struct OAuthCallbackResultEntry {
    payload: Value,
    created_at: Instant,
}

#[derive(Clone)]
struct CookieQrMeta {
    auto_complete: bool,
    app: String,
    created_at: Instant,
}

#[derive(Clone)]
struct OAuthStartMeta {
    client_id: String,
    client_secret: String,
    token_url: String,
    base_url: String,
    created_at: Instant,
}

#[derive(Clone)]
struct PluginUiTicketEntry {
    plugin_id: String,
    entry_path: String,
    created_at: Instant,
    expires_at: Instant,
}

static GUANGYA_AUTH_SESSIONS: LazyLock<DashMap<String, GuangyaAuthEntry>> =
    LazyLock::new(DashMap::new);
static CLOUD189_AUTH_SESSIONS: LazyLock<DashMap<String, Cloud189AuthEntry>> =
    LazyLock::new(DashMap::new);
static ALIPAN_AUTH_SESSIONS: LazyLock<DashMap<String, AlipanAuthEntry>> =
    LazyLock::new(DashMap::new);
static OPEN115_AUTH_SESSIONS: LazyLock<DashMap<String, Open115AuthEntry>> =
    LazyLock::new(DashMap::new);
static COOKIE_QR_META: LazyLock<DashMap<String, CookieQrMeta>> = LazyLock::new(DashMap::new);
static OAUTH_CALLBACK_RESULTS: LazyLock<DashMap<String, OAuthCallbackResultEntry>> =
    LazyLock::new(DashMap::new);
static OAUTH_START_META: LazyLock<DashMap<String, OAuthStartMeta>> = LazyLock::new(DashMap::new);
static PLUGIN_UI_TICKETS: LazyLock<DashMap<String, PluginUiTicketEntry>> =
    LazyLock::new(DashMap::new);

pub fn routes() -> Router<AppState> {
    Router::new()
        // Catalog & listing
        .route("/api/plugins", get(list_plugins))
        .route("/api/plugins/catalog", get(get_plugin_catalog))
        // Dynamic form options
        .route(
            "/api/plugins/form-options",
            get(get_form_options).post(post_form_options),
        )
        .route(
            "/api/plugins/{id}/form-options",
            get(get_plugin_form_options).post(post_plugin_form_options),
        )
        // Ephemeral connectivity tests
        .route(
            "/api/plugins/instances/test",
            post(test_plugin_instance_generic),
        )
        .route(
            "/api/plugins/{id}/instances/test",
            post(test_plugin_instance_typed),
        )
        // Instance CRUD & secrets
        .route("/api/plugins/{id}/instances", post(create_plugin_instance))
        .route(
            "/api/plugins/{id}/instances/{instance_id}",
            put(update_plugin_instance).delete(delete_plugin_instance),
        )
        .route(
            "/api/plugins/{id}/secrets/{key}",
            get(get_plugin_secret_status),
        )
        // Universal auth flows (plugin-scoped + generic)
        .route(
            "/api/plugins/auth/{flow}/start",
            post(auth_flow_start_generic),
        )
        .route(
            "/api/plugins/auth/{flow}/status",
            get(auth_flow_status_generic),
        )
        .route(
            "/api/plugins/{id}/auth/{flow}/start",
            post(auth_flow_start_typed),
        )
        .route(
            "/api/plugins/{id}/auth/{flow}/status",
            get(auth_flow_status_typed),
        )
        // OAuth2 PKCE start & redirect callback token exchange
        .route("/api/plugins/oauth/start", post(oauth_start_generic))
        .route("/api/plugins/{id}/oauth/start", post(oauth_start_typed))
        .route("/api/plugins/oauth/callback", get(oauth_callback_generic))
        .route(
            "/api/plugins/{id}/oauth/callback",
            get(oauth_callback_typed),
        )
        .route(
            "/api/plugins/{id}/oauth/callback/{session_id}",
            get(oauth_callback_with_session),
        )
        // Plugin & instance action dispatch (115 coplay_*/QR, Dian115, PT, TG FTS5, cloud drivers)
        .route(
            "/api/plugins/{id}/actions/{action}",
            post(plugin_action_typed),
        )
        .route(
            "/api/plugins/instances/{instance_id}/actions/{action}",
            post(instance_action_generic),
        )
        .route(
            "/api/plugins/{id}/instances/{instance_id}/actions/{action}",
            post(instance_action_typed),
        )
        // Diagnostics
        .route(
            "/api/plugins/instances/{instance_id}/diagnose",
            post(diagnose_instance_generic),
        )
        .route(
            "/api/plugins/{id}/instances/{instance_id}/diagnose",
            post(diagnose_instance_typed),
        )
        // Hot-installable UDS Plugin Packages & Sandbox UI assets / bridge endpoints
        .route("/api/plugins/packages", get(list_plugin_packages))
        .route(
            "/api/plugins/packages/inspect-url",
            post(inspect_package_url),
        )
        .route(
            "/api/plugins/packages/install/upload",
            post(install_package_upload)
                .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES + 2 * 1024 * 1024)),
        )
        .route(
            "/api/plugins/packages/install/url",
            post(install_package_url),
        )
        .route(
            "/api/plugins/packages/{id}/install",
            post(install_builtin_package),
        )
        .route(
            "/api/plugins/packages/{id}/enabled",
            put(set_plugin_package_enabled),
        )
        .route(
            "/api/plugins/packages/{id}/check-update",
            post(check_package_update),
        )
        .route("/api/plugins/packages/{id}/upgrade", post(upgrade_package))
        .route("/api/plugins/packages/{id}", delete(uninstall_package))
        .route(
            "/api/plugins/ui-bridge",
            get(get_ui_bridge).post(get_ui_bridge),
        )
        .route("/api/plugins/{id}/ui-ticket", post(issue_ui_ticket))
        .route("/api/plugins/{id}/ui-assets", get(serve_ui_asset_root))
        .route(
            "/api/plugins/{id}/ui-assets/{*filepath}",
            get(serve_ui_asset),
        )
        .route(
            "/third-party-tools/plugin/{id}",
            get(serve_third_party_plugin_asset_root),
        )
        .route(
            "/third-party-tools/plugin/{id}/{*filepath}",
            get(serve_third_party_plugin_asset),
        )
        .route(
            "/api/plugins/{id}/instances/{instance_id}/ui-config",
            get(get_instance_ui_config)
                .patch(patch_instance_ui_config)
                .put(patch_instance_ui_config),
        )
}

// =============================================================================
// Plugin Normalization & Built-in Manifest Catalog
// =============================================================================

fn normalize_plugin_type(raw: &str) -> String {
    normalize_plugin_id(raw)
}

fn infer_plugin_category(plugin_type: &str) -> &'static str {
    match normalize_plugin_type(plugin_type).as_str() {
        "115" | "webdav" | "alipan" | "123pan" | "cloud189" | "openlist" | "guangyapan"
        | "local" => "storage",
        "pansou" | "dian115" | "tg" | "anime" | "pt" => "source",
        "qbittorrent" | "transmission" => "downloader",
        _ => "other",
    }
}

fn resolve_plugin_category(state: &AppState, plugin_type: &str) -> String {
    let norm = normalize_plugin_type(plugin_type);
    if let Some(cat) = state.plugin_host.resolve_external_category(&norm) {
        let cat_norm = cat.trim().to_ascii_lowercase();
        if matches!(cat_norm.as_str(), "storage" | "source" | "downloader") {
            return cat_norm;
        }
    }
    let trimmed = plugin_type.trim();
    if !trimmed.is_empty()
        && trimmed != norm
        && let Some(cat) = state.plugin_host.resolve_external_category(trimmed)
    {
        let cat_norm = cat.trim().to_ascii_lowercase();
        if matches!(cat_norm.as_str(), "storage" | "source" | "downloader") {
            return cat_norm;
        }
    }
    infer_plugin_category(plugin_type).to_owned()
}

fn effective_instance_category(state: &AppState, inst: &PluginInstanceConfig) -> String {
    let explicit = inst.category.trim().to_ascii_lowercase();
    if matches!(explicit.as_str(), "storage" | "source" | "downloader") {
        return explicit;
    }
    resolve_plugin_category(state, &inst.plugin_type)
}

fn wrap_plugin_descriptor(mut manifest: Value, aliases: &[&str]) -> Value {
    let id = manifest
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let display_name = manifest
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let category = manifest
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("storage")
        .to_owned();
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_owned();
    let description = manifest
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    // Ensure both `settings_schema` and `config_schema` are populated on built-ins EXCEPT `tg`
    // (which relies on `config_schema` native `primary`/`tgAuth`/`advanced` grouping in
    // `SourceInstanceEditorDrawer.tsx` without double-rendering `PluginSchemaForm`).
    if manifest.get("settings_schema").is_none() {
        if id != "tg" {
            let fields = manifest
                .pointer("/config_schema/fields")
                .cloned()
                .unwrap_or_else(|| json!([]));
            if let Some(obj) = manifest.as_object_mut() {
                obj.insert(
                    "settings_schema".into(),
                    json!({
                        "version": 1,
                        "sections": [
                            {
                                "id": "general",
                                "title": "基础配置",
                                "fields": fields,
                            }
                        ]
                    }),
                );
            }
        }
    } else if manifest.get("config_schema").is_none() {
        let mut flat = Vec::new();
        if let Some(sections) = manifest
            .pointer("/settings_schema/sections")
            .and_then(Value::as_array)
        {
            for sec in sections {
                if let Some(fields) = sec.get("fields").and_then(Value::as_array) {
                    flat.extend(fields.iter().cloned());
                }
            }
        }
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert("config_schema".into(), json!({ "fields": flat }));
        }
    }

    if let Some(obj) = manifest.as_object_mut() {
        obj.entry("name").or_insert_with(|| json!(display_name));
        obj.entry("kind").or_insert_with(|| json!(category));
        obj.entry("api_version").or_insert_with(|| json!("vfs.v1"));
        obj.entry("auth_flows").or_insert_with(|| json!([]));
        obj.entry("actions").or_insert_with(|| json!([]));
    }

    let settings_schema_opt = manifest.get("settings_schema").cloned();
    let capabilities = manifest
        .get("capabilities")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let auth_flows = manifest
        .get("auth_flows")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let actions = manifest
        .get("actions")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let flat_fields = manifest
        .pointer("/config_schema/fields")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut descriptor = json!({
        "id": id,
        "aliases": aliases,
        "name": display_name,
        "display_name": display_name,
        "category": category,
        "kind": category,
        "version": version,
        "description": description,
        "running": true,
        "ready": true,
        "status": "ready",
        "builtin": true,
        "embedded": true,
        "source": "builtin",
        "removable": false,
        "has_builtin_fallback": false,
        "binary_path": "embedded-static",
        "capabilities": capabilities,
        "fields": flat_fields,
        "auth_flows": auth_flows,
        "actions": actions,
        "manifest": manifest,
    });
    if let Some(settings_schema) = settings_schema_opt
        && let Some(obj) = descriptor.as_object_mut()
    {
        obj.insert("settings_schema".into(), settings_schema);
    }
    descriptor
}

fn wrap_external_plugin_descriptor(
    ext: &ExternalPluginSnapshot,
    source_label: &str,
    aliases: Value,
    installed_version: Option<&str>,
) -> Value {
    let mut manifest = ext.manifest.clone();
    if !manifest.is_object() {
        manifest = json!({});
    }
    let id = ext.id.clone();
    let display_name = manifest
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&id)
        .to_owned();
    let category = manifest
        .get("category")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&ext.category)
        .to_owned();
    let version = installed_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            manifest
                .get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_owned();
    let description = manifest
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Some(obj) = manifest.as_object_mut() {
        obj.entry("id").or_insert_with(|| json!(id));
        obj.entry("name").or_insert_with(|| json!(display_name));
        obj.entry("display_name")
            .or_insert_with(|| json!(display_name));
        obj.entry("category").or_insert_with(|| json!(category));
        obj.entry("kind").or_insert_with(|| json!(category));
        if !version.is_empty() {
            obj.insert("version".into(), json!(version));
        }
        obj.entry("api_version").or_insert_with(|| json!("vfs.v1"));
        obj.entry("auth_flows").or_insert_with(|| json!([]));
        obj.entry("actions").or_insert_with(|| json!([]));
    }
    let settings_schema_opt = manifest.get("settings_schema").cloned();
    let capabilities = manifest
        .get("capabilities")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let auth_flows = manifest
        .get("auth_flows")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let actions = manifest
        .get("actions")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let flat_fields = manifest
        .pointer("/config_schema/fields")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut desc = json!({
        "id": id,
        "aliases": aliases,
        "name": display_name,
        "display_name": display_name,
        "category": category,
        "kind": category,
        "version": version,
        "description": description,
        "running": ext.running,
        "ready": ext.running,
        "status": if ext.running { "ready" } else { "stopped" },
        "builtin": false,
        "embedded": false,
        "source": source_label,
        "removable": ext.removable,
        "has_builtin_fallback": ext.has_builtin_fallback || source_label == "override",
        "binary_path": ext.binary_path,
        "socket_path": ext.socket_path,
        "capabilities": capabilities,
        "fields": flat_fields,
        "auth_flows": auth_flows,
        "actions": actions,
        "manifest": manifest,
    });
    if let Some(settings_schema) = settings_schema_opt
        && let Some(obj) = desc.as_object_mut()
    {
        obj.insert("settings_schema".into(), settings_schema);
    }
    desc
}

fn merged_plugin_catalog(state: &AppState) -> Vec<Value> {
    let mut catalog = builtin_plugin_catalog();
    let records = state.plugin_installer.list_installed_records();
    for ext in state.plugin_host.list_known_external_plugins() {
        let installed_ver = records.get(&ext.id).map(|r| r.version.as_str());
        if let Some(slot) = catalog
            .iter_mut()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(ext.id.as_str()))
        {
            let aliases = slot.get("aliases").cloned().unwrap_or_else(|| json!([]));
            *slot = wrap_external_plugin_descriptor(&ext, "override", aliases, installed_ver);
        } else {
            catalog.push(wrap_external_plugin_descriptor(
                &ext,
                "external",
                json!([]),
                installed_ver,
            ));
        }
    }
    catalog
}

fn builtin_plugin_catalog() -> Vec<Value> {
    let ver = env!("CARGO_PKG_VERSION");
    vec![
        // ---- Storage Drivers (115 + 6 Cloud Drivers + Local) ----
        wrap_plugin_descriptor(
            json!({
                "id": "115",
                "category": "storage",
                "display_name": "115 网盘",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "115 网盘 Cookie / 开放平台双通道驱动（302 直链、秒传、转存、离线下载）",
                "capabilities": [
                    "vfs_read", "vfs_write", "tree_export", "search", "upload_stream",
                    "space_info", "stream_resolve", "rapid_upload", "share_transfer",
                    "offline_download", "playback_lease", "pickcode_lookup"
                ],
                "default_policy": { "api_qps": 1, "download_qps": 1, "max_concurrent": 3 },
                "auth_flows": [
                    { "id": "cookie_qrcode", "title": "115 App 扫码登录", "kind": "qrcode" },
                    { "id": "open_qrcode", "title": "115 开放平台扫码登录", "kind": "qrcode" },
                    { "id": "open_oauth", "title": "115 开放平台 OAuth 授权", "kind": "oauth" }
                ],
                "actions": [
                    { "id": "signin", "title": "每日签到", "description": "执行当前 115 Cookie 账号每日签到" },
                    { "id": "account_info", "title": "查询账号信息", "description": "查询 115 账号 VIP 到期与容量信息" },
                    {
                        "id": "share_list",
                        "title": "115 分享目录列表",
                        "description": "递归读取 115 分享链接中的文件清单供精准选集转存",
                        "input_schema": {
                            "fields": [
                                { "key": "link", "label": "分享链接", "type": "text", "required": true, "placeholder": "https://115.com/s/xxxx?password=yyyy" }
                            ]
                        }
                    },
                    {
                        "id": "share_transfer",
                        "title": "115 分享链接转存",
                        "description": "解析 115 分享链接并转存至指定网盘目录",
                        "input_schema": {
                            "fields": [
                                { "key": "link", "label": "分享链接", "type": "text", "required": true, "placeholder": "https://115.com/s/xxxx?password=yyyy" },
                                { "key": "save_path", "label": "保存路径", "type": "text", "required": true, "placeholder": "/待整理" }
                            ]
                        }
                    },
                    {
                        "id": "offline_add",
                        "title": "添加离线下载",
                        "description": "向当前 115 账号提交磁力或 HTTP 离线任务",
                        "input_schema": {
                            "fields": [
                                { "key": "urls", "label": "下载链接", "type": "text", "required": true, "placeholder": "支持换行分隔多个链接" },
                                { "key": "dir_id", "label": "目标目录 ID", "type": "text", "default": "0" }
                            ]
                        }
                    },
                    {
                        "id": "offline_list",
                        "title": "离线任务列表",
                        "description": "分页查询 115 离线下载任务状态与配额",
                        "input_schema": {
                            "fields": [
                                { "key": "page", "label": "页码", "type": "number", "default": 1 }
                            ]
                        }
                    },
                    {
                        "id": "offline_delete",
                        "title": "删除离线任务",
                        "description": "按 info_hash 批量删除 115 离线任务",
                        "input_schema": {
                            "fields": [
                                { "key": "hashes", "label": "任务 Hash 列表", "type": "text", "required": true },
                                { "key": "delete_files", "label": "同时删除源文件", "type": "boolean", "default": false }
                            ]
                        }
                    },
                    {
                        "id": "offline_clear",
                        "title": "清理离线任务",
                        "description": "按状态标志清理 115 离线任务（0=已完成,1=全部,2=失败,3=进行中,4=已完成含文件,5=全部含文件）",
                        "input_schema": {
                            "fields": [
                                { "key": "clear_flag", "label": "清理标志", "type": "number", "default": 0 }
                            ]
                        }
                    },
                    { "id": "cookie_qrcode_result", "title": "获取 115 扫码结果", "description": "换取 115 App 扫码登录 Cookie 凭证" },
                    { "id": "coplay_status", "title": "同播复制状态", "description": "查看 115 同播复制活跃会话、待清理副本与目录缓存统计" },
                    { "id": "coplay_cleanup", "title": "清理过期同播副本", "description": "立即扫描并删除已过期的 115 同播复制临时副本" },
                    { "id": "coplay_reset", "title": "重置同播复制缓存", "description": "清空 115 同播复制会话与目录缓存状态" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "auth_mode", "label": "认证方式", "type": "select", "default": "cookie", "options": ["cookie", "open115"] },
                        { "key": "role", "label": "账号角色", "type": "select", "default": "main", "options": ["main", "guest", "personal"] },
                        { "key": "token", "label": "115 Cookie", "type": "password", "secret": true, "placeholder": "UID=...; CID=...; SEID=...; KID=..." },
                        { "key": "refresh_token", "label": "开放平台 Refresh Token（open115 模式）", "type": "password", "secret": true },
                        { "key": "root_path", "label": "根目录", "type": "text", "default": "/" },
                        { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "redirect", "options": ["auto", "redirect", "proxy"] }
                    ]
                }
            }),
            &["p115"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "webdav",
                "category": "storage",
                "display_name": "WebDAV",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "标准 WebDAV 存储驱动（Basic/Digest/Bearer，支持流式代理与 302）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "upload_stream", "stream_resolve"],
                "default_policy": { "api_qps": 0, "download_qps": 0, "max_concurrent": 0 },
                "auth_flows": [],
                "actions": [
                    { "id": "space_info", "title": "查询容量信息", "description": "查询 WebDAV 存储空间信息" },
                    { "id": "list_root", "title": "列出根目录", "description": "读取 WebDAV 根目录条目" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "服务地址 Base URL", "type": "url", "required": true, "placeholder": "https://example.com/dav" },
                        { "key": "root_path", "label": "远程根路径 Root Path", "type": "text", "default": "/", "placeholder": "/" },
                        { "key": "username", "label": "用户名", "type": "text", "placeholder": "username" },
                        { "key": "password", "label": "密码", "type": "password", "secret": true, "placeholder": "••••••••" },
                        { "key": "token", "label": "Bearer Token（可选）", "type": "password", "secret": true, "placeholder": "可选静态令牌", "help": "填写后优先使用 Bearer 鉴权" },
                        { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "auto", "options": ["auto", "redirect", "proxy"] },
                        { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                    ]
                }
            }),
            &[],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "openlist",
                "category": "storage",
                "display_name": "OpenList / AList",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "OpenList / AList v3 存储驱动（JWT 鉴权、302 直链重定向、文件管理）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "search", "upload_stream", "stream_resolve"],
                "default_policy": { "api_qps": 0, "download_qps": 0, "max_concurrent": 0 },
                "auth_flows": [],
                "actions": [
                    { "id": "space_info", "title": "查询容量信息", "description": "查询 OpenList 存储空间信息" },
                    { "id": "list_root", "title": "列出根目录", "description": "读取 OpenList 根目录条目" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "服务地址 Base URL", "type": "url", "required": true, "placeholder": "http://127.0.0.1:5244" },
                        { "key": "root_path", "label": "远程根路径 Root Path", "type": "text", "default": "/", "placeholder": "/" },
                        { "key": "token", "label": "API Token（优先于账密）", "type": "password", "secret": true, "placeholder": "可选静态令牌", "help": "推荐优先使用长期 Token；未填时使用用户名密码登录" },
                        { "key": "username", "label": "用户名（若用 Token 可留空）", "type": "text", "placeholder": "username" },
                        { "key": "password", "label": "密码", "type": "password", "secret": true, "placeholder": "••••••••" },
                        { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "auto", "options": ["auto", "redirect", "proxy"] },
                        { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                    ]
                }
            }),
            &["alist"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "alipan",
                "category": "storage",
                "display_name": "阿里云盘 (OpenAPI)",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "阿里云盘官方 OpenAPI 驱动（资源库/备份盘、自建 OAuth 扫码、秒传与 302 直链）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "search", "upload_stream", "space_info", "stream_resolve"],
                "default_policy": { "api_qps": 3, "download_qps": 1, "max_concurrent": 3 },
                "auth_flows": [
                    {
                        "id": ALIPAN_AUTH_FLOW_ID,
                        "title": "阿里云盘 App 扫码授权（自有应用）",
                        "kind": ALIPAN_AUTH_FLOW_KIND,
                        "param_fields": ["client_id", "client_secret", "base_url"]
                    }
                ],
                "actions": [
                    { "id": "account_info", "title": "查询账号与空间信息", "description": "获取阿里云盘用户 ID、当前 Drive ID 与总/已用空间" }
                ],
                "settings_schema": {
                    "version": 1,
                    "sections": [
                        {
                            "id": "auth",
                            "title": "OpenAPI 鉴权",
                            "description": "兼容 OpenList aliyundrive_open 刷新方式：填写自有 ClientID/Secret 后可点击上方按钮直接扫码拿 Token；也可启用在线刷新 API 或直接粘贴 Refresh Token。",
                            "fields": [
                                { "key": "refresh_token", "label": "Refresh Token", "type": "password", "secret": true, "placeholder": "阿里云盘 OpenAPI refresh_token（扫码可自动回填）" },
                                { "key": "use_online_api", "label": "使用在线刷新 API", "type": "boolean", "default": true, "help": "未填写自有 ClientID/Secret 时通过在线 API 刷新令牌；使用自有应用扫码后会自动关闭此项" },
                                { "key": "api_url_address", "label": "在线刷新 API 地址", "type": "url", "default": "https://api.oplist.org/alicloud/renewapi", "placeholder": "https://api.oplist.org/alicloud/renewapi" },
                                { "key": "alipan_type", "label": "在线刷新凭证类型", "type": "select", "default": "default", "options": ["default", "alipanTV"] },
                                { "key": "client_id", "label": "自有 Client ID（可选）", "type": "text", "placeholder": "自有应用扫码或本地刷新时必填" },
                                { "key": "client_secret", "label": "自有 Client Secret（可选）", "type": "password", "secret": true, "placeholder": "自有应用扫码或本地刷新时必填" },
                                { "key": "token", "label": "静态 Access Token（可选）", "type": "password", "secret": true, "placeholder": "仅当手动维护短期令牌时填写" },
                                { "key": "base_url", "label": "自定义 OpenAPI 域名（可选）", "type": "url", "placeholder": "https://openapi.alipan.com" }
                            ]
                        },
                        {
                            "id": "storage",
                            "title": "网盘空间与播放",
                            "fields": [
                                { "key": "drive_type", "label": "空间类型", "type": "select", "default": "resource", "options": ["resource", "backup", "default"], "help": "resource=资源库，backup=备份盘" },
                                { "key": "root_path", "label": "远程根路径", "type": "text", "default": "/", "placeholder": "/" },
                                { "key": "root_folder_id", "label": "根目录 ID（可选，默认 root）", "type": "text", "placeholder": "root" },
                                { "key": "remove_way", "label": "删除方式", "type": "select", "default": "trash", "options": ["trash", "delete"] },
                                { "key": "rapid_upload", "label": "启用秒传检测", "type": "boolean", "default": true },
                                { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "redirect", "options": ["auto", "redirect", "proxy"] },
                                { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                            ]
                        }
                    ]
                }
            }),
            &["aliyun"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "123pan",
                "category": "storage",
                "display_name": "123云盘 (OpenAPI)",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "123 云盘官方 OpenAPI 驱动（Client Credentials、直链/302 播放、离线下载）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "search", "upload_stream", "space_info", "stream_resolve", "offline_download"],
                "default_policy": { "api_qps": 8, "download_qps": 4, "max_concurrent": 4 },
                "auth_flows": [],
                "actions": [
                    { "id": "account_info", "title": "查询账号与空间信息", "description": "获取 123云盘 UID、昵称、会员状态、空间用量及剩余直链流量" },
                    {
                        "id": "offline_download",
                        "title": "提交离线下载任务",
                        "description": "通过 123 OpenAPI 提交 HTTP/HTTPS 离线下载任务",
                        "input_schema": {
                            "fields": [
                                { "key": "url", "label": "下载链接", "type": "url", "required": true, "placeholder": "https://example.com/video.mkv" },
                                { "key": "dir_id", "label": "目标目录 ID（可选）", "type": "text", "placeholder": "留空保存到默认离线目录" },
                                { "key": "file_name", "label": "自定义文件名（可选）", "type": "text", "placeholder": "留空自动识别" }
                            ]
                        }
                    },
                    {
                        "id": "offline_status",
                        "title": "查询离线任务进度",
                        "description": "根据离线下载返回的 TaskID 查询当前下载进度与状态",
                        "input_schema": {
                            "fields": [
                                { "key": "task_id", "label": "离线任务 ID", "type": "text", "required": true, "placeholder": "输入提交离线任务时返回的 task_id" }
                            ]
                        }
                    }
                ],
                "settings_schema": {
                    "version": 1,
                    "sections": [
                        {
                            "id": "auth",
                            "title": "开放平台鉴权",
                            "description": "在 123云盘开放平台 (123pan.com/developer) 获取 ClientID 与 ClientSecret，或直接填入 Access Token。",
                            "fields": [
                                { "key": "client_id", "label": "Client ID", "type": "text", "placeholder": "开放平台应用 ClientID" },
                                { "key": "client_secret", "label": "Client Secret", "type": "password", "secret": true, "placeholder": "开放平台应用 ClientSecret" },
                                { "key": "token", "label": "Access Token（可选，优先于 ClientID）", "type": "password", "secret": true, "placeholder": "已有静态 Access Token 时可直填" },
                                { "key": "base_url", "label": "自定义 API 地址（可选）", "type": "url", "placeholder": "https://open-api.123pan.com", "help": "留空使用官方开放平台地址" }
                            ]
                        },
                        {
                            "id": "storage",
                            "title": "目录与播放",
                            "fields": [
                                { "key": "root_path", "label": "远程根路径", "type": "text", "default": "/", "placeholder": "/" },
                                { "key": "root_folder_id", "label": "根目录 ID（可选，优先于根路径）", "type": "text", "placeholder": "0" },
                                { "key": "use_direct_link", "label": "优先使用直链空间接口", "type": "boolean", "default": false },
                                { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "redirect", "options": ["auto", "redirect", "proxy"] },
                                { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                            ]
                        }
                    ]
                }
            }),
            &["pan123"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "cloud189",
                "category": "storage",
                "display_name": "天翼云盘 (PC协议)",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "天翼云盘 PC 扫码驱动（个人盘 / 家庭云、HMAC 签名直链与文件管理）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "search", "upload_stream", "space_info", "stream_resolve"],
                "default_policy": { "api_qps": 5, "download_qps": 3, "max_concurrent": 4 },
                "auth_flows": [
                    {
                        "id": CLOUD189_AUTH_FLOW_ID,
                        "title": "天翼云盘 App 扫码登录",
                        "kind": CLOUD189_AUTH_FLOW_KIND
                    }
                ],
                "actions": [
                    { "id": "account_info", "title": "查询账号与容量信息", "description": "获取天翼云盘登录账号、个人云/家庭云容量及家庭云列表" }
                ],
                "settings_schema": {
                    "version": 1,
                    "sections": [
                        {
                            "id": "auth",
                            "title": "账号授权",
                            "description": "推荐点击「天翼云盘 App 扫码登录」自动回填 Access Token 与 Refresh Token，避免密码登录触发短信或图形验证码风控。",
                            "fields": [
                                { "key": "refresh_token", "label": "Refresh Token（推荐，用于自动续期）", "type": "password", "secret": true, "placeholder": "扫码登录自动回填" },
                                { "key": "access_token", "label": "Access Token（可选）", "type": "password", "secret": true, "placeholder": "扫码登录自动回填" }
                            ]
                        },
                        {
                            "id": "storage",
                            "title": "个人云 / 家庭云与播放",
                            "fields": [
                                { "key": "drive_type", "label": "云盘空间", "type": "select", "default": "personal", "options": ["personal", "family"], "help": "personal=个人云，family=家庭云" },
                                { "key": "family_id", "label": "家庭云 ID（仅家庭云，留空自动探测）", "type": "text", "placeholder": "留空自动获取第一个家庭云" },
                                { "key": "root_path", "label": "远程根路径", "type": "text", "default": "/", "placeholder": "/" },
                                { "key": "root_folder_id", "label": "根目录 ID（可选）", "type": "text", "placeholder": "个人云默认 -11，家庭云默认为空" },
                                { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "redirect", "options": ["auto", "redirect", "proxy"] },
                                { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                            ]
                        }
                    ]
                }
            }),
            &["189"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "guangyapan",
                "category": "storage",
                "display_name": "光鸭云盘 (迅雷)",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "光鸭云盘（GuangyaPan）OAuth 设备码驱动（302 直链、秒传、云端收藏离线任务）",
                "capabilities": ["vfs_read", "vfs_write", "tree_export", "search", "upload_stream", "space_info", "stream_resolve", "offline_download"],
                "default_policy": { "api_qps": 4, "download_qps": 3, "max_concurrent": 4 },
                "auth_flows": [
                    {
                        "id": GUANGYA_AUTH_FLOW_ID,
                        "title": "光鸭云盘扫码授权",
                        "kind": GUANGYA_AUTH_FLOW_KIND,
                        "param_fields": ["device_id"]
                    }
                ],
                "actions": [
                    { "id": "account_info", "title": "查询账号与空间资产", "description": "获取光鸭云盘用户信息、VIP 状态、总/已用空间及剩余直链流量" },
                    {
                        "id": "offline_download",
                        "title": "提交云添加离线任务",
                        "description": "支持磁力链接 (magnet)、ed2k、迅雷链与 HTTP/HTTPS 链接云添加",
                        "input_schema": {
                            "fields": [
                                { "key": "url", "label": "资源链接", "type": "text", "required": true, "placeholder": "magnet:?xt=urn:btih:..." },
                                { "key": "parent_id", "label": "目标目录 ID（可选）", "type": "text", "placeholder": "留空保存到当前根目录" },
                                { "key": "new_name", "label": "自定义名称（可选）", "type": "text", "placeholder": "留空使用默认名称" }
                            ]
                        }
                    },
                    {
                        "id": "offline_tasks",
                        "title": "查询离线任务列表",
                        "description": "查看最近的光鸭云添加离线任务状态，或按指定 TaskID 筛选",
                        "input_schema": {
                            "fields": [
                                { "key": "task_id", "label": "指定任务 ID（可选）", "type": "text", "placeholder": "留空列出最近的离线任务" },
                                { "key": "limit", "label": "返回条数", "type": "number", "default": 20, "placeholder": "20" }
                            ]
                        }
                    }
                ],
                "settings_schema": {
                    "version": 1,
                    "sections": [
                        {
                            "id": "auth",
                            "title": "账号凭证",
                            "description": "推荐点击「光鸭云盘扫码授权」自动获取并回填凭证；也可手动填写 Access Token / Refresh Token。",
                            "fields": [
                                { "key": "refresh_token", "label": "Refresh Token（推荐，用于自动续期）", "type": "password", "secret": true, "placeholder": "扫码授权自动回填" },
                                { "key": "access_token", "label": "Access Token（可选）", "type": "password", "secret": true, "placeholder": "已有短期令牌时可填写" },
                                { "key": "device_id", "label": "Device ID（可选）", "type": "text", "placeholder": "留空自动生成 32 位十六进制设备标识" }
                            ]
                        },
                        {
                            "id": "storage",
                            "title": "目录与播放",
                            "fields": [
                                { "key": "root_path", "label": "远程根路径", "type": "text", "default": "/", "placeholder": "/" },
                                { "key": "root_folder_id", "label": "根目录 ID（可选，优先于根路径）", "type": "text", "placeholder": "留空为云盘根目录" },
                                { "key": "stream_mode", "label": "播放模式", "type": "select", "default": "redirect", "options": ["auto", "redirect", "proxy"] },
                                { "key": "insecure_tls", "label": "跳过 TLS 证书校验", "type": "boolean", "default": false }
                            ]
                        }
                    ]
                }
            }),
            &["guangya"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "local",
                "category": "storage",
                "display_name": "本地文件系统",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "挂载本机或外接硬盘目录作为存储源",
                "capabilities": ["vfs_read", "vfs_write", "stream_resolve"],
                "auth_flows": [],
                "actions": [
                    { "id": "space_info", "title": "查询磁盘空间", "description": "查询本地挂载目录磁盘空间" },
                    { "id": "list_root", "title": "列出根目录", "description": "读取本地目录内容" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "本地目录路径", "type": "text", "required": true }
                    ]
                }
            }),
            &["localfs"],
        ),
        // ---- Resource Sources (5 Built-in Sources) ----
        wrap_plugin_descriptor(
            json!({
                "id": "pansou",
                "category": "source",
                "display_name": "PanSou 多网盘聚合源",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "PanSou 聚合网盘搜索源（支持 115 / 夸克 / 阿里 / 天翼等云盘筛选与被动 Feed）",
                "capabilities": ["source_search", "source_feed", "source_diagnose", "source_cloud_share"],
                "default_policy": { "api_qps": 1, "min_interval_sec": 1.5, "jitter_ratio": 0.2, "max_concurrent": 2 },
                "auth_flows": [],
                "actions": [
                    { "id": "diagnose", "title": "连通性诊断", "description": "检测 PanSou 服务健康状态与搜索返回样本" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "PanSou 服务地址", "type": "url", "required": true, "placeholder": "http://127.0.0.1:8888" },
                        { "key": "token", "label": "API Token（可选）", "type": "password", "secret": true, "placeholder": "Bearer Token 或 X-API-Key" },
                        { "key": "cloud_types", "label": "网盘类型过滤（可选）", "type": "text", "placeholder": "115,quark,123,aliyun,baidu,magnet" },
                        { "key": "feed_keywords", "label": "被动 Feed 关键词（可选）", "type": "text", "placeholder": "4K,HDR,杜比视界" },
                        { "key": "proxy_url", "label": "独立代理地址（可选，留空遵循「使用系统代理」开关）", "type": "text" },
                        { "key": "timeout_sec", "label": "请求超时（秒）", "type": "number", "default": 20 }
                    ]
                }
            }),
            &[],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "dian115",
                "category": "source",
                "display_name": "颠影（MADREEL）115 影视库",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "点115 / MADREEL 协议源（多账号池、Turnstile、积分预算护栏、大包/公开合集与 11 项标准动作）",
                "capabilities": ["source_search", "source_payload", "source_diagnose", "source_cloud_share", "source_tmdb_indexed"],
                "default_policy": { "api_qps": 0.8, "min_interval_sec": 1.0, "jitter_ratio": 0.2, "max_concurrent": 2 },
                "scheduled_actions": [
                    {
                        "id": "auto_signin",
                        "action_id": "checkin",
                        "title": "自动签到",
                        "default_cron": "0 5 8 * * *",
                        "enable_extra_key": "auto_signin",
                        "mode_extra_key": "signin_mode",
                        "catchup_after_hour": 8
                    }
                ],
                "ui_entry": {
                    "enabled": true,
                    "title": "颠影资源与权益",
                    "description": "多账号积分/解锁额度看板、大包专区搜索与解锁投递、公开片单浏览与一键订阅",
                    "entry_path": "index.html",
                    "width": "1060px",
                    "height": 720,
                    "permissions": ["action", "dispatch_source", "read_subscriptions", "read_search_meta", "create_subscription"]
                },
                "auth_flows": [],
                "actions": [
                    { "id": "checkin", "title": "立即签到", "description": "调用颠影每日签到接口获取积分" },
                    { "id": "daily_signin", "title": "每日签到（兼容别名）", "description": "执行颠影每日签到获取积分" },
                    { "id": "account_info", "title": "查询账号与积分", "description": "查询所有颠影账号积分、每日解锁额度、VIP 状态与本地解锁缓存统计" },
                    { "id": "account_status", "title": "查询账号状态（兼容别名）", "description": "查询所有颠影账号积分、解锁额度与健康状态" },
                    { "id": "entitlements", "title": "刷新每日解锁额度", "description": "同步所有颠影账号的今日普通解锁与大包解锁剩余额度" },
                    { "id": "list_big_packages", "title": "浏览大包专区", "description": "检索与筛选颠影大包专区资源" },
                    { "id": "big_package_detail", "title": "查看大包详情", "description": "获取指定大包资源的详情与可解锁分享版本" },
                    { "id": "list_collections", "title": "浏览公开片单", "description": "检索与筛选颠影公开片单" },
                    { "id": "collection_detail", "title": "查看片单详情", "description": "获取片单元数据、条目列表与去重后的可订阅 TMDB 影视清单" },
                    { "id": "unlock_share", "title": "手动解锁单个分享", "description": "使用多账号负载均衡手动解锁指定 share_id" },
                    { "id": "unlock_resource", "title": "手动解锁资源（兼容别名）", "description": "使用多账号负载均衡手动解锁指定 share_id / resource_id" },
                    { "id": "relogin", "title": "刷新账号登录态", "description": "使用已保存的邮箱与密码重新登录颠影并刷新 portal_token" },
                    { "id": "test_turnstile", "title": "测试 Turnstile 求解", "description": "按当前站点策略调用 Turnstile 求解服务生成一次登录 token" },
                    { "id": "clear_unlock_cache", "title": "清理本地解锁缓存", "description": "清空本地已解锁链接缓存" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "站点地址", "type": "url", "default": "https://m.dian115.com" },
                        { "key": "username", "label": "登录邮箱", "type": "text" },
                        { "key": "password", "label": "登录密码", "type": "password", "secret": true },
                        { "key": "token", "label": "portal_token Cookie（可选，Turnstile 兜底）", "type": "password", "secret": true, "advanced": true },
                        { "key": "accounts", "label": "多账号列表（每行一个，解锁自动负载均衡）", "type": "textarea", "secret": true },
                        { "key": "turnstile_solver_url", "label": "Turnstile 求解服务地址（可选）", "type": "url", "advanced": true },
                        { "key": "turnstile_solver_key", "label": "Turnstile 求解服务 Key（可选）", "type": "password", "secret": true, "advanced": true },
                        { "key": "auto_unlock_paid", "label": "订阅自动消耗积分解锁", "type": "boolean", "default": false },
                        { "key": "daily_point_budget", "label": "每日自动解锁积分预算", "type": "number", "default": 30 },
                        { "key": "auto_signin", "label": "每日自动签到", "type": "boolean", "default": false },
                        { "key": "signin_mode", "label": "签到模式", "type": "select", "default": "normal", "options": ["normal", "lucky"] }
                    ]
                }
            }),
            &["nullbr"],
        ),
        wrap_plugin_descriptor(
            {
                let tg_presets = preset_channel_groups();
                let tg_115_focus = tg_presets
                    .get("115_focus")
                    .map(|v| v.join(","))
                    .unwrap_or_else(|| {
                        "Lsp115,guaguale115,vip115hot,Channel_Shares_115,tgsearchers7".into()
                    });
                let tg_multi_4k = tg_presets
                    .get("multi_4k")
                    .map(|v| v.join(","))
                    .unwrap_or_else(|| {
                        "Lsp115,vip115hot,Quark_Movies,Aliyun_4K_Movies,alyp_4K_Movies,PanjClub,tgsearchers7".into()
                    });
                let tg_all_rec = tg_presets
                    .get("all_recommended")
                    .map(|v| v.join(","))
                    .unwrap_or_else(|| {
                        "Lsp115,guaguale115,vip115hot,Channel_Shares_115,Quark_Movies,Aliyun_4K_Movies,alyp_4K_Movies,Q66Share,tgsearchers7,PanjClub,yunpanpan,tianyirigeng".into()
                    });
                json!({
                    "id": "tg",
                    "category": "source",
                    "display_name": "Telegram 频道网盘源（公开 + 登录态 + 实时/历史索引）",
                    "version": ver,
                    "api_version": "vfs.v1",
                    "description": "Telegram 公开/私密频道抓取、MTProto 秒级实时监听与 SQLite FTS5 全文历史索引",
                    "capabilities": ["source_search", "source_feed", "source_diagnose", "source_cloud_share"],
                    "default_policy": { "api_qps": 0.5, "min_interval_sec": 2.0, "jitter_ratio": 0.25, "max_concurrent": 2 },
                    "auth_flows": [
                        { "id": "qr_login", "title": "Telegram 扫码登录（私密/需登录频道）", "kind": "qrcode" }
                    ],
                    "actions": [
                        { "id": "submit_2fa", "title": "提交两步验证密码", "description": "为已扫码等待两步验证的 Telegram 登录会话提交 2FA 云端密码" },
                        { "id": "list_channels", "title": "读取已加入频道", "description": "使用当前 Telegram 登录会话拉取账号已加入的公开/私密频道与群组" },
                        { "id": "history_status", "title": "查看历史索引状态", "description": "查看本地 SQLite 历史索引库条目统计、各频道回溯游标与实时回溯进度" },
                        { "id": "sync_latest", "title": "增量同步最新消息", "description": "立即抓取各频道自上次索引以来新发布的消息并写入本地历史索引库" },
                        { "id": "start_backfill", "title": "回溯历史消息建库", "description": "后台限速翻页抓取所配频道的历史消息，建立本地历史资源索引库（支持断点续抓）" },
                        { "id": "stop_backfill", "title": "停止历史回溯", "description": "取消正在运行中的频道历史回溯任务" },
                        { "id": "clear_history", "title": "清空本地历史索引", "description": "清空本地历史索引记录与回溯游标（下次可重新回溯）" },
                        { "id": "realtime_status", "title": "查看实时监听状态", "description": "查看已登录 MTProto 秒级实时监听的连接状态、追踪频道数与最近捕获的资源" },
                        { "id": "search_history", "title": "检索本地历史索引", "description": "在本地 FTS5 历史索引库中按关键词/TMDB/IMDb/豆瓣快速检索" },
                        { "id": "index_stats", "title": "查看索引统计（兼容别名）", "description": "查看本地 FTS5 历史索引条目与频道统计" },
                        { "id": "rebuild_fts", "title": "重建 FTS5 全文索引", "description": "重建本地 Telegram 历史消息 SQLite FTS5 全文索引" },
                        { "id": "status", "title": "查看通道状态", "description": "查看 Telegram 频道索引与实时监听状态" }
                    ],
                    "config_schema": {
                        "fields": [
                            {
                                "key": "channels",
                                "label": "频道列表（支持公开与私密频道）",
                                "type": "textarea",
                                "required": true,
                                "default": tg_115_focus,
                                "placeholder": "Lsp115, https://t.me/+私密邀请码, -1001234567890, https://t.me/c/1234567890/1",
                                "presets": [
                                    {
                                        "label": "115 主力推荐 (5)",
                                        "value": tg_115_focus,
                                        "description": "侧重 115 网盘影视剧集与原盘资源"
                                    },
                                    {
                                        "label": "115+夸克+阿里 4K (7)",
                                        "value": tg_multi_4k,
                                        "description": "兼顾 115 / 夸克 / 阿里高画质 4K 片源"
                                    },
                                    {
                                        "label": "全网盘综合推荐 (12)",
                                        "value": tg_all_rec,
                                        "description": "覆盖 115 / 夸克 / 阿里 / 天翼等常用公开源"
                                    }
                                ],
                                "help": "逗号或换行分隔。公开频道填用户名或 t.me/s/链接；私密/需登录频道支持邀请链接 (t.me/+xxx)、频道 ID (-100...) 或私有消息链接 (t.me/c/...)，扫码登录后也可点击「读取已加入频道」直接勾选"
                            },
                            {
                                "key": "fetch_mode",
                                "label": "抓取模式",
                                "type": "select",
                                "default": "auto",
                                "options": ["auto", "web", "mtproto"],
                                "help": "auto：公开频道优先免登录网页预览，私密频道或网页搜索 0 命中时自动回退 MTProto；web：仅网页预览；mtproto：全部走登录态（历史检索与翻页更全）"
                            },
                            {
                                "key": "cloud_types",
                                "label": "仅保留网盘类型（可选）",
                                "type": "text",
                                "default": "",
                                "placeholder": "115,quark,123,aliyun,magnet",
                                "help": "逗号分隔；留空保留全部可识别网盘，仅用 115 时建议填 115"
                            },
                            {
                                "key": "enable_history_index",
                                "label": "启用本地历史索引库",
                                "type": "boolean",
                                "default": true,
                                "help": "开启后自动将巡检与搜索结果沉淀到本机 SQLite，并支持一键回溯历史消息，搜旧资源毫秒级命中"
                            },
                            {
                                "key": "search_pages",
                                "label": "在线搜索翻页深度",
                                "type": "number",
                                "default": 2,
                                "placeholder": "2",
                                "help": "搜旧资源时单频道最多翻页数（范围 1–5，建议 2–3；越大越深但耗时略增）"
                            },
                            {
                                "key": "enable_global_search",
                                "label": "已登录时启用全账号跨频道搜索",
                                "type": "boolean",
                                "default": true,
                                "help": "扫码登录后自动调用 MTProto 全局搜索（messages.searchGlobal），可搜遍账号已加入的所有频道与群组"
                            },
                            {
                                "key": "enable_realtime_monitor",
                                "label": "已登录时开启 MTProto 秒级实时监听",
                                "type": "boolean",
                                "default": true,
                                "help": "扫码登录后保持 MTProto 长连接，监听频道新消息与编辑补链，秒级写入本地索引库并优先返回给订阅 Feed"
                            },
                            {
                                "key": "realtime_scope",
                                "label": "实时监听范围",
                                "type": "select",
                                "default": "configured",
                                "options": ["configured", "all_joined"],
                                "help": "configured：仅实时捕获当前配置的频道列表；all_joined：实时捕获账号已加入的所有频道与群组"
                            },
                            {
                                "key": "history_backfill_pages",
                                "label": "单次回溯每频道翻页数",
                                "type": "number",
                                "default": 20,
                                "placeholder": "20",
                                "help": "点击「历史索引 → 开始回溯」时每个频道向历史翻取的页数（1–200；网页约 20 条/页，MTProto 约 60 条/页）"
                            },
                            {
                                "key": "history_sync_interval_sec",
                                "label": "自动增量追新间隔（秒）",
                                "type": "number",
                                "default": 180,
                                "placeholder": "180",
                                "help": "启用本地历史索引后，后台自动增量拉取各频道新消息的周期（30–3600 秒，默认 180 秒；填 0 关闭定时追新）。可兜底未加入频道、静音大频道及重启断档"
                            },
                            {
                                "key": "concurrency",
                                "label": "并发抓取数",
                                "type": "number",
                                "default": 4,
                                "placeholder": "4",
                                "help": "同时抓取的频道数量（范围 1–10，建议 4–6，过高可能触发限流）"
                            },
                            {
                                "key": "api_id",
                                "label": "Telegram API ID（私密频道必填）",
                                "type": "number",
                                "default": 0,
                                "placeholder": "例如 12345678",
                                "help": "如需抓取私密或关闭网页预览的频道，请在 https://my.telegram.org/apps 申请"
                            },
                            {
                                "key": "api_hash",
                                "label": "Telegram API Hash（私密频道必填）",
                                "type": "text",
                                "default": "",
                                "placeholder": "32 位十六进制 API Hash"
                            },
                            {
                                "key": "token",
                                "label": "Telegram 登录会话（Session，可选）",
                                "type": "password",
                                "secret": true,
                                "default": "",
                                "placeholder": "点击下方「Telegram 扫码登录」自动填入；编辑时留空保留原会话",
                                "help": "扫码登录后自动生成并保存在本机配置；仅抓取公开频道时可留空"
                            },
                            {
                                "key": "base_url",
                                "label": "Telegram 预览基址（可选）",
                                "type": "url",
                                "default": "https://t.me/s",
                                "placeholder": "https://t.me/s",
                                "help": "网页预览模式可填自建反代地址"
                            },
                            {
                                "key": "proxy_url",
                                "label": "独立代理地址（可选，留空遵循「使用系统代理」开关）",
                                "type": "text",
                                "default": "",
                                "placeholder": "留空默认直连（开启「使用系统代理」后走全局代理）；填 direct 强制直连；或填 http://IP:端口 / socks5://IP:端口",
                                "help": "留空时默认直连，开启实例「使用系统代理」开关后走 Lux「服务器设置 → 网络代理设置」；填写完整代理地址可单独覆盖；填 direct 可强制直连。同时作用于网页预览抓取与 MTProto 登录连接"
                            },
                            {
                                "key": "timeout_sec",
                                "label": "单频道请求超时（秒）",
                                "type": "number",
                                "default": 20
                            }
                        ]
                    }
                })
            },
            &["telegram"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "anime",
                "category": "source",
                "display_name": "动漫 / 公开 BT 源",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "蜜柑计划 / Nyaa / 动漫花园番剧 RSS 订阅与磁力检索",
                "capabilities": ["source_search", "source_feed", "source_payload", "source_diagnose", "source_torrent"],
                "default_policy": { "api_qps": 1.0, "min_interval_sec": 1.5, "jitter_ratio": 0.2, "max_concurrent": 2 },
                "auth_flows": [],
                "actions": [
                    { "id": "diagnose", "title": "连通性诊断", "description": "检测站点 RSS 与搜索可用性" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "site", "label": "站点预设", "type": "select", "required": true, "default": "mikan", "options": ["mikan", "nyaa", "dmhy"] },
                        { "key": "base_url", "label": "站点地址 / 镜像域名（可选）", "type": "url" },
                        { "key": "custom_rss_url", "label": "自定义 RSS 订阅链接（可选）", "type": "url" },
                        { "key": "subgroups", "label": "字幕组 / 发布组白名单（可选）", "type": "text" },
                        { "key": "exclude_keywords", "label": "排除关键词（可选）", "type": "text" },
                        { "key": "nyaa_category", "label": "Nyaa 分类代码（仅 Nyaa 生效）", "type": "text", "default": "1_0" },
                        { "key": "nyaa_filter", "label": "Nyaa 过滤模式（仅 Nyaa 生效）", "type": "select", "default": "0", "options": ["0", "1", "2"] },
                        { "key": "proxy_url", "label": "独立代理地址（可选，留空遵循「使用系统代理」开关）", "type": "text" }
                    ]
                }
            }),
            &["rss", "mikan", "nyaa", "dmhy"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "pt",
                "category": "source",
                "display_name": "声明式 PT 站点引擎",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "内置 28 个中文 PT 站点 + NexusPHP / M-Team API / Torznab / 自定义适配包",
                "capabilities": ["source_search", "source_feed", "source_detail", "source_payload", "source_diagnose", "source_torrent"],
                "default_policy": { "api_qps": 0.33, "min_interval_sec": 3.0, "jitter_ratio": 0.25, "max_concurrent": 1 },
                "auth_flows": [],
                "actions": [
                    { "id": "list_site_catalog", "title": "列出内置与自定义 PT 站点目录", "description": "返回内置站点预设与自定义适配包合并后的站点清单" },
                    { "id": "discover_rss", "title": "自动提取 Passkey 并生成 RSS 链接", "description": "使用当前站点 Cookie 从 usercp.php 自动提取 passkey 并生成标准 torrentrss.php 链接" },
                    { "id": "discover_passkey", "title": "提取 Passkey（兼容别名）", "description": "discover_rss 的兼容别名，提取 Passkey 与自动 RSS 链接" },
                    { "id": "keepalive", "title": "执行网页保活与登录态检测", "description": "Cookie 型站点低频访问首页刷新活跃时间并检测 Cookie 是否失效" },
                    { "id": "checkin", "title": "执行标准 NexusPHP 站点签到", "description": "仅对声明支持无验证码签到的站点执行每日 attendance 签到" },
                    { "id": "fetch_rss", "title": "抓取并解析站点 RSS", "description": "按配置或指定 RSS 链接实时解析最新种子" },
                    { "id": "diagnose", "title": "连通性诊断", "description": "检测 PT 站点登录态、搜索与 RSS 可用性" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "site_id", "label": "站点标识（如 hdsky / mteam）", "type": "text", "required": true, "placeholder": "hdsky" },
                        { "key": "driver", "label": "站点驱动类型", "type": "select", "default": "nexusphp", "options": ["nexusphp", "mteam_api", "custom_script"] },
                        { "key": "base_url", "label": "站点 Web 地址（内置站可留空）", "type": "url" },
                        { "key": "api_url", "label": "API 基地址（API 站必填）", "type": "url" },
                        { "key": "token", "label": "Cookie / API Key", "type": "password", "secret": true },
                        { "key": "passkey", "label": "下载 / RSS Passkey（可选）", "type": "password", "secret": true },
                        { "key": "rss_url", "label": "自定义 RSS 订阅链接（可选）", "type": "url" },
                        { "key": "feed_mode", "label": "被动巡检（Feed）模式", "type": "select", "default": "auto", "options": ["auto", "rss_only", "web_only"] },
                        { "key": "auto_confirm_announcement", "label": "自动确认站点强制公告", "type": "boolean", "default": true },
                        { "key": "keepalive_enabled", "label": "开启低频网页保活", "type": "boolean", "default": true },
                        { "key": "auto_checkin", "label": "开启每日自动签到（仅标准 NexusPHP）", "type": "boolean", "default": false },
                        { "key": "user_agent", "label": "User-Agent", "type": "text" },
                        { "key": "site_config_yaml", "label": "自定义站点 YAML 覆盖（可选）", "type": "textarea" }
                    ]
                }
            }),
            &["torznab"],
        ),
        // ---- Downloaders (2 Built-in Downloaders) ----
        wrap_plugin_descriptor(
            json!({
                "id": "qbittorrent",
                "category": "downloader",
                "display_name": "qBittorrent 下载器",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "qBittorrent WebUI v2 全功能客户端（限速、种子上传、三层路径探测、Tracker 与队列管理）",
                "capabilities": ["download_submit", "download_query", "download_delete", "download_file_select", "download_move", "download_limits"],
                "default_policy": { "api_qps": 5.0, "max_concurrent": 4 },
                "auth_flows": [],
                "actions": [
                    { "id": "status", "title": "查询下载器状态", "description": "获取 qBittorrent 版本与可用磁盘空间" },
                    { "id": "get_limits", "title": "查询限速配置", "description": "获取当前全局上传/下载限速" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "WebUI 地址", "type": "url", "required": true, "placeholder": "http://127.0.0.1:8080" },
                        { "key": "username", "label": "用户名", "type": "text", "placeholder": "admin" },
                        { "key": "password", "label": "密码", "type": "password", "secret": true },
                        { "key": "default_save_path", "label": "默认下载目录（qB 视角）", "type": "text", "placeholder": "/downloads/lux" },
                        { "key": "local_save_path", "label": "本机对应路径（同路径留空）", "type": "text" },
                        { "key": "default_category", "label": "默认分类", "type": "text", "default": "lux" }
                    ]
                }
            }),
            &["qb"],
        ),
        wrap_plugin_descriptor(
            json!({
                "id": "transmission",
                "category": "downloader",
                "display_name": "Transmission 下载器",
                "version": ver,
                "api_version": "vfs.v1",
                "description": "Transmission JSON-RPC 客户端（全任务控制、限速、种子上传与路径自动探测）",
                "capabilities": ["download_submit", "download_query", "download_delete", "download_file_select", "download_move", "download_limits"],
                "default_policy": { "api_qps": 5.0, "max_concurrent": 4 },
                "auth_flows": [],
                "actions": [
                    { "id": "status", "title": "查询下载器状态", "description": "获取 Transmission 版本与可用磁盘空间" },
                    { "id": "get_limits", "title": "查询限速配置", "description": "获取当前全局上传/下载限速" }
                ],
                "config_schema": {
                    "fields": [
                        { "key": "base_url", "label": "RPC 地址", "type": "url", "required": true, "placeholder": "http://127.0.0.1:9091/transmission/rpc" },
                        { "key": "username", "label": "用户名", "type": "text", "placeholder": "transmission" },
                        { "key": "password", "label": "密码", "type": "password", "secret": true },
                        { "key": "default_save_path", "label": "默认下载目录（TR 视角）", "type": "text", "placeholder": "/downloads/lux" },
                        { "key": "local_save_path", "label": "本机对应路径（同路径留空）", "type": "text" }
                    ]
                }
            }),
            &["tr"],
        ),
    ]
}

fn find_builtin_manifest(plugin_id: &str) -> Option<Value> {
    let norm = normalize_plugin_type(plugin_id);
    builtin_plugin_catalog()
        .into_iter()
        .find(|d| d.get("id").and_then(Value::as_str) == Some(norm.as_str()))
        .and_then(|d| d.get("manifest").cloned())
}

// =============================================================================
// Catalog & Instance CRUD
// =============================================================================

#[derive(Deserialize, Default)]
struct ListPluginsQuery {
    #[serde(default)]
    category: String,
    #[serde(default)]
    include_uninstalled: bool,
}

fn apply_embedded_descriptor_state(
    desc: &mut Value,
    cfg: &HexgateConfig,
    has_external_pkg: bool,
    external_running: Option<bool>,
) {
    let Some(id) = desc.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let is_core = is_embedded_core_builtin(&id);
    let installed = cfg.is_plugin_installed_in_embedded(&id, has_external_pkg);
    let disabled = cfg.plugins.is_plugin_disabled(&id);
    let (configured_count, active_count) = cfg.count_plugin_configurations(&id);
    let configured = configured_count > 0;
    let enabled = installed && !disabled && active_count > 0;
    let running = if has_external_pkg {
        external_running.unwrap_or(false) && enabled
    } else {
        enabled
    };
    let status = if !installed {
        "not_installed"
    } else if disabled {
        "disabled"
    } else if enabled {
        if running { "ready" } else { "stopped" }
    } else if configured {
        "disabled"
    } else {
        "unconfigured"
    };
    if let Some(obj) = desc.as_object_mut() {
        obj.insert("installed".into(), json!(installed));
        obj.insert("builtin".into(), json!(is_core && !has_external_pkg));
        obj.insert("embedded".into(), json!(is_core && !has_external_pkg));
        obj.insert("enabled".into(), json!(enabled));
        obj.insert("configured".into(), json!(configured));
        obj.insert("instance_count".into(), json!(configured_count));
        obj.insert("active_instance_count".into(), json!(active_count));
        obj.insert("running".into(), json!(running));
        obj.insert("ready".into(), json!(running));
        obj.insert("status".into(), json!(status));
        obj.insert(
            "removable".into(),
            json!(has_external_pkg || (installed && !is_core)),
        );
        if !has_external_pkg && !is_core {
            obj.insert("source".into(), json!("catalog"));
        }
    }
}

async fn list_plugins(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListPluginsQuery>,
) -> Json<Value> {
    let filter_cat = q.category.trim().to_ascii_lowercase();
    let use_filter = !filter_cat.is_empty() && filter_cat != "all";

    let raw_cfg = state.config.read().clone();
    let masked = raw_cfg.masked_for_api();
    let source_order: Vec<String> = masked
        .subscription
        .source_order
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let embedded = state.is_embedded_in_lux();
    let existing_instance_types: HashSet<String> = raw_cfg
        .plugins
        .instances
        .iter()
        .map(|i| normalize_plugin_type(&i.plugin_type))
        .collect();
    let catalog: Vec<Value> = merged_plugin_catalog(&state)
        .into_iter()
        .filter_map(|mut p| {
            if use_filter
                && !p
                    .get("category")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == filter_cat)
            {
                return None;
            }
            if embedded {
                let id = p.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let source = p.get("source").and_then(Value::as_str).unwrap_or("builtin");
                let has_ext = source == "external" || source == "override";
                let ext_running =
                    has_ext.then(|| p.get("running").and_then(Value::as_bool).unwrap_or(false));
                apply_embedded_descriptor_state(&mut p, &raw_cfg, has_ext, ext_running);
                let is_installed = p.get("installed").and_then(Value::as_bool).unwrap_or(false);
                if !q.include_uninstalled && !is_installed && !existing_instance_types.contains(&id)
                {
                    return None;
                }
            }
            Some(p)
        })
        .collect();
    let mut instances: Vec<PluginInstanceConfig> = raw_cfg
        .plugins
        .instances
        .iter()
        .zip(masked.plugins.instances)
        .filter_map(|(raw_inst, masked_inst)| {
            let effective_cat = effective_instance_category(&state, raw_inst);
            if use_filter && !effective_cat.eq_ignore_ascii_case(&filter_cat) {
                return None;
            }
            let mut out = mask_plugin_instance_with_bullets(&state, raw_inst, masked_inst);
            out.category = effective_cat;
            Some(out)
        })
        .collect();

    if filter_cat == "source" && !source_order.is_empty() {
        let rank_of = |id: &str| {
            source_order
                .iter()
                .position(|s| s.eq_ignore_ascii_case(id))
                .unwrap_or(usize::MAX)
        };
        instances.sort_by_key(|inst| rank_of(&inst.id));
    }

    Json(json!({
        "plugins": catalog,
        "catalog": catalog,
        "instances": instances,
        "source_order": source_order,
        "registered_drivers": state.drivers.list(),
        "registered_sources": state.sources.iter().map(|e| e.key().clone()).collect::<Vec<_>>(),
        "registered_downloaders": state.downloaders.iter().map(|e| e.key().clone()).collect::<Vec<_>>(),
        "data": {
            "plugins": catalog,
            "instances": instances,
            "source_order": source_order,
        }
    }))
}

async fn get_plugin_catalog(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListPluginsQuery>,
) -> Response {
    let filter_cat = q.category.trim().to_ascii_lowercase();
    let use_filter = !filter_cat.is_empty() && filter_cat != "all";
    let catalog: Vec<Value> = merged_plugin_catalog(&state)
        .into_iter()
        .filter(|p| {
            !use_filter
                || p.get("category")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == filter_cat)
        })
        .collect();
    let total = catalog.len();
    api_ok(json!({
        "catalog": catalog,
        "plugins": catalog,
        "total": total,
        "data": catalog,
    }))
}

fn pt_instance_effective_driver(inst: &PluginInstanceConfig) -> String {
    let explicit = extra_str(inst, "driver");
    if !explicit.is_empty() {
        return explicit.to_ascii_lowercase();
    }
    let raw_kind = inst.plugin_type.trim().to_ascii_lowercase();
    if raw_kind == "torznab" {
        return "torznab".into();
    }
    let site_id = {
        let s = extra_str(inst, "site_id");
        if !s.is_empty() { s } else { inst.id.clone() }
    };
    if let Some(preset) = ptcatalog::find_builtin_by_id(&site_id)
        && !preset.driver.trim().is_empty()
    {
        return preset.driver.trim().to_ascii_lowercase();
    }
    ptcatalog::DRIVER_NEXUSPHP.to_owned()
}

fn pt_instance_needs_auto_rss_fill(inst: &PluginInstanceConfig, force: bool) -> bool {
    if !inst.enabled || normalize_plugin_type(&inst.plugin_type) != "pt" {
        return false;
    }
    if pt_instance_effective_driver(inst) != ptcatalog::DRIVER_NEXUSPHP {
        return false;
    }
    let has_cookie = !inst.token.trim().is_empty() || !extra_str(inst, "cookie").is_empty();
    let has_passkey = !extra_str(inst, "passkey").is_empty();
    let has_auto_rss = !extra_str(inst, "auto_rss_url").is_empty();
    if !has_cookie && !has_passkey {
        return false;
    }
    if force {
        return true;
    }
    !has_passkey || !has_auto_rss
}

async fn auto_fill_pt_rss_for_instance(state: &AppState, instance_id: &str, force: bool) -> bool {
    let inst = {
        let cfg = state.config.read();
        cfg.plugins
            .instances
            .iter()
            .find(|i| i.id.eq_ignore_ascii_case(instance_id))
            .cloned()
    };
    let Some(inst) = inst else {
        return false;
    };
    if !pt_instance_needs_auto_rss_fill(&inst, force) {
        return false;
    }
    let Ok(src) = build_pt_source(state, &inst) else {
        return false;
    };
    let Ok(res) = tokio::time::timeout(Duration::from_secs(8), src.discover_rss(force)).await
    else {
        return false;
    };
    let pk = res.passkey.trim().to_owned();
    let auto_rss = res.auto_rss_url.trim().to_owned();
    if !res.supported || (pk.is_empty() && auto_rss.is_empty()) {
        return false;
    }

    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    let mut changed = false;
    if let Some(slot) = next
        .plugins
        .instances
        .iter_mut()
        .find(|i| i.id.eq_ignore_ascii_case(instance_id))
    {
        let cur_pk = extra_str(slot, "passkey");
        if !pk.is_empty() && (cur_pk.is_empty() || force) && cur_pk != pk {
            slot.extra
                .insert("passkey".into(), serde_yaml_ng::Value::String(pk));
            changed = true;
        }
        let cur_auto = extra_str(slot, "auto_rss_url");
        if !auto_rss.is_empty() && cur_auto != auto_rss {
            slot.extra.insert(
                "auto_rss_url".into(),
                serde_yaml_ng::Value::String(auto_rss),
            );
            changed = true;
        }
    }
    if !changed {
        return false;
    }
    if state.persist_config(None, next.clone()).is_ok() {
        state.after_config_saved(&old_cfg, &next).await;
        return true;
    }
    false
}

async fn create_plugin_instance(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    Json(mut inst): Json<PluginInstanceConfig>,
) -> Response {
    if inst.plugin_type.trim().is_empty() {
        inst.plugin_type = normalize_plugin_type(&plugin_id);
    } else {
        inst.plugin_type = normalize_plugin_type(&inst.plugin_type);
    }
    if inst.plugin_type.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "plugin type is required");
    }
    if inst.id.trim().is_empty() {
        inst.id = format!(
            "{}_{}",
            inst.plugin_type.trim().to_ascii_lowercase(),
            &Uuid::now_v7().simple().to_string()[..8]
        );
    }
    if inst.name.trim().is_empty() {
        inst.name = inst.id.clone();
    }
    let raw_cat = inst.category.trim();
    if raw_cat.is_empty() || raw_cat.eq_ignore_ascii_case("other") {
        inst.category = resolve_plugin_category(&state, &inst.plugin_type);
    }

    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    if next.plugins.instances.iter().any(|i| i.id == inst.id) {
        return api_err(
            StatusCode::CONFLICT,
            format!("plugin instance already exists: {}", inst.id),
        );
    }
    let created_id = inst.id.clone();
    let created_type = inst.plugin_type.clone();
    let created_enabled = inst.enabled;
    let created_is_pt = inst.plugin_type == "pt" && inst.enabled;
    next.plugins.instances.push(inst);
    if state.is_embedded_in_lux() {
        if created_enabled {
            next.plugins.mark_plugin_activated(&created_type);
        } else {
            next.plugins.mark_plugin_installed(&created_type);
        }
    }
    match state.persist_config(None, next.clone()) {
        Ok(mut rev) => {
            state.after_config_saved(&old_cfg, &next).await;
            if created_is_pt && auto_fill_pt_rss_for_instance(&state, &created_id, false).await {
                rev = state.config_revision();
            }
            let masked_inst = {
                let raw_cfg = state.config.read().clone();
                let masked_cfg = raw_cfg.masked_for_api();
                raw_cfg
                    .plugins
                    .instances
                    .iter()
                    .zip(masked_cfg.plugins.instances)
                    .find(|(raw_i, _)| raw_i.id == created_id)
                    .map(|(raw_i, masked_i)| {
                        mask_plugin_instance_with_bullets(&state, raw_i, masked_i)
                    })
            };
            api_ok(json!({
                "saved": true,
                "revision": rev,
                "id": created_id,
                "instance": masked_inst,
                "data": masked_inst,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_plugin_instance(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, instance_id)): Path<(String, String)>,
    Json(mut inst): Json<PluginInstanceConfig>,
) -> Response {
    let existing = state.config.read().clone();
    let mut next = existing.clone();
    let Some(slot) = next
        .plugins
        .instances
        .iter_mut()
        .find(|i| i.id == instance_id)
    else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("plugin instance not found: {instance_id}"),
        );
    };

    inst.id = instance_id.clone();
    if inst.plugin_type.trim().is_empty() {
        inst.plugin_type = if slot.plugin_type.is_empty() {
            normalize_plugin_type(&plugin_id)
        } else {
            slot.plugin_type.clone()
        };
    } else {
        inst.plugin_type = normalize_plugin_type(&inst.plugin_type);
    }
    if inst.name.trim().is_empty() {
        inst.name = slot.name.clone();
    }
    let raw_cat = inst.category.trim();
    if raw_cat.is_empty() || raw_cat.eq_ignore_ascii_case("other") {
        inst.category = resolve_plugin_category(&state, &inst.plugin_type);
    }
    restore_plugin_instance_secrets_keep_empty(&state, &mut inst, slot);
    if inst.plugin_type == "pt" {
        let old_pk = extra_str(slot, "passkey");
        let effective_pk = extra_str(&inst, "passkey");
        let old_auto = extra_str(slot, "auto_rss_url");
        let new_auto = extra_str(&inst, "auto_rss_url");
        if new_auto.is_empty()
            && !old_auto.is_empty()
            && slot
                .base_url
                .trim()
                .eq_ignore_ascii_case(inst.base_url.trim())
            && effective_pk == old_pk
        {
            inst.extra.insert(
                "auto_rss_url".into(),
                serde_yaml_ng::Value::String(old_auto),
            );
        }
    }
    let updated_type = inst.plugin_type.clone();
    let updated_enabled = inst.enabled;
    let updated_is_pt = inst.plugin_type == "pt" && inst.enabled;
    *slot = inst;
    if state.is_embedded_in_lux() && updated_enabled {
        next.plugins.mark_plugin_activated(&updated_type);
    }
    // Preserve masked passwords/tokens/extra secrets from existing config
    next.merge_secrets_from(&existing);

    match state.persist_config(None, next.clone()) {
        Ok(mut rev) => {
            state.after_config_saved(&existing, &next).await;
            if updated_is_pt && auto_fill_pt_rss_for_instance(&state, &instance_id, false).await {
                rev = state.config_revision();
            }
            let masked_inst = {
                let raw_cfg = state.config.read().clone();
                let masked_cfg = raw_cfg.masked_for_api();
                raw_cfg
                    .plugins
                    .instances
                    .iter()
                    .zip(masked_cfg.plugins.instances)
                    .find(|(raw_i, _)| raw_i.id == instance_id)
                    .map(|(raw_i, masked_i)| {
                        mask_plugin_instance_with_bullets(&state, raw_i, masked_i)
                    })
            };
            api_ok(json!({
                "updated": true,
                "revision": rev,
                "id": instance_id,
                "instance": masked_inst,
                "data": masked_inst,
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_plugin_instance(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((_plugin_id, instance_id)): Path<(String, String)>,
) -> Response {
    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    let before = next.plugins.instances.len();
    next.plugins.instances.retain(|i| i.id != instance_id);
    if next.plugins.instances.len() == before {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("plugin instance not found: {instance_id}"),
        );
    }
    match state.persist_config(None, next.clone()) {
        Ok(rev) => {
            state.after_config_saved(&old_cfg, &next).await;
            api_ok(json!({ "deleted": 1, "id": instance_id, "revision": rev }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct PluginSecretQuery {
    #[serde(default)]
    instance_id: String,
}

fn restore_plugin_instance_secrets_keep_empty(
    state: &AppState,
    inst: &mut PluginInstanceConfig,
    old: &PluginInstanceConfig,
) {
    let norm_plugin = normalize_plugin_type(&inst.plugin_type);
    restore_secret_keep_empty(&mut inst.password, &old.password);
    restore_secret_keep_empty(&mut inst.token, &old.token);

    for (k, old_val) in &old.extra {
        if !is_ui_config_secret_key(state, k, &norm_plugin) {
            continue;
        }
        let old_non_empty = yaml_value_is_non_empty(old_val);
        match inst.extra.get(k) {
            None | Some(serde_yaml_ng::Value::Null) => {
                if old_non_empty {
                    inst.extra.insert(k.clone(), old_val.clone());
                }
            }
            Some(serde_yaml_ng::Value::String(new_s)) => {
                if let Some(old_s) = old_val.as_str() {
                    let mut merged = new_s.clone();
                    restore_secret_keep_empty(&mut merged, old_s);
                    inst.extra
                        .insert(k.clone(), serde_yaml_ng::Value::String(merged));
                } else {
                    let trimmed = new_s.trim();
                    if trimmed == CLEAR_SECRET_SENTINEL {
                        inst.extra
                            .insert(k.clone(), serde_yaml_ng::Value::String(String::new()));
                    } else if trimmed.is_empty() || is_secret_mask_sentinel(trimmed) {
                        if old_non_empty {
                            inst.extra.insert(k.clone(), old_val.clone());
                        } else {
                            inst.extra
                                .insert(k.clone(), serde_yaml_ng::Value::String(String::new()));
                        }
                    }
                }
            }
            Some(_) => {}
        }
    }

    let keys_to_normalize: Vec<String> = inst
        .extra
        .iter()
        .filter(|(k, v)| {
            is_ui_config_secret_key(state, k, &norm_plugin)
                && v.as_str().is_some_and(|s| {
                    let t = s.trim();
                    t == CLEAR_SECRET_SENTINEL || is_secret_mask_sentinel(t)
                })
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys_to_normalize {
        inst.extra
            .insert(k, serde_yaml_ng::Value::String(String::new()));
    }
}

fn is_known_plugin_secret_key(state: &AppState, key: &str, plugin_id: &str) -> bool {
    is_ui_config_secret_key(state, key, plugin_id)
}

fn yaml_scalar_to_string(v: &serde_yaml_ng::Value) -> String {
    if let Some(s) = v.as_str() {
        s.to_owned()
    } else if let Some(n) = v.as_i64() {
        n.to_string()
    } else if let Some(u) = v.as_u64() {
        u.to_string()
    } else if let Some(f) = v.as_f64() {
        f.to_string()
    } else if let Some(b) = v.as_bool() {
        b.to_string()
    } else {
        String::new()
    }
}

fn read_plugin_instance_secret_value(inst: &PluginInstanceConfig, raw_key: &str) -> String {
    let clean = raw_key
        .trim()
        .strip_prefix("extra.")
        .unwrap_or(raw_key.trim());
    match clean.to_ascii_lowercase().as_str() {
        "password" => inst.password.clone(),
        "token" => inst.token.clone(),
        "access_token" => inst
            .extra
            .get("access_token")
            .or_else(|| inst.extra.get(clean))
            .map(yaml_scalar_to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| inst.token.clone()),
        _ => inst
            .extra
            .get(clean)
            .or_else(|| {
                inst.extra
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(clean))
                    .map(|(_, v)| v)
            })
            .map(yaml_scalar_to_string)
            .unwrap_or_default(),
    }
}

/// Admin-only explicit secret reveal (`GET /api/plugins/{id}/secrets/{key}`):
/// returns the actual stored plaintext secret value (NEVER `"********"`).
async fn get_plugin_secret_status(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, key)): Path<(String, String)>,
    Query(q): Query<PluginSecretQuery>,
) -> Response {
    let norm = normalize_plugin_type(&plugin_id);
    let clean_key = key.trim();
    if norm.is_empty() || clean_key.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 和字段键名不能为空");
    }
    if !is_known_plugin_secret_key(&state, clean_key, &norm) {
        return api_err(
            StatusCode::FORBIDDEN,
            format!("字段 \"{clean_key}\" 非声明的敏感密钥字段，拒绝读取"),
        );
    }

    let cfg = state.config.read();
    let iid = q.instance_id.trim();
    let matched_inst: Option<&PluginInstanceConfig> = if !iid.is_empty() {
        cfg.plugins.instances.iter().find(|i| {
            (normalize_plugin_type(&i.plugin_type) == norm || i.id == iid)
                && (i.id.eq_ignore_ascii_case(iid) || i.name.eq_ignore_ascii_case(iid))
        })
    } else {
        let mut by_type: Vec<&PluginInstanceConfig> = cfg
            .plugins
            .instances
            .iter()
            .filter(|i| normalize_plugin_type(&i.plugin_type) == norm || i.id == plugin_id)
            .collect();
        if by_type.len() == 1 {
            by_type.pop()
        } else {
            by_type
                .into_iter()
                .find(|i| i.id.eq_ignore_ascii_case(&plugin_id))
        }
    };

    let Some(inst) = matched_inst else {
        return api_err(
            StatusCode::NOT_FOUND,
            if iid.is_empty() {
                format!("未找到插件 {norm} 对应的唯一实例，请指定 instance_id")
            } else {
                format!("未找到插件实例: {iid}")
            },
        );
    };

    let value = read_plugin_instance_secret_value(inst, clean_key);
    let has_value = !value.is_empty();
    let mut resp = api_ok(json!({
        "plugin_id": norm,
        "instance_id": inst.id,
        "key": clean_key,
        "has_value": has_value,
        "configured": has_value,
        "value": value,
    }));
    let headers = resp.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp
}

// =============================================================================
// Dynamic Form Options
// =============================================================================

#[derive(Deserialize, Default)]
struct FormOptionsQuery {
    #[serde(default)]
    field: String,
    #[serde(default)]
    plugin_id: String,
}

async fn get_form_options(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<FormOptionsQuery>,
) -> Response {
    build_form_options_response(&state, &q.plugin_id, &q.field).await
}

async fn post_form_options(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or(Value::Null);
    let plugin_id = raw
        .get("plugin_id")
        .or_else(|| raw.get("plugin"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let field = raw
        .get("field")
        .or_else(|| raw.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("");
    build_form_options_response(&state, plugin_id, field).await
}

async fn get_plugin_form_options(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    Query(q): Query<FormOptionsQuery>,
) -> Response {
    let norm = normalize_plugin_type(&plugin_id);
    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
        let req = json!({
            "field_key": q.field,
            "field": q.field,
        });
        return match client.form_options(&req).await {
            Ok(val) => api_ok(val),
            Err(e) => map_hex_error_response(e),
        };
    }
    build_form_options_response(&state, &plugin_id, &q.field).await
}

async fn post_plugin_form_options(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let norm = normalize_plugin_type(&plugin_id);
    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
        return match client.form_options(&raw).await {
            Ok(val) => api_ok(val),
            Err(e) => map_hex_error_response(e),
        };
    }
    let field = raw
        .get("field")
        .or_else(|| raw.get("field_key"))
        .or_else(|| raw.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("");
    build_form_options_response(&state, &plugin_id, field).await
}

async fn build_form_options_response(state: &AppState, plugin_id: &str, field: &str) -> Response {
    let cfg = state.config.read().clone();

    let mut storages: Vec<Value> = state
        .drivers
        .list()
        .into_iter()
        .map(|d| json!({ "value": d.name, "label": d.name }))
        .collect();
    for inst in cfg
        .plugins
        .instances
        .iter()
        .filter(|i| effective_instance_category(state, i) == "storage")
    {
        if !storages
            .iter()
            .any(|v| v.get("value").and_then(Value::as_str) == Some(inst.id.as_str()))
        {
            storages.push(json!({
                "value": inst.id,
                "label": format!("{} ({})", inst.name, inst.plugin_type),
                "plugin_type": inst.plugin_type,
                "enabled": inst.enabled,
            }));
        }
    }

    let downloaders: Vec<Value> = cfg
        .plugins
        .instances
        .iter()
        .filter(|i| effective_instance_category(state, i) == "downloader")
        .map(|i| {
            json!({
                "value": i.id,
                "label": format!("{} ({})", i.name, i.plugin_type),
                "plugin_type": i.plugin_type,
                "enabled": i.enabled,
            })
        })
        .collect();

    let sources: Vec<Value> = cfg
        .plugins
        .instances
        .iter()
        .filter(|i| effective_instance_category(state, i) == "source")
        .map(|i| {
            json!({
                "value": i.id,
                "label": format!("{} ({})", i.name, i.plugin_type),
                "plugin_type": i.plugin_type,
                "enabled": i.enabled,
            })
        })
        .collect();

    let pt_sites: Vec<Value> = ptcatalog::builtin_presets()
        .into_iter()
        .map(|p| {
            json!({
                "value": p.id,
                "label": p.name,
                "driver": p.driver,
                "auth_type": p.auth_type,
                "base_url": p.base_url,
            })
        })
        .collect();

    let mut p115_accounts: Vec<Value> = Vec::new();
    for (idx, c) in cfg.cookies.main_cookies.iter().enumerate() {
        let name = if c.name.trim().is_empty() {
            format!("main-{}", idx + 1)
        } else {
            c.name.clone()
        };
        p115_accounts.push(json!({
            "value": name,
            "label": name,
            "tier": "main",
            "enabled": c.enabled,
        }));
    }
    for (idx, c) in cfg.cookies.guest_cookies.iter().enumerate() {
        let name = if c.name.trim().is_empty() {
            format!("guest-{}", idx + 1)
        } else {
            c.name.clone()
        };
        p115_accounts.push(json!({
            "value": name,
            "label": name,
            "tier": "guest",
            "enabled": c.enabled,
        }));
    }

    let custom_pt_adapters: Vec<Value> = state
        .store
        .list_custom_pt_adapters()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| {
            json!({
                "value": a.id,
                "label": a.name,
                "enabled": a.enabled,
            })
        })
        .collect();

    let all_map = json!({
        "storages": storages,
        "drivers": storages,
        "downloaders": downloaders,
        "sources": sources,
        "pt_sites": pt_sites,
        "custom_pt_adapters": custom_pt_adapters,
        "p115_accounts": p115_accounts,
        "stream_modes": [
            { "value": "auto", "label": "自动 (Auto)" },
            { "value": "redirect", "label": "302 直链重定向 (Redirect)" },
            { "value": "proxy", "label": "流式代理 (Proxy)" }
        ],
        "cloud189_drive_types": [
            { "value": "personal", "label": "个人云" },
            { "value": "family", "label": "家庭云" }
        ],
        "alipan_drive_types": [
            { "value": "resource", "label": "资源库" },
            { "value": "backup", "label": "备份盘" }
        ],
        "anime_sites": [
            { "value": "mikan", "label": "蜜柑计划 (Mikan)" },
            { "value": "nyaa", "label": "Nyaa" },
            { "value": "dmhy", "label": "动漫花园 (DMHY)" }
        ],
        "dian115_signin_modes": [
            { "value": "auto", "label": "自动签到" },
            { "value": "normal", "label": "普通签到" },
            { "value": "lucky", "label": "幸运抽奖签到" }
        ]
    });

    let selected_options = if !field.trim().is_empty() {
        all_map
            .get(field.trim())
            .cloned()
            .unwrap_or_else(|| json!([]))
    } else if normalize_plugin_type(plugin_id) == "pt" {
        json!(pt_sites)
    } else {
        all_map.clone()
    };

    api_ok(json!({
        "options": selected_options,
        "data": all_map,
    }))
}

// =============================================================================
// Ephemeral Plugin Builders (for Live Test, Actions & Diagnose)
// =============================================================================

fn extra_str(inst: &PluginInstanceConfig, key: &str) -> String {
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

fn extra_bool(inst: &PluginInstanceConfig, key: &str, default: bool) -> bool {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_bool().or_else(|| {
                v.as_str()
                    .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
            })
        })
        .unwrap_or(default)
}

fn extra_u64(inst: &PluginInstanceConfig, key: &str, default: u64) -> u64 {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn extra_i32(inst: &PluginInstanceConfig, key: &str, default: i32) -> i32 {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .or_else(|| v.as_u64().and_then(|n| i32::try_from(n).ok()))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn extra_vec_str(inst: &PluginInstanceConfig, key: &str) -> Vec<String> {
    match inst.extra.get(key) {
        Some(v) if v.is_sequence() => v
            .as_sequence()
            .map(|seq| {
                seq.iter()
                    .filter_map(|item| item.as_str().map(|s| s.trim().to_owned()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        Some(v) => v
            .as_str()
            .unwrap_or("")
            .split([',', '\n', '\r'])
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        None => Vec::new(),
    }
}

fn effective_proxy(state: &AppState, inst: &PluginInstanceConfig) -> String {
    let global_proxy = system_proxy_opt(state);
    crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref()).unwrap_or_default()
}

fn system_proxy_opt(state: &AppState) -> Option<String> {
    let raw = state.config.read().system.proxy.trim().to_owned();
    if raw.is_empty() { None } else { Some(raw) }
}

fn json_value_as_opt_bool(v: &Value) -> Option<bool> {
    if let Some(b) = v.as_bool() {
        return Some(b);
    }
    if let Some(n) = v.as_i64() {
        return Some(n != 0);
    }
    if let Some(n) = v.as_u64() {
        return Some(n != 0);
    }
    if let Some(s) = v.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => return Some(true),
            "false" | "0" | "no" | "off" => return Some(false),
            _ => {}
        }
    }
    None
}

fn json_nested_opt_bool(raw: &Value, key: &str) -> Option<bool> {
    let unwrapped = raw.get("params").filter(|v| v.is_object()).unwrap_or(raw);
    unwrapped
        .get(key)
        .or_else(|| raw.get(key))
        .or_else(|| {
            unwrapped
                .get("extra")
                .and_then(Value::as_object)
                .and_then(|e| e.get(key))
        })
        .or_else(|| {
            raw.get("extra")
                .and_then(Value::as_object)
                .and_then(|e| e.get(key))
        })
        .and_then(json_value_as_opt_bool)
}

fn auth_params_want_system_proxy(state: &AppState, params: &Value) -> bool {
    if let Some(flag) = json_nested_opt_bool(params, "use_proxy") {
        return flag;
    }
    let instance_id = json_nested_str(params, "instance_id");
    if !instance_id.is_empty() {
        let cfg = state.config.read();
        if let Some(inst) = cfg.plugins.instances.iter().find(|i| {
            i.id.eq_ignore_ascii_case(&instance_id) || i.name.eq_ignore_ascii_case(&instance_id)
        }) {
            return inst.wants_system_proxy();
        }
    }
    false
}

fn build_webdav_cfg(state: &AppState, inst: &PluginInstanceConfig) -> WebDavConfig {
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    WebDavConfig::from_plugin_instance(inst).with_proxy_fallback(effective.as_deref())
}

fn build_openlist_cfg(state: &AppState, inst: &PluginInstanceConfig) -> OpenListConfig {
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    OpenListConfig::from_plugin_instance(inst).with_proxy_fallback(effective.as_deref())
}

fn build_alipan_cfg(state: &AppState, inst: &PluginInstanceConfig) -> AlipanConfig {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    AlipanConfig::from_plugin_instance(inst, Some(state_dir))
        .with_proxy_fallback(effective.as_deref())
}

fn build_pan123_cfg(state: &AppState, inst: &PluginInstanceConfig) -> Pan123Config {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    Pan123Config::from_plugin_instance(inst, Some(state_dir))
        .with_proxy_fallback(effective.as_deref())
}

fn build_cloud189_cfg(state: &AppState, inst: &PluginInstanceConfig) -> Cloud189Config {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    Cloud189Config::from_plugin_instance(inst, Some(state_dir))
        .with_proxy_fallback(effective.as_deref())
}

fn build_guangya_cfg(state: &AppState, inst: &PluginInstanceConfig) -> GuangyaConfig {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = system_proxy_opt(state);
    let effective = crate::state::resolve_plugin_effective_proxy(inst, global_proxy.as_deref());
    GuangyaConfig::from_plugin_instance(inst, Some(state_dir))
        .with_proxy_fallback(effective.as_deref())
}

fn build_guangya_auth_cfg(state: &AppState, params: &Value) -> GuangyaConfig {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = auth_params_want_system_proxy(state, params)
        .then(|| system_proxy_opt(state))
        .flatten();
    GuangyaConfig::from_auth_start_params(params, Some(state_dir))
        .with_proxy_fallback(global_proxy.as_deref())
}

fn build_cloud189_auth_cfg(state: &AppState, params: &Value) -> Cloud189Config {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = auth_params_want_system_proxy(state, params)
        .then(|| system_proxy_opt(state))
        .flatten();
    Cloud189Config::from_auth_start_params(params, Some(state_dir))
        .with_proxy_fallback(global_proxy.as_deref())
}

fn build_alipan_auth_cfg(state: &AppState, params: &Value) -> AlipanConfig {
    let state_dir = state.data_dir().join("plugins").join("state");
    let global_proxy = auth_params_want_system_proxy(state, params)
        .then(|| system_proxy_opt(state))
        .flatten();
    AlipanConfig::from_auth_start_params(params, Some(state_dir))
        .with_proxy_fallback(global_proxy.as_deref())
}

fn build_dian115_source(
    state: &AppState,
    inst: &PluginInstanceConfig,
) -> hexgate_core::Result<std::sync::Arc<Dian115Source>> {
    let sys_proxy = state.config.read().system.proxy.clone();
    let proxy_opt = (!sys_proxy.trim().is_empty()).then_some(sys_proxy.as_str());
    let id = if !inst.id.trim().is_empty() {
        inst.id.trim()
    } else {
        inst.name.trim()
    };
    let fp = AppState::dian115_instance_fingerprint(inst, proxy_opt);
    if !id.is_empty()
        && let Some(entry) = state.dian115_sources.get(id)
        && entry.value().0 == fp
    {
        return Ok(entry.value().1.clone());
    }
    let state_dir = state.plugin_host.state_dir().to_path_buf();
    Ok(std::sync::Arc::new(Dian115Source::from_plugin_instance(
        inst,
        proxy_opt,
        Some(state_dir),
    )?))
}

#[allow(dead_code)]
fn build_dian115_cfg(state: &AppState, inst: &PluginInstanceConfig) -> Dian115Config {
    let state_dir = state.data_dir().join("plugins").join("state");
    let sys_proxy = state.config.read().system.proxy.clone();
    let proxy_opt = (!sys_proxy.trim().is_empty()).then_some(sys_proxy.as_str());
    Dian115Config::from_plugin_instance(inst, proxy_opt, Some(state_dir)).unwrap_or_default()
}

fn build_pansou_cfg(state: &AppState, inst: &PluginInstanceConfig) -> PanSouConfig {
    PanSouConfig {
        id: if inst.id.trim().is_empty() {
            "pansou".into()
        } else {
            inst.id.clone()
        },
        base_url: inst.base_url.clone(),
        token: inst.token.clone(),
        cloud_types: extra_vec_str(inst, "cloud_types"),
        feed_keywords: extra_vec_str(inst, "feed_keywords"),
        proxy_url: effective_proxy(state, inst),
        insecure_tls: inst.insecure_tls,
        timeout_sec: extra_u64(inst, "timeout_sec", 20),
    }
}

fn build_pt_cfg(state: &AppState, inst: &PluginInstanceConfig) -> PtSourceConfig {
    let state_dir = state.data_dir().join("plugins").join("state");
    let raw_kind = inst.plugin_type.trim().to_ascii_lowercase();
    PtSourceConfig {
        id: if inst.id.is_empty() {
            "pt".into()
        } else {
            inst.id.clone()
        },
        site_id: {
            let s = extra_str(inst, "site_id");
            if !s.is_empty() { s } else { inst.id.clone() }
        },
        driver: {
            let d = extra_str(inst, "driver");
            if !d.is_empty() {
                d
            } else if raw_kind == "torznab" {
                "torznab".into()
            } else {
                String::new()
            }
        },
        auth_type: extra_str(inst, "auth_type"),
        base_url: inst.base_url.clone(),
        api_url: extra_str(inst, "api_url"),
        token: inst.token.trim().to_owned(),
        cookie: extra_str(inst, "cookie"),
        api_key: extra_str(inst, "api_key"),
        passkey: extra_str(inst, "passkey"),
        rss_url: extra_str(inst, "rss_url"),
        feed_mode: extra_str(inst, "feed_mode"),
        auto_confirm_announcement: extra_bool(inst, "auto_confirm_announcement", true),
        user_agent: extra_str(inst, "user_agent"),
        proxy_url: effective_proxy(state, inst),
        insecure_tls: inst.insecure_tls,
        state_dir: Some(state_dir),
        site_config_yaml: extra_str(inst, "site_config_yaml"),
    }
}

fn build_pt_source(
    state: &AppState,
    inst: &PluginInstanceConfig,
) -> hexgate_core::Result<PtSource> {
    let mut cfg = build_pt_cfg(state, inst);
    if let Some((resolved_id, custom_pkg, custom_settings)) =
        state.resolve_custom_pt_adapter_for_instance(inst)?
    {
        cfg.driver = ptcatalog::DRIVER_CUSTOM_SCRIPT.to_owned();
        if !resolved_id.is_empty() {
            cfg.site_id = resolved_id;
        }
        PtSource::from_config_with_custom_adapter(
            cfg,
            Some(custom_pkg),
            custom_settings,
            extra_str(inst, "authorization"),
        )
    } else {
        PtSource::from_config(cfg)
    }
}

fn build_remote_instance_config_json(
    state: &AppState,
    inst: &PluginInstanceConfig,
    effective_id: &str,
    plugin_id: &str,
) -> Value {
    state.build_remote_plugin_instance_config_json(inst, effective_id, plugin_id)
}

fn map_hex_error_response(err: HexError) -> Response {
    match err {
        HexError::InvalidInput(msg) => api_err(StatusCode::BAD_REQUEST, msg),
        HexError::NotFound(msg) => api_err(StatusCode::NOT_FOUND, msg),
        HexError::Auth(msg) => api_err(StatusCode::UNAUTHORIZED, msg),
        HexError::RiskBlocked(msg) => api_err(StatusCode::FORBIDDEN, msg),
        HexError::RateLimited(msg) => api_err(StatusCode::TOO_MANY_REQUESTS, msg),
        HexError::Unsupported(msg) => api_err(StatusCode::NOT_IMPLEMENTED, msg),
        other => api_err(StatusCode::BAD_GATEWAY, other.to_string()),
    }
}

fn map_install_error_response(err: InstallError) -> Response {
    match err {
        InstallError::Conflict {
            ref plugin_id,
            ref existing_version,
            ref incoming_version,
            ref existing_source,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": err.to_string(),
                "conflict": true,
                "plugin_id": plugin_id,
                "existing_version": existing_version,
                "incoming_version": incoming_version,
                "existing_source": existing_source,
            })),
        )
            .into_response(),
        InstallError::Hex(e) => map_hex_error_response(e),
    }
}

fn json_nested_i32(raw: &Value, key: &str) -> i32 {
    let unwrapped = raw.get("params").filter(|v| v.is_object()).unwrap_or(raw);
    unwrapped
        .get(key)
        .or_else(|| raw.get(key))
        .and_then(|v| {
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .or_else(|| v.as_u64().and_then(|n| i32::try_from(n).ok()))
                .or_else(|| {
                    v.as_f64()
                        .filter(|f| f.is_finite() && *f >= i32::MIN as f64 && *f <= i32::MAX as f64)
                        .map(|f| f as i32)
                })
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
        })
        .unwrap_or(0)
}

/// Hydrate Telegram MTProto credentials from auth/action request params, automatically resolving
/// masked `"********"` secrets (or empty values when `instance_id` is supplied) from saved `"tg"`
/// instances in `state.config`, and falling back `proxy_url` to global proxy only when `use_proxy`
/// is explicitly enabled while preserving explicit `"direct"` / `"none"` / `"off"`.
fn hydrate_tg_credentials(state: &AppState, params: &Value) -> (i32, String, String, String) {
    let mut api_id = json_nested_i32(params, "api_id");
    let mut api_hash = json_nested_str(params, "api_hash");
    let mut token = json_nested_str(params, "token");
    let mut proxy_url = json_nested_str(params, "proxy_url");
    let mut use_proxy = json_nested_opt_bool(params, "use_proxy");
    let instance_id = json_nested_str(params, "instance_id");

    let api_hash_masked = is_secret_mask_sentinel(&api_hash);
    let token_masked = is_secret_mask_sentinel(&token);
    let need_api_hash = api_hash_masked || (api_hash.is_empty() && !instance_id.is_empty());
    let need_token = token_masked || (token.is_empty() && !instance_id.is_empty());

    let cfg = state.config.read();
    if need_api_hash
        || need_token
        || (api_id <= 0 && !instance_id.is_empty())
        || (proxy_url.is_empty()
            && (!instance_id.is_empty() || (use_proxy.is_none() && api_id > 0)))
    {
        let tg_instances: Vec<&PluginInstanceConfig> = cfg
            .plugins
            .instances
            .iter()
            .filter(|i| normalize_plugin_type(&i.plugin_type) == "tg")
            .collect();

        let matched = (!instance_id.is_empty())
            .then(|| {
                tg_instances
                    .iter()
                    .copied()
                    .find(|i| i.id.eq_ignore_ascii_case(&instance_id))
            })
            .flatten()
            .or_else(|| {
                (api_id > 0)
                    .then(|| {
                        tg_instances
                            .iter()
                            .copied()
                            .find(|i| extra_i32(i, "api_id", 0) == api_id)
                    })
                    .flatten()
            })
            .or_else(|| {
                tg_instances.iter().copied().find(|i| {
                    let h = extra_str(i, "api_hash");
                    let t = if !i.token.trim().is_empty() {
                        i.token.trim().to_owned()
                    } else {
                        extra_str(i, "token")
                    };
                    (need_api_hash && !h.is_empty() && !is_secret_mask_sentinel(&h))
                        || (need_token && !t.is_empty() && !is_secret_mask_sentinel(&t))
                })
            });

        if let Some(inst) = matched {
            if api_id <= 0 {
                api_id = extra_i32(inst, "api_id", 0);
            }
            if need_api_hash {
                let real_hash = extra_str(inst, "api_hash");
                if !real_hash.is_empty() && !is_secret_mask_sentinel(&real_hash) {
                    api_hash = real_hash;
                } else if api_hash_masked {
                    api_hash.clear();
                }
            }
            if need_token {
                let real_tok = if !inst.token.trim().is_empty() {
                    inst.token.trim().to_owned()
                } else {
                    extra_str(inst, "token")
                };
                if !real_tok.is_empty() && !is_secret_mask_sentinel(&real_tok) {
                    token = real_tok;
                } else if token_masked {
                    token.clear();
                }
            }
            if proxy_url.is_empty() {
                let inst_proxy = extra_str(inst, "proxy_url");
                if !inst_proxy.is_empty() {
                    proxy_url = inst_proxy;
                } else {
                    let inst_proxy2 = extra_str(inst, "proxy");
                    if !inst_proxy2.is_empty() {
                        proxy_url = inst_proxy2;
                    }
                }
            }
            if use_proxy.is_none() {
                use_proxy = Some(inst.wants_system_proxy());
            }
        }
    }

    if is_secret_mask_sentinel(&api_hash) {
        api_hash.clear();
    }
    if is_secret_mask_sentinel(&token) {
        token.clear();
    }
    if proxy_url.is_empty() && use_proxy.unwrap_or(false) {
        let sys_proxy = cfg.system.proxy.trim();
        if !sys_proxy.is_empty() {
            proxy_url = sys_proxy.to_owned();
        }
    }
    (api_id, api_hash, token, proxy_url)
}

/// Merge masked secrets (`"********"` / `"••••••••"`) from an existing saved instance so testing a
/// saved instance from the frontend form works seamlessly.
fn hydrate_masked_instance(
    state: &AppState,
    mut inst: PluginInstanceConfig,
) -> PluginInstanceConfig {
    if inst.id.trim().is_empty() {
        return inst;
    }
    let existing = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id.eq_ignore_ascii_case(inst.id.trim()))
        .cloned();
    if let Some(old) = existing {
        restore_plugin_instance_secrets_keep_empty(state, &mut inst, &old);
    }
    inst
}

// =============================================================================
// Live Connectivity Testing (`POST /api/plugins/instances/test`)
// =============================================================================

async fn test_plugin_instance_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let plugin_hint = raw
        .get("plugin_type")
        .or_else(|| raw.get("plugin_id"))
        .or_else(|| raw.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let payload = raw.get("instance").cloned().unwrap_or(raw);
    let inst: PluginInstanceConfig = match serde_json::from_value(payload) {
        Ok(i) => i,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid instance payload: {e}"),
            );
        }
    };
    run_instance_connectivity_test(state, &plugin_hint, inst).await
}

async fn test_plugin_instance_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    Json(raw): Json<Value>,
) -> Response {
    let payload = raw.get("instance").cloned().unwrap_or(raw);
    let inst: PluginInstanceConfig = match serde_json::from_value(payload) {
        Ok(i) => i,
        Err(e) => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("invalid instance payload: {e}"),
            );
        }
    };
    run_instance_connectivity_test(state, &plugin_id, inst).await
}

async fn run_instance_connectivity_test(
    state: AppState,
    plugin_hint: &str,
    raw_inst: PluginInstanceConfig,
) -> Response {
    let mut inst = hydrate_masked_instance(&state, raw_inst);
    if inst.plugin_type.trim().is_empty() {
        inst.plugin_type = plugin_hint.trim().to_owned();
    }
    let kind = normalize_plugin_type(&inst.plugin_type);
    if kind.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "plugin_type is required");
    }

    let started = Instant::now();

    // Forward connectivity test to external UDS plugin if running/respawnable for `kind`
    if let Ok((client, _)) = state.plugin_host.ensure_client(&kind).await {
        let test_id = format!("__test_{}", Uuid::now_v7().simple());
        let cfg_json = build_remote_instance_config_json(&state, &inst, &test_id, &kind);
        let ext_manifest = state
            .plugin_host
            .get_running_plugin(&kind)
            .map(|s| s.manifest)
            .or_else(|| find_builtin_manifest(&kind));
        let ext_res: Result<(String, Value, usize), String> =
            match client.upsert_instance(&test_id, &cfg_json).await {
                Ok(()) => {
                    let test_out = match client.test_instance(&test_id).await {
                        Ok(()) => Ok((
                            format!("外置插件 {kind} 连通成功"),
                            json!({ "external": true }),
                            0usize,
                        )),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = client.delete_instance(&test_id).await;
                    test_out
                }
                Err(e) => Err(e.to_string()),
            };
        let latency_ms = started.elapsed().as_millis() as i64;
        return match ext_res {
            Ok((message, details, root_entries)) => api_ok(json!({
                "ok": true,
                "name": inst.name,
                "type": kind,
                "plugin_type": kind,
                "root_entries": root_entries,
                "latency_ms": latency_ms,
                "message": message,
                "details": details,
                "manifest": ext_manifest,
                "data": {
                    "ok": true,
                    "root_entries": root_entries,
                    "latency_ms": latency_ms,
                    "message": message,
                    "details": details,
                }
            })),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "name": inst.name,
                    "type": kind,
                    "plugin_type": kind,
                    "latency_ms": latency_ms,
                    "error": format!("连接失败: {err}"),
                    "message": err,
                })),
            )
                .into_response(),
        };
    }

    // Tuple: (human message, details json, root_entries count)
    let result: Result<(String, Value, usize), String> = match kind.as_str() {
        "115" => {
            if !inst.token.trim().is_empty() {
                // Default direct; honor explicit per-instance proxy override or opt-in `use_proxy`.
                let global_proxy = system_proxy_opt(&state);
                let proxy =
                    crate::state::resolve_plugin_effective_proxy(&inst, global_proxy.as_deref());
                match Pan115Client::from_cookie(inst.token.trim(), proxy.as_deref()) {
                    Ok(client) => match client.get_user().await {
                        Ok(u) => match client.list_page("0", 0, 100, true, None).await {
                            Ok((entries, total)) => Ok((
                                format!(
                                    "115 Cookie 验证成功: {}（根目录 {} 项）",
                                    u.user_name, total
                                ),
                                json!({ "user": u, "root_entries": entries.len(), "total": total }),
                                entries.len(),
                            )),
                            Err(e) => Err(e.to_string()),
                        },
                        Err(e) => Err(e.to_string()),
                    },
                    Err(e) => Err(e.to_string()),
                }
            } else if let Some(drv) = state.pool115.primary_driver() {
                drv.list_dir("0")
                    .await
                    .map(|list| {
                        let count = list.len();
                        (
                            format!("115 驱动连通正常（根目录 {count} 项）"),
                            json!({ "count": count, "root_entries": count }),
                            count,
                        )
                    })
                    .map_err(|e| e.to_string())
            } else {
                Err("未配置 115 Cookie".into())
            }
        }
        "webdav" => {
            if inst.base_url.trim().is_empty() {
                Err("base_url is required".into())
            } else {
                let drv = WebDavDriver::new_with_config(build_webdav_cfg(&state, &inst));
                drv.list_dir("/")
                    .await
                    .map(|entries| {
                        let count = entries.len();
                        (
                            format!("WebDAV 连通成功（根目录 {count} 项）"),
                            json!({ "count": count, "root_entries": count }),
                            count,
                        )
                    })
                    .map_err(|e| e.to_string())
            }
        }
        "openlist" => {
            if inst.base_url.trim().is_empty() {
                Err("base_url is required".into())
            } else {
                let drv = OpenListDriver::new_with_config(build_openlist_cfg(&state, &inst));
                drv.list_dir("/")
                    .await
                    .map(|entries| {
                        let count = entries.len();
                        (
                            format!("OpenList 连通成功（根目录 {count} 项）"),
                            json!({ "count": count, "root_entries": count }),
                            count,
                        )
                    })
                    .map_err(|e| e.to_string())
            }
        }
        "alipan" => {
            let drv = AlipanDriver::new_with_config(build_alipan_cfg(&state, &inst));
            match drv.list_dir("/").await {
                Ok(entries) => {
                    let count = entries.len();
                    let info = drv.account_info().await.ok();
                    let label = info
                        .as_ref()
                        .map(|i| i.nick_name.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("已认证");
                    Ok((
                        format!("阿里云盘连通成功: {label}（根目录 {count} 项）"),
                        json!({ "account": info, "root_entries": count }),
                        count,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "123pan" => {
            let drv = Pan123Driver::new_with_config(build_pan123_cfg(&state, &inst));
            match drv.list_dir("/").await {
                Ok(entries) => {
                    let count = entries.len();
                    let info = drv.account_info().await.ok();
                    let label = info
                        .as_ref()
                        .map(|i| i.nickname.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("已认证");
                    Ok((
                        format!("123云盘连通成功: {label}（根目录 {count} 项）"),
                        json!({ "account": info, "root_entries": count }),
                        count,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "cloud189" => {
            let drv = Cloud189Driver::new_with_config(build_cloud189_cfg(&state, &inst));
            match drv.list_dir("/").await {
                Ok(entries) => {
                    let count = entries.len();
                    let info = drv.account_info().await.ok();
                    let label = info
                        .as_ref()
                        .map(|i| i.login_name.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("已认证");
                    Ok((
                        format!("天翼云盘连通成功: {label}（根目录 {count} 项）"),
                        json!({ "account": info, "root_entries": count }),
                        count,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "guangyapan" => {
            let drv = GuangyaDriver::new_with_config(build_guangya_cfg(&state, &inst));
            match drv.list_dir("/").await {
                Ok(entries) => {
                    let count = entries.len();
                    let info = drv.account_info().await.ok();
                    let label = info
                        .as_ref()
                        .map(|i| i.name.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("已认证");
                    Ok((
                        format!("光鸭云盘连通成功: {label}（根目录 {count} 项）"),
                        json!({ "account": info, "root_entries": count }),
                        count,
                    ))
                }
                Err(e) => Err(e.to_string()),
            }
        }
        "local" => {
            let root = if !inst.base_url.trim().is_empty() {
                inst.base_url.trim().to_owned()
            } else {
                extra_str(&inst, "root_dir")
            };
            if root.is_empty() {
                Err("local root directory is required".into())
            } else {
                let drv = LocalFsDriver::new("test-local", root);
                drv.list_dir("/")
                    .await
                    .map(|entries| {
                        let count = entries.len();
                        (
                            format!("本地目录可读（{count} 项）"),
                            json!({ "count": count, "root_entries": count }),
                            count,
                        )
                    })
                    .map_err(|e| e.to_string())
            }
        }
        "pansou" => {
            let mut cfg = build_pansou_cfg(&state, &inst);
            cfg.id = "test-pansou".into();
            match PanSouSource::from_config(cfg) {
                Ok(src) => src
                    .diagnose()
                    .await
                    .and_then(|d| {
                        if d.ok {
                            Ok((d.message.clone(), json!(d), d.sample_count))
                        } else {
                            Err(hexgate_core::HexError::upstream(d.message))
                        }
                    })
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        "dian115" => match build_dian115_source(&state, &inst) {
            Ok(src) => src
                .diagnose()
                .await
                .and_then(|d| {
                    if d.ok {
                        Ok((d.message.clone(), json!(d), d.sample_count))
                    } else {
                        Err(hexgate_core::HexError::upstream(d.message))
                    }
                })
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        },
        "tg" => {
            let sys_proxy = state.config.read().system.proxy.clone();
            let proxy_opt = (!sys_proxy.trim().is_empty()).then_some(sys_proxy.as_str());
            match state.build_tg_channel_source(&inst, proxy_opt) {
                Ok(src) => src
                    .diagnose()
                    .await
                    .and_then(|d| {
                        if d.ok {
                            Ok((d.message.clone(), json!(d), d.sample_count))
                        } else {
                            Err(hexgate_core::HexError::upstream(d.message))
                        }
                    })
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        "anime" => {
            let site_hint = {
                let s = extra_str(&inst, "site");
                if !s.is_empty() { s } else { "mikan".into() }
            };
            let cfg = AnimeRssConfig {
                id: "test-anime".into(),
                site: AnimeSite::parse_str(&site_hint),
                base_url: inst.base_url.clone(),
                custom_rss_url: extra_str(&inst, "custom_rss_url"),
                subgroups: extra_vec_str(&inst, "subgroups"),
                exclude_keywords: extra_vec_str(&inst, "exclude_keywords"),
                nyaa_category: extra_str(&inst, "nyaa_category"),
                nyaa_filter: extra_str(&inst, "nyaa_filter"),
                proxy_url: effective_proxy(&state, &inst),
                insecure_tls: inst.insecure_tls,
                timeout_sec: extra_u64(&inst, "timeout_sec", 20),
            };
            match AnimeRssSource::from_config(cfg) {
                Ok(src) => src
                    .diagnose()
                    .await
                    .and_then(|d| {
                        if d.ok {
                            Ok((d.message.clone(), json!(d), d.sample_count))
                        } else {
                            Err(hexgate_core::HexError::upstream(d.message))
                        }
                    })
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            }
        }
        "pt" => match build_pt_source(&state, &inst) {
            Ok(src) => src
                .diagnose()
                .await
                .and_then(|d| {
                    if d.ok {
                        Ok((d.message.clone(), json!(d), d.sample_count))
                    } else {
                        Err(hexgate_core::HexError::upstream(d.message))
                    }
                })
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        },
        "qbittorrent" => {
            if inst.base_url.trim().is_empty() {
                Err("base_url is required".into())
            } else {
                let global_proxy = system_proxy_opt(&state);
                let proxy =
                    crate::state::resolve_plugin_effective_proxy(&inst, global_proxy.as_deref());
                let effective_insecure_tls =
                    inst.insecure_tls || parse_loose_bool(&extra_str(&inst, "insecure_tls"));
                let dl = QBittorrentClient::new(
                    "test-qb",
                    &inst.base_url,
                    &inst.username,
                    &inst.password,
                )
                .with_defaults(
                    extra_str(&inst, "default_save_path"),
                    extra_str(&inst, "default_category"),
                    effective_insecure_tls,
                )
                .with_proxy(proxy.as_deref());
                dl.get_version_and_free_space()
                    .await
                    .and_then(|st| {
                        if st.ok {
                            Ok((format!("qBittorrent {} 连通成功", st.version), json!(st), 0))
                        } else {
                            Err(hexgate_core::HexError::upstream(st.message))
                        }
                    })
                    .map_err(|e| e.to_string())
            }
        }
        "transmission" => {
            if inst.base_url.trim().is_empty() {
                Err("base_url is required".into())
            } else {
                let global_proxy = system_proxy_opt(&state);
                let proxy =
                    crate::state::resolve_plugin_effective_proxy(&inst, global_proxy.as_deref());
                let effective_insecure_tls =
                    inst.insecure_tls || parse_loose_bool(&extra_str(&inst, "insecure_tls"));
                let dl = TransmissionClient::new(
                    "test-tr",
                    &inst.base_url,
                    &inst.username,
                    &inst.password,
                )
                .with_defaults(
                    extra_str(&inst, "default_save_path"),
                    effective_insecure_tls,
                )
                .with_proxy(proxy.as_deref());
                dl.get_version_and_free_space()
                    .await
                    .and_then(|st| {
                        if st.ok {
                            Ok((
                                format!("Transmission {} 连通成功", st.version),
                                json!(st),
                                0,
                            ))
                        } else {
                            Err(hexgate_core::HexError::upstream(st.message))
                        }
                    })
                    .map_err(|e| e.to_string())
            }
        }
        other => Err(format!("unsupported plugin type for test: {other}")),
    };

    let latency_ms = started.elapsed().as_millis() as i64;
    let manifest = find_builtin_manifest(&kind);
    match result {
        Ok((message, details, root_entries)) => api_ok(json!({
            "ok": true,
            "name": inst.name,
            "type": kind,
            "plugin_type": kind,
            "root_entries": root_entries,
            "latency_ms": latency_ms,
            "message": message,
            "details": details,
            "manifest": manifest,
            "data": {
                "ok": true,
                "root_entries": root_entries,
                "latency_ms": latency_ms,
                "message": message,
                "details": details,
            }
        })),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "ok": false,
                "name": inst.name,
                "type": kind,
                "plugin_type": kind,
                "latency_ms": latency_ms,
                "error": format!("连接失败: {err}"),
                "message": err,
            })),
        )
            .into_response(),
    }
}

// =============================================================================
// Universal Auth / QR / Device Code / OAuth Flows
// =============================================================================

#[derive(Deserialize, Default)]
struct AuthStatusQuery {
    #[serde(default, alias = "uid")]
    session_id: String,
    #[serde(default)]
    plugin_id: String,
}

fn infer_plugin_from_flow(plugin_hint: &str, flow: &str) -> String {
    let norm = normalize_plugin_type(plugin_hint);
    if !norm.is_empty() {
        return norm;
    }
    let f = flow.trim().to_ascii_lowercase();
    if f.contains("guangya")
        || f.contains("device_oauth")
        || f.contains("device_code")
        || f.contains("device_auth")
    {
        "guangyapan".into()
    } else if f.contains("189") || f.contains("cloud189") || f.contains("pc_qr") {
        "cloud189".into()
    } else if f.contains("ali") {
        "alipan".into()
    } else if f.contains("115") || f.contains("cookie_qr") || f.contains("open_qr") {
        "115".into()
    } else if f == "qr_login" || f.contains("telegram") || f.starts_with("tg_") {
        "tg".into()
    } else {
        f
    }
}

async fn auth_flow_start_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(flow): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let hint = raw
        .get("plugin_id")
        .or_else(|| raw.get("plugin_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plugin = infer_plugin_from_flow(hint, &flow);
    start_auth_flow_impl(state, plugin, flow, raw).await
}

async fn auth_flow_start_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, flow)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let plugin = infer_plugin_from_flow(&plugin_id, &flow);
    start_auth_flow_impl(state, plugin, flow, raw).await
}

fn p115_cookie_qrcode_image_url(uid: &str) -> String {
    format!(
        "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid={}",
        urlencoding::encode(uid.trim())
    )
}

fn format_p115_cookie_header_and_parts(cred: &Credential) -> (String, Value) {
    let mut map = serde_json::Map::new();
    map.insert("UID".into(), json!(cred.uid));
    map.insert("CID".into(), json!(cred.cid));
    map.insert("SEID".into(), json!(cred.seid));
    let kid = cred.kid.trim();
    if !kid.is_empty() {
        map.insert("KID".into(), json!(kid));
    }
    let header = if kid.is_empty() {
        format!("UID={}; CID={}; SEID={}", cred.uid, cred.cid, cred.seid)
    } else {
        format!(
            "UID={}; CID={}; SEID={}; KID={}",
            cred.uid, cred.cid, cred.seid, kid
        )
    };
    (header, Value::Object(map))
}

fn parse_cookie_qr_start_opts(params: &Value) -> (bool, String) {
    let unwrapped = params.get("params").unwrap_or(params);
    let auto_complete = unwrapped
        .get("auto_complete")
        .or_else(|| params.get("auto_complete"))
        .and_then(|v| {
            v.as_bool().or_else(|| {
                v.as_str()
                    .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" => Some(true),
                        "false" | "0" | "no" => Some(false),
                        _ => None,
                    })
            })
        })
        .unwrap_or(true);
    let app = first_non_empty(&[&json_nested_str(params, "app"), "web"]);
    (auto_complete, app)
}

fn build_p115_cookie_qr_start_payload(session: &QRCodeSession) -> Value {
    let qr_img_url = p115_cookie_qrcode_image_url(&session.uid);
    let result_val = json!({
        "uid": session.uid,
        "time": session.time,
        "sign": session.sign,
        "qrcode": session.qrcode,
    });
    json!({
        "session_id": session.uid,
        "status": "pending",
        "qrcode_url": qr_img_url,
        "qrcode_content": session.qrcode,
        "scan_url": session.qrcode,
        "message": "请使用 115 手机 App 扫描二维码",
        "result": result_val,
    })
}

fn build_p115_cookie_qr_completion_payload(
    sid: &str,
    raw_status: i32,
    msg: &str,
    cred: &Credential,
    account_name: &str,
) -> Value {
    let (cookie_str, cookie_parts) = format_p115_cookie_header_and_parts(cred);
    let acct = account_name.trim();
    json!({
        "session_id": sid,
        "status": "completed",
        "raw_status": raw_status,
        "message": "扫码登录成功",
        "msg": msg,
        "result": {
            "raw_status": raw_status,
            "cookie": cookie_str,
            "cookie_str": cookie_str,
            "token": cookie_str,
            "cookie_parts": cookie_parts,
            "user_name": acct,
            "account_name": acct,
        },
    })
}

fn build_p115_cookie_qr_result_payload(app: &str, cred: &Credential, account_name: &str) -> Value {
    let (cookie_str, cookie_parts) = format_p115_cookie_header_and_parts(cred);
    let acct = account_name.trim();
    json!({
        "ok": true,
        "message": format!("扫码登录成功 (app={app})"),
        "data": {
            "cookie": cookie_parts,
            "cookie_str": cookie_str,
            "cookie_string": cookie_str,
            "user_name": acct,
            "account_name": acct,
        }
    })
}

async fn resolve_p115_cookie_account_name(
    _state: &AppState,
    shared_client: &Pan115Client,
    cred: &Credential,
    fallback: &str,
) -> String {
    let (cookie_str, _) = format_p115_cookie_header_and_parts(cred);
    if let Ok(temp_client) = Pan115Client::from_cookie(&cookie_str, None) {
        temp_client.set_api_endpoints(shared_client.api_endpoints());
        if let Ok(user) = temp_client.get_user().await {
            let name = user.user_name.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    fallback.trim().to_owned()
}

#[cfg(test)]
fn map_open115_qr_status(raw_status: i64) -> &'static str {
    match raw_status {
        0 => "pending",
        1 => "scanned",
        -1 | -2 => "expired",
        _ => "pending",
    }
}

fn prune_expired_open115_auth_sessions() {
    OPEN115_AUTH_SESSIONS.retain(|_, v| v.created_at.elapsed() <= OPEN115_AUTH_SESSION_TTL);
}

/// Prune expired sessions (> `ttl`) and trim oldest entries to stay within `max_entries` before
/// inserting a new auth/QR session (D6-P2-3).
fn prune_and_insert_timed_session<V, F>(
    map: &DashMap<String, V>,
    key: String,
    value: V,
    now: Instant,
    ttl: Duration,
    max_entries: usize,
    created_at: F,
) where
    F: Fn(&V) -> Instant,
{
    map.retain(|_, v| now.saturating_duration_since(created_at(v)) <= ttl);
    if max_entries > 0 {
        let target_len = if map.contains_key(&key) {
            max_entries
        } else {
            max_entries.saturating_sub(1)
        };
        if map.len() > target_len {
            let mut entries: Vec<(String, Instant)> = map
                .iter()
                .filter(|e| e.key() != &key)
                .map(|e| (e.key().clone(), created_at(e.value())))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let to_evict = map.len().saturating_sub(target_len);
            for (old_key, _) in entries.into_iter().take(to_evict) {
                map.remove(&old_key);
            }
        }
    }
    map.insert(key, value);
}

fn prune_expired_oauth_callback_results() {
    OAUTH_CALLBACK_RESULTS.retain(|_, v| v.created_at.elapsed() <= OAUTH_CALLBACK_RESULT_TTL);
}

fn record_oauth_callback_result_at(key: String, payload: Value, now: Instant) {
    prune_and_insert_timed_session(
        &OAUTH_CALLBACK_RESULTS,
        key,
        OAuthCallbackResultEntry {
            payload,
            created_at: now,
        },
        now,
        OAUTH_CALLBACK_RESULT_TTL,
        MAX_PLUGIN_AUTH_SESSIONS,
        |e| e.created_at,
    );
}

fn record_oauth_callback_result(key: String, payload: Value) {
    record_oauth_callback_result_at(key, payload, Instant::now());
}

fn resolve_open115_qr_client_id(params: &Value, cfg: &HexgateConfig) -> String {
    let from_req = json_nested_str(params, "client_id");
    if !from_req.is_empty() {
        return from_req;
    }
    let from_cfg = cfg.open_platform.client_id.trim();
    if !from_cfg.is_empty() {
        return from_cfg.to_owned();
    }
    DEFAULT_OPEN_CLIENT_ID.to_owned()
}

async fn start_auth_flow_impl(
    state: AppState,
    plugin: String,
    flow: String,
    params: Value,
) -> Response {
    let norm = normalize_plugin_type(&plugin);
    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
        let mut inner = params
            .get("params")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(params);
        if !inner.is_object() {
            inner = json!({});
        }
        inject_system_proxy_into_action_params(&state, &norm, &mut inner);
        return match client.start_auth_flow(&flow, inner).await {
            Ok(val) => api_ok(val),
            Err(e) => map_hex_error_response(e),
        };
    }

    let flow_low = flow.trim().to_ascii_lowercase();

    // Browser OAuth2 PKCE redirect flows (115 `open_oauth`, alipan/123pan/guangyapan `oauth`, etc.)
    if flow_low == "oauth"
        || flow_low == "open_oauth"
        || (flow_low.ends_with("_oauth")
            && !(norm == "guangyapan" && flow_low == GUANGYA_AUTH_FLOW_ID))
    {
        return start_plugin_oauth_impl(state, norm, params).await;
    }

    match norm.as_str() {
        "115" => {
            if flow_low.contains("open") || flow_low.contains("pkce") {
                let client_id = {
                    let cfg = state.config.read();
                    resolve_open115_qr_client_id(&params, &cfg)
                };
                let client = state.open_anon_client().with_client_id(&client_id);
                match client.auth_device_code().await {
                    Ok(session) => {
                        let sid = session.uid.clone();
                        let qr = session.qrcode.clone();
                        let res_val = json!({
                            "uid": session.uid,
                            "time": session.time,
                            "sign": session.sign,
                            "qrcode": session.qrcode,
                            "code_verifier": session.code_verifier,
                        });
                        let now = Instant::now();
                        prune_and_insert_timed_session(
                            &OPEN115_AUTH_SESSIONS,
                            sid.clone(),
                            Open115AuthEntry {
                                client_id,
                                session,
                                created_at: now,
                            },
                            now,
                            OPEN115_AUTH_SESSION_TTL,
                            MAX_PLUGIN_AUTH_SESSIONS,
                            |v| v.created_at,
                        );
                        api_ok(json!({
                            "session_id": sid,
                            "status": "pending",
                            "qrcode_url": qr,
                            "message": "请使用 115 手机 App 扫描二维码进行开放平台授权",
                            "result": res_val,
                            "data": { "session_id": sid, "qrcode_url": qr, "result": res_val },
                        }))
                    }
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                }
            } else {
                // Default 115 Cookie QR login (aligned with Go drivers/115/actions.go & QRCodeModal.tsx)
                let (auto_complete, app) = parse_cookie_qr_start_opts(&params);
                let client = match state.shared_qr_pan_client() {
                    Ok(c) => c,
                    Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
                };
                match client.qrcode_start().await {
                    Ok(session) => {
                        let sid = session.uid.clone();
                        let payload = build_p115_cookie_qr_start_payload(&session);
                        let now = Instant::now();
                        prune_and_insert_timed_session(
                            &COOKIE_QR_META,
                            sid.clone(),
                            CookieQrMeta {
                                auto_complete,
                                app,
                                created_at: now,
                            },
                            now,
                            COOKIE_QR_META_TTL,
                            MAX_PLUGIN_AUTH_SESSIONS,
                            |v| v.created_at,
                        );
                        crate::routes::p115_strm::insert_qr_session(
                            &state.qr_sessions,
                            sid,
                            session,
                        );
                        api_ok(payload)
                    }
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                }
            }
        }
        "guangyapan" => {
            if !flow_low.is_empty()
                && flow_low != GUANGYA_AUTH_FLOW_ID
                && flow_low != "device_code"
                && flow_low != GUANGYA_AUTH_FLOW_KIND
            {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported guangyapan auth flow: {flow}"),
                );
            }
            let cfg = build_guangya_auth_cfg(&state, &params);
            let unwrapped = params.get("params").unwrap_or(&params);
            let scope = unwrapped
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let drv = GuangyaDriver::new_with_config(cfg.clone());
            match drv.start_device_auth(scope).await {
                Ok(code) => {
                    let sid = format!("gy_{}", Uuid::now_v7().simple());
                    let payload = code.to_auth_start_json(&sid);
                    let now = Instant::now();
                    prune_and_insert_timed_session(
                        &GUANGYA_AUTH_SESSIONS,
                        sid,
                        GuangyaAuthEntry {
                            cfg,
                            code,
                            created_at: now,
                        },
                        now,
                        PLUGIN_AUTH_SESSION_TTL,
                        MAX_PLUGIN_AUTH_SESSIONS,
                        |v| v.created_at,
                    );
                    api_ok(payload)
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "cloud189" => {
            if !flow_low.is_empty() && flow_low != CLOUD189_AUTH_FLOW_ID && flow_low != "pc_qr" {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported cloud189 auth flow: {flow}"),
                );
            }
            let cfg = build_cloud189_auth_cfg(&state, &params);
            let drv = Cloud189Driver::new_with_config(cfg.clone());
            match drv.start_qr_login().await {
                Ok(session) => {
                    let sid = format!("c189_{}", Uuid::now_v7().simple());
                    let payload = session.to_auth_start_json(&sid);
                    let now = Instant::now();
                    prune_and_insert_timed_session(
                        &CLOUD189_AUTH_SESSIONS,
                        sid,
                        Cloud189AuthEntry {
                            cfg,
                            session,
                            created_at: now,
                        },
                        now,
                        PLUGIN_AUTH_SESSION_TTL,
                        MAX_PLUGIN_AUTH_SESSIONS,
                        |v| v.created_at,
                    );
                    api_ok(payload)
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "alipan" => {
            if !flow_low.is_empty() && flow_low != ALIPAN_AUTH_FLOW_ID {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported alipan auth flow: {flow}"),
                );
            }
            let cfg = build_alipan_auth_cfg(&state, &params);
            let drv = AlipanDriver::new_with_config(cfg.clone());
            match drv.start_qr_login().await {
                Ok(session) => {
                    let sid = format!("ali_{}", Uuid::now_v7().simple());
                    let payload = session.to_auth_start_json(&sid);
                    let now = Instant::now();
                    prune_and_insert_timed_session(
                        &ALIPAN_AUTH_SESSIONS,
                        sid,
                        AlipanAuthEntry {
                            cfg,
                            session,
                            created_at: now,
                        },
                        now,
                        PLUGIN_AUTH_SESSION_TTL,
                        MAX_PLUGIN_AUTH_SESSIONS,
                        |v| v.created_at,
                    );
                    api_ok(payload)
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "tg" => {
            if !flow_low.is_empty() && flow_low != "qr_login" && flow_low != "qrcode" {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported tg auth flow: {flow}"),
                );
            }
            let (api_id, api_hash, _token, proxy_url) = hydrate_tg_credentials(&state, &params);
            let two_factor_password = json_nested_str(&params, "two_factor_password");
            match state
                .tg_qr_auth
                .start_qr_login(TgQrAuthStartParams {
                    api_id,
                    api_hash,
                    proxy_url,
                    two_factor_password,
                })
                .await
            {
                Ok(resp) => api_ok(resp),
                Err(HexError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        other => api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported auth flow: plugin={other} flow={flow}"),
        ),
    }
}

async fn auth_flow_status_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(flow): Path<String>,
    Query(q): Query<AuthStatusQuery>,
) -> Response {
    let plugin = infer_plugin_from_flow(&q.plugin_id, &flow);
    poll_auth_flow_impl(state, plugin, flow, q.session_id).await
}

async fn auth_flow_status_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, flow)): Path<(String, String)>,
    Query(q): Query<AuthStatusQuery>,
) -> Response {
    let plugin = infer_plugin_from_flow(&plugin_id, &flow);
    poll_auth_flow_impl(state, plugin, flow, q.session_id).await
}

async fn poll_auth_flow_impl(
    state: AppState,
    plugin: String,
    flow: String,
    session_id: String,
) -> Response {
    let sid = session_id.trim();
    if sid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "session_id is required");
    }
    let norm = normalize_plugin_type(&plugin);
    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
        return match client.poll_auth_flow(&flow, sid).await {
            Ok(mut val) => {
                if val.get("status").and_then(Value::as_str) == Some("completed")
                    && let Some(res_val) = val.get("result").cloned()
                {
                    let inst_id = res_val
                        .get("instance_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let manifest = state
                        .plugin_host
                        .get_running_plugin(&norm)
                        .map(|s| s.manifest);
                    if !inst_id.is_empty()
                        && persist_plugin_extra_fields(
                            &state,
                            &norm,
                            &inst_id,
                            &res_val,
                            manifest.as_ref(),
                        )
                        .await
                        && let Some(res_obj) = val.get_mut("result").and_then(Value::as_object_mut)
                    {
                        res_obj.insert("persisted".into(), json!(true));
                    }
                }
                api_ok(val)
            }
            Err(e) => map_hex_error_response(e),
        };
    }

    let flow_low = flow.trim().to_ascii_lowercase();

    // Check if an OAuth browser redirect callback completed or failed for this session_id
    prune_expired_oauth_callback_results();
    if let Some(cb) = OAUTH_CALLBACK_RESULTS
        .get(sid)
        .map(|e| e.value().payload.clone())
    {
        let ok = cb
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| cb.get("status").and_then(Value::as_str) == Some("completed"));
        let status_str = if ok { "completed" } else { "failed" };
        let message = cb
            .get("message")
            .or_else(|| cb.get("error_description"))
            .or_else(|| cb.get("error"))
            .and_then(Value::as_str)
            .unwrap_or(if ok {
                "OAuth 授权已完成"
            } else {
                "OAuth 授权失败"
            })
            .to_owned();
        return api_ok(json!({
            "session_id": sid,
            "status": status_str,
            "message": message,
            "result": cb,
            "callback": cb,
            "data": cb,
        }));
    }

    // Pending browser OAuth state still awaiting redirect callback
    if state.plugin_oauth_states.contains_key(sid) {
        return api_ok(json!({
            "session_id": sid,
            "status": "pending",
            "message": "等待 OAuth 回调完成授权",
            "result": {},
        }));
    }

    match norm.as_str() {
        "115" => {
            if flow_low.contains("open") || flow_low.contains("pkce") {
                prune_expired_open115_auth_sessions();
                let Some(entry) = OPEN115_AUTH_SESSIONS.get(sid).map(|e| e.value().clone()) else {
                    return api_err(
                        StatusCode::NOT_FOUND,
                        "open115 qr session not found or expired",
                    );
                };
                let client = state.open_anon_client().with_client_id(&entry.client_id);
                // Match Go `drivers/115/actions.go` & `/api/115open/qrcode/status`: poll PKCE
                // deviceCodeToToken directly so confirmed scans return tokens cleanly without
                // relying on the fragile legacy QR status endpoint.
                match client
                    .qrcode_result(&entry.session.uid, &entry.session.code_verifier)
                    .await
                {
                    Ok(res) if res.status == "success" && !res.access_token.is_empty() => {
                        OPEN115_AUTH_SESSIONS.remove(sid);
                        api_ok(json!({
                            "session_id": sid,
                            "status": "completed",
                            "raw_status": 2,
                            "result": {
                                "access_token": res.access_token,
                                "refresh_token": res.refresh_token,
                                "expires_in": res.expires_in,
                                "expires_at": res.expires_at,
                                "open_id": res.open_id,
                            },
                            "data": {
                                "access_token": res.access_token,
                                "refresh_token": res.refresh_token,
                                "expires_in": res.expires_in,
                                "expires_at": res.expires_at,
                                "open_id": res.open_id,
                            }
                        }))
                    }
                    Ok(res) if res.status == "expired" => {
                        OPEN115_AUTH_SESSIONS.remove(sid);
                        api_ok(json!({
                            "session_id": sid,
                            "status": "expired",
                            "raw_status": -1,
                            "message": res.message,
                        }))
                    }
                    Ok(res) if res.status == "canceled" => {
                        OPEN115_AUTH_SESSIONS.remove(sid);
                        api_ok(json!({
                            "session_id": sid,
                            "status": "canceled",
                            "raw_status": -2,
                            "message": res.message,
                        }))
                    }
                    Ok(res) => api_ok(json!({
                        "session_id": sid,
                        "status": "pending",
                        "raw_status": 0,
                        "message": res.message,
                    })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                }
            } else {
                // 115 Cookie QR status (honors auto_complete matching Go drivers/115/actions.go)
                let Some(session) = state.qr_sessions.get(sid).map(|e| e.value().clone()) else {
                    return api_err(StatusCode::NOT_FOUND, "qr session not found or expired");
                };
                let client = match state.shared_qr_pan_client() {
                    Ok(c) => c,
                    Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
                };
                match client.qrcode_status(&session).await {
                    Ok(st) => {
                        if st.is_expired() || st.is_canceled() {
                            crate::routes::p115_strm::remove_qr_session(&state.qr_sessions, sid);
                            COOKIE_QR_META.remove(sid);
                            return api_ok(json!({
                                "session_id": sid,
                                "status": "expired",
                                "raw_status": st.status,
                                "message": "二维码已失效或取消",
                                "msg": st.msg,
                                "result": { "raw_status": st.status },
                            }));
                        }
                        if st.is_allowed() {
                            let meta = COOKIE_QR_META.get(sid).map(|e| e.value().clone());
                            let auto_complete =
                                meta.as_ref().map(|m| m.auto_complete).unwrap_or(true);
                            if !auto_complete {
                                return api_ok(json!({
                                    "session_id": sid,
                                    "status": "completed",
                                    "raw_status": st.status,
                                    "message": "已确认授权",
                                    "msg": st.msg,
                                    "result": { "raw_status": st.status },
                                }));
                            }
                            let app = meta
                                .as_ref()
                                .map(|m| m.app.as_str())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("web");
                            match client
                                .qrcode_login_with_app_detached(&session.uid, app)
                                .await
                            {
                                Ok(cred) => {
                                    crate::routes::p115_strm::remove_qr_session(
                                        &state.qr_sessions,
                                        sid,
                                    );
                                    COOKIE_QR_META.remove(sid);
                                    let account_name = resolve_p115_cookie_account_name(
                                        &state, &client, &cred, "",
                                    )
                                    .await;
                                    api_ok(build_p115_cookie_qr_completion_payload(
                                        sid,
                                        st.status,
                                        &st.msg,
                                        &cred,
                                        &account_name,
                                    ))
                                }
                                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                            }
                        } else {
                            let (status_str, message) = match st.status {
                                0 => ("pending", "等待扫码"),
                                1 => ("scanned", "已扫码，请在手机确认登录"),
                                _ => ("pending", ""),
                            };
                            api_ok(json!({
                                "session_id": sid,
                                "status": status_str,
                                "raw_status": st.status,
                                "message": message,
                                "msg": st.msg,
                                "result": { "raw_status": st.status },
                            }))
                        }
                    }
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                }
            }
        }
        "guangyapan" => {
            let Some(entry) = GUANGYA_AUTH_SESSIONS.get(sid).map(|e| e.value().clone()) else {
                return api_err(
                    StatusCode::NOT_FOUND,
                    "guangyapan auth session not found or expired",
                );
            };
            if entry.created_at.elapsed() > PLUGIN_AUTH_SESSION_TTL {
                GUANGYA_AUTH_SESSIONS.remove(sid);
                return api_err(
                    StatusCode::NOT_FOUND,
                    "guangyapan auth session not found or expired",
                );
            }
            let drv = GuangyaDriver::new_with_config(entry.cfg);
            match drv.poll_device_auth(&entry.code.device_code).await {
                Ok(poll) => {
                    if matches!(
                        poll,
                        GuangyaDeviceAuthPoll::Expired { .. }
                            | GuangyaDeviceAuthPoll::Completed { .. }
                    ) {
                        GUANGYA_AUTH_SESSIONS.remove(sid);
                    }
                    api_ok(poll.to_auth_status_json(sid))
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "cloud189" => {
            let Some(entry) = CLOUD189_AUTH_SESSIONS.get(sid).map(|e| e.value().clone()) else {
                return api_err(
                    StatusCode::NOT_FOUND,
                    "cloud189 qr session not found or expired",
                );
            };
            if entry.created_at.elapsed() > PLUGIN_AUTH_SESSION_TTL {
                CLOUD189_AUTH_SESSIONS.remove(sid);
                return api_err(
                    StatusCode::NOT_FOUND,
                    "cloud189 qr session not found or expired",
                );
            }
            let drv = Cloud189Driver::new_with_config(entry.cfg);
            match drv.poll_qr_login(&entry.session).await {
                Ok(poll) => {
                    if matches!(
                        poll,
                        Cloud189QrPoll::Expired { .. }
                            | Cloud189QrPoll::Failed { .. }
                            | Cloud189QrPoll::Completed { .. }
                    ) {
                        CLOUD189_AUTH_SESSIONS.remove(sid);
                    }
                    api_ok(poll.to_auth_status_json(sid))
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "alipan" => {
            let Some(entry) = ALIPAN_AUTH_SESSIONS.get(sid).map(|e| e.value().clone()) else {
                return api_err(
                    StatusCode::NOT_FOUND,
                    "alipan qr session not found or expired",
                );
            };
            if entry.created_at.elapsed() > PLUGIN_AUTH_SESSION_TTL {
                ALIPAN_AUTH_SESSIONS.remove(sid);
                return api_err(
                    StatusCode::NOT_FOUND,
                    "alipan qr session not found or expired",
                );
            }
            let drv = AlipanDriver::new_with_config(entry.cfg);
            match drv.poll_qr_login(&entry.session).await {
                Ok(poll) => {
                    if matches!(
                        poll,
                        AlipanQrPoll::Expired { .. }
                            | AlipanQrPoll::Failed { .. }
                            | AlipanQrPoll::Completed { .. }
                    ) {
                        ALIPAN_AUTH_SESSIONS.remove(sid);
                    }
                    api_ok(poll.to_auth_status_json(sid))
                }
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "tg" => {
            if !flow_low.is_empty() && flow_low != "qr_login" && flow_low != "qrcode" {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported tg auth status flow: {flow}"),
                );
            }
            match state.tg_qr_auth.poll_qr_login(sid) {
                Ok(resp) => api_ok(resp),
                Err(HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        other => api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported auth status flow: plugin={other} flow={flow}"),
        ),
    }
}

fn base64url_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn generate_oauth_state_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn generate_pkce_code_verifier() -> String {
    let mut bytes = [0u8; 48];
    OsRng.fill_bytes(&mut bytes);
    base64url_no_pad(&bytes)
}

fn derive_pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_no_pad(&digest)
}

fn prune_expired_oauth_states(state: &AppState) {
    state
        .plugin_oauth_states
        .retain(|_, v| v.created_at.elapsed() <= PLUGIN_OAUTH_STATE_TTL);
    OAUTH_START_META.retain(|_, v| v.created_at.elapsed() <= PLUGIN_OAUTH_STATE_TTL);
    prune_expired_oauth_callback_results();
}

fn json_nested_str(raw: &Value, key: &str) -> String {
    let unwrapped = raw.get("params").unwrap_or(raw);
    unwrapped
        .get(key)
        .or_else(|| raw.get(key))
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn first_non_empty(candidates: &[&str]) -> String {
    for c in candidates {
        let trimmed = c.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    String::new()
}

fn find_plugin_instance_for_oauth(
    cfg: &hexgate_core::HexgateConfig,
    plugin_id: &str,
    instance_id: &str,
) -> Option<PluginInstanceConfig> {
    let iid = instance_id.trim();
    if !iid.is_empty() {
        return cfg
            .plugins
            .instances
            .iter()
            .find(|i| {
                i.id.eq_ignore_ascii_case(iid)
                    || (normalize_plugin_type(&i.plugin_type) == plugin_id
                        && i.name.eq_ignore_ascii_case(iid))
            })
            .cloned();
    }
    let mut matched: Vec<&PluginInstanceConfig> = cfg
        .plugins
        .instances
        .iter()
        .filter(|i| normalize_plugin_type(&i.plugin_type) == plugin_id)
        .collect();
    if matched.len() == 1 {
        return matched.pop().cloned();
    }
    None
}

fn default_oauth_redirect_uri(cfg: &hexgate_core::HexgateConfig, plugin_id: &str) -> String {
    let host = cfg.system.host.trim().trim_end_matches('/');
    if !host.is_empty() && (host.starts_with("http://") || host.starts_with("https://")) {
        format!("{host}/api/plugins/{plugin_id}/oauth/callback")
    } else {
        format!("http://127.0.0.1:2084/api/plugins/{plugin_id}/oauth/callback")
    }
}

#[allow(clippy::too_many_arguments)]
fn build_provider_authorize_url(
    plugin_id: &str,
    base_url_override: &str,
    authorize_url_override: &str,
    client_id: &str,
    redirect_uri: &str,
    oauth_state: &str,
    code_challenge: &str,
    scope: &str,
) -> Result<String, String> {
    let enc_cid = urlencoding::encode(client_id);
    let enc_redir = urlencoding::encode(redirect_uri);
    let enc_state = urlencoding::encode(oauth_state);
    let enc_chal = urlencoding::encode(code_challenge);
    let base_trim = base_url_override.trim().trim_end_matches('/');

    if !authorize_url_override.trim().is_empty() {
        let base = authorize_url_override.trim();
        let sep = if base.contains('?') { '&' } else { '?' };
        let mut url = format!(
            "{base}{sep}client_id={enc_cid}&redirect_uri={enc_redir}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256"
        );
        if !scope.trim().is_empty() {
            url.push_str(&format!("&scope={}", urlencoding::encode(scope.trim())));
        }
        return Ok(url);
    }

    match plugin_id {
        "alipan" => {
            let base = if base_trim.is_empty() {
                "https://openapi.alipan.com"
            } else {
                base_trim
            };
            let eff_scope = if scope.trim().is_empty() {
                "user:base,file:all:read,file:all:write"
            } else {
                scope.trim()
            };
            Ok(format!(
                "{base}/oauth/authorize?client_id={enc_cid}&redirect_uri={enc_redir}&scope={}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256",
                urlencoding::encode(eff_scope)
            ))
        }
        "123pan" => {
            let base = if base_trim.is_empty() {
                DEFAULT_PAN123_API
            } else {
                base_trim
            };
            Ok(format!(
                "{base}/oauth/authorize?client_id={enc_cid}&redirect_uri={enc_redir}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256"
            ))
        }
        "115" => {
            let base = if base_trim.is_empty() {
                OPEN_PASSPORT_BASE
            } else {
                base_trim
            };
            Ok(format!(
                "{base}/open/authorize?client_id={enc_cid}&redirect_uri={enc_redir}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256"
            ))
        }
        "guangyapan" => {
            let base = if base_trim.is_empty() {
                DEFAULT_GUANGYA_ACCOUNT_BASE
            } else {
                base_trim
            };
            let eff_cid = if client_id.trim().is_empty() {
                GUANGYA_CLIENT_ID
            } else {
                client_id.trim()
            };
            Ok(format!(
                "{base}/oauth/authorize?client_id={}&redirect_uri={enc_redir}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256",
                urlencoding::encode(eff_cid)
            ))
        }
        "cloud189" => {
            let base = if base_trim.is_empty() {
                "https://open.e.189.cn"
            } else {
                base_trim
            };
            Ok(format!(
                "{base}/api/logbox/oauth2/authorize?client_id={enc_cid}&redirect_uri={enc_redir}&response_type=code&state={enc_state}&code_challenge={enc_chal}&code_challenge_method=S256"
            ))
        }
        other => Err(format!(
            "plugin {other} does not support OAuth2 authorization"
        )),
    }
}

fn default_provider_token_url(plugin_id: &str, base_url_override: &str) -> Result<String, String> {
    let base_trim = base_url_override.trim().trim_end_matches('/');
    match plugin_id {
        "alipan" => {
            let base = if base_trim.is_empty() {
                "https://openapi.alipan.com"
            } else {
                base_trim
            };
            Ok(format!("{base}/oauth/access_token"))
        }
        "123pan" => {
            let base = if base_trim.is_empty() {
                DEFAULT_PAN123_API
            } else {
                base_trim
            };
            Ok(format!("{base}/oauth/token"))
        }
        "115" => {
            let base = if base_trim.is_empty() {
                OPEN_PASSPORT_BASE
            } else {
                base_trim
            };
            Ok(format!("{base}/open/authCodeToToken"))
        }
        "guangyapan" => {
            let base = if base_trim.is_empty() {
                DEFAULT_GUANGYA_ACCOUNT_BASE
            } else {
                base_trim
            };
            Ok(format!("{base}/oauth/token"))
        }
        "cloud189" => {
            let base = if base_trim.is_empty() {
                "https://open.e.189.cn"
            } else {
                base_trim
            };
            Ok(format!("{base}/api/oauth2/accessToken.do"))
        }
        other => Err(format!(
            "no OAuth2 token endpoint defined for plugin {other}"
        )),
    }
}

async fn oauth_start_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let plugin_hint = first_non_empty(&[
        &json_nested_str(&raw, "plugin_id"),
        &json_nested_str(&raw, "plugin_type"),
        &json_nested_str(&raw, "plugin"),
    ]);
    let plugin_id = normalize_plugin_type(&plugin_hint);
    if plugin_id.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "plugin_id is required for OAuth start",
        );
    }
    start_plugin_oauth_impl(state, plugin_id, raw).await
}

async fn oauth_start_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let norm = normalize_plugin_type(&plugin_id);
    if norm.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "plugin_id is required");
    }
    start_plugin_oauth_impl(state, norm, raw).await
}

async fn start_plugin_oauth_impl(state: AppState, plugin_id: String, raw: Value) -> Response {
    prune_expired_oauth_states(&state);

    let cfg = state.config.read().clone();
    let req_instance_id = json_nested_str(&raw, "instance_id");
    let matched_inst = find_plugin_instance_for_oauth(&cfg, &plugin_id, &req_instance_id);
    let effective_instance_id = first_non_empty(&[
        &req_instance_id,
        matched_inst.as_ref().map(|i| i.id.as_str()).unwrap_or(""),
    ]);

    let inst_client_id = matched_inst
        .as_ref()
        .map(|i| extra_str(i, "client_id"))
        .unwrap_or_default();
    let inst_client_secret = matched_inst
        .as_ref()
        .map(|i| extra_str(i, "client_secret"))
        .unwrap_or_default();
    let inst_base_url = matched_inst
        .as_ref()
        .map(|i| i.base_url.clone())
        .unwrap_or_default();
    let inst_token_url = matched_inst
        .as_ref()
        .map(|i| {
            let t = extra_str(i, "oauth_token_url");
            if !t.is_empty() {
                t
            } else {
                extra_str(i, "token_url")
            }
        })
        .unwrap_or_default();
    let inst_auth_url = matched_inst
        .as_ref()
        .map(|i| extra_str(i, "authorize_url"))
        .unwrap_or_default();
    let inst_redirect = matched_inst
        .as_ref()
        .map(|i| extra_str(i, "redirect_uri"))
        .unwrap_or_default();

    let open_cid = if plugin_id == "115" {
        if !cfg.open_platform.client_id.trim().is_empty() {
            cfg.open_platform.client_id.trim().to_owned()
        } else {
            DEFAULT_OPEN_CLIENT_ID.to_owned()
        }
    } else if plugin_id == "guangyapan" {
        GUANGYA_CLIENT_ID.to_owned()
    } else {
        String::new()
    };
    let open_secret = if plugin_id == "115" {
        cfg.open_platform.client_secret.trim().to_owned()
    } else {
        String::new()
    };

    let client_id = first_non_empty(&[
        &json_nested_str(&raw, "client_id"),
        &inst_client_id,
        &open_cid,
    ]);
    let client_secret = first_non_empty(&[
        &json_nested_str(&raw, "client_secret"),
        &inst_client_secret,
        &open_secret,
    ]);
    let base_url = first_non_empty(&[&json_nested_str(&raw, "base_url"), &inst_base_url]);
    let token_url = first_non_empty(&[
        &json_nested_str(&raw, "token_url"),
        &json_nested_str(&raw, "oauth_token_url"),
        &inst_token_url,
    ]);
    let authorize_url_override =
        first_non_empty(&[&json_nested_str(&raw, "authorize_url"), &inst_auth_url]);
    let scope = json_nested_str(&raw, "scope");
    let redirect_uri = {
        let r = first_non_empty(&[&json_nested_str(&raw, "redirect_uri"), &inst_redirect]);
        if r.is_empty() {
            default_oauth_redirect_uri(&cfg, &plugin_id)
        } else {
            r
        }
    };

    if client_id.is_empty() && authorize_url_override.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("client_id is required to start OAuth flow for plugin {plugin_id}"),
        );
    }

    let oauth_state = generate_oauth_state_token();
    let code_verifier = generate_pkce_code_verifier();
    let code_challenge = derive_pkce_s256_challenge(&code_verifier);

    let authorize_url = match build_provider_authorize_url(
        &plugin_id,
        &base_url,
        &authorize_url_override,
        &client_id,
        &redirect_uri,
        &oauth_state,
        &code_challenge,
        &scope,
    ) {
        Ok(u) => u,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e),
    };

    let now = Instant::now();
    state.plugin_oauth_states.insert(
        oauth_state.clone(),
        PluginOAuthPendingState {
            plugin_id: plugin_id.clone(),
            instance_id: effective_instance_id.clone(),
            redirect_uri: redirect_uri.clone(),
            code_verifier,
            created_at: now,
        },
    );
    OAUTH_START_META.insert(
        oauth_state.clone(),
        OAuthStartMeta {
            client_id,
            client_secret,
            token_url,
            base_url,
            created_at: now,
        },
    );

    api_ok(json!({
        "ok": true,
        "plugin_id": plugin_id,
        "instance_id": effective_instance_id,
        "session_id": oauth_state,
        "state": oauth_state,
        "authorize_url": authorize_url,
        "auth_url": authorize_url,
        "redirect_uri": redirect_uri,
        "code_challenge_method": "S256",
        "expires_in": PLUGIN_OAUTH_STATE_TTL.as_secs(),
    }))
}

async fn oauth_callback_generic(
    State(state): State<AppState>,
    uri: Uri,
    Query(raw_query): Query<BTreeMap<String, String>>,
) -> Response {
    handle_oauth_callback(state, None, None, uri, raw_query).await
}

async fn oauth_callback_typed(
    State(state): State<AppState>,
    Path(plugin_id): Path<String>,
    uri: Uri,
    Query(raw_query): Query<BTreeMap<String, String>>,
) -> Response {
    handle_oauth_callback(
        state,
        Some(normalize_plugin_type(&plugin_id)),
        None,
        uri,
        raw_query,
    )
    .await
}

async fn oauth_callback_with_session(
    State(state): State<AppState>,
    Path((plugin_id, session_id)): Path<(String, String)>,
    uri: Uri,
    Query(raw_query): Query<BTreeMap<String, String>>,
) -> Response {
    handle_oauth_callback(
        state,
        Some(normalize_plugin_type(&plugin_id)),
        Some(session_id),
        uri,
        raw_query,
    )
    .await
}

struct ExchangedOAuthTokens {
    access_token: String,
    refresh_token: String,
    user_id: String,
    expires_in: i64,
    expires_at: i64,
    persist_extra: Option<Value>,
}

fn resolve_oauth_token_exchange_proxy(
    token_url: &str,
    inst: Option<&PluginInstanceConfig>,
    global_proxy: &str,
) -> Option<String> {
    if let Some(inst) = inst {
        let inst_proxy = extra_str(inst, "proxy_url");
        if !inst_proxy.is_empty() {
            if matches!(
                inst_proxy.trim().to_ascii_lowercase().as_str(),
                "direct" | "none" | "off"
            ) {
                return Some("direct".to_owned());
            }
            return Some(inst_proxy);
        }
        let inst_proxy_alt = extra_str(inst, "proxy");
        if !inst_proxy_alt.is_empty() {
            if matches!(
                inst_proxy_alt.trim().to_ascii_lowercase().as_str(),
                "direct" | "none" | "off"
            ) {
                return Some("direct".to_owned());
            }
            return Some(inst_proxy_alt);
        }
        if inst.wants_system_proxy() {
            let gp = global_proxy.trim();
            return (!gp.is_empty()).then(|| gp.to_owned());
        }
    }
    if crate::state::is_private_or_local_base_url(token_url) {
        return Some("direct".to_owned());
    }
    None
}

fn build_oauth_token_exchange_client(
    token_url: &str,
    inst: Option<&PluginInstanceConfig>,
    global_proxy: &str,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5));

    if inst.is_some_and(|i| i.insecure_tls) {
        builder = builder.danger_accept_invalid_certs(true);
    }

    let effective = resolve_oauth_token_exchange_proxy(token_url, inst, global_proxy);
    builder = hexgate_drivers::apply_optional_proxy(builder, effective.as_deref());

    builder
        .build()
        .map_err(|e| format!("构造 OAuth 令牌请求客户端失败: {e}"))
}

async fn exchange_oauth_authorization_code(
    state: &AppState,
    pending: &PluginOAuthPendingState,
    meta: Option<&OAuthStartMeta>,
    inst: Option<&PluginInstanceConfig>,
    code: &str,
) -> Result<ExchangedOAuthTokens, String> {
    let cfg = state.config.read().clone();
    let inst_cid = inst.map(|i| extra_str(i, "client_id")).unwrap_or_default();
    let inst_secret = inst
        .map(|i| extra_str(i, "client_secret"))
        .unwrap_or_default();
    let inst_base = inst.map(|i| i.base_url.clone()).unwrap_or_default();
    let inst_token_url = inst
        .map(|i| {
            let t = extra_str(i, "oauth_token_url");
            if !t.is_empty() {
                t
            } else {
                extra_str(i, "token_url")
            }
        })
        .unwrap_or_default();

    let open_cid = if pending.plugin_id == "115" {
        if !cfg.open_platform.client_id.trim().is_empty() {
            cfg.open_platform.client_id.trim().to_owned()
        } else {
            DEFAULT_OPEN_CLIENT_ID.to_owned()
        }
    } else if pending.plugin_id == "guangyapan" {
        GUANGYA_CLIENT_ID.to_owned()
    } else {
        String::new()
    };
    let open_secret = if pending.plugin_id == "115" {
        cfg.open_platform.client_secret.trim().to_owned()
    } else {
        String::new()
    };

    let client_id = first_non_empty(&[
        meta.map(|m| m.client_id.as_str()).unwrap_or(""),
        &inst_cid,
        &open_cid,
    ]);
    let client_secret = first_non_empty(&[
        meta.map(|m| m.client_secret.as_str()).unwrap_or(""),
        &inst_secret,
        &open_secret,
    ]);
    let base_url = first_non_empty(&[meta.map(|m| m.base_url.as_str()).unwrap_or(""), &inst_base]);
    let token_url = {
        let explicit = first_non_empty(&[
            meta.map(|m| m.token_url.as_str()).unwrap_or(""),
            &inst_token_url,
        ]);
        if !explicit.is_empty() {
            explicit
        } else {
            default_provider_token_url(&pending.plugin_id, &base_url)?
        }
    };

    let oauth_http = build_oauth_token_exchange_client(&token_url, inst, &cfg.system.proxy)?;
    let use_json_body = matches!(pending.plugin_id.as_str(), "alipan" | "guangyapan");
    let req_builder = oauth_http.post(&token_url);
    let resp = if use_json_body {
        let mut payload = json!({
            "grant_type": "authorization_code",
            "code": code,
            "redirect_uri": pending.redirect_uri,
            "code_verifier": pending.code_verifier,
        });
        if let Some(obj) = payload.as_object_mut() {
            if !client_id.is_empty() {
                obj.insert("client_id".into(), json!(client_id));
            }
            if !client_secret.is_empty() {
                obj.insert("client_secret".into(), json!(client_secret));
            }
        }
        req_builder
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("请求 OAuth 令牌接口失败: {e}"))?
    } else {
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", pending.redirect_uri.as_str()),
            ("code_verifier", pending.code_verifier.as_str()),
        ];
        if !client_id.is_empty() {
            form.push(("client_id", client_id.as_str()));
        }
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret.as_str()));
        }
        req_builder
            .form(&form)
            .send()
            .await
            .map_err(|e| format!("请求 OAuth 令牌接口失败: {e}"))?
    };

    let status = resp.status();
    let raw_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("读取 OAuth 令牌响应失败: {e}"))?;
    let parsed: Value = serde_json::from_slice(&raw_bytes)
        .map_err(|e| format!("解析 OAuth 令牌 JSON 失败 (HTTP {}): {e}", status.as_u16()))?;

    if !status.is_success() {
        let err_msg = parsed
            .get("error_description")
            .or_else(|| parsed.get("message"))
            .or_else(|| parsed.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("upstream OAuth token endpoint returned error");
        return Err(format!(
            "OAuth 换取令牌失败 (HTTP {}): {err_msg}",
            status.as_u16()
        ));
    }

    let data = parsed
        .get("data")
        .filter(|d| d.is_object())
        .unwrap_or(&parsed);
    let access_token = data
        .get("access_token")
        .or_else(|| data.get("accessToken"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let refresh_token = data
        .get("refresh_token")
        .or_else(|| data.get("refreshToken"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if access_token.is_empty() {
        let err_msg = parsed
            .get("error_description")
            .or_else(|| parsed.get("message"))
            .or_else(|| parsed.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("令牌接口未返回 access_token");
        return Err(format!("OAuth 换取令牌失败: {err_msg}"));
    }

    let expires_in = data
        .get("expires_in")
        .or_else(|| data.get("expiresIn"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
        .unwrap_or(0);
    let now_ts = Utc::now().timestamp();
    let expires_at = data
        .get("expires_at")
        .or_else(|| data.get("expiresAt"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str()?.trim().parse().ok())
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc3339(v.as_str()?.trim())
                        .ok()
                        .map(|dt| dt.timestamp())
                })
        })
        .unwrap_or_else(|| {
            if expires_in > 0 {
                now_ts + expires_in
            } else {
                0
            }
        });

    let user_id = data
        .get("user_id")
        .or_else(|| data.get("uid"))
        .or_else(|| data.get("open_id"))
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| v.as_i64().filter(|n| *n > 0).map(|n| n.to_string()))
                .or_else(|| v.as_u64().filter(|n| *n > 0).map(|n| n.to_string()))
        })
        .unwrap_or_default();

    let persist_extra = data
        .get("persist_extra")
        .or_else(|| parsed.get("persist_extra"))
        .filter(|v| v.is_object())
        .cloned();

    Ok(ExchangedOAuthTokens {
        access_token,
        refresh_token,
        user_id,
        expires_in,
        expires_at,
        persist_extra,
    })
}

fn allowed_plugin_schema_keys(manifest: Option<&Value>) -> HashSet<String> {
    let mut allowed = HashSet::new();
    let Some(m) = manifest else {
        return allowed;
    };
    if let Some(fields) = m.pointer("/config_schema/fields").and_then(Value::as_array) {
        for f in fields {
            if let Some(k) = f.get("key").and_then(Value::as_str).map(str::trim)
                && !k.is_empty()
            {
                allowed.insert(k.to_owned());
            }
        }
    }
    if let Some(sections) = m
        .pointer("/settings_schema/sections")
        .and_then(Value::as_array)
    {
        for sec in sections {
            if let Some(fields) = sec.get("fields").and_then(Value::as_array) {
                for f in fields {
                    if let Some(k) = f.get("key").and_then(Value::as_str).map(str::trim)
                        && !k.is_empty()
                    {
                        allowed.insert(k.to_owned());
                    }
                }
            }
        }
    }
    allowed
}

/// Automatically persist `persist_extra` returned by OAuth callback / auth poll / plugin action
/// into the matching plugin instance's `extra` map and save `config.yaml` (matching Go
/// `internal/server/plugin_oauth.go:persistPluginExtraFieldsWithManifest`).
async fn persist_plugin_extra_fields(
    state: &AppState,
    plugin_id: &str,
    instance_id: &str,
    data: &Value,
    manifest: Option<&Value>,
) -> bool {
    let norm = normalize_plugin_type(plugin_id);
    let iid = instance_id.trim();
    if norm.is_empty() || iid.is_empty() {
        return false;
    }
    let Some(raw_persist) = data.get("persist_extra").and_then(Value::as_object) else {
        return false;
    };
    if raw_persist.is_empty() {
        return false;
    }

    let allowed = allowed_plugin_schema_keys(manifest);
    let mut updates: Vec<(String, serde_yaml_ng::Value)> = Vec::new();
    for (k, v) in raw_persist {
        let key = k.trim();
        if key.is_empty() || key.starts_with('_') || v.is_null() {
            continue;
        }
        if !allowed.is_empty() && !allowed.contains(key) {
            continue;
        }
        if let Ok(yv) = serde_yaml_ng::to_value(v) {
            updates.push((key.to_owned(), yv));
        }
    }
    if updates.is_empty() {
        return false;
    }

    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    let Some(slot) = next.plugins.instances.iter_mut().find(|cur| {
        normalize_plugin_type(&cur.plugin_type) == norm
            && (cur.id.eq_ignore_ascii_case(iid) || cur.name.eq_ignore_ascii_case(iid))
    }) else {
        return false;
    };
    for (k, yv) in updates {
        slot.extra.insert(k, yv);
    }
    let updated_inst = slot.clone();
    if state.persist_config(None, next.clone()).is_err() {
        return false;
    }
    state.after_config_saved(&old_cfg, &next).await;
    if updated_inst.enabled
        && let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await
    {
        let cfg_json =
            build_remote_instance_config_json(state, &updated_inst, &updated_inst.id, &norm);
        let _ = client.upsert_instance(&updated_inst.id, &cfg_json).await;
    }
    true
}

fn resolve_plugin_oauth_callback_action(
    manifest: Option<&Value>,
    plugin_id: &str,
) -> (Option<String>, String) {
    let display_name = manifest
        .and_then(|m| m.get("display_name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(plugin_id)
        .to_owned();
    let Some(m) = manifest else {
        return (Some("complete_oauth_callback".to_owned()), display_name);
    };
    let Some(flows) = m.get("auth_flows").and_then(Value::as_array) else {
        return (Some("complete_oauth_callback".to_owned()), display_name);
    };
    if flows.is_empty() {
        return (Some("complete_oauth_callback".to_owned()), display_name);
    }
    for flow in flows {
        let kind = flow
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if kind.eq_ignore_ascii_case("oauth") {
            let cb = flow
                .get("callback_action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("complete_oauth_callback");
            return (Some(cb.to_owned()), display_name);
        }
    }
    (None, display_name)
}

fn inject_system_proxy_into_action_params(state: &AppState, _plugin_id: &str, params: &mut Value) {
    let sys_proxy = state.config.read().system.proxy.trim().to_owned();
    if sys_proxy.is_empty() {
        return;
    }
    if !auth_params_want_system_proxy(state, params) {
        return;
    }
    if let Some(obj) = params.as_object_mut() {
        let has_proxy = obj
            .get("proxy_url")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || obj
                .get("proxy")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
        if !has_proxy {
            obj.insert("proxy_url".into(), Value::String(sys_proxy));
            obj.insert("_proxy_source".into(), Value::String("system".into()));
        }
    }
}

fn query_val<'a>(q: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    q.get(key).map(|s| s.trim()).unwrap_or("")
}

async fn handle_external_uds_oauth_callback(
    state: AppState,
    plugin_id: String,
    session_id: Option<String>,
    uri: Uri,
    raw_query: BTreeMap<String, String>,
) -> Option<Response> {
    let (client, _) = state.plugin_host.ensure_client(&plugin_id).await.ok()?;
    let manifest = state
        .plugin_host
        .get_running_plugin(&plugin_id)
        .map(|s| s.manifest);
    let (action_opt, display_name) =
        resolve_plugin_oauth_callback_action(manifest.as_ref(), &plugin_id);
    let Some(action_id) = action_opt else {
        return Some(render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            &format!("{display_name} 不支持 OAuth 回调"),
            "该插件未声明 OAuth 认证流。",
            false,
            json!({ "ok": false, "status": "failed", "plugin_id": plugin_id, "error": "unsupported_oauth" }),
        ));
    };

    let mut params = serde_json::Map::new();
    for (k, v) in &raw_query {
        params.insert(k.clone(), Value::String(v.trim().to_owned()));
    }
    params.insert("callback_url".into(), Value::String(uri.to_string()));

    let sid = first_non_empty(&[
        session_id.as_deref().unwrap_or(""),
        query_val(&raw_query, "session_id"),
    ]);
    if !sid.is_empty() {
        params.insert("session_id".into(), Value::String(sid.clone()));
    }

    let state_param = query_val(&raw_query, "state");
    let pid_param = query_val(&raw_query, "pid");
    let code_param = query_val(&raw_query, "code");
    let access_token_param = query_val(&raw_query, "access_token");
    let token_param = query_val(&raw_query, "token");
    if sid.is_empty()
        && state_param.is_empty()
        && pid_param.is_empty()
        && code_param.is_empty()
        && access_token_param.is_empty()
        && token_param.is_empty()
    {
        return Some(render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            "授权参数不完整",
            "缺少授权会话标识，请返回 Lux 重新点击登录。",
            false,
            json!({ "ok": false, "status": "failed", "plugin_id": plugin_id, "error": "missing_session_id" }),
        ));
    }

    let set_if_empty = |map: &mut serde_json::Map<String, Value>, key: &str, cands: &[&str]| {
        let already = map
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !already {
            let val = first_non_empty(cands);
            if !val.is_empty() {
                map.insert(key.to_owned(), Value::String(val));
            }
        }
    };
    set_if_empty(&mut params, "access_token", &[token_param]);
    set_if_empty(
        &mut params,
        "userid",
        &[
            query_val(&raw_query, "user_id"),
            query_val(&raw_query, "userId"),
            query_val(&raw_query, "uid"),
            query_val(&raw_query, "id"),
        ],
    );
    set_if_empty(
        &mut params,
        "proxy_user_key",
        &[
            query_val(&raw_query, "proxyUserKey"),
            query_val(&raw_query, "user_key"),
            query_val(&raw_query, "userKey"),
            query_val(&raw_query, "key"),
        ],
    );
    set_if_empty(
        &mut params,
        "username",
        &[
            query_val(&raw_query, "name"),
            query_val(&raw_query, "nickname"),
            query_val(&raw_query, "display_name"),
        ],
    );
    set_if_empty(&mut params, "error", &[query_val(&raw_query, "err")]);
    set_if_empty(
        &mut params,
        "error_description",
        &[query_val(&raw_query, "message")],
    );

    let mut params_val = Value::Object(params);
    inject_system_proxy_into_action_params(&state, &plugin_id, &mut params_val);

    let cache_key = first_non_empty(&[&sid, state_param, pid_param]);
    let resp = match client.execute_plugin_action(&action_id, params_val).await {
        Ok(r) => r,
        Err(err) => {
            let err_str = err.to_string();
            let payload = json!({
                "ok": false,
                "status": "failed",
                "plugin_id": plugin_id,
                "error": err_str,
                "message": err_str,
            });
            if !cache_key.is_empty() {
                record_oauth_callback_result(cache_key, payload.clone());
            }
            return Some(render_plugin_oauth_result_page(
                StatusCode::BAD_REQUEST,
                false,
                &format!("{display_name} 授权失败"),
                &err_str,
                false,
                payload,
            ));
        }
    };

    let resp_ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(true);
    if !resp_ok {
        let msg = resp
            .get("message")
            .or_else(|| resp.get("error"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{display_name} 授权未完成，请返回 Lux 重试。"));
        let payload = json!({
            "ok": false,
            "status": "failed",
            "plugin_id": plugin_id,
            "error": msg,
            "message": msg,
        });
        if !cache_key.is_empty() {
            record_oauth_callback_result(cache_key, payload.clone());
        }
        return Some(render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            &format!("{display_name} 授权失败"),
            &msg,
            false,
            payload,
        ));
    }

    let data = resp.get("data").filter(|d| d.is_object()).unwrap_or(&resp);
    let inst_id = first_non_empty(&[
        data.get("instance_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        query_val(&raw_query, "instance_id"),
    ]);
    let auto_saved = if !inst_id.is_empty() {
        persist_plugin_extra_fields(&state, &plugin_id, &inst_id, data, manifest.as_ref()).await
    } else {
        false
    };

    let detail = resp
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{display_name} 账号授权已完成。"));

    let mut stored = data.clone();
    if let Some(obj) = stored.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("status".into(), json!("completed"));
        obj.insert("plugin_id".into(), json!(plugin_id));
        if !inst_id.is_empty() {
            obj.insert("instance_id".into(), json!(inst_id));
        }
        obj.insert("auto_saved".into(), json!(auto_saved));
        obj.insert("persisted".into(), json!(auto_saved));
        obj.insert("message".into(), json!(detail));
        obj.insert("received_at".into(), json!(Utc::now().to_rfc3339()));
    }
    if !cache_key.is_empty() {
        record_oauth_callback_result(cache_key, stored.clone());
    }

    Some(render_plugin_oauth_result_page(
        StatusCode::OK,
        true,
        &format!("{display_name} 账号授权成功"),
        &detail,
        auto_saved,
        json!({
            "ok": true,
            "plugin_id": plugin_id,
            "instance_id": inst_id,
            "auto_saved": auto_saved,
            "persisted": auto_saved,
        }),
    ))
}

fn persist_oauth_tokens_to_config(
    state: &AppState,
    pending: &PluginOAuthPendingState,
    tokens: &ExchangedOAuthTokens,
) -> Result<bool, String> {
    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    let mut saved = false;

    let target_idx = if !pending.instance_id.trim().is_empty() {
        next.plugins.instances.iter().position(|i| {
            i.id.eq_ignore_ascii_case(pending.instance_id.trim())
                || (normalize_plugin_type(&i.plugin_type) == pending.plugin_id
                    && i.name.eq_ignore_ascii_case(pending.instance_id.trim()))
        })
    } else {
        let matches: Vec<usize> = next
            .plugins
            .instances
            .iter()
            .enumerate()
            .filter(|(_, i)| normalize_plugin_type(&i.plugin_type) == pending.plugin_id)
            .map(|(idx, _)| idx)
            .collect();
        if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        }
    };

    if let Some(idx) = target_idx {
        let slot = &mut next.plugins.instances[idx];
        slot.token = tokens.access_token.clone();
        slot.extra.insert(
            "access_token".into(),
            serde_yaml_ng::Value::String(tokens.access_token.clone()),
        );
        if !tokens.refresh_token.is_empty() {
            slot.extra.insert(
                "refresh_token".into(),
                serde_yaml_ng::Value::String(tokens.refresh_token.clone()),
            );
        }
        if tokens.expires_at > 0 {
            slot.extra.insert(
                "expires_at".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(tokens.expires_at)),
            );
        }
        if tokens.expires_in > 0 {
            slot.extra.insert(
                "expires_in".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(tokens.expires_in)),
            );
        }
        if pending.plugin_id == "alipan" {
            slot.extra
                .insert("use_online_api".into(), serde_yaml_ng::Value::Bool(false));
        }
        saved = true;
    } else if pending.plugin_id == "115" {
        let target_name = pending.instance_id.trim();
        let now_ts = Utc::now().timestamp();
        let existing_acc = if !target_name.is_empty() {
            next.open_platform
                .accounts
                .iter_mut()
                .find(|a| a.name.eq_ignore_ascii_case(target_name))
        } else {
            next.open_platform.accounts.first_mut()
        };
        if let Some(acc) = existing_acc {
            acc.access_token = tokens.access_token.clone();
            if !tokens.refresh_token.is_empty() {
                acc.refresh_token = tokens.refresh_token.clone();
            }
            if !tokens.user_id.is_empty() {
                acc.user_id = tokens.user_id.clone();
            }
            if tokens.expires_in > 0 {
                acc.expires_in = tokens.expires_in;
            }
            acc.token_obtained_at = now_ts;
        } else {
            next.open_platform
                .accounts
                .push(hexgate_core::config::OpenPlatformAccount {
                    name: if target_name.is_empty() {
                        "open115-oauth".into()
                    } else {
                        target_name.to_owned()
                    },
                    user_id: tokens.user_id.clone(),
                    enabled: true,
                    role: "main".into(),
                    refresh_token: tokens.refresh_token.clone(),
                    access_token: tokens.access_token.clone(),
                    expires_in: tokens.expires_in,
                    token_obtained_at: now_ts,
                    ..Default::default()
                });
        }
        saved = true;
    }

    if !saved {
        return Ok(false);
    }

    state
        .persist_config(None, next)
        .map_err(|e| format!("保存 OAuth 凭证到 config.yaml 失败: {e}"))?;
    let _ = state.sync_runtime_from_config();
    Ok(true)
}

async fn handle_oauth_callback(
    state: AppState,
    plugin_hint: Option<String>,
    session_id: Option<String>,
    uri: Uri,
    raw_query: BTreeMap<String, String>,
) -> Response {
    prune_expired_oauth_states(&state);

    // Forward to external UDS plugin if explicit `plugin_hint`, query `plugin_id`/`plugin`/`provider`,
    // pending OAuth state, or a unique running OAuth-capable UDS plugin matches.
    let resolved_uds_hint: Option<String> = if let Some(ref hint) = plugin_hint
        && !hint.is_empty()
        && hint != "oauth"
    {
        Some(hint.clone())
    } else {
        let from_query = first_non_empty(&[
            query_val(&raw_query, "plugin_id"),
            query_val(&raw_query, "plugin"),
            query_val(&raw_query, "provider"),
        ]);
        if !from_query.is_empty() {
            Some(normalize_plugin_type(&from_query))
        } else {
            let state_key = first_non_empty(&[
                query_val(&raw_query, "state"),
                session_id.as_deref().unwrap_or("").trim(),
                query_val(&raw_query, "session_id"),
            ]);
            let from_pending = (!state_key.is_empty())
                .then(|| {
                    state
                        .plugin_oauth_states
                        .get(&state_key)
                        .map(|e| e.value().plugin_id.clone())
                })
                .flatten();
            if from_pending.is_some() {
                from_pending
            } else {
                let uds_oauth_plugins: Vec<String> = state
                    .plugin_host
                    .list_known_external_plugins()
                    .into_iter()
                    .filter(|ext| {
                        ext.manifest
                            .get("auth_flows")
                            .and_then(Value::as_array)
                            .is_some_and(|flows| {
                                flows.iter().any(|f| {
                                    f.get("kind")
                                        .and_then(Value::as_str)
                                        .is_some_and(|k| k.trim().eq_ignore_ascii_case("oauth"))
                                })
                            })
                    })
                    .map(|ext| ext.id)
                    .collect();
                if uds_oauth_plugins.len() == 1 {
                    Some(uds_oauth_plugins[0].clone())
                } else {
                    None
                }
            }
        }
    };

    if let Some(ref hint) = resolved_uds_hint
        && !hint.is_empty()
        && hint != "oauth"
        && let Some(ext_resp) = handle_external_uds_oauth_callback(
            state.clone(),
            hint.clone(),
            session_id.clone(),
            uri.clone(),
            raw_query.clone(),
        )
        .await
    {
        return ext_resp;
    }

    let q_code = query_val(&raw_query, "code");
    let q_state = query_val(&raw_query, "state");
    let q_error = first_non_empty(&[query_val(&raw_query, "error"), query_val(&raw_query, "err")]);
    let q_error_description = first_non_empty(&[
        query_val(&raw_query, "error_description"),
        query_val(&raw_query, "message"),
    ]);

    let oauth_state = first_non_empty(&[q_state, session_id.as_deref().unwrap_or("").trim()]);
    if oauth_state.is_empty() {
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            "授权参数不完整",
            "缺少 OAuth state 防伪参数，请返回 Lux 重新发起授权。",
            false,
            json!({ "ok": false, "status": "failed", "error": "missing_state" }),
        );
    }

    let Some((_, pending)) = state.plugin_oauth_states.remove(&oauth_state) else {
        OAUTH_START_META.remove(&oauth_state);
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            "OAuth 状态校验失败",
            "OAuth state 无效、已使用或已过期（CSRF 防护），请返回 Lux 重新发起授权。",
            false,
            json!({ "ok": false, "status": "failed", "error": "invalid_or_expired_state", "state": oauth_state }),
        );
    };
    let meta = OAUTH_START_META.remove(&oauth_state).map(|(_, v)| v);

    if pending.created_at.elapsed() > PLUGIN_OAUTH_STATE_TTL {
        let payload = json!({
            "ok": false,
            "status": "failed",
            "error": "state_expired",
            "message": "OAuth 授权会话已过期",
            "plugin_id": pending.plugin_id,
        });
        record_oauth_callback_result(oauth_state, payload.clone());
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            "授权会话已过期",
            "OAuth 授权会话已超过 10 分钟有效期，请返回 Lux 重新发起授权。",
            false,
            payload,
        );
    }

    if let Some(ref hint) = plugin_hint
        && !hint.is_empty()
        && hint != "oauth"
        && hint != &pending.plugin_id
    {
        let payload = json!({
            "ok": false,
            "status": "failed",
            "error": "plugin_mismatch",
            "message": "OAuth state 归属插件与回调路径不匹配",
            "plugin_id": pending.plugin_id,
        });
        record_oauth_callback_result(oauth_state, payload.clone());
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            "插件标识不匹配",
            "OAuth state 归属插件与回调路径不匹配，已拒绝本次请求。",
            false,
            payload,
        );
    }

    let builtin_manifest = find_builtin_manifest(&pending.plugin_id);
    let display_name = builtin_manifest
        .as_ref()
        .and_then(|m| {
            m.get("display_name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| pending.plugin_id.clone());

    if !q_error.is_empty() {
        let detail = first_non_empty(&[&q_error_description, &q_error]);
        let payload = json!({
            "ok": false,
            "status": "failed",
            "plugin_id": pending.plugin_id,
            "instance_id": pending.instance_id,
            "error": q_error,
            "error_description": q_error_description,
            "message": detail,
        });
        record_oauth_callback_result(oauth_state, payload.clone());
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            &format!("{display_name} 授权未完成"),
            &detail,
            false,
            payload,
        );
    }

    if q_code.is_empty() {
        let payload = json!({
            "ok": false,
            "status": "failed",
            "plugin_id": pending.plugin_id,
            "instance_id": pending.instance_id,
            "error": "missing_code",
            "message": "回调缺少 authorization code",
        });
        record_oauth_callback_result(oauth_state, payload.clone());
        return render_plugin_oauth_result_page(
            StatusCode::BAD_REQUEST,
            false,
            &format!("{display_name} 授权参数不完整"),
            "回调缺少 authorization code，请返回 Lux 重新点击授权。",
            false,
            payload,
        );
    }

    let matched_inst = {
        let cfg = state.config.read();
        find_plugin_instance_for_oauth(&cfg, &pending.plugin_id, &pending.instance_id)
    };

    let tokens = match exchange_oauth_authorization_code(
        &state,
        &pending,
        meta.as_ref(),
        matched_inst.as_ref(),
        q_code,
    )
    .await
    {
        Ok(t) => t,
        Err(err) => {
            let payload = json!({
                "ok": false,
                "status": "failed",
                "plugin_id": pending.plugin_id,
                "instance_id": pending.instance_id,
                "error": err,
                "message": err,
            });
            record_oauth_callback_result(oauth_state, payload.clone());
            return render_plugin_oauth_result_page(
                StatusCode::BAD_GATEWAY,
                false,
                &format!("{display_name} 授权失败"),
                &err,
                false,
                payload,
            );
        }
    };

    let mut auto_saved = match persist_oauth_tokens_to_config(&state, &pending, &tokens) {
        Ok(saved) => saved,
        Err(err) => {
            let payload = json!({
                "ok": false,
                "status": "failed",
                "plugin_id": pending.plugin_id,
                "instance_id": pending.instance_id,
                "error": err,
                "message": err,
            });
            record_oauth_callback_result(oauth_state, payload.clone());
            return render_plugin_oauth_result_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                false,
                &format!("{display_name} 凭证保存失败"),
                &err,
                false,
                payload,
            );
        }
    };

    if let Some(ref extra_val) = tokens.persist_extra {
        let effective_iid = first_non_empty(&[
            &pending.instance_id,
            matched_inst.as_ref().map(|i| i.id.as_str()).unwrap_or(""),
        ]);
        if !effective_iid.is_empty()
            && persist_plugin_extra_fields(
                &state,
                &pending.plugin_id,
                &effective_iid,
                &json!({ "persist_extra": extra_val }),
                builtin_manifest.as_ref(),
            )
            .await
        {
            auto_saved = true;
        }
    }

    let detail = if auto_saved {
        format!("{display_name} OAuth 授权已完成并自动写入配置。")
    } else {
        format!("{display_name} OAuth 授权已完成。")
    };

    let poll_payload = json!({
        "ok": true,
        "status": "completed",
        "message": detail,
        "plugin_id": pending.plugin_id,
        "instance_id": pending.instance_id,
        "auto_saved": auto_saved,
        "persisted": auto_saved,
        "access_token": tokens.access_token,
        "refresh_token": tokens.refresh_token,
        "expires_in": tokens.expires_in,
        "expires_at": tokens.expires_at,
        "received_at": Utc::now().to_rfc3339(),
    });
    record_oauth_callback_result(oauth_state, poll_payload);

    let post_payload = json!({
        "ok": true,
        "plugin_id": pending.plugin_id,
        "instance_id": pending.instance_id,
        "auto_saved": auto_saved,
        "persisted": auto_saved,
        "expires_at": tokens.expires_at,
        "received_at": Utc::now().to_rfc3339(),
    });

    render_plugin_oauth_result_page(
        StatusCode::OK,
        true,
        &format!("{display_name} 账号授权成功"),
        &detail,
        auto_saved,
        post_payload,
    )
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_plugin_oauth_result_page(
    status: StatusCode,
    ok: bool,
    title: &str,
    detail: &str,
    auto_saved: bool,
    post_payload: Value,
) -> Response {
    let (icon, accent, accent_bg, hint) = if ok {
        (
            "✓",
            "#10b981",
            "rgba(16, 185, 129, 0.12)",
            if auto_saved {
                "授权信息已自动回传并保存到当前实例，可以关闭此页面返回 Lux。"
            } else {
                "授权信息已自动回传给 Lux，请切回原页面点击「保存实例」生效。"
            },
        )
    } else {
        (
            "✕",
            "#ef4444",
            "rgba(239, 68, 68, 0.12)",
            "请返回 Lux 页面重试授权。",
        )
    };
    let json_payload = serde_json::to_string(&post_payload)
        .unwrap_or_else(|_| "{}".into())
        .replace('<', "\\u003c");
    let auto_close = if ok {
        "setTimeout(function(){try{if(window.opener){window.close();}}catch(e){}},1200);"
    } else {
        ""
    };

    let page = format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>{esc_title} - Lux</title>
<style>
  :root {{ color-scheme: light dark; }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0;
    min-height: 100dvh;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #f8fafc;
    color: #0f172a;
  }}
  @media (prefers-color-scheme: dark) {{
    body {{ background: #0b1120; color: #f8fafc; }}
    .card {{ background: #111827 !important; border-color: rgba(148,163,184,0.2) !important; }}
    .muted {{ color: #94a3b8 !important; }}
    .btn-secondary {{ background: rgba(148,163,184,0.14) !important; color: #e2e8f0 !important; }}
  }}
  .card {{
    width: 100%;
    max-width: 420px;
    border-radius: 20px;
    border: 1px solid rgba(15,23,42,0.08);
    background: #ffffff;
    padding: 28px 24px;
    text-align: center;
    box-shadow: 0 18px 40px rgba(15,23,42,0.08);
  }}
  .icon {{
    width: 56px;
    height: 56px;
    margin: 0 auto 16px;
    border-radius: 999px;
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 28px;
    font-weight: 700;
    color: {accent};
    background: {accent_bg};
  }}
  h1 {{ margin: 0 0 8px; font-size: 19px; font-weight: 650; }}
  p {{ margin: 0; font-size: 14px; line-height: 1.6; word-break: break-word; }}
  .muted {{ margin-top: 10px; font-size: 13px; color: #64748b; }}
  .actions {{ margin-top: 22px; display: flex; gap: 10px; justify-content: center; flex-wrap: wrap; }}
  .btn {{
    display: inline-flex;
    align-items: center;
    justify-content: center;
    height: 40px;
    padding: 0 18px;
    border-radius: 12px;
    font-size: 14px;
    font-weight: 550;
    border: none;
    text-decoration: none;
    cursor: pointer;
  }}
  .btn-primary {{ background: #2563eb; color: #ffffff; }}
  .btn-secondary {{ background: #f1f5f9; color: #0f172a; }}
</style>
</head>
<body>
  <main class="card">
    <div class="icon">{icon}</div>
    <h1>{esc_title}</h1>
    <p>{esc_detail}</p>
    <p class="muted">{esc_hint}</p>
    <div class="actions">
      <button type="button" class="btn btn-primary" onclick="window.close()">关闭此页</button>
      <a class="btn btn-secondary" href="/">返回 Hexgate</a>
    </div>
  </main>
  <script>
  try {{
    if (window.opener) {{
      window.opener.postMessage({{ type: "hexgate:oauth_callback", payload: {json_payload} }}, "*");
    }}
  }} catch (_) {{}}
  {auto_close}
  </script>
</body>
</html>"#,
        esc_title = escape_html(title),
        esc_detail = escape_html(detail),
        esc_hint = escape_html(hint),
    );

    let mut resp = (status, Html(page)).into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

// =============================================================================
// Plugin & Instance Action Dispatch (incl. 115 QR Result & All 11 Dian115 Actions)
// =============================================================================

#[derive(Deserialize, Default)]
struct QrResultParams {
    #[serde(default = "default_qr_app")]
    app: String,
    #[serde(default, alias = "session_id")]
    uid: String,
    #[serde(default)]
    display_name: String,
}
fn default_qr_app() -> String {
    "web".into()
}

#[derive(Deserialize, Default)]
struct QrResultReq {
    #[serde(default)]
    params: Option<QrResultParams>,
    #[serde(default)]
    app: String,
    #[serde(default, alias = "session_id")]
    uid: String,
    #[serde(default)]
    display_name: String,
}

async fn handle_p115_qrcode_result(state: &AppState, raw: Value) -> Response {
    let req: QrResultReq = serde_json::from_value(raw).unwrap_or_default();
    let (uid, app, display_name) = if let Some(p) = req.params {
        (
            p.uid,
            if p.app.trim().is_empty() {
                default_qr_app()
            } else {
                p.app
            },
            p.display_name,
        )
    } else {
        (
            req.uid,
            if req.app.trim().is_empty() {
                default_qr_app()
            } else {
                req.app
            },
            req.display_name,
        )
    };
    let sid = uid.trim();
    let Some(session) = state.qr_sessions.get(sid).map(|e| e.value().clone()) else {
        return api_err(StatusCode::NOT_FOUND, "qr session not found or expired");
    };
    let client = match state.shared_qr_pan_client() {
        Ok(c) => c,
        Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let app_trim = app.trim();
    match client
        .qrcode_login_with_app_detached(&session.uid, app_trim)
        .await
    {
        Ok(cred) => {
            crate::routes::p115_strm::remove_qr_session(&state.qr_sessions, sid);
            COOKIE_QR_META.remove(sid);
            let account_name =
                resolve_p115_cookie_account_name(state, &client, &cred, &display_name).await;
            api_ok(build_p115_cookie_qr_result_payload(
                app_trim,
                &cred,
                &account_name,
            ))
        }
        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

fn clean_115_path(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    parts.join("/")
}

fn is_alnum_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn take_leading_alnum(s: &str) -> String {
    s.chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn parse_115_receive_code(raw: &str, parsed: Option<&url::Url>) -> String {
    if let Some(u) = parsed {
        for (k, v) in u.query_pairs() {
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "password" | "pwd" | "receive_code"
            ) {
                let val = v.trim();
                if !val.is_empty() {
                    return val.to_owned();
                }
            }
        }
        if let Some(frag) = u.fragment() {
            let trimmed = frag.trim();
            if trimmed.len() >= 4 && is_alnum_token(trimmed) {
                return trimmed.to_owned();
            }
        }
    }

    // Fallback scan for query params inside raw text
    let lower = raw.to_ascii_lowercase();
    for key in ["password=", "pwd=", "receive_code="] {
        if let Some(idx) = lower.find(key) {
            let rest = &raw[idx + key.len()..];
            let tok = take_leading_alnum(rest.trim_start());
            if !tok.is_empty() {
                return tok;
            }
        }
    }

    // Fallback scan for fragment `#xxxx`
    if let Some(idx) = raw.find('#') {
        let rest = &raw[idx + 1..];
        let tok = take_leading_alnum(rest);
        if tok.len() >= 4 {
            return tok;
        }
    }

    // Fallback scan for Chinese labels: 访问码 / 访问密码 / 提取码 / 密码
    for label in ["访问密码", "访问码", "提取码", "密码"] {
        if let Some(idx) = raw.find(label) {
            let mut rest = raw[idx + label.len()..].trim_start();
            rest = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('：'))
                .unwrap_or(rest)
                .trim_start();
            let tok = take_leading_alnum(rest);
            if !tok.is_empty() {
                return tok;
            }
        }
    }

    String::new()
}

fn parse_115_share_link_with_fallback(
    raw: &str,
    fallback_share_code: &str,
    fallback_receive_code: &str,
) -> Result<(String, String), String> {
    let mut share_code = fallback_share_code.trim().to_owned();
    let mut receive_code = fallback_receive_code.trim().to_owned();
    let raw_trim = raw.trim();
    if raw_trim.is_empty() {
        if !share_code.is_empty() && !receive_code.is_empty() {
            return Ok((share_code, receive_code));
        }
        return Err("缺少分享链接".into());
    }

    let first_url_token = raw_trim
        .split_whitespace()
        .find(|t| {
            let l = t.to_ascii_lowercase();
            l.contains("115.com/s/") || l.contains("115cdn.com/s/") || l.starts_with("s/")
        })
        .unwrap_or(raw_trim);

    let normalized = if first_url_token.contains("://") {
        first_url_token.to_owned()
    } else {
        format!("https://{first_url_token}")
    };
    let parsed = url::Url::parse(&normalized).ok();

    if let Some(ref u) = parsed {
        let segs: Vec<&str> = u.path().trim_matches('/').split('/').collect();
        for idx in 0..segs.len() {
            if segs[idx].eq_ignore_ascii_case("s") && idx + 1 < segs.len() {
                let cand = take_leading_alnum(segs[idx + 1].trim());
                if !cand.is_empty() && share_code.is_empty() {
                    share_code = cand;
                }
                break;
            }
        }
    }
    if share_code.is_empty() {
        let low = raw_trim.to_ascii_lowercase();
        if let Some(pos) = low.find("/s/") {
            let cand = take_leading_alnum(&raw_trim[pos + 3..]);
            if !cand.is_empty() {
                share_code = cand;
            }
        } else if let Some(rest) = raw_trim
            .strip_prefix("s/")
            .or_else(|| raw_trim.strip_prefix("S/"))
        {
            let cand = take_leading_alnum(rest);
            if !cand.is_empty() {
                share_code = cand;
            }
        }
    }
    if receive_code.is_empty() {
        receive_code = parse_115_receive_code(raw_trim, parsed.as_ref());
    }

    if !share_code.is_empty() && !receive_code.is_empty() {
        Ok((share_code, receive_code))
    } else {
        Err("无法解析 115 分享链接，请确认链接包含分享码和提取码".into())
    }
}

fn is_115_share_already_received(msg: &str) -> bool {
    msg.contains("文件已接收")
        || msg.contains("已接收")
        || msg.contains("已经转存过")
        || msg.contains("4200045")
        || msg.contains("4100024")
}

fn map_115_share_error_response(op: &str, err: HexError) -> Response {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let (status, share_err) = if msg.contains("已过期")
        || msg.contains("已取消")
        || msg.contains("不存在")
        || lower.contains("expired")
        || lower.contains("4100010")
        || lower.contains("4100012")
    {
        (StatusCode::NOT_FOUND, Some("share_expired"))
    } else if msg.contains("违规")
        || msg.contains("封禁")
        || msg.contains("禁止")
        || lower.contains("forbid")
        || lower.contains("banned")
        || matches!(err, HexError::RiskBlocked(_))
    {
        (StatusCode::FORBIDDEN, Some("share_banned"))
    } else if msg.contains("空间不足")
        || lower.contains("quota")
        || lower.contains("space")
        || matches!(err, HexError::RateLimited(_))
    {
        (StatusCode::TOO_MANY_REQUESTS, Some("quota_exceeded"))
    } else {
        return map_hex_error_response(err);
    };
    let mut body = json!({
        "ok": false,
        "error": format!("{op}: {msg}"),
    });
    if let Some(code) = share_err
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("details".into(), json!({ "share_error": code }));
    }
    (status, Json(body)).into_response()
}

fn resolve_p115_driver(
    state: &AppState,
    account_hint: Option<&str>,
) -> Option<std::sync::Arc<Driver115>> {
    if let Some(hint) = account_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(drv) = state.pool115.driver_by_name(hint) {
            return Some(drv);
        }
        let lower = hint.to_ascii_lowercase();
        let cfg = state.config.read();
        if let Some(idx_str) = lower.strip_prefix("115-main-")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx > 0
            && let Some(entry) = cfg.cookies.main_cookies.get(idx - 1)
            && !entry.name.trim().is_empty()
            && let Some(drv) = state.pool115.driver_by_name(entry.name.trim())
        {
            return Some(drv);
        }
        if let Some(idx_str) = lower.strip_prefix("115-guest-")
            && let Ok(idx) = idx_str.parse::<usize>()
            && idx > 0
            && let Some(entry) = cfg.cookies.guest_cookies.get(idx - 1)
            && !entry.name.trim().is_empty()
            && let Some(drv) = state.pool115.driver_by_name(entry.name.trim())
        {
            return Some(drv);
        }
    }
    state.pool115.primary_driver()
}

fn json_string_slice(params: &Value, key: &str) -> Vec<String> {
    params
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_value_as_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn push_offline_url_lines(raw: &str, split_commas: bool, dst: &mut Vec<String>) {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    if split_commas {
        for part in normalized.split(['\n', ',']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                dst.push(trimmed.to_owned());
            }
        }
    } else {
        for part in normalized.split('\n') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                dst.push(trimmed.to_owned());
            }
        }
    }
}

fn parse_p115_offline_urls(params: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match params.get("urls") {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_offline_url_lines(s, false, &mut out);
                }
            }
        }
        Some(Value::String(s)) => {
            push_offline_url_lines(s, true, &mut out);
        }
        _ => {}
    }
    if out.is_empty() {
        match params.get("url") {
            Some(Value::String(s)) => push_offline_url_lines(s, false, &mut out),
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        push_offline_url_lines(s, false, &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_p115_offline_hashes(params: &Value) -> Vec<String> {
    let mut hashes = json_string_slice(params, "hashes");
    if hashes.is_empty()
        && let Some(raw) = params.get("hashes").and_then(Value::as_str)
    {
        for part in raw.split(['\n', ',', ';']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                hashes.push(trimmed.to_owned());
            }
        }
    }
    if hashes.is_empty()
        && let Some(raw) = params
            .get("info_hash")
            .or_else(|| params.get("hash"))
            .and_then(Value::as_str)
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            hashes.push(trimmed.to_owned());
        }
    }
    hashes
}

fn clean_distinct_sorted_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut set: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in names {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            set.push(trimmed.to_owned());
        }
    }
    set.sort();
    set
}

async fn fetch_root_share_snap_with_retry(
    drv: &Driver115,
    share_code: &str,
    receive_code: &str,
    max_attempts: usize,
    base_backoff: Duration,
) -> hexgate_core::Result<(Vec<hexgate_core::VfsFile>, Vec<String>)> {
    let attempts = max_attempts.max(1);
    let mut last_root: Option<Vec<hexgate_core::VfsFile>> = None;
    let mut last_err: Option<HexError> = None;

    for attempt in 1..=attempts {
        let fetched = if attempt == 1 {
            drv.list_share_files(share_code, receive_code, "0").await
        } else {
            // Bypass empty `share_snap_cache` entries on retry attempts while checking violation flags.
            let mut page = drv
                .client()
                .share_snap_page(share_code, receive_code, "0", 0, 1000)
                .await;
            if let Ok(ref p) = page
                && p.items.is_empty()
                && p.forbid_reason.is_empty()
                && p.have_vio_file == 0
            {
                page = drv
                    .client()
                    .share_snap_page(share_code, receive_code, "", 0, 1000)
                    .await;
            }
            page.and_then(|p| {
                if !p.forbid_reason.is_empty() || p.have_vio_file > 0 {
                    return Err(HexError::RiskBlocked(format!(
                        "share content forbidden or violated: {}",
                        p.forbid_reason
                    )));
                }
                Ok(p.items
                    .into_iter()
                    .map(|i| hexgate_core::VfsFile {
                        id: i.file_id,
                        parent_id: i.parent_id,
                        name: i.name,
                        size: i.size,
                        is_dir: i.is_dir,
                        sha1: i.sha1,
                        ..Default::default()
                    })
                    .collect())
            })
        };

        match fetched {
            Ok(root) => {
                let mut seen: HashSet<String> = HashSet::new();
                let ids: Vec<String> = root
                    .iter()
                    .map(|f| f.id.trim().to_owned())
                    .filter(|id| !id.is_empty() && id != "0" && seen.insert(id.clone()))
                    .collect();
                if !ids.is_empty() {
                    return Ok((root, ids));
                }
                last_root = Some(root);
                last_err = None;
            }
            Err(err) => {
                if matches!(err, HexError::RiskBlocked(_) | HexError::Auth(_)) {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }

        if attempt < attempts && !base_backoff.is_zero() {
            tokio::time::sleep(base_backoff * (attempt as u32)).await;
        }
    }

    if let Some(root) = last_root {
        return Ok((root, Vec::new()));
    }
    Err(last_err.unwrap_or_else(|| HexError::upstream("get share snap failed")))
}

async fn resolve_115_share_top_level(
    drv: &Driver115,
    share_code: &str,
    receive_code: &str,
    root_files: &[hexgate_core::VfsFile],
    requested_ids: &[String],
    requested_names: &[String],
) -> Vec<String> {
    if requested_ids.is_empty() {
        return clean_distinct_sorted_names(root_files.iter().map(|f| f.name.clone()));
    }
    let explicit_names = clean_distinct_sorted_names(requested_names.iter().cloned());
    if !explicit_names.is_empty() {
        return explicit_names;
    }
    let want: HashSet<&str> = requested_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let mut matched_ids: HashSet<&str> = HashSet::new();
    let mut root_matched: Vec<String> = Vec::new();
    for f in root_files {
        let id = f.id.trim();
        if want.contains(id) {
            matched_ids.insert(id);
            root_matched.push(f.name.clone());
        }
    }
    let root_matched_clean = clean_distinct_sorted_names(root_matched);
    if matched_ids.len() == want.len() && !root_matched_clean.is_empty() {
        return root_matched_clean;
    }
    if let Ok(all_entries) = drv
        .list_share_files_recursive(share_code, receive_code, 4)
        .await
    {
        let found: Vec<String> = all_entries
            .into_iter()
            .filter(|e| want.contains(e.id.trim()))
            .map(|e| e.name)
            .collect();
        let cleaned = clean_distinct_sorted_names(found);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    if !root_matched_clean.is_empty() {
        root_matched_clean
    } else {
        clean_distinct_sorted_names(root_files.iter().map(|f| f.name.clone()))
    }
}

async fn dispatch_p115_action(
    state: &AppState,
    account_hint: Option<&str>,
    action: &str,
    params: &Value,
) -> Response {
    let act = action.trim().to_ascii_lowercase();
    match act.as_str() {
        "cookie_qrcode_result" => handle_p115_qrcode_result(state, params.clone()).await,
        "coplay_status" => {
            let stats = state.pool115.coplay().stats();
            let enabled = state.pool115.is_coplay_enabled();
            let copy_dir = state.pool115.coplay_copy_dir();
            let path_query = params
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut data = json!({
                "enabled": enabled,
                "copy_dir": copy_dir,
                "active_sessions": stats.active_sessions,
                "scheduled_cleanups": stats.scheduled_cleanups,
                "cached_dirs": stats.cached_dirs,
            });
            if let Some(p) = path_query
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert("path".into(), json!(p));
                obj.insert(
                    "path_active_sessions".into(),
                    json!(state.pool115.coplay().active_sessions(p)),
                );
            }
            api_ok(json!({
                "ok": true,
                "message": format!(
                    "115 同播复制{}（活跃会话 {}，待清理副本 {}，缓存目录 {}）",
                    if enabled { "已启用" } else { "未启用" },
                    stats.active_sessions,
                    stats.scheduled_cleanups,
                    stats.cached_dirs
                ),
                "data": data,
            }))
        }
        "coplay_cleanup" => {
            let cleaned = state.pool115.clean_expired_coplay_copies().await;
            let stats = state.pool115.coplay().stats();
            api_ok(json!({
                "ok": true,
                "message": format!("已清理 {cleaned} 个过期 115 同播复制副本"),
                "data": {
                    "cleaned": cleaned,
                    "active_sessions": stats.active_sessions,
                    "scheduled_cleanups": stats.scheduled_cleanups,
                    "cached_dirs": stats.cached_dirs,
                },
            }))
        }
        "coplay_reset" | "coplay_clear" => {
            if let Some(clone_path) = params
                .get("clone_path")
                .or_else(|| params.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                state.pool115.coplay().remove_sessions_for_copy(clone_path);
            } else {
                state.pool115.coplay().clear_caches();
            }
            let stats = state.pool115.coplay().stats();
            api_ok(json!({
                "ok": true,
                "message": "已重置 115 同播复制缓存与会话",
                "data": {
                    "reset": true,
                    "active_sessions": stats.active_sessions,
                    "scheduled_cleanups": stats.scheduled_cleanups,
                    "cached_dirs": stats.cached_dirs,
                },
            }))
        }
        "signin" | "checkin" => {
            let drv = account_hint
                .and_then(|name| state.pool115.driver_by_name(name))
                .or_else(|| state.pool115.primary_driver());
            let Some(drv) = drv else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.points_sign_in().await {
                Ok(val) => api_ok(json!({
                    "ok": true,
                    "message": "115 签到请求已执行",
                    "data": val,
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "account_info" => {
            let drv = account_hint
                .and_then(|name| state.pool115.driver_by_name(name))
                .or_else(|| state.pool115.primary_driver());
            let Some(drv) = drv else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.get_account_info().await {
                Ok(info) => api_ok(json!({
                    "ok": true,
                    "message": "获取 115 账号信息成功",
                    "data": info,
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "space_info" => {
            let drv = account_hint
                .and_then(|name| state.pool115.driver_by_name(name))
                .or_else(|| state.pool115.primary_driver());
            let Some(drv) = drv else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.space_info().await {
                Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "share_list" => {
            let link = params.get("link").and_then(Value::as_str).unwrap_or("");
            let share_code_in = params
                .get("share_code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let receive_code_in = params
                .get("receive_code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (share_code, receive_code) =
                match parse_115_share_link_with_fallback(link, share_code_in, receive_code_in) {
                    Ok(pair) => pair,
                    Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
                };
            let max_depth = params
                .get("max_depth")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .map(|n| (n as usize).clamp(1, 8))
                .unwrap_or(4);
            let Some(drv) = resolve_p115_driver(state, account_hint) else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv
                .list_share_files_recursive_with_title(&share_code, &receive_code, max_depth)
                .await
            {
                Ok((share_title, entries)) => {
                    let files: Vec<Value> = entries
                        .iter()
                        .map(|f| {
                            let mut obj = json!({
                                "id": f.id,
                                "name": f.name,
                                "path": f.path,
                                "size": f.size,
                                "is_dir": f.is_dir,
                            });
                            if let Some(m) = obj.as_object_mut() {
                                if !f.parent_id.is_empty() {
                                    m.insert("parent_id".into(), json!(f.parent_id));
                                }
                                if !f.sha1.is_empty() {
                                    m.insert("sha1".into(), json!(f.sha1));
                                }
                            }
                            obj
                        })
                        .collect();
                    let count = files.len();
                    api_ok(json!({
                        "ok": true,
                        "message": format!("读取到 {count} 个分享条目"),
                        "data": {
                            "share_code": share_code,
                            "receive_code": receive_code,
                            "share_title": share_title,
                            "files": files,
                        },
                    }))
                }
                Err(e) => map_115_share_error_response("share list", e),
            }
        }
        "share_transfer" => {
            let link = params.get("link").and_then(Value::as_str).unwrap_or("");
            let share_code_in = params
                .get("share_code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let receive_code_in = params
                .get("receive_code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (share_code, receive_code) =
                match parse_115_share_link_with_fallback(link, share_code_in, receive_code_in) {
                    Ok(pair) => pair,
                    Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
                };
            let save_path = clean_115_path(
                params
                    .get("save_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let Some(drv) = resolve_p115_driver(state, account_hint) else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            let dst_dir_id = if save_path.is_empty() {
                "0".to_owned()
            } else {
                match drv.ensure_dir_path(&save_path).await {
                    Ok(id) => id,
                    Err(e) => return map_hex_error_response(e),
                }
            };
            let requested_ids = json_string_slice(params, "file_ids");
            let requested_names = json_string_slice(params, "file_names");
            let (root_files, file_ids) = if !requested_ids.is_empty() {
                let root = if requested_names.is_empty() {
                    drv.list_share_files(&share_code, &receive_code, "0")
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (root, requested_ids.clone())
            } else {
                let (root, ids) = match fetch_root_share_snap_with_retry(
                    &drv,
                    &share_code,
                    &receive_code,
                    4,
                    Duration::from_millis(500),
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(e) => return map_115_share_error_response("get share snap", e),
                };
                if ids.is_empty() {
                    return api_err(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "分享链接中没有可转存的文件（快照条目 {} 个，但没有解析到文件 ID）",
                            root.len()
                        ),
                    );
                }
                (root, ids)
            };

            let mut already_received = false;
            if let Err(err) = drv
                .receive_share_selective(&share_code, &receive_code, &dst_dir_id, Some(&file_ids))
                .await
            {
                if is_115_share_already_received(&err.to_string()) {
                    already_received = true;
                } else {
                    return map_115_share_error_response("share receive", err);
                }
            }

            let top_level = resolve_115_share_top_level(
                &drv,
                &share_code,
                &receive_code,
                &root_files,
                &requested_ids,
                &requested_names,
            )
            .await;
            let received_file_ids: Vec<String> = if already_received {
                Vec::new()
            } else {
                file_ids.clone()
            };
            api_ok(json!({
                "ok": true,
                "message": "分享转存完成",
                "data": {
                    "share_code": share_code,
                    "receive_code": receive_code,
                    "save_path": save_path,
                    "dst_dir_id": dst_dir_id,
                    "received_file_ids": received_file_ids,
                    "already_received": already_received,
                    "requested_files": file_ids.len(),
                    "top_level": top_level,
                },
            }))
        }
        "offline_add" => {
            let list = parse_p115_offline_urls(params);
            if list.is_empty() {
                return api_err(StatusCode::BAD_REQUEST, "下载链接不能为空");
            }
            let dir_id = params
                .get("dir_id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| "0".to_owned());
            let resolved_storage =
                resolve_p115_driver(state, account_hint).map(|d| d.account_name().to_owned());
            let storage = resolved_storage
                .as_deref()
                .or(account_hint)
                .unwrap_or("115");
            match state
                .services
                .filemanager
                .add_offline_batch(storage, &list, &dir_id)
                .await
            {
                Ok(hashes) => api_ok(json!({
                    "ok": true,
                    "message": format!("已提交 {} 条 115 离线任务", list.len()),
                    "data": { "hashes": hashes },
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "offline_list" => {
            let page = params
                .get("page")
                .and_then(json_value_as_i64)
                .unwrap_or(1)
                .max(1) as u64;
            let Some(drv) = resolve_p115_driver(state, account_hint) else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.offline_list(page).await {
                Ok(resp) => api_ok(json!({
                    "ok": true,
                    "data": {
                        "tasks": resp.tasks,
                        "count": resp.count,
                        "page": resp.page,
                        "page_count": resp.page_count,
                        "page_row": resp.page_row,
                        "total": resp.total,
                        "quota_total": resp.quota_total,
                        "quota_remain": resp.quota_remain,
                    },
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "offline_delete" => {
            let hashes = parse_p115_offline_hashes(params);
            if hashes.is_empty() {
                return api_err(StatusCode::BAD_REQUEST, "hashes 不能为空");
            }
            let delete_files = params
                .get("delete_files")
                .or_else(|| params.get("delete_source_files"))
                .and_then(|v| {
                    v.as_bool().or_else(|| {
                        v.as_str().map(|s| {
                            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
                        })
                    })
                })
                .unwrap_or(false);
            let Some(drv) = resolve_p115_driver(state, account_hint) else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.offline_delete(&hashes, delete_files).await {
                Ok(()) => api_ok(json!({
                    "ok": true,
                    "message": "离线任务已删除",
                    "data": {
                        "deleted": hashes.len(),
                        "delete_files": delete_files,
                    },
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "offline_clear" => {
            let clear_flag = params
                .get("clear_flag")
                .or_else(|| params.get("flag"))
                .and_then(json_value_as_i64)
                .unwrap_or(0);
            let Some(drv) = resolve_p115_driver(state, account_hint) else {
                return api_err(StatusCode::NOT_FOUND, "未找到可用的 115 Cookie 账号");
            };
            match drv.offline_clear(clear_flag).await {
                Ok(()) => api_ok(json!({
                    "ok": true,
                    "message": "离线任务已清理",
                    "data": {
                        "clear_flag": clear_flag,
                    },
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        other => api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported 115 action: {other}"),
        ),
    }
}

async fn list_pt_site_catalog_response(state: &AppState) -> Response {
    let presets: Vec<Value> = ptcatalog::builtin_presets()
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "driver": p.driver,
                "auth_type": p.auth_type,
                "base_url": p.base_url,
                "api_url": p.api_url,
                "domains": p.domains,
                "builtin": true,
            })
        })
        .collect();
    let custom: Vec<Value> = state
        .store
        .list_custom_pt_adapters()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| {
            json!({
                "id": a.id,
                "name": a.name,
                "driver": ptcatalog::DRIVER_CUSTOM_SCRIPT,
                "enabled": a.enabled,
                "builtin": false,
            })
        })
        .collect();
    let mut sites: Vec<Value> = Vec::with_capacity(presets.len() + custom.len());
    let mut seen_ids: HashSet<String> = HashSet::new();
    for item in &presets {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            seen_ids.insert(id.to_ascii_lowercase());
        }
        sites.push(item.clone());
    }
    for item in &custom {
        let key = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !key.is_empty() && seen_ids.contains(&key) {
            if let Some(slot) = sites.iter_mut().find(|s| {
                s.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(&key))
            }) {
                *slot = item.clone();
            }
        } else {
            if !key.is_empty() {
                seen_ids.insert(key);
            }
            sites.push(item.clone());
        }
    }
    let total = sites.len();
    api_ok(json!({
        "ok": true,
        "message": format!("共加载 {total} 个 PT 站点适配配置"),
        "data": {
            "sites": sites,
            "builtin": presets,
            "custom": custom,
            "total": total,
        }
    }))
}

async fn plugin_action_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, action)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let norm = normalize_plugin_type(&plugin_id);
    let params = raw
        .get("params")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| raw.clone());

    if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
        let mut ext_params = params;
        inject_system_proxy_into_action_params(&state, &norm, &mut ext_params);
        return match client.execute_plugin_action(&action, ext_params).await {
            Ok(mut val) => {
                let is_ok = val.get("ok").and_then(Value::as_bool).unwrap_or(true);
                if is_ok && let Some(data_val) = val.get("data").cloned() {
                    let inst_id = data_val
                        .get("instance_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let manifest = state
                        .plugin_host
                        .get_running_plugin(&norm)
                        .map(|s| s.manifest);
                    if !inst_id.is_empty()
                        && persist_plugin_extra_fields(
                            &state,
                            &norm,
                            &inst_id,
                            &data_val,
                            manifest.as_ref(),
                        )
                        .await
                        && let Some(data_obj) = val.get_mut("data").and_then(Value::as_object_mut)
                    {
                        data_obj.insert("persisted".into(), json!(true));
                    }
                }
                api_ok(val)
            }
            Err(e) => map_hex_error_response(e),
        };
    }

    if norm == "115" {
        if action.eq_ignore_ascii_case("cookie_qrcode_result") {
            return handle_p115_qrcode_result(&state, raw).await;
        }
        let account_hint = raw
            .get("instance_id")
            .or_else(|| params.get("account_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return dispatch_p115_action(&state, account_hint, &action, &params).await;
    }

    if norm == "pt" && action.eq_ignore_ascii_case("list_site_catalog") {
        return list_pt_site_catalog_response(&state).await;
    }

    if norm == "tg" {
        let act = action.trim().to_ascii_lowercase();
        let find_saved_tg = || {
            let cfg = state.config.read();
            raw.get("instance_id")
                .or_else(|| params.get("instance_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|iid| cfg.plugins.instances.iter().find(|i| i.id == iid).cloned())
                .or_else(|| {
                    cfg.plugins
                        .instances
                        .iter()
                        .find(|i| normalize_plugin_type(&i.plugin_type) == "tg")
                        .cloned()
                })
        };

        match act.as_str() {
            "submit_2fa" => {
                let session_id = first_non_empty(&[
                    &json_nested_str(&raw, "session_id"),
                    &json_nested_str(&raw, "uid"),
                ]);
                let password = first_non_empty(&[
                    &json_nested_str(&raw, "password"),
                    &json_nested_str(&raw, "two_factor_password"),
                ]);
                return match state.tg_qr_auth.submit_2fa(&session_id, &password).await {
                    Ok(msg) => api_ok(json!({ "ok": true, "message": msg })),
                    Err(HexError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
                    Err(HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                };
            }
            "list_channels" => {
                let (api_id, api_hash, token, proxy_url) = hydrate_tg_credentials(&state, &raw);
                if api_id > 0 && !api_hash.is_empty() && !token.is_empty() {
                    return match MtprotoManager::list_joined_channels_oneshot(
                        api_id, &api_hash, &token, &proxy_url,
                    )
                    .await
                    {
                        Ok(channels) => api_ok(json!({
                            "ok": true,
                            "message": format!("共发现 {} 个已加入的频道/群组", channels.len()),
                            "data": {
                                "channels": channels,
                                "count": channels.len(),
                                "mtproto_available": true,
                            }
                        })),
                        Err(HexError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    };
                }
                if let Some(inst) = find_saved_tg() {
                    return dispatch_instance_action(state, inst, action, params).await;
                }
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "请先填写 api_id、api_hash 并完成扫码登录",
                );
            }
            "history_status" | "index_stats" => {
                if let Some(inst) = find_saved_tg() {
                    return dispatch_instance_action(state, inst, action, params).await;
                }
                return match state.tg_history {
                    Some(ref hist) => match hist.stats().await {
                        Ok(stats) => api_ok(json!({
                            "ok": true,
                            "message": format!(
                                "本地历史库共 {} 条资源（{} 个频道）",
                                stats.total_items, stats.total_channels
                            ),
                            "data": {
                                "enabled": true,
                                "default_backfill_pages": 20,
                                "configured_channels": 0,
                                "stats": stats,
                            }
                        })),
                        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
                    },
                    None => api_ok(json!({
                        "ok": true,
                        "message": "本地历史索引库未初始化",
                        "data": {
                            "enabled": false,
                            "default_backfill_pages": 20,
                            "configured_channels": 0,
                        }
                    })),
                };
            }
            "clear_history" => {
                if let Some(inst) = find_saved_tg() {
                    return dispatch_instance_action(state, inst, action, params).await;
                }
                return match state.tg_history {
                    Some(ref hist) => match hist.clear().await {
                        Ok(removed) => api_ok(json!({
                            "ok": true,
                            "message": format!("已清空 {removed} 条本地历史索引记录并重置回溯游标"),
                            "data": { "removed": removed }
                        })),
                        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
                    },
                    None => api_ok(json!({
                        "ok": true,
                        "message": "本地历史索引库为空",
                        "data": { "removed": 0 }
                    })),
                };
            }
            _ => {}
        }
    }

    // Resolve optional `instance_id` from request body or first matching instance in config
    let target_inst = raw
        .get("instance_id")
        .and_then(Value::as_str)
        .and_then(|iid| {
            state
                .config
                .read()
                .plugins
                .instances
                .iter()
                .find(|i| i.id == iid)
                .cloned()
        })
        .or_else(|| {
            state
                .config
                .read()
                .plugins
                .instances
                .iter()
                .find(|i| normalize_plugin_type(&i.plugin_type) == norm)
                .cloned()
        });

    let Some(inst) = target_inst else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("no configured instance found for plugin {norm}"),
        );
    };
    dispatch_instance_action(state, inst, action, params).await
}

async fn instance_action_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((instance_id, action)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let params = raw
        .get("params")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| raw.clone());
    let found_inst = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned();
    if let Some(inst) = found_inst {
        return dispatch_instance_action(state, inst, action, params).await;
    }
    if instance_id.eq_ignore_ascii_case("115")
        || instance_id.to_ascii_lowercase().starts_with("115-")
        || state.pool115.driver_by_name(&instance_id).is_some()
    {
        return dispatch_p115_action(&state, Some(&instance_id), &action, &params).await;
    }
    api_err(
        StatusCode::NOT_FOUND,
        format!("plugin instance not found: {instance_id}"),
    )
}

async fn instance_action_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, instance_id, action)): Path<(String, String, String)>,
    body: Option<Json<Value>>,
) -> Response {
    let raw = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let params = raw
        .get("params")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| raw.clone());
    let norm = normalize_plugin_type(&plugin_id);
    if norm == "115" {
        if let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await {
            let found_inst = state
                .config
                .read()
                .plugins
                .instances
                .iter()
                .find(|i| i.id == instance_id)
                .cloned();
            if let Some(inst) = found_inst {
                let cfg_json = build_remote_instance_config_json(&state, &inst, &inst.id, &norm);
                if let Err(e) = client.upsert_instance(&inst.id, &cfg_json).await {
                    return map_hex_error_response(e);
                }
            }
            return match client
                .execute_instance_action_long(&instance_id, &action, params)
                .await
            {
                Ok(val) => api_ok(val),
                Err(e) => map_hex_error_response(e),
            };
        }
        return dispatch_p115_action(&state, Some(&instance_id), &action, &params).await;
    }
    let Some(inst) = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned()
    else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("plugin instance not found: {instance_id}"),
        );
    };
    dispatch_instance_action(state, inst, action, params).await
}

fn dian115_json_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn dian115_json_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn dian115_json_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "true".into(),
        _ => String::new(),
    }
}

fn dian115_classify_share_kind(
    share_kind: &str,
    offline_type: &str,
) -> (&'static str, &'static str) {
    let sk = share_kind.trim().to_ascii_lowercase();
    let ot = offline_type.trim().to_ascii_lowercase();
    if sk == "offline" || !ot.is_empty() {
        if ot == "ed2k" {
            ("ed2k", "ed2k")
        } else {
            ("magnet", "magnet")
        }
    } else {
        ("cloud_share", "115")
    }
}

fn dian115_inline_share_link(obj: &Value) -> (String, String) {
    let raw_url = first_non_empty(&[
        &dian115_json_str(obj.get("url_115")),
        &dian115_json_str(obj.get("url")),
        &dian115_json_str(obj.get("cached_url")),
    ]);
    let sc = dian115_json_str(obj.get("share_code"));
    let rc = first_non_empty(&[
        &dian115_json_str(obj.get("receive_code")),
        &dian115_json_str(obj.get("cached_receive_code")),
    ]);
    if !raw_url.is_empty() {
        return (raw_url, rc);
    }
    if !sc.is_empty() {
        let u = if rc.is_empty() {
            format!("https://115cdn.com/s/{sc}")
        } else {
            format!("https://115cdn.com/s/{sc}?password={rc}")
        };
        return (u, rc);
    }
    (String::new(), String::new())
}

fn dian115_base_url_for_inst(inst: &PluginInstanceConfig) -> String {
    let raw = if !inst.base_url.trim().is_empty() {
        inst.base_url.trim().to_owned()
    } else {
        extra_str(inst, "base_url")
    };
    if raw.is_empty() {
        "https://m.dian115.com".into()
    } else {
        raw.trim_end_matches('/').to_owned()
    }
}

fn dian115_normalize_list_big_packages_params(params: &Value) -> Value {
    let mut obj = params.as_object().cloned().unwrap_or_default();
    if !obj.contains_key("q")
        && let Some(kw) = obj.get("keyword").cloned()
    {
        obj.insert("q".into(), kw);
    }
    if let Some(cost_range) = obj
        .get("cost_range")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned)
    {
        let (min_c, max_c) = match cost_range.as_str() {
            "40-99" => (40, 99),
            "100-199" => (100, 199),
            "200-300" => (200, 300),
            "300+" => (300, 0),
            _ => (0, 0),
        };
        if min_c > 0 && !obj.contains_key("min_cost") {
            obj.insert("min_cost".into(), json!(min_c));
        }
        if max_c > 0 && !obj.contains_key("max_cost") {
            obj.insert("max_cost".into(), json!(max_c));
        }
    }
    if let Some(size_range) = obj
        .get("size_range")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned)
    {
        let (min_gb, max_gb) = match size_range.as_str() {
            "0-100" => (0.0, 99.999),
            "100-500" => (100.0, 499.999),
            "500-1024" => (500.0, 1023.999),
            "1024+" => (1024.0, 0.0),
            _ => (0.0, 0.0),
        };
        if min_gb > 0.0 && !obj.contains_key("min_size_gb") {
            obj.insert("min_size_gb".into(), json!(min_gb));
        }
        if max_gb > 0.0 && !obj.contains_key("max_size_gb") {
            obj.insert("max_size_gb".into(), json!(max_gb));
        }
    }
    Value::Object(obj)
}

fn dian115_normalize_list_collections_params(params: &Value) -> Value {
    let mut obj = params.as_object().cloned().unwrap_or_default();
    if !obj.contains_key("q")
        && let Some(kw) = obj.get("keyword").cloned()
    {
        obj.insert("q".into(), kw);
    }
    if let Some(items_range) = obj
        .get("items_range")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned)
    {
        let (min_i, max_i) = match items_range.as_str() {
            "1-9" => (1, 9),
            "10-29" => (10, 29),
            "30+" => (30, 0),
            _ => (0, 0),
        };
        if min_i > 0 && !obj.contains_key("min_items") {
            obj.insert("min_items".into(), json!(min_i));
        }
        if max_i > 0 && !obj.contains_key("max_items") {
            obj.insert("max_items".into(), json!(max_i));
        }
    }
    Value::Object(obj)
}

fn dian115_normalize_big_packages_data(raw: &Value, base_url: &str) -> Value {
    let raw_items = raw
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items: Vec<Value> = raw_items
        .iter()
        .map(|entry| {
            let res = entry.get("resource").filter(|r| r.is_object()).unwrap_or(entry);
            let res_id = {
                let id1 = dian115_json_i64(entry.get("resource_id"));
                if id1 > 0 { id1 } else { dian115_json_i64(res.get("id")) }
            };
            let min_cost = {
                let c = dian115_json_i64(entry.get("min_unlock_cost"));
                if c > 0 {
                    c
                } else {
                    dian115_json_i64(res.get("unlock_cost"))
                }
            };
            let detail_url = {
                let d = dian115_json_str(entry.get("detail_url"));
                if !d.is_empty() {
                    d
                } else if res_id > 0 {
                    format!(
                        "{base_url}{}",
                        hexgate_sources::dian115::resource_by_id_page_path(res_id)
                    )
                } else {
                    String::new()
                }
            };
            let unlock_count = {
                let u = dian115_json_i64(entry.get("unlock_count"));
                if u > 0 { u } else { dian115_json_i64(res.get("unlock_count")) }
            };
            let view_count = {
                let v = dian115_json_i64(entry.get("view_count"));
                if v > 0 { v } else { dian115_json_i64(res.get("view_count")) }
            };
            json!({
                "resource_id": res_id,
                "resource_key": if res_id > 0 { hexgate_sources::dian115::resource_by_id_key(res_id) } else { String::new() },
                "title": first_non_empty(&[&dian115_json_str(entry.get("title")), &dian115_json_str(res.get("title"))]),
                "description": first_non_empty(&[&dian115_json_str(entry.get("description")), &dian115_json_str(res.get("description"))]),
                "poster_url": first_non_empty(&[&dian115_json_str(entry.get("poster_url")), &dian115_json_str(res.get("poster_url"))]),
                "backdrop_url": first_non_empty(&[&dian115_json_str(entry.get("backdrop_url")), &dian115_json_str(res.get("backdrop_url"))]),
                "min_unlock_cost": min_cost,
                "max_size_bytes": dian115_json_i64(entry.get("max_size_bytes")),
                "max_size_human": dian115_json_str(entry.get("max_size_human")),
                "share_count": dian115_json_i64(entry.get("share_count")),
                "has_chn_sub": dian115_json_bool(entry.get("has_chn_sub")),
                "is_unlocked": dian115_json_bool(entry.get("is_unlocked")),
                "unlock_count": unlock_count,
                "view_count": view_count,
                "created_at": first_non_empty(&[&dian115_json_str(entry.get("created_at")), &dian115_json_str(res.get("created_at"))]),
                "updated_at": first_non_empty(&[&dian115_json_str(entry.get("updated_at")), &dian115_json_str(res.get("updated_at"))]),
                "detail_url": detail_url,
            })
        })
        .collect();
    let total = {
        let t = dian115_json_i64(raw.get("total"));
        if t > 0 { t } else { items.len() as i64 }
    };
    let page = dian115_json_i64(raw.get("page")).max(1);
    let size = {
        let s = dian115_json_i64(raw.get("size"));
        if s > 0 { s } else { 16 }
    };
    json!({
        "total": total,
        "page": page,
        "size": size,
        "items": items,
    })
}

fn dian115_normalize_big_package_detail_data(
    raw: &Value,
    fallback_res_id: i64,
    base_url: &str,
) -> Value {
    let container = if dian115_json_i64(raw.pointer("/resource/id")) == 0
        && raw.get("data").is_some_and(Value::is_object)
    {
        raw.get("data").unwrap_or(raw)
    } else {
        raw
    };
    let res = container.get("resource").unwrap_or(&Value::Null);
    let res_id = {
        let a = dian115_json_i64(res.get("resource_id"));
        let b = dian115_json_i64(res.get("id"));
        if a > 0 {
            a
        } else if b > 0 {
            b
        } else {
            fallback_res_id
        }
    };
    let res_title = dian115_json_str(res.get("title"));
    let default_cost = {
        let c = dian115_json_i64(res.get("default_unlock_cost"));
        if c > 0 {
            c
        } else {
            dian115_json_i64(res.get("unlock_cost"))
        }
    };
    let res_detail_url = if res_id > 0 {
        format!(
            "{base_url}{}",
            hexgate_sources::dian115::resource_by_id_page_path(res_id)
        )
    } else {
        String::new()
    };
    let res_map = json!({
        "resource_id": res_id,
        "resource_key": if res_id > 0 { hexgate_sources::dian115::resource_by_id_key(res_id) } else { String::new() },
        "kind": first_non_empty(&[&dian115_json_str(res.get("kind")), "big_package"]),
        "title": res_title,
        "description": dian115_json_str(res.get("description")),
        "poster_url": dian115_json_str(res.get("poster_url")),
        "backdrop_url": dian115_json_str(res.get("backdrop_url")),
        "default_unlock_cost": default_cost,
        "is_unlocked": dian115_json_bool(res.get("is_unlocked")),
        "unlock_count": dian115_json_i64(res.get("unlock_count")),
        "view_count": dian115_json_i64(res.get("view_count")),
        "created_at": dian115_json_str(res.get("created_at")),
        "detail_url": res_detail_url,
    });

    let raw_shares = container
        .get("shares")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut shares = Vec::with_capacity(raw_shares.len());
    for sh in &raw_shares {
        let status = dian115_json_str(sh.get("status")).to_ascii_lowercase();
        if matches!(
            status.as_str(),
            "deleted" | "disabled" | "banned" | "invalid"
        ) {
            continue;
        }
        let share_id = {
            let s1 = dian115_json_i64(sh.get("share_id"));
            if s1 > 0 {
                s1
            } else {
                dian115_json_i64(sh.get("id"))
            }
        };
        if share_id <= 0 {
            continue;
        }
        let sh_res_id = {
            let r = dian115_json_i64(sh.get("resource_id"));
            if r > 0 { r } else { res_id }
        };
        let share_kind = dian115_json_str(sh.get("share_kind")).to_ascii_lowercase();
        let offline_type = dian115_json_str(sh.get("offline_type")).to_ascii_lowercase();
        let (source_kind, provider) = dian115_classify_share_kind(&share_kind, &offline_type);
        let title = first_non_empty(&[
            &dian115_json_str(sh.get("title")),
            &dian115_json_str(sh.get("title_override")),
            &dian115_json_str(sh.get("offline_title")),
            &dian115_json_str(sh.get("file_name")),
            &res_title,
        ]);
        let (cached_url, cached_rc) = dian115_inline_share_link(sh);
        let unlocked = dian115_json_bool(sh.get("is_unlocked")) || !cached_url.is_empty();
        let cost = if unlocked {
            0
        } else {
            dian115_json_i64(sh.get("unlock_cost")).max(0)
        };
        let sharer_nickname = first_non_empty(&[
            &dian115_json_str(sh.get("sharer_nickname")),
            &dian115_json_str(sh.pointer("/sharer/nickname")),
        ]);
        let sharer_official = dian115_json_bool(sh.get("sharer_official"))
            || dian115_json_bool(sh.pointer("/sharer/is_official"));
        let share_detail_url = format!(
            "{base_url}{}",
            hexgate_sources::dian115::share_page_path(share_id)
        );
        shares.push(json!({
            "share_id": share_id,
            "resource_id": sh_res_id,
            "external_id": hexgate_sources::dian115::format_external_id(share_id, sh_res_id),
            "source_kind": source_kind,
            "provider": provider,
            "share_kind": share_kind,
            "offline_type": offline_type,
            "title": title,
            "subtitle": dian115_json_str(sh.get("subtitle")),
            "unlock_cost": cost,
            "is_unlocked": unlocked,
            "cached_unlocked": !cached_url.is_empty(),
            "cached_url": cached_url,
            "cached_receive_code": cached_rc,
            "total_size_bytes": dian115_json_i64(sh.get("total_size_bytes")),
            "total_size_human": dian115_json_str(sh.get("total_size_human")),
            "episode_count": dian115_json_i64(sh.get("episode_count")),
            "file_extension": dian115_json_str(sh.get("file_extension")),
            "file_list": sh.get("file_list").cloned().unwrap_or_else(|| json!([])),
            "subtitle_label": dian115_json_str(sh.get("subtitle_label")),
            "has_chinese_subtitle": dian115_json_bool(sh.get("has_chinese_subtitle")),
            "tag_decoded": sh.get("tag_decoded").cloned().unwrap_or_else(|| json!({})),
            "sharer_nickname": sharer_nickname,
            "sharer_official": sharer_official,
            "created_at": dian115_json_str(sh.get("created_at")),
            "detail_url": share_detail_url,
            "is_big_package": true,
        }));
    }

    json!({
        "resource": res_map,
        "shares": shares,
    })
}

fn dian115_normalize_collections_list_data(raw: &Value, base_url: &str) -> Value {
    let raw_items = raw
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items: Vec<Value> = raw_items
        .iter()
        .map(|col| {
            let cid = dian115_json_i64(col.get("id"));
            let detail_url = {
                let d = dian115_json_str(col.get("detail_url"));
                if !d.is_empty() {
                    d
                } else if cid > 0 {
                    format!("{base_url}/collections/{cid}")
                } else {
                    String::new()
                }
            };
            json!({
                "id": cid,
                "title": dian115_json_str(col.get("title")),
                "description": dian115_json_str(col.get("description")),
                "cover_url": dian115_json_str(col.get("cover_url")),
                "backdrop_url": dian115_json_str(col.get("backdrop_url")),
                "item_count": dian115_json_i64(col.get("item_count")),
                "unlock_count": dian115_json_i64(col.get("unlock_count")),
                "follower_count": dian115_json_i64(col.get("follower_count")),
                "owner_nickname": dian115_json_str(col.get("owner_nickname")),
                "created_at": dian115_json_str(col.get("created_at")),
                "updated_at": dian115_json_str(col.get("updated_at")),
                "detail_url": detail_url,
            })
        })
        .collect();
    let total = {
        let t = dian115_json_i64(raw.get("total"));
        if t > 0 { t } else { items.len() as i64 }
    };
    let page = dian115_json_i64(raw.get("page")).max(1);
    let size = {
        let s = dian115_json_i64(raw.get("size"));
        if s > 0 { s } else { 30 }
    };
    json!({
        "total": total,
        "page": page,
        "size": size,
        "items": items,
    })
}

fn dian115_parse_seasons_vec(v: Option<&Value>) -> Vec<i32> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| {
                let n = dian115_json_i64(Some(x)) as i32;
                (n > 0).then_some(n)
            })
            .collect(),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|&x| x > 0)
            .map(|x| vec![x as i32])
            .unwrap_or_default(),
        Some(Value::String(s)) => s
            .split([',', ';', ' ', '/'])
            .filter_map(|p| p.trim().parse::<i32>().ok().filter(|&x| x > 0))
            .collect(),
        _ => Vec::new(),
    }
}

fn dian115_normalize_collection_detail_data(raw: &Value, base_url: &str) -> Value {
    let col_outer = raw.get("collection").unwrap_or(&Value::Null);
    let col = col_outer
        .get("collection")
        .filter(|v| v.is_object())
        .unwrap_or(col_outer);
    let col_id = dian115_json_i64(col.get("id"));
    let col_map = json!({
        "id": col_id,
        "title": dian115_json_str(col.get("title")),
        "description": dian115_json_str(col.get("description")),
        "cover_url": dian115_json_str(col.get("cover_url")),
        "backdrop_url": dian115_json_str(col.get("backdrop_url")),
        "item_count": dian115_json_i64(col.get("item_count")),
        "unlock_count": dian115_json_i64(col.get("unlock_count")),
        "follower_count": dian115_json_i64(col.get("follower_count")),
        "owner_nickname": dian115_json_str(col.get("owner_nickname")),
        "created_at": dian115_json_str(col.get("created_at")),
        "updated_at": dian115_json_str(col.get("updated_at")),
        "detail_url": if col_id > 0 { format!("{base_url}/collections/{col_id}") } else { String::new() },
    });

    let items_outer = raw.get("items").unwrap_or(&Value::Null);
    let raw_items: Vec<Value> = items_outer
        .as_array()
        .or_else(|| items_outer.get("items").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    struct MediaAgg {
        media_type: String,
        tmdb_id: i64,
        title: String,
        year: i64,
        poster_url: String,
        overview: String,
        seasons: HashSet<i32>,
        share_count: usize,
        min_unlock_cost: i64,
        has_cost: bool,
        order: usize,
    }

    let mut media_by_key: HashMap<String, MediaAgg> = HashMap::new();
    let mut item_maps: Vec<Value> = Vec::with_capacity(raw_items.len());

    for (idx, it) in raw_items.iter().enumerate() {
        let status = dian115_json_str(it.get("status")).to_ascii_lowercase();
        if matches!(
            status.as_str(),
            "deleted" | "disabled" | "banned" | "invalid"
        ) {
            continue;
        }
        let share_id = dian115_json_i64(it.get("share_id"));
        let res_id = dian115_json_i64(it.get("resource_id"));
        let tmdb_id = dian115_json_i64(it.get("tmdb_id"));
        let media_type =
            hexgate_sources::dian115::normalize_media_type(&dian115_json_str(it.get("media_type")));
        let share_kind = dian115_json_str(it.get("share_kind")).to_ascii_lowercase();
        let offline_type = dian115_json_str(it.get("offline_type")).to_ascii_lowercase();
        let (source_kind, provider) = dian115_classify_share_kind(&share_kind, &offline_type);
        let (cached_url, cached_rc) = dian115_inline_share_link(it);
        let unlocked = dian115_json_bool(it.get("is_unlocked")) || !cached_url.is_empty();
        let cost = if unlocked {
            0
        } else {
            dian115_json_i64(it.get("unlock_cost")).max(0)
        };
        let resource_title = dian115_json_str(it.get("resource_title"));
        let display_title = first_non_empty(&[
            &dian115_json_str(it.get("display_title")),
            &dian115_json_str(it.get("title_override")),
            &dian115_json_str(it.get("offline_title")),
            &dian115_json_str(it.get("file_name")),
            &resource_title,
        ]);
        let season = dian115_json_i64(it.get("season")) as i32;
        let seasons = dian115_parse_seasons_vec(it.get("seasons"));
        let detail_url = if share_id > 0 {
            format!(
                "{base_url}{}",
                hexgate_sources::dian115::share_page_path(share_id)
            )
        } else {
            String::new()
        };
        let ext_id = if share_id > 0 {
            hexgate_sources::dian115::format_external_id(share_id, res_id)
        } else {
            String::new()
        };

        item_maps.push(json!({
            "item_id": dian115_json_i64(it.get("item_id")),
            "position": dian115_json_i64(it.get("position")),
            "resource_id": res_id,
            "share_id": share_id,
            "external_id": ext_id,
            "tmdb_id": tmdb_id,
            "media_type": media_type,
            "resource_title": resource_title,
            "display_title": display_title,
            "resource_year": dian115_json_i64(it.get("resource_year")),
            "resource_poster": dian115_json_str(it.get("resource_poster")),
            "resource_overview": dian115_json_str(it.get("resource_overview")),
            "season": season,
            "seasons": seasons,
            "seasons_csv": dian115_json_str(it.get("seasons_csv")),
            "episode_count": dian115_json_i64(it.get("episode_count")),
            "total_episode_count": dian115_json_i64(it.get("total_episode_count")),
            "source_kind": source_kind,
            "provider": provider,
            "share_kind": share_kind,
            "offline_type": offline_type,
            "size_bytes": dian115_json_i64(it.get("size_bytes")),
            "size_human": dian115_json_str(it.get("size_human")),
            "has_chinese_subtitle": dian115_json_bool(it.get("has_chinese_subtitle")),
            "subtitle_label": dian115_json_str(it.get("subtitle_label")),
            "tag_decoded": it.get("tag_decoded").cloned().unwrap_or_else(|| json!({})),
            "unlock_cost": cost,
            "is_unlocked": unlocked,
            "cached_unlocked": !cached_url.is_empty(),
            "cached_url": cached_url,
            "cached_receive_code": cached_rc,
            "note": dian115_json_str(it.get("note")),
            "detail_url": detail_url,
        }));

        if tmdb_id > 0 {
            let mkey = format!("{media_type}:{tmdb_id}");
            let agg = media_by_key.entry(mkey).or_insert_with(|| MediaAgg {
                media_type: media_type.to_owned(),
                tmdb_id,
                title: resource_title.clone(),
                year: dian115_json_i64(it.get("resource_year")),
                poster_url: dian115_json_str(it.get("resource_poster")),
                overview: dian115_json_str(it.get("resource_overview")),
                seasons: HashSet::new(),
                share_count: 0,
                min_unlock_cost: 0,
                has_cost: false,
                order: idx,
            });
            agg.share_count += 1;
            if !agg.has_cost || cost < agg.min_unlock_cost {
                agg.min_unlock_cost = cost;
                agg.has_cost = true;
            }
            if media_type == "tv" {
                if season > 0 {
                    agg.seasons.insert(season);
                }
                for s in &seasons {
                    if *s > 0 {
                        agg.seasons.insert(*s);
                    }
                }
            }
        }
    }

    let mut media_list: Vec<MediaAgg> = media_by_key.into_values().collect();
    media_list.sort_by_key(|a| a.order);
    let media_summary: Vec<Value> = media_list
        .into_iter()
        .map(|agg| {
            let mut seasons: Vec<i32> = agg.seasons.into_iter().collect();
            seasons.sort();
            json!({
                "media_type": agg.media_type,
                "tmdb_id": agg.tmdb_id,
                "title": agg.title,
                "year": agg.year,
                "poster_url": agg.poster_url,
                "overview": agg.overview,
                "seasons": seasons,
                "share_count": agg.share_count,
                "min_unlock_cost": agg.min_unlock_cost,
            })
        })
        .collect();

    json!({
        "collection": col_map,
        "items": item_maps,
        "media_summary": media_summary,
    })
}

async fn execute_dian115_action_normalized(
    inst: &PluginInstanceConfig,
    src: &Dian115Source,
    action: &str,
    params: &Value,
) -> Response {
    let act = action.trim().to_ascii_lowercase();
    let base_url = dian115_base_url_for_inst(inst);
    match act.as_str() {
        "entitlements" => match src.execute_action("entitlements", params).await {
            Ok(res) => api_ok(json!({
                "ok": res.ok,
                "message": res.message,
                "data": res.data,
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        "list_big_packages" => {
            let norm_params = dian115_normalize_list_big_packages_params(params);
            match src.execute_action("list_big_packages", &norm_params).await {
                Ok(res) => api_ok(json!({
                    "ok": res.ok,
                    "message": res.message,
                    "data": dian115_normalize_big_packages_data(&res.data, &base_url),
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "big_package_detail" => {
            let rid = dian115_json_i64(params.get("resource_id").or_else(|| params.get("id")));
            match src.execute_action("big_package_detail", params).await {
                Ok(res) => api_ok(json!({
                    "ok": res.ok,
                    "message": res.message,
                    "data": dian115_normalize_big_package_detail_data(&res.data, rid, &base_url),
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "list_collections" => {
            let norm_params = dian115_normalize_list_collections_params(params);
            match src.execute_action("list_collections", &norm_params).await {
                Ok(res) => api_ok(json!({
                    "ok": res.ok,
                    "message": res.message,
                    "data": dian115_normalize_collections_list_data(&res.data, &base_url),
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "collection_detail" => match src.execute_action("collection_detail", params).await {
            Ok(res) => {
                let normalized = dian115_normalize_collection_detail_data(&res.data, &base_url);
                let item_cnt = normalized
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let media_cnt = normalized
                    .get("media_summary")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let title = dian115_json_str(normalized.pointer("/collection/title"));
                let msg = if title.is_empty() {
                    res.message
                } else {
                    format!("片单《{title}》共 {item_cnt} 条资源（{media_cnt} 部可订阅影视）")
                };
                api_ok(json!({
                    "ok": res.ok,
                    "message": msg,
                    "data": normalized,
                }))
            }
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        },
        _ => {
            let normalized_action = match act.as_str() {
                "unlock_resource" => "unlock_share",
                _ => action,
            };
            match src.execute_action(normalized_action, params).await {
                Ok(res) => api_ok(json!({
                    "ok": res.ok,
                    "message": res.message,
                    "data": res.data,
                })),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
    }
}

async fn dispatch_instance_action(
    state: AppState,
    inst: PluginInstanceConfig,
    action: String,
    params: Value,
) -> Response {
    let kind = normalize_plugin_type(&inst.plugin_type);
    let act = action.trim().to_ascii_lowercase();

    // Forward to external UDS plugin if running/respawnable for `kind`
    if let Ok((client, _)) = state.plugin_host.ensure_client(&kind).await {
        let cfg_json = build_remote_instance_config_json(&state, &inst, &inst.id, &kind);
        if let Err(e) = client.upsert_instance(&inst.id, &cfg_json).await {
            return map_hex_error_response(e);
        }
        return match client
            .execute_instance_action_long(&inst.id, &action, params)
            .await
        {
            Ok(val) => api_ok(val),
            Err(e) => map_hex_error_response(e),
        };
    }

    match kind.as_str() {
        "115" => {
            let hint = if !inst.name.trim().is_empty() {
                Some(inst.name.as_str())
            } else {
                Some(inst.id.as_str())
            };
            dispatch_p115_action(&state, hint, &action, &params).await
        }
        // All 11+ Dian115 actions delegated natively to the long-lived `Arc<Dian115Source>`
        // cached in `state.dian115_sources` so browser sessions, risk cooldowns, and caches persist
        "dian115" => {
            let src = match state.get_or_build_dian115_source(&inst) {
                Ok(s) => s,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            execute_dian115_action_normalized(&inst, &src, &action, &params).await
        }
        // All Go TG actions wired to the long-lived `Arc<TgChannelSource>` in `state.tg_sources`
        "tg" => {
            let src = match state.get_or_build_tg_source(&inst) {
                Ok(s) => s,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            match src.execute_action_arc(&action, &params).await {
                Ok(res) => api_ok(json!({
                    "ok": res.ok,
                    "message": res.message,
                    "data": res.data,
                })),
                Err(HexError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
                Err(HexError::Unsupported(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
                Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
            }
        }
        "pt" => {
            if act == "list_site_catalog" {
                return list_pt_site_catalog_response(&state).await;
            }
            if matches!(
                act.as_str(),
                "sync_cookie" | "update_cookie" | "cookie_sync"
            ) {
                let new_cookie = first_non_empty(&[
                    params.get("cookie").and_then(Value::as_str).unwrap_or(""),
                    params.get("token").and_then(Value::as_str).unwrap_or(""),
                ]);
                if new_cookie.is_empty() {
                    return api_err(StatusCode::BAD_REQUEST, "cookie is required");
                }
                let old_cfg = state.config.read().clone();
                let mut next = old_cfg.clone();
                if let Some(slot) = next.plugins.instances.iter_mut().find(|i| i.id == inst.id) {
                    slot.token = new_cookie;
                }
                if let Err(e) = state.persist_config(None, next.clone()) {
                    return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
                }
                state.after_config_saved(&old_cfg, &next).await;
                let rss_discovered = auto_fill_pt_rss_for_instance(&state, &inst.id, false).await;
                let refreshed = state
                    .config
                    .read()
                    .plugins
                    .instances
                    .iter()
                    .find(|i| i.id == inst.id)
                    .cloned();
                let auto_rss_url = refreshed
                    .as_ref()
                    .map(|i| extra_str(i, "auto_rss_url"))
                    .unwrap_or_default();
                let has_passkey = refreshed
                    .as_ref()
                    .is_some_and(|i| !extra_str(i, "passkey").is_empty());
                return api_ok(json!({
                    "ok": true,
                    "message": if rss_discovered {
                        "Cookie 已同步并自动提取 Passkey 与 RSS 链接"
                    } else {
                        "Cookie 已同步"
                    },
                    "data": {
                        "synced": true,
                        "rss_discovered": rss_discovered,
                        "has_passkey": has_passkey,
                        "auto_rss_url": auto_rss_url,
                    }
                }));
            }
            let src = match build_pt_source(&state, &inst) {
                Ok(s) => s,
                Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
            };
            match act.as_str() {
                "keepalive" => {
                    let res =
                        if let Some((site_id, site_name, inactivity_days, checkin_supported)) =
                            crate::routes::hexpool_pt_mcp::pt_instance_is_web_visit_without_cookie(
                                &inst,
                            )
                        {
                            hexgate_sources::PtKeepaliveResult {
                                ok: false,
                                status: "no_cookie".into(),
                                mode: ptcatalog::KEEPALIVE_MODE_WEB_VISIT.into(),
                                site_id,
                                skipped: false,
                                inactivity_days,
                                checkin_supported,
                                http_status: 0,
                                announcement_confirmed: false,
                                checked_at: Utc::now().to_rfc3339(),
                                message: format!(
                                    "站点 {site_name} 未配置 Cookie，无法执行网页保活"
                                ),
                            }
                        } else {
                            state.pt_keepalive.run_keepalive(&src).await
                        };
                    crate::routes::hexpool_pt_mcp::record_pt_keepalive_direct_result(
                        &state, &inst, &res,
                    )
                    .await;
                    api_ok(json!({ "ok": res.ok, "message": res.message, "data": res }))
                }
                "checkin" | "signin" => {
                    let res = if let Some((site_id, site_name, _, _)) =
                        crate::routes::hexpool_pt_mcp::pt_instance_is_web_visit_without_cookie(
                            &inst,
                        ) {
                        hexgate_sources::PtCheckinResult {
                            ok: false,
                            status: "no_cookie".into(),
                            site_id,
                            already_signed: false,
                            points_delta: 0,
                            consecutive_signin: 0,
                            http_status: 0,
                            checked_at: Utc::now().to_rfc3339(),
                            message: format!("站点 {site_name} 未配置 Cookie，无法执行签到"),
                        }
                    } else {
                        state.pt_keepalive.run_checkin(&src).await
                    };
                    crate::routes::hexpool_pt_mcp::record_pt_checkin_direct_result(
                        &state, &inst, &res,
                    )
                    .await;
                    api_ok(json!({ "ok": res.ok, "message": res.message, "data": res }))
                }
                _ => match src.execute_action(&action, &params).await {
                    Ok(mut res) => {
                        if matches!(act.as_str(), "discover_rss" | "discover_passkey") && res.ok {
                            let pk = res
                                .data
                                .get("passkey")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_owned();
                            let auto_rss = res
                                .data
                                .get("auto_rss_url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_owned();
                            if !pk.is_empty() || !auto_rss.is_empty() {
                                let overwrite = params
                                    .get("force")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let old_cfg = state.config.read().clone();
                                let mut next = old_cfg.clone();
                                let mut mutated = false;
                                if let Some(slot) =
                                    next.plugins.instances.iter_mut().find(|i| i.id == inst.id)
                                {
                                    if !pk.is_empty()
                                        && (overwrite || extra_str(slot, "passkey").is_empty())
                                    {
                                        slot.extra.insert(
                                            "passkey".into(),
                                            serde_yaml_ng::Value::String(pk),
                                        );
                                        mutated = true;
                                    }
                                    if !auto_rss.is_empty() {
                                        slot.extra.insert(
                                            "auto_rss_url".into(),
                                            serde_yaml_ng::Value::String(auto_rss),
                                        );
                                        mutated = true;
                                    }
                                }
                                if mutated && state.persist_config(None, next).is_ok() {
                                    let _ = state.sync_runtime_from_config();
                                    if let Some(obj) = res.data.as_object_mut() {
                                        obj.insert("persisted".into(), json!(true));
                                    }
                                }
                            }
                        }
                        api_ok(json!({
                            "ok": res.ok,
                            "message": res.message,
                            "data": res.data,
                        }))
                    }
                    Err(hexgate_core::HexError::InvalidInput(msg)) => {
                        api_err(StatusCode::BAD_REQUEST, msg)
                    }
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
            }
        }
        "guangyapan" => {
            let drv = GuangyaDriver::new_with_config(build_guangya_cfg(&state, &inst));
            match act.as_str() {
                "account_info" => match drv.account_info().await {
                    Ok(info) => api_ok(json!({ "ok": true, "data": info })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "space_info" => match drv.space_info().await {
                    Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "offline_download" => {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    if url.is_empty() {
                        return api_err(StatusCode::BAD_REQUEST, "资源链接不能为空");
                    }
                    let parent_id = params
                        .get("parent_id")
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                        })
                        .unwrap_or_default();
                    let new_name = params
                        .get("new_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    match drv.offline_download(&url, &parent_id, &new_name).await {
                        Ok(task_id) => api_ok(json!({
                            "ok": true,
                            "message": format!("光鸭离线任务已提交 (TaskID: {task_id})"),
                            "task_id": task_id,
                            "data": { "task_id": task_id },
                        })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    }
                }
                "offline_tasks" | "list_offline_tasks" => {
                    let limit = params
                        .get("limit")
                        .or_else(|| params.get("page_size"))
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        })
                        .unwrap_or(20)
                        .clamp(1, 100) as usize;
                    let mut task_ids: Vec<String> = Vec::new();
                    if let Some(tid) = params
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        task_ids.push(tid.to_owned());
                    }
                    if let Some(arr) = params.get("task_ids").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                            {
                                task_ids.push(s.to_owned());
                            }
                        }
                    }
                    let ids_opt = (!task_ids.is_empty()).then_some(task_ids.as_slice());
                    match drv.list_offline_tasks(ids_opt, limit).await {
                        Ok((total, tasks)) => api_ok(json!({
                            "ok": true,
                            "message": format!("共查询到 {} 条光鸭离线任务（总计 {} 条）", tasks.len(), total),
                            "data": { "total": total, "tasks": tasks }
                        })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    }
                }
                other => api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported guangyapan action: {other}"),
                ),
            }
        }
        "alipan" => {
            let drv = AlipanDriver::new_with_config(build_alipan_cfg(&state, &inst));
            match act.as_str() {
                "account_info" => match drv.account_info().await {
                    Ok(info) => api_ok(json!({ "ok": true, "data": info })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "space_info" => match drv.space_info().await {
                    Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                other => api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported alipan action: {other}"),
                ),
            }
        }
        "123pan" => {
            let drv = Pan123Driver::new_with_config(build_pan123_cfg(&state, &inst));
            match act.as_str() {
                "account_info" => match drv.account_info().await {
                    Ok(info) => api_ok(json!({ "ok": true, "data": info })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "space_info" => match drv.space_info().await {
                    Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "offline_download" => {
                    let url = params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    if url.is_empty() {
                        return api_err(StatusCode::BAD_REQUEST, "下载链接不能为空");
                    }
                    let dir_id = params.get("dir_id").and_then(|v| {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    });
                    let file_name = params
                        .get("file_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    match drv
                        .offline_download(&url, dir_id.as_deref(), file_name.as_deref())
                        .await
                    {
                        Ok(task_id) => api_ok(json!({
                            "ok": true,
                            "message": format!("离线下载任务已提交 (TaskID: {task_id})"),
                            "task_id": task_id.to_string(),
                            "data": { "task_id": task_id },
                        })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    }
                }
                "offline_status" => {
                    let task_id = params
                        .get("task_id")
                        .and_then(|v| {
                            v.as_i64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                        })
                        .unwrap_or(0);
                    if task_id <= 0 {
                        return api_err(StatusCode::BAD_REQUEST, "请提供有效的数字离线任务 ID");
                    }
                    match drv.offline_status(task_id).await {
                        Ok(st) => {
                            let status_label = match st.status {
                                2 => "已完成",
                                1 => "失败",
                                3 => "重试中",
                                _ => "进行中",
                            };
                            api_ok(json!({
                                "ok": true,
                                "message": format!("任务 {}：{} ({:.1}%)", st.task_id, status_label, st.process),
                                "task_id": st.task_id.to_string(),
                                "data": {
                                    "task_id": st.task_id,
                                    "status": st.status,
                                    "status_label": status_label,
                                    "progress_pct": st.process,
                                    "process": st.process,
                                },
                            }))
                        }
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    }
                }
                other => api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported 123pan action: {other}"),
                ),
            }
        }
        "cloud189" => {
            let drv = Cloud189Driver::new_with_config(build_cloud189_cfg(&state, &inst));
            match act.as_str() {
                "account_info" => match drv.account_info().await {
                    Ok(info) => api_ok(json!({ "ok": true, "data": info })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "space_info" => match drv.space_info().await {
                    Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                other => api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported cloud189 action: {other}"),
                ),
            }
        }
        "qbittorrent" | "transmission" => {
            let Some(dl) = state.downloaders.get(&inst.id).map(|e| e.value().clone()) else {
                return api_err(
                    StatusCode::NOT_FOUND,
                    format!("downloader instance not active: {}", inst.id),
                );
            };
            match act.as_str() {
                "status" | "free_space" => match dl.get_version_and_free_space().await {
                    Ok(st) => api_ok(json!({ "ok": st.ok, "data": st })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                "get_limits" => match dl.get_limits().await {
                    Ok(lim) => api_ok(json!({ "ok": true, "data": lim })),
                    Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                },
                other => api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported downloader action: {other}"),
                ),
            }
        }
        _ => {
            if act == "diagnose" {
                return run_instance_diagnose(state, &inst.id).await;
            }
            if let Some(drv) = state.drivers.get(&inst.id) {
                return match act.as_str() {
                    "space_info" => match drv.space_info().await {
                        Ok(sp) => api_ok(json!({ "ok": true, "data": sp })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    },
                    "list_root" => match drv.list_dir("/").await {
                        Ok(list) => api_ok(json!({ "ok": true, "data": list })),
                        Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
                    },
                    other => api_err(
                        StatusCode::BAD_REQUEST,
                        format!("unsupported action {other} for plugin {kind}"),
                    ),
                };
            }
            api_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported action {act} for plugin {kind}"),
            )
        }
    }
}

// =============================================================================
// Plugin Instance Diagnostics
// =============================================================================

async fn diagnose_instance_generic(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
) -> Response {
    run_instance_diagnose(state, &instance_id).await
}

async fn diagnose_instance_typed(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((_plugin_id, instance_id)): Path<(String, String)>,
) -> Response {
    run_instance_diagnose(state, &instance_id).await
}

async fn run_instance_diagnose(state: AppState, instance_id: &str) -> Response {
    // 1. Live ResourceSource diagnose
    if let Some(src) = state.sources.get(instance_id).map(|e| e.value().clone()) {
        return match src.diagnose().await {
            Ok(d) => api_ok(json!({
                "ok": d.ok,
                "instance_id": instance_id,
                "kind": src.kind(),
                "latency_ms": d.latency_ms,
                "message": d.message,
                "sample_count": d.sample_count,
                "checks": d.checks,
                "data": d,
            })),
            Err(e) => api_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }

    // 2. Live DownloaderClient diagnose
    if let Some(dl) = state
        .downloaders
        .get(instance_id)
        .map(|e| e.value().clone())
    {
        let started = Instant::now();
        return match dl.get_version_and_free_space().await {
            Ok(st) => {
                let latency_ms = started.elapsed().as_millis() as i64;
                api_ok(json!({
                    "ok": st.ok,
                    "instance_id": instance_id,
                    "kind": dl.kind(),
                    "latency_ms": latency_ms,
                    "message": st.message,
                    "checks": [{ "name": "version_and_free_space", "ok": st.ok, "message": st.version }],
                    "data": st,
                }))
            }
            Err(e) => api_ok(json!({
                "ok": false,
                "instance_id": instance_id,
                "kind": dl.kind(),
                "latency_ms": started.elapsed().as_millis() as i64,
                "message": e.to_string(),
                "checks": [{ "name": "version_and_free_space", "ok": false, "message": e.to_string() }],
            })),
        };
    }

    // 3. Live StorageDriver diagnose
    if let Some(drv) = state.drivers.get(instance_id) {
        let started = Instant::now();
        let list_res = drv.list_dir("/").await;
        let space_res = drv.space_info().await;
        let latency_ms = started.elapsed().as_millis() as i64;
        let ok = list_res.is_ok();
        let msg = match &list_res {
            Ok(entries) => format!("存储驱动正常（根目录 {} 项）", entries.len()),
            Err(e) => e.to_string(),
        };
        return api_ok(json!({
            "ok": ok,
            "instance_id": instance_id,
            "latency_ms": latency_ms,
            "message": msg,
            "checks": [
                {
                    "name": "list_root",
                    "ok": list_res.is_ok(),
                    "message": list_res.as_ref().map(|v| format!("{} entries", v.len())).unwrap_or_else(|e| e.to_string()),
                },
                {
                    "name": "space_info",
                    "ok": space_res.is_ok(),
                    "message": space_res.as_ref().map(|s| format!("used={} / total={}", s.used_bytes, s.total_bytes)).unwrap_or_else(|e| e.to_string()),
                }
            ],
            "data": { "ok": ok, "latency_ms": latency_ms, "message": msg },
        }));
    }

    // 4. Fallback: disabled instance in config -> external UDS diagnose or ephemeral test
    let fallback_inst = state
        .config
        .read()
        .plugins
        .instances
        .iter()
        .find(|i| i.id == instance_id)
        .cloned();
    if let Some(inst) = fallback_inst {
        let kind = normalize_plugin_type(&inst.plugin_type);
        if let Ok((client, _)) = state.plugin_host.ensure_client(&kind).await
            && let Some(ext_snap) = state.plugin_host.get_running_plugin(&kind)
        {
            let cfg_json = build_remote_instance_config_json(&state, &inst, &inst.id, &kind);
            if let Err(e) = client.upsert_instance(&inst.id, &cfg_json).await {
                return map_hex_error_response(e);
            }
            if ext_snap.category == "source" {
                let res = client.source_diagnose(&inst.id).await;
                if !inst.enabled {
                    let _ = client.delete_instance(&inst.id).await;
                }
                return match res {
                    Ok(d) => api_ok(json!({
                        "ok": d.ok,
                        "instance_id": instance_id,
                        "kind": kind,
                        "latency_ms": d.latency_ms,
                        "message": d.message,
                        "sample_count": d.sample_count,
                        "checks": d.checks,
                        "data": d,
                    })),
                    Err(e) => map_hex_error_response(e),
                };
            }
            if !inst.enabled {
                let _ = client.delete_instance(&inst.id).await;
            }
        }
        let hint = inst.plugin_type.clone();
        return run_instance_connectivity_test(state, &hint, inst).await;
    }

    api_err(
        StatusCode::NOT_FOUND,
        format!("plugin instance not found: {instance_id}"),
    )
}

// =============================================================================
// External UDS Plugin Host & Hot-Installable Packages + Sandbox UI Bridge
// =============================================================================

fn parse_loose_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    )
}

fn resolve_package_proxy_opts(
    state: &AppState,
    use_proxy: Option<bool>,
    target_url: Option<&str>,
) -> (bool, Option<String>) {
    let sys_proxy = state.config.read().system.proxy.trim().to_owned();
    let has_sys_proxy = !sys_proxy.is_empty()
        && !matches!(
            sys_proxy.to_ascii_lowercase().as_str(),
            "direct" | "none" | "off"
        );
    match use_proxy {
        Some(true) => (true, (!sys_proxy.is_empty()).then_some(sys_proxy)),
        Some(false) => (false, None),
        None => {
            let is_public = target_url
                .map(str::trim)
                .is_some_and(|u| !u.is_empty() && !crate::state::is_private_or_local_base_url(u));
            if has_sys_proxy && is_public {
                (true, Some(sys_proxy))
            } else {
                (false, None)
            }
        }
    }
}

fn installed_package_source_url(state: &AppState, plugin_id: &str) -> Option<String> {
    state
        .plugin_installer
        .list_installed_records()
        .get(plugin_id)
        .map(|rec| rec.source_url.trim().to_owned())
        .filter(|url| !url.is_empty())
}

fn extract_safe_package_icon_url(manifest: &Value, embedded: bool) -> Option<String> {
    let raw = manifest
        .get("icon_url")
        .or_else(|| manifest.get("iconUrl"))
        .or_else(|| manifest.get("icon"))
        .or_else(|| manifest.get("ui_entry").and_then(|ui| ui.get("icon")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if raw.len() > 256 || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return None;
    }
    if raw.starts_with('/') {
        if raw.starts_with("//") || raw.contains('\\') || raw.split('/').any(|seg| seg == "..") {
            return None;
        }
        if embedded && let Some(rest) = raw.strip_prefix("/api/plugins/") {
            return Some(format!("/api/hex/plugins/{rest}"));
        }
        return Some(raw.to_owned());
    }
    None
}

async fn list_plugin_packages(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListPluginsQuery>,
) -> Response {
    let filter_cat = q.category.trim().to_ascii_lowercase();
    let use_filter = !filter_cat.is_empty() && filter_cat != "all";
    let ver = env!("CARGO_PKG_VERSION");

    let host_info = state.plugin_installer.host_info();
    let mode = if host_info.install_enabled {
        "hybrid_uds"
    } else {
        "builtin_static"
    };
    let host = json!({
        "mode": mode,
        "kind": mode,
        "os": host_info.os,
        "arch": host_info.arch,
        "platform": host_info.platform,
        "install_enabled": host_info.install_enabled,
        "install_root": host_info.install_root,
    });

    let cfg = state.config.read().clone();
    let embedded = state.is_embedded_in_lux();
    let slots = state.plugin_host.discover_binary_slots();
    let running_list = state.plugin_host.list_running_plugins();
    let running_map: BTreeMap<String, ExternalPluginSnapshot> = running_list
        .into_iter()
        .map(|snap| (snap.id.clone(), snap))
        .collect();
    let records = state.plugin_installer.list_installed_records();

    let mut ordered_ids: Vec<String> = Vec::new();
    let mut pkg_map: BTreeMap<String, Value> = BTreeMap::new();
    let mut builtin_ids = std::collections::HashSet::new();

    for desc in builtin_plugin_catalog() {
        let id = desc
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if id.is_empty() {
            continue;
        }
        builtin_ids.insert(id.clone());
        ordered_ids.push(id.clone());

        let category = desc
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("storage")
            .to_owned();
        let display_name = desc
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_owned();
        let description = desc
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let manifest = desc.get("manifest").cloned().unwrap_or_else(|| json!({}));
        let api_version = manifest
            .get("api_version")
            .and_then(Value::as_str)
            .unwrap_or("vfs.v1")
            .to_owned();

        let (configured_count, active_count) = cfg.count_plugin_configurations(&id);
        let configured = configured_count > 0;
        let (
            is_builtin,
            installed,
            enabled,
            running,
            removable,
            source_kind,
            install_method,
            status_str,
        ) = if embedded {
            let is_core = is_embedded_core_builtin(&id);
            let is_installed = cfg.is_plugin_installed_in_embedded(&id, false);
            let is_disabled = cfg.plugins.is_plugin_disabled(&id);
            let is_enabled = is_installed && !is_disabled && active_count > 0;
            let st = if !is_installed {
                "not_installed"
            } else if is_disabled {
                "disabled"
            } else if is_enabled {
                "ready"
            } else if configured {
                "disabled"
            } else {
                "unconfigured"
            };
            (
                is_core,
                is_installed,
                is_enabled,
                is_enabled,
                is_installed && !is_core,
                if is_core { "builtin" } else { "catalog" },
                if is_core { "builtin" } else { "catalog" },
                st,
            )
        } else {
            (true, true, true, true, false, "builtin", "builtin", "ready")
        };

        let icon_url = extract_safe_package_icon_url(&manifest, embedded);
        let mut builtin_pkg = json!({
            "id": id,
            "category": category,
            "display_name": display_name,
            "name": display_name,
            "version": ver,
            "api_version": api_version,
            "description": description,
            "compatible_editions": [HEXGATE_EDITION_TAG],
            "compatible": true,
            "source": source_kind,
            "host": mode,
            "mode": mode,
            "running": running,
            "ready": running,
            "enabled": enabled,
            "configured": configured,
            "instance_count": configured_count,
            "active_instance_count": active_count,
            "installed": installed,
            "builtin": is_builtin,
            "embedded": is_builtin,
            "removable": removable,
            "has_builtin_fallback": false,
            "can_upgrade": false,
            "install_method": install_method,
            "source_url": "",
            "sha256": "",
            "installed_at": "",
            "updated_at": "",
            "binary_path": "builtin_static",
            "socket_path": "",
            "status": status_str,
            "manifest": manifest,
        });
        if let Some(url) = icon_url
            && let Some(obj) = builtin_pkg.as_object_mut()
        {
            obj.insert("icon_url".into(), json!(url));
        }
        pkg_map.insert(id.clone(), builtin_pkg);
    }

    let mut ext_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    ext_ids.extend(slots.keys().cloned());
    ext_ids.extend(running_map.keys().cloned());
    ext_ids.extend(records.keys().cloned());

    for id in ext_ids {
        let has_builtin = builtin_ids.contains(&id) || state.plugin_host.has_builtin(&id);
        let snap = running_map.get(&id);
        let slot = slots.get(&id);
        let rec = records.get(&id);
        let existing_builtin = pkg_map.get(&id).cloned();

        let source = if let Some(s) = snap {
            if s.source == "external" && has_builtin {
                "override".to_owned()
            } else {
                s.source.clone()
            }
        } else if let Some(sl) = slot {
            sl.source.clone()
        } else if rec.is_some() {
            if has_builtin {
                "override".to_owned()
            } else {
                "external".to_owned()
            }
        } else {
            "builtin".to_owned()
        };

        let running = snap.map(|s| s.running).unwrap_or(source == "builtin");
        let removable = snap
            .map(|s| s.removable)
            .or_else(|| slot.map(|s| s.removable))
            .unwrap_or(rec.is_some() && source != "builtin");
        let has_builtin_fallback = snap
            .map(|s| s.has_builtin_fallback)
            .or_else(|| slot.map(|s| s.has_builtin_fallback))
            .unwrap_or(has_builtin && source != "builtin");

        let category = snap
            .and_then(|s| s.manifest.get("category").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| snap.map(|s| s.category.as_str()).filter(|s| !s.is_empty()))
            .or_else(|| rec.map(|r| r.category.as_str()).filter(|s| !s.is_empty()))
            .or_else(|| slot.map(|s| s.category.as_str()).filter(|s| !s.is_empty()))
            .or_else(|| {
                existing_builtin
                    .as_ref()
                    .and_then(|b| b.get("category").and_then(Value::as_str))
            })
            .unwrap_or("storage")
            .to_owned();

        let display_name = snap
            .and_then(|s| s.manifest.get("display_name").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                rec.map(|r| r.display_name.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                existing_builtin
                    .as_ref()
                    .and_then(|b| b.get("display_name").and_then(Value::as_str))
            })
            .unwrap_or(&id)
            .to_owned();

        let version = rec
            .filter(|_| source != "builtin")
            .map(|r| r.version.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                snap.and_then(|s| s.manifest.get("version").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                existing_builtin
                    .as_ref()
                    .and_then(|b| b.get("version").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_owned();

        let api_version = snap
            .and_then(|s| s.manifest.get("api_version").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                rec.map(|r| r.api_version.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("vfs.v1")
            .to_owned();

        let description = snap
            .and_then(|s| s.manifest.get("description").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                existing_builtin
                    .as_ref()
                    .and_then(|b| b.get("description").and_then(Value::as_str))
            })
            .unwrap_or("")
            .to_owned();

        let binary_path = snap
            .map(|s| s.binary_path.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| slot.map(|s| s.active_path.to_string_lossy().into_owned()))
            .or_else(|| rec.map(|r| r.binary_path.clone()))
            .unwrap_or_default();

        let socket_path = snap.map(|s| s.socket_path.clone()).unwrap_or_default();

        let mut manifest = snap
            .map(|s| s.manifest.clone())
            .or_else(|| {
                existing_builtin
                    .as_ref()
                    .and_then(|b| b.get("manifest").cloned())
            })
            .unwrap_or_else(|| {
                json!({
                    "id": id,
                    "category": category,
                    "display_name": display_name,
                    "version": version,
                    "api_version": api_version,
                    "description": description,
                })
            });
        if !version.is_empty()
            && let Some(obj) = manifest.as_object_mut()
        {
            obj.insert("version".into(), json!(version));
        }

        let install_method = rec
            .map(|r| r.install_method.clone())
            .unwrap_or_else(|| source.clone());
        let source_url = rec.map(|r| r.source_url.clone()).unwrap_or_default();
        let sha256 = rec.map(|r| r.sha256.clone()).unwrap_or_default();
        let installed_at = rec.map(|r| r.installed_at.clone()).unwrap_or_default();
        let updated_at = rec.map(|r| r.updated_at.clone()).unwrap_or_default();
        let can_upgrade = install_method == "manifest_url" && !source_url.trim().is_empty();

        let (configured_count, active_count) = cfg.count_plugin_configurations(&id);
        let configured = configured_count > 0;
        let (eff_enabled, eff_running, eff_status) = if embedded {
            let is_disabled = cfg.plugins.is_plugin_disabled(&id);
            let is_enabled = !is_disabled && active_count > 0;
            let is_running = running && is_enabled;
            let st = if is_disabled {
                "disabled"
            } else if is_enabled {
                if is_running { "ready" } else { "stopped" }
            } else if configured {
                "disabled"
            } else {
                "unconfigured"
            };
            (is_enabled, is_running, st)
        } else {
            (running, running, if running { "ready" } else { "stopped" })
        };

        let eff_removable = if embedded && source == "builtin" {
            !is_embedded_core_builtin(&id)
        } else {
            removable
        };

        let icon_url = extract_safe_package_icon_url(&manifest, embedded);
        let mut pkg_val = json!({
            "id": id,
            "category": category,
            "display_name": display_name,
            "name": display_name,
            "version": version,
            "api_version": api_version,
            "description": description,
            "compatible_editions": [HEXGATE_EDITION_TAG],
            "compatible": true,
            "source": source,
            "host": mode,
            "mode": mode,
            "running": eff_running,
            "ready": eff_running,
            "enabled": eff_enabled,
            "configured": configured,
            "instance_count": configured_count,
            "active_instance_count": active_count,
            "installed": true,
            "builtin": source == "builtin" && (!embedded || is_embedded_core_builtin(&id)),
            "embedded": source == "builtin" && (!embedded || is_embedded_core_builtin(&id)),
            "removable": eff_removable,
            "has_builtin_fallback": has_builtin_fallback,
            "can_upgrade": can_upgrade,
            "install_method": install_method,
            "source_url": source_url,
            "sha256": sha256,
            "installed_at": installed_at,
            "updated_at": updated_at,
            "binary_path": binary_path,
            "socket_path": socket_path,
            "status": eff_status,
            "manifest": manifest,
        });
        if let Some(url) = icon_url
            && let Some(obj) = pkg_val.as_object_mut()
        {
            obj.insert("icon_url".into(), json!(url));
        }
        if let Some(record) = rec
            && let Some(obj) = pkg_val.as_object_mut()
        {
            obj.insert("install_meta".into(), json!(record));
        }

        if !pkg_map.contains_key(&id) {
            ordered_ids.push(id.clone());
        }
        pkg_map.insert(id, pkg_val);
    }

    if let Some(store_bridge) = state.host_plugin_store() {
        let store_entries = store_bridge.list_hexgate_store_entries().await;
        for entry in store_entries {
            let short_id = normalize_plugin_type(&entry.id);
            if short_id.is_empty() || pkg_map.contains_key(&short_id) {
                continue;
            }
            let category = match entry.category.trim().to_ascii_lowercase().as_str() {
                "storage" => "storage",
                "source" => "source",
                "downloader" => "downloader",
                _ => "storage",
            };
            let display_name = if entry.display_name.trim().is_empty() {
                short_id.clone()
            } else {
                entry.display_name.trim().to_owned()
            };
            let compatible = store_entry_compatible_with_hexgate(&entry);
            let compatible_editions = if entry.compatible_editions.is_empty() {
                vec![HEXGATE_EDITION_TAG.to_owned()]
            } else {
                entry.compatible_editions.clone()
            };
            let source_url = entry
                .manifest_url
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let mut manifest = json!({
                "id": short_id,
                "unified_id": entry.unified_id,
                "category": category,
                "display_name": display_name,
                "version": entry.version,
                "api_version": "vfs.v1",
                "description": entry.description,
            });
            if let Some(raw_icon) = entry
                .icon_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                && let Some(obj) = manifest.as_object_mut()
            {
                obj.insert("icon_url".into(), json!(raw_icon));
            }
            let icon_url = extract_safe_package_icon_url(&manifest, embedded);
            let (configured_count, active_count) = cfg.count_plugin_configurations(&short_id);
            let mut store_pkg = json!({
                "id": short_id,
                "category": category,
                "display_name": display_name,
                "name": display_name,
                "version": entry.version,
                "api_version": "vfs.v1",
                "description": entry.description,
                "compatible_editions": compatible_editions,
                "compatible": compatible,
                "source": "catalog",
                "host": mode,
                "mode": mode,
                "running": false,
                "ready": false,
                "enabled": false,
                "configured": configured_count > 0,
                "instance_count": configured_count,
                "active_instance_count": active_count,
                "installed": false,
                "builtin": false,
                "embedded": false,
                "removable": false,
                "has_builtin_fallback": false,
                "can_upgrade": false,
                "install_method": "catalog",
                "source_url": source_url,
                "sha256": "",
                "installed_at": "",
                "updated_at": "",
                "binary_path": "",
                "socket_path": "",
                "status": "not_installed",
                "manifest": manifest,
            });
            if let Some(url) = icon_url
                && let Some(obj) = store_pkg.as_object_mut()
            {
                obj.insert("icon_url".into(), json!(url));
            }
            ordered_ids.push(short_id.clone());
            pkg_map.insert(short_id, store_pkg);
        }
    }

    let packages: Vec<Value> = ordered_ids
        .into_iter()
        .filter_map(|id| pkg_map.remove(&id))
        .filter(|p| {
            !use_filter
                || p.get("category")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c == filter_cat)
        })
        .collect();

    api_ok(json!({
        "edition": HEXGATE_EDITION_TAG,
        "host": host,
        "mode": mode,
        "supports_external_install": host_info.install_enabled,
        "packages": packages,
        "data": packages,
    }))
}

#[derive(Deserialize, Default)]
struct InspectPackageUrlBody {
    #[serde(default)]
    url: String,
    #[serde(default)]
    auth_header: Option<String>,
    #[serde(default)]
    use_proxy: Option<bool>,
}

async fn inspect_package_url(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(body): Json<InspectPackageUrlBody>,
) -> Response {
    let (use_proxy, proxy_url) =
        resolve_package_proxy_opts(&state, body.use_proxy, Some(&body.url));
    match state
        .plugin_installer
        .inspect_url(InspectUrlRequest {
            url: body.url,
            auth_header: body.auth_header,
            use_proxy,
            proxy_url,
        })
        .await
    {
        Ok(res) => api_ok(res),
        Err(e) => map_hex_error_response(e),
    }
}

async fn install_package_upload(
    _auth: AdminAuth,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Response {
    let mut filename = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut allow_overwrite = false;
    let mut expected_sha256: Option<String> = None;
    let mut plugin_id: Option<String> = None;

    loop {
        let next_field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                let status = e.status();
                let resp_status = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                };
                return api_err(resp_status, format!("解析上传表单失败: {e}"));
            }
        };

        let field_name = next_field.name().unwrap_or("").trim().to_ascii_lowercase();
        match field_name.as_str() {
            "file" => {
                if let Some(fname) = next_field.file_name() {
                    filename = fname.trim().to_owned();
                }
                let mut buf = Vec::new();
                let mut field = next_field;
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if buf.len() + chunk.len() > MAX_UPLOAD_BYTES {
                                return api_err(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    format!(
                                        "插件文件大小超过上限（最大 {} MiB）",
                                        MAX_UPLOAD_BYTES >> 20
                                    ),
                                );
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            return api_err(
                                StatusCode::BAD_REQUEST,
                                format!("读取上传插件文件失败: {e}"),
                            );
                        }
                    }
                }
                file_bytes = Some(buf);
            }
            "allow_overwrite" => {
                if let Ok(txt) = next_field.text().await {
                    allow_overwrite = parse_loose_bool(&txt);
                }
            }
            "sha256" => {
                if let Ok(txt) = next_field.text().await {
                    let s = txt.trim().to_owned();
                    if !s.is_empty() {
                        expected_sha256 = Some(s);
                    }
                }
            }
            "plugin_id" => {
                if let Ok(txt) = next_field.text().await {
                    let s = txt.trim().to_owned();
                    if !s.is_empty() {
                        plugin_id = Some(s);
                    }
                }
            }
            _ => {}
        }
    }

    let Some(bytes) = file_bytes else {
        return api_err(StatusCode::BAD_REQUEST, "请选择要上传的插件文件");
    };
    if filename.is_empty() {
        filename = "plugin.bin".into();
    }

    match state
        .plugin_installer
        .install_from_bytes(
            &filename,
            &bytes,
            InstallBytesOptions {
                plugin_id,
                expected_sha256,
                allow_overwrite,
                source_url: None,
                install_method: Some("upload".into()),
                package_version: None,
            },
        )
        .await
    {
        Ok(res) => {
            let _ = state.sync_runtime_from_config();
            state.emit_topic_event(
                "plugins",
                json!({
                    "scope": "plugin_packages",
                    "plugin_id": res.package.id,
                    "action": "installed",
                }),
            );
            api_ok(res)
        }
        Err(err) => map_install_error_response(err),
    }
}

#[derive(Deserialize, Default)]
struct InstallPackageUrlBody {
    #[serde(default)]
    url: String,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    auth_header: Option<String>,
    #[serde(default)]
    use_proxy: Option<bool>,
    #[serde(default)]
    allow_overwrite: bool,
}

async fn install_package_url(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(body): Json<InstallPackageUrlBody>,
) -> Response {
    let (use_proxy, proxy_url) =
        resolve_package_proxy_opts(&state, body.use_proxy, Some(&body.url));
    match state
        .plugin_installer
        .install_from_url(InstallUrlRequest {
            url: body.url,
            plugin_id: body.plugin_id,
            sha256: body.sha256,
            auth_header: body.auth_header,
            use_proxy,
            proxy_url,
            allow_overwrite: body.allow_overwrite,
        })
        .await
    {
        Ok(res) => {
            let _ = state.sync_runtime_from_config();
            state.emit_topic_event(
                "plugins",
                json!({
                    "scope": "plugin_packages",
                    "plugin_id": res.package.id,
                    "action": "installed",
                }),
            );
            api_ok(res)
        }
        Err(err) => map_install_error_response(err),
    }
}

#[derive(Deserialize, Default)]
struct PackageUpdateBody {
    #[serde(default)]
    auth_header: Option<String>,
    #[serde(default)]
    use_proxy: Option<bool>,
}

async fn check_package_update(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PackageUpdateBody>>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let source_url = installed_package_source_url(&state, &plugin_id);
    let (use_proxy, proxy_url) =
        resolve_package_proxy_opts(&state, req.use_proxy, source_url.as_deref());
    match state
        .plugin_installer
        .check_update_with_proxy(
            &plugin_id,
            req.auth_header.as_deref(),
            use_proxy,
            proxy_url.as_deref(),
        )
        .await
    {
        Ok(res) => api_ok(res),
        Err(e) => map_hex_error_response(e),
    }
}

async fn upgrade_package(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PackageUpdateBody>>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let source_url = installed_package_source_url(&state, &plugin_id);
    let (use_proxy, proxy_url) =
        resolve_package_proxy_opts(&state, req.use_proxy, source_url.as_deref());
    match state
        .plugin_installer
        .upgrade_from_manifest_with_proxy(
            &plugin_id,
            req.auth_header.as_deref(),
            use_proxy,
            proxy_url.as_deref(),
        )
        .await
    {
        Ok(res) => {
            let _ = state.sync_runtime_from_config();
            state.emit_topic_event(
                "plugins",
                json!({
                    "scope": "plugin_packages",
                    "plugin_id": res.package.id,
                    "action": "upgraded",
                }),
            );
            api_ok(res)
        }
        Err(err) => map_install_error_response(err),
    }
}

#[derive(Deserialize, Default)]
struct SetPackageEnabledBody {
    enabled: bool,
}

fn store_entry_compatible_with_hexgate(entry: &hexgate_core::HostHexgateStoreEntry) -> bool {
    entry.compatible_editions.is_empty()
        || entry
            .compatible_editions
            .iter()
            .any(|ed| ed.trim().eq_ignore_ascii_case(HEXGATE_EDITION_TAG))
}

fn select_store_entry_install_target(
    entry: &hexgate_core::HostHexgateStoreEntry,
    host_os: &str,
    host_arch: &str,
) -> Option<(String, Option<String>)> {
    if let Some(manifest_url) = entry
        .manifest_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some((manifest_url.to_owned(), None));
    }
    for pkg in &entry.packages {
        let p_os = pkg.platform.trim();
        let p_arch = pkg.arch.trim();
        let os_match = p_os.eq_ignore_ascii_case(host_os) || p_os == "*";
        let arch_match = match host_arch {
            "amd64" => matches!(
                p_arch.to_ascii_lowercase().as_str(),
                "amd64" | "x86_64" | "*"
            ),
            "arm64" => matches!(
                p_arch.to_ascii_lowercase().as_str(),
                "arm64" | "aarch64" | "*"
            ),
            other => p_arch.eq_ignore_ascii_case(other) || p_arch == "*",
        };
        if os_match && arch_match && !pkg.package_url.trim().is_empty() {
            let sha = pkg.sha256.trim();
            return Some((
                pkg.package_url.trim().to_owned(),
                (!sha.is_empty()).then(|| sha.to_owned()),
            ));
        }
    }
    None
}

async fn install_builtin_package(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }
    let is_builtin_catalog = find_builtin_manifest(&plugin_id).is_some();
    let host_store = state.host_plugin_store();
    let store_entry = if let Some(ref bridge) = host_store {
        bridge.find_hexgate_store_entry(&plugin_id).await
    } else {
        None
    };

    if !is_builtin_catalog && store_entry.is_none() {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("插件目录中未找到插件: {plugin_id}"),
        );
    }

    let host_info = state.plugin_installer.host_info();
    let mut installed_via = "embedded_catalog";
    let mut installed_external = false;

    if !is_builtin_catalog {
        let Some(entry) = store_entry else {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("插件目录中未找到插件: {plugin_id}"),
            );
        };
        if !store_entry_compatible_with_hexgate(&entry) {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("插件「{plugin_id}」不兼容当前融合版（{HEXGATE_EDITION_TAG}）"),
            );
        }
        if !host_info.install_enabled {
            return api_err(
                StatusCode::FORBIDDEN,
                "当前环境已禁用在线插件安装（LUX_ALLOW_PLUGIN_INSTALL=false）",
            );
        }
        let Some((target_url, sha256)) =
            select_store_entry_install_target(&entry, &host_info.os, &host_info.arch)
        else {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "插件「{plugin_id}」未提供当前平台（{}）的可用安装包",
                    host_info.platform
                ),
            );
        };
        let (use_proxy, proxy_url) = resolve_package_proxy_opts(&state, None, Some(&target_url));
        if let Err(err) = state
            .plugin_installer
            .install_from_url(InstallUrlRequest {
                url: target_url,
                plugin_id: Some(plugin_id.clone()),
                sha256,
                auth_header: None,
                use_proxy,
                proxy_url,
                allow_overwrite: true,
            })
            .await
        {
            return map_install_error_response(err);
        }
        installed_via = "store_registry";
        installed_external = true;
    } else if state.is_embedded_in_lux()
        && !is_embedded_core_builtin(&plugin_id)
        && host_info.install_enabled
        && !state.plugin_host.is_known_external_plugin(&plugin_id)
    {
        if let Some(ref entry) = store_entry
            && store_entry_compatible_with_hexgate(entry)
            && let Some((target_url, sha256)) =
                select_store_entry_install_target(entry, &host_info.os, &host_info.arch)
        {
            let (use_proxy, proxy_url) =
                resolve_package_proxy_opts(&state, None, Some(&target_url));
            match state
                .plugin_installer
                .install_from_url(InstallUrlRequest {
                    url: target_url,
                    plugin_id: Some(plugin_id.clone()),
                    sha256,
                    auth_header: None,
                    use_proxy,
                    proxy_url,
                    allow_overwrite: true,
                })
                .await
            {
                Ok(_) => {
                    installed_via = "store_registry";
                    installed_external = true;
                }
                Err(err) => {
                    tracing::info!(
                        plugin_id = %plugin_id,
                        error = %err,
                        "remote Hexgate vfs.v1 store package unavailable for current host; activating embedded catalog fallback"
                    );
                }
            }
        } else if (host_store.is_none()
            || std::env::var_os("HEXGATE_PLUGIN_REGISTRY_URL").is_some())
            && let Some(registry_url) = configured_hexgate_plugin_registry_url()
        {
            let (use_proxy, proxy_url) =
                resolve_package_proxy_opts(&state, None, Some(&registry_url));
            if let Ok(inspect) = state
                .plugin_installer
                .inspect_url(InspectUrlRequest {
                    url: registry_url,
                    auth_header: None,
                    use_proxy,
                    proxy_url: proxy_url.clone(),
                })
                .await
                && let Some(registry) = inspect.registry
                && let Some(entry) = registry
                    .plugins
                    .into_iter()
                    .find(|entry| normalize_plugin_type(&entry.id) == plugin_id)
                && !entry.manifest_url.trim().is_empty()
            {
                match state
                    .plugin_installer
                    .install_from_url(InstallUrlRequest {
                        url: entry.manifest_url,
                        plugin_id: Some(plugin_id.clone()),
                        sha256: (!entry.artifact_sha256.trim().is_empty())
                            .then_some(entry.artifact_sha256),
                        auth_header: None,
                        use_proxy,
                        proxy_url,
                        allow_overwrite: true,
                    })
                    .await
                {
                    Ok(_) => {
                        installed_via = "external_registry";
                        installed_external = true;
                    }
                    Err(err) => {
                        tracing::info!(
                            plugin_id = %plugin_id,
                            error = %err,
                            "remote Hexgate vfs.v1 package unavailable for current host; activating embedded catalog fallback"
                        );
                    }
                }
            }
        }
    }

    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();
    next.plugins.mark_plugin_installed(&plugin_id);
    if let Err(e) = state.persist_config(None, next.clone()) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.after_config_saved(&old_cfg, &next).await;
    if installed_external {
        let _ = state.sync_runtime_from_config();
    }
    state.emit_topic_event(
        "plugins",
        json!({
            "scope": "plugin_packages",
            "plugin_id": plugin_id,
            "action": "installed",
        }),
    );

    let (configured_count, active_count) = next.count_plugin_configurations(&plugin_id);
    let enabled = !next.plugins.is_plugin_disabled(&plugin_id) && active_count > 0;
    api_ok(json!({
        "ok": true,
        "id": plugin_id,
        "installed": true,
        "installed_via": installed_via,
        "enabled": enabled,
        "configured": configured_count > 0,
        "instance_count": configured_count,
        "active_instance_count": active_count,
    }))
}

async fn set_plugin_package_enabled(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SetPackageEnabledBody>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }

    let has_ext = state.plugin_host.is_known_external_plugin(&plugin_id)
        || state
            .plugin_installer
            .list_installed_records()
            .contains_key(&plugin_id);
    if !has_ext && find_builtin_manifest(&plugin_id).is_none() {
        return api_err(StatusCode::NOT_FOUND, format!("未找到插件: {plugin_id}"));
    }

    let old_cfg = state.config.read().clone();
    let mut next = old_cfg.clone();

    if state.is_embedded_in_lux() && !next.is_plugin_installed_in_embedded(&plugin_id, has_ext) {
        return api_err(StatusCode::BAD_REQUEST, "请先安装该插件后再调整启用状态");
    }

    if body.enabled {
        let (configured_count, active_count) = next.count_plugin_configurations(&plugin_id);
        if configured_count == 0 {
            return api_err(
                StatusCode::BAD_REQUEST,
                "请先点击「配置」添加至少一个有效实例后再启用该插件",
            );
        }
        if active_count == 0 {
            if plugin_id == "115" {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    "请先在 115 号池中启用至少一个有效账号后再启用该插件",
                );
            }
            for inst in &mut next.plugins.instances {
                if normalize_plugin_type(&inst.plugin_type) == plugin_id {
                    inst.enabled = true;
                }
            }
        }
        next.plugins.set_plugin_disabled(&plugin_id, false);
    } else {
        next.plugins.set_plugin_disabled(&plugin_id, true);
    }

    if let Err(e) = state.persist_config(None, next.clone()) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.after_config_saved(&old_cfg, &next).await;
    state.emit_topic_event(
        "plugins",
        json!({
            "scope": "plugin_packages",
            "plugin_id": plugin_id,
            "action": if body.enabled { "enabled" } else { "disabled" },
        }),
    );

    let (configured_count, active_count) = next.count_plugin_configurations(&plugin_id);
    let enabled = !next.plugins.is_plugin_disabled(&plugin_id) && active_count > 0;
    api_ok(json!({
        "ok": true,
        "id": plugin_id,
        "enabled": enabled,
        "configured": configured_count > 0,
        "instance_count": configured_count,
        "active_instance_count": active_count,
    }))
}

#[derive(Deserialize, Default)]
struct UninstallPackageQuery {
    #[serde(default)]
    delete_instances: String,
    #[serde(default)]
    delete_state: String,
}

async fn uninstall_package(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<UninstallPackageQuery>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }
    let delete_instances = parse_loose_bool(&q.delete_instances);
    let delete_state = parse_loose_bool(&q.delete_state);

    let has_external_pkg = state.plugin_host.is_known_external_plugin(&plugin_id)
        || state
            .plugin_installer
            .list_installed_records()
            .contains_key(&plugin_id);

    if state.is_embedded_in_lux() && !has_external_pkg {
        if is_embedded_core_builtin(&plugin_id) {
            return api_err(
                StatusCode::BAD_REQUEST,
                "核心内置插件不支持卸载，可点击开关停用",
            );
        }
        if find_builtin_manifest(&plugin_id).is_none() {
            return api_err(StatusCode::NOT_FOUND, format!("未找到插件: {plugin_id}"));
        }

        let old_cfg = state.config.read().clone();
        let mut next = old_cfg.clone();
        next.plugins.mark_plugin_uninstalled(&plugin_id);

        let mut deleted_instance_count = 0usize;
        if delete_instances {
            let mut removed_ids: Vec<String> = Vec::new();
            next.plugins.instances.retain(|inst| {
                if normalize_plugin_type(&inst.plugin_type) == plugin_id {
                    removed_ids.push(inst.id.clone());
                    false
                } else {
                    true
                }
            });
            deleted_instance_count = removed_ids.len();
            if deleted_instance_count > 0 {
                next.subscription
                    .source_order
                    .retain(|sid| !removed_ids.iter().any(|r| r.eq_ignore_ascii_case(sid)));
            }
        }

        if let Err(e) = state.persist_config(None, next.clone()) {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        state.after_config_saved(&old_cfg, &next).await;
        state.emit_topic_event(
            "plugins",
            json!({
                "scope": "plugin_packages",
                "plugin_id": plugin_id,
                "action": "uninstalled",
            }),
        );
        return api_ok(json!({
            "ok": true,
            "deleted_id": plugin_id,
            "fallback_builtin": false,
            "removed_state": false,
            "deleted_instance_count": deleted_instance_count,
        }));
    }

    let res = match state
        .plugin_installer
        .uninstall_plugin(&plugin_id, delete_state)
        .await
    {
        Ok(r) => r,
        Err(e) => return map_hex_error_response(e),
    };

    let mut deleted_instance_count = 0usize;
    let should_mark_uninstalled = state.is_embedded_in_lux() && !res.fallback_builtin;
    if delete_instances || should_mark_uninstalled {
        let old_cfg = state.config.read().clone();
        let mut next = old_cfg.clone();
        if should_mark_uninstalled {
            next.plugins.mark_plugin_uninstalled(&plugin_id);
        }
        if delete_instances {
            let mut removed_ids: Vec<String> = Vec::new();
            next.plugins.instances.retain(|inst| {
                if normalize_plugin_type(&inst.plugin_type) == plugin_id {
                    removed_ids.push(inst.id.clone());
                    false
                } else {
                    true
                }
            });
            deleted_instance_count = removed_ids.len();
            if deleted_instance_count > 0 {
                next.subscription
                    .source_order
                    .retain(|sid| !removed_ids.iter().any(|r| r.eq_ignore_ascii_case(sid)));
            }
        }
        if (deleted_instance_count > 0 || should_mark_uninstalled)
            && state.save_config(next.clone()).is_ok()
        {
            state.after_config_saved(&old_cfg, &next).await;
        }
    }

    let _ = state.sync_runtime_from_config();
    state.emit_topic_event(
        "plugins",
        json!({
            "scope": "plugin_packages",
            "plugin_id": plugin_id,
            "action": "uninstalled",
        }),
    );

    api_ok(json!({
        "ok": res.ok,
        "deleted_id": res.deleted_id,
        "fallback_builtin": res.fallback_builtin,
        "removed_state": res.removed_state,
        "deleted_instance_count": deleted_instance_count,
    }))
}

async fn get_ui_bridge(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let host_info = state.plugin_installer.host_info();
    let mode = if host_info.install_enabled {
        "hybrid_uds"
    } else {
        "builtin_static"
    };
    let ids: Vec<Value> = merged_plugin_catalog(&state)
        .into_iter()
        .filter_map(|p| p.get("id").cloned())
        .collect();
    let payload = json!({
        "mode": mode,
        "supported": true,
        "embedded_plugins": ids,
        "version": env!("CARGO_PKG_VERSION"),
    });
    api_ok(json!({ "data": payload, "mode": mode, "supported": true }))
}

#[derive(Deserialize, Default)]
struct IssueUiTicketReq {
    #[serde(default)]
    instance_id: String,
}

fn hash_ui_ticket(raw: &str) -> String {
    let digest = Sha256::digest(raw.trim().as_bytes());
    hex::encode(digest)
}

fn prune_expired_ui_tickets() {
    let now = Instant::now();
    PLUGIN_UI_TICKETS.retain(|_, v| v.expires_at > now);
}

fn manifest_has_ui_entry(manifest: &Value) -> Option<(Value, String)> {
    let ui_entry = manifest.get("ui_entry").filter(|v| v.is_object())?;
    let explicit_enabled = ui_entry.get("enabled").and_then(Value::as_bool);
    if explicit_enabled == Some(false) {
        return None;
    }
    let raw_entry = ui_entry
        .get("entry_path")
        .or_else(|| ui_entry.get("entry"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_entry.is_empty() {
        if explicit_enabled == Some(true) {
            return Some((ui_entry.clone(), "index.html".to_owned()));
        }
        return None;
    }
    Some((ui_entry.clone(), raw_entry.to_owned()))
}

async fn issue_ui_ticket(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<IssueUiTicketReq>>,
) -> Response {
    let plugin_id = normalize_plugin_type(&id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }
    let mut manifest_opt = state
        .plugin_host
        .get_running_plugin(&plugin_id)
        .map(|s| s.manifest);
    if manifest_opt.is_none() && state.plugin_host.is_known_external_plugin(&plugin_id) {
        let _ = state.plugin_host.ensure_client(&plugin_id).await;
        manifest_opt = state
            .plugin_host
            .get_running_plugin(&plugin_id)
            .map(|s| s.manifest);
    }
    let manifest_opt = manifest_opt.or_else(|| find_builtin_manifest(&plugin_id));
    let Some(manifest) = manifest_opt else {
        return api_err(StatusCode::NOT_FOUND, format!("未找到插件: {plugin_id}"));
    };
    let Some((ui_entry, raw_entry_path)) = manifest_has_ui_entry(&manifest) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("插件 {plugin_id} 未启用自定义 UI 入口"),
        );
    };
    let entry_path = match sanitize_ui_asset_path(&raw_entry_path) {
        Ok(p) => p,
        Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
    };
    let req = body.map(|b| b.0).unwrap_or_default();

    prune_expired_ui_tickets();
    if PLUGIN_UI_TICKETS.len() >= MAX_ACTIVE_UI_TICKETS {
        let oldest = PLUGIN_UI_TICKETS
            .iter()
            .min_by_key(|e| e.value().created_at)
            .map(|e| e.key().clone());
        if let Some(k) = oldest {
            PLUGIN_UI_TICKETS.remove(&k);
        }
    }

    let mut raw_bytes = [0u8; 32];
    OsRng.fill_bytes(&mut raw_bytes);
    let raw_ticket = hex::encode(raw_bytes);
    let now = Instant::now();
    let expires_at_dt =
        Utc::now() + chrono::Duration::seconds(PLUGIN_UI_TICKET_TTL.as_secs() as i64);

    PLUGIN_UI_TICKETS.insert(
        hash_ui_ticket(&raw_ticket),
        PluginUiTicketEntry {
            plugin_id: plugin_id.clone(),
            entry_path: entry_path.clone(),
            created_at: now,
            expires_at: now + PLUGIN_UI_TICKET_TTL,
        },
    );

    let mode = if state.plugin_installer.host_info().install_enabled {
        "hybrid_uds"
    } else {
        "builtin_static"
    };
    let entry_url = format!("/api/plugins/{plugin_id}/ui-assets/{entry_path}?ticket={raw_ticket}");
    let mut resp = api_ok(json!({
        "ticket": raw_ticket,
        "plugin_id": plugin_id,
        "instance_id": req.instance_id.trim(),
        "entry_path": entry_path,
        "entry_url": entry_url,
        "ttl_seconds": PLUGIN_UI_TICKET_TTL.as_secs(),
        "expires_in": PLUGIN_UI_TICKET_TTL.as_secs(),
        "expires_at": expires_at_dt.to_rfc3339(),
        "ui_entry": ui_entry,
        "mode": mode,
    }));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    resp
}

#[derive(Deserialize, Default)]
struct UiAssetQuery {
    #[serde(default)]
    ticket: String,
}

fn sanitize_ui_asset_path(raw: &str) -> Result<String, &'static str> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err("invalid asset path: forbidden control or separator character");
    }
    let raw_lower = raw.to_ascii_lowercase();
    if raw_lower.contains("%00") || raw_lower.contains("%5c") || raw_lower.contains("..") {
        return Err("invalid asset path: path traversal is forbidden");
    }
    let decoded =
        urlencoding::decode(raw).map_err(|_| "invalid asset path: malformed percent encoding")?;
    if decoded.contains('\0') || decoded.contains('\\') || decoded.contains("..") {
        return Err("invalid asset path: path traversal is forbidden");
    }
    let trimmed = decoded.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok("index.html".to_owned());
    }
    if trimmed.contains(':') {
        return Err("invalid asset path: scheme or drive prefix is forbidden");
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("invalid asset path: path traversal is forbidden");
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok("index.html".to_owned())
    } else {
        Ok(parts.join("/"))
    }
}

fn mime_for_ui_asset(path: &str) -> &'static str {
    let low = path.to_ascii_lowercase();
    if low.ends_with(".html") || low.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if low.ends_with(".js") || low.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if low.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if low.ends_with(".svg") {
        "image/svg+xml"
    } else if low.ends_with(".json") {
        "application/json; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

const SANDBOX_COMMON_CSS: &str = r###":root {
  --bg: var(--color-background, #0f172a);
  --fg: var(--color-foreground, #e2e8f0);
  --card: var(--color-card, #1e293b);
  --muted: var(--color-muted, rgba(148,163,184,0.14));
  --muted-fg: var(--color-muted-foreground, #94a3b8);
  --border: var(--color-border, rgba(148,163,184,0.24));
  --primary: var(--color-primary, #6366f1);
  --primary-fg: var(--color-primary-foreground, #ffffff);
  --success: #10b981;
  --danger: #ef4444;
}
* { box-sizing: border-box; }
html, body {
  margin: 0; padding: 0; height: 100%;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  background: var(--bg); color: var(--fg); font-size: 13px; line-height: 1.5;
}
body { display: flex; flex-direction: column; }
.header { padding: 14px 16px; border-bottom: 1px solid var(--border); background: var(--card); display: flex; align-items: center; justify-content: space-between; gap: 10px; }
.title { font-size: 15px; font-weight: 600; margin: 0; }
.sub { font-size: 12px; color: var(--muted-fg); margin: 2px 0 0; }
.main { flex: 1; overflow-y: auto; padding: 16px; display: flex; flex-direction: column; gap: 12px; }
.card { border: 1px solid var(--border); border-radius: 12px; background: var(--card); padding: 14px; }
.row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.btn { height: 30px; padding: 0 12px; border-radius: 8px; border: 1px solid var(--border); background: transparent; color: var(--fg); cursor: pointer; font-size: 12px; font-weight: 500; }
.btn-primary { background: var(--primary); color: var(--primary-fg); border-color: transparent; }
.btn:disabled { opacity: 0.5; cursor: not-allowed; }
.input { height: 30px; padding: 0 10px; border-radius: 8px; border: 1px solid var(--border); background: var(--bg); color: var(--fg); font-size: 12px; min-width: 180px; }
.badge { display: inline-flex; align-items: center; padding: 2px 8px; border-radius: 999px; font-size: 11px; border: 1px solid var(--border); background: var(--muted); }
.badge-ok { color: var(--success); border-color: rgba(16,185,129,0.4); }
.badge-err { color: var(--danger); border-color: rgba(239,68,68,0.4); }
pre { margin: 8px 0 0; padding: 10px; border-radius: 8px; background: var(--bg); border: 1px solid var(--border); overflow-x: auto; font-size: 11.5px; max-height: 260px; }
"###;

const SANDBOX_ICON_SVG: &str = r###"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48" fill="none"><rect width="48" height="48" rx="12" fill="#6366f1"/><path d="M16 18h16v4H16zm0 8h10v4H16z" fill="#fff"/></svg>"###;

const DIAN115_SANDBOX_HTML: &str = include_str!("dian115_ui.html");

const DIAN115_SANDBOX_JS: &str = r###"(() => {
  const CHANNEL = "hexgate-plugin-bridge";
  const pending = new Map();
  let seq = 0;

  function applyTheme(theme) {
    if (!theme || typeof theme !== "object") return;
    const root = document.documentElement;
    if (theme.mode === "light") {
      root.style.setProperty("--bg", "#f8fafc");
      root.style.setProperty("--fg", "#0f172a");
      root.style.setProperty("--card", "#ffffff");
    }
  }

  function callHost(type, payload) {
    return new Promise((resolve, reject) => {
      const id = "req_" + (++seq);
      pending.set(id, { resolve, reject });
      window.parent.postMessage({ channel: CHANNEL, type, id, payload }, "*");
      setTimeout(() => {
        if (pending.has(id)) {
          pending.delete(id);
          reject(new Error("Host bridge timeout"));
        }
      }, 30000);
    });
  }

  window.addEventListener("message", (ev) => {
    const msg = ev.data;
    if (!msg || typeof msg !== "object" || msg.channel !== CHANNEL) return;
    if (msg.type === "theme") { applyTheme(msg.payload); return; }
    if (msg.type === "init") {
      applyTheme(msg.payload && msg.payload.theme);
      const bar = document.getElementById("status-bar");
      if (bar) bar.innerHTML = '<span class="badge badge-ok">沙箱 Bridge 已就绪</span>';
      return;
    }
    if (msg.type === "response" && msg.id && pending.has(msg.id)) {
      const h = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.payload && msg.payload.ok) h.resolve(msg.payload.data);
      else h.reject(new Error((msg.payload && msg.payload.error) || "请求失败"));
    }
  });

  async function runAction(action, params) {
    const out = document.getElementById("output");
    const meta = document.getElementById("meta-label");
    if (meta) meta.textContent = "执行动作: " + action;
    if (out) out.textContent = "执行中...";
    try {
      const res = await callHost("action", { action, params: params || {} });
      if (out) out.textContent = JSON.stringify(res, null, 2);
    } catch (err) {
      if (out) out.textContent = "错误: " + (err && err.message ? err.message : String(err));
    }
  }

  const qVal = () => (document.getElementById("q-input")?.value || "").trim();
  document.getElementById("btn-account")?.addEventListener("click", () => runAction("account_info"));
  document.getElementById("btn-signin")?.addEventListener("click", () => runAction("daily_signin"));
  document.getElementById("btn-entitlements")?.addEventListener("click", () => runAction("entitlements"));
  document.getElementById("btn-bigpkg")?.addEventListener("click", () => runAction("list_big_packages", { keyword: qVal() }));
  document.getElementById("btn-collections")?.addEventListener("click", () => runAction("list_collections", { keyword: qVal() }));
  document.getElementById("btn-clear-cache")?.addEventListener("click", () => runAction("clear_unlock_cache"));

  callHost("ready", {}).catch(() => {});
})();"###;

const GENERIC_SANDBOX_JS: &str = r###"(() => {
  const CHANNEL = "hexgate-plugin-bridge";
  const pending = new Map();
  let seq = 0;

  function callHost(type, payload) {
    return new Promise((resolve, reject) => {
      const id = "req_" + (++seq);
      pending.set(id, { resolve, reject });
      window.parent.postMessage({ channel: CHANNEL, type, id, payload }, "*");
      setTimeout(() => {
        if (pending.has(id)) {
          pending.delete(id);
          reject(new Error("Host bridge timeout"));
        }
      }, 30000);
    });
  }

  window.addEventListener("message", (ev) => {
    const msg = ev.data;
    if (!msg || typeof msg !== "object" || msg.channel !== CHANNEL) return;
    if (msg.type === "init") {
      const st = document.getElementById("bridge-state");
      if (st) st.textContent = "已连接 (" + ((msg.payload && msg.payload.plugin_id) || "") + ")";
      return;
    }
    if (msg.type === "response" && msg.id && pending.has(msg.id)) {
      const h = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.payload && msg.payload.ok) h.resolve(msg.payload.data);
      else h.reject(new Error((msg.payload && msg.payload.error) || "请求失败"));
    }
  });

  document.getElementById("btn-load-cfg")?.addEventListener("click", async () => {
    const out = document.getElementById("inspector-output");
    try {
      const res = await callHost("get_config", {});
      if (out) out.textContent = JSON.stringify(res, null, 2);
    } catch (err) {
      if (out) out.textContent = "错误: " + (err && err.message ? err.message : String(err));
    }
  });

  document.querySelectorAll("[data-action]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const action = btn.getAttribute("data-action");
      const out = document.getElementById("inspector-output");
      if (out) out.textContent = "执行中: " + action + "...";
      try {
        const res = await callHost("action", { action, params: {} });
        if (out) out.textContent = JSON.stringify(res, null, 2);
      } catch (err) {
        if (out) out.textContent = "错误: " + (err && err.message ? err.message : String(err));
      }
    });
  });

  callHost("ready", {}).catch(() => {});
})();"###;

fn render_generic_plugin_sandbox_html(manifest: &Value) -> String {
    let id = manifest
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("plugin");
    let display = manifest
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or(id);
    let desc = manifest
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    let mut action_btns = String::new();
    if let Some(actions) = manifest.get("actions").and_then(Value::as_array) {
        for act in actions {
            let aid = act.get("id").and_then(Value::as_str).unwrap_or("");
            let title = act.get("title").and_then(Value::as_str).unwrap_or(aid);
            if !aid.is_empty() {
                action_btns.push_str(&format!(
                    r#"<button class="btn" data-action="{}">{}</button>"#,
                    escape_html(aid),
                    escape_html(title)
                ));
            }
        }
    }
    let manifest_pretty =
        escape_html(&serde_json::to_string_pretty(manifest).unwrap_or_else(|_| "{}".into()));
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>{esc_display} - Hexgate 内置插件控制台</title>
<style>
{inline_css}
</style>
</head>
<body>
  <header class="header">
    <div>
      <h1 class="title">{esc_display} <span class="badge">v{esc_ver}</span></h1>
      <p class="sub">{esc_desc}</p>
    </div>
    <div class="row">
      <span id="bridge-state" class="badge badge-ok">builtin_static</span>
      <button id="btn-load-cfg" class="btn btn-primary">读取实例配置</button>
    </div>
  </header>
  <main class="main">
    <section class="card">
      <strong>可用内置动作</strong>
      <div class="row" style="margin-top:8px;">{action_btns}</div>
      <pre id="inspector-output">点击上方动作或「读取实例配置」通过安全沙箱 Bridge 检查状态。</pre>
    </section>
    <section class="card">
      <strong>插件 Manifest ({esc_id})</strong>
      <pre>{manifest_pretty}</pre>
    </section>
  </main>
  <script>
{inline_js}
  </script>
</body>
</html>"#,
        esc_id = escape_html(id),
        esc_display = escape_html(display),
        esc_desc = escape_html(desc),
        esc_ver = escape_html(version),
        inline_css = SANDBOX_COMMON_CSS,
        inline_js = GENERIC_SANDBOX_JS,
    )
}

fn build_sandbox_bytes_response(content_type: &str, body: Vec<u8>) -> Response {
    let mut resp = (StatusCode::OK, body).into_response();
    let headers = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        headers.insert(CONTENT_TYPE, ct);
    } else {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PLUGIN_SANDBOX_CSP),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

fn ui_asset_unauthorized(msg: &str) -> Response {
    let mut resp = api_err(StatusCode::UNAUTHORIZED, msg);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn serve_plugin_ui_asset_inner(
    state: &AppState,
    id: &str,
    raw_filepath: &str,
    ticket: &str,
) -> Response {
    let plugin_id = normalize_plugin_type(id);
    if plugin_id.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 不能为空");
    }

    // Strict ticket-only authentication gate (aligned with Go plugin_ui.go):
    // Main-site Admin Bearer JWTs are intentionally NOT accepted here; access requires a
    // valid, non-expired, single-use `?ticket=` scoped to `plugin_id`.
    let raw_ticket = ticket.trim();
    if raw_ticket.is_empty() {
        return ui_asset_unauthorized("缺少一次性 UI 票据");
    }
    prune_expired_ui_tickets();
    let hashed = hash_ui_ticket(raw_ticket);
    let now = Instant::now();
    let Some(ticket_entry) = PLUGIN_UI_TICKETS
        .remove_if(&hashed, |_, entry| {
            entry.plugin_id == plugin_id && entry.expires_at > now
        })
        .map(|(_, entry)| entry)
    else {
        let reason = PLUGIN_UI_TICKETS
            .get(&hashed)
            .map(|entry| (entry.plugin_id.clone(), entry.expires_at));
        return match reason {
            None => ui_asset_unauthorized("UI 票据无效或已使用"),
            Some((pid, _)) if pid != plugin_id => ui_asset_unauthorized("UI 票据与目标插件不匹配"),
            Some(_) => {
                PLUGIN_UI_TICKETS.remove(&hashed);
                ui_asset_unauthorized("UI 票据已过期")
            }
        };
    };

    let effective_raw = if raw_filepath.trim().trim_start_matches('/').is_empty() {
        let ticket_entry_path = ticket_entry.entry_path.trim().trim_start_matches('/');
        if ticket_entry_path.is_empty() {
            "index.html"
        } else {
            ticket_entry_path
        }
    } else {
        raw_filepath
    };
    let clean_path = match sanitize_ui_asset_path(effective_raw) {
        Ok(p) => p,
        Err(msg) => return api_err(StatusCode::BAD_REQUEST, msg),
    };

    // 1. Prefer external UDS plugin UI assets (UDS /v1/ui-assets/* + static_dir fallback)
    match state
        .plugin_host
        .fetch_ui_asset(&plugin_id, &clean_path)
        .await
    {
        Ok(Some((bytes, content_type))) => {
            let ct = if content_type.trim().is_empty() {
                mime_for_ui_asset(&clean_path).to_owned()
            } else {
                content_type
            };
            return build_sandbox_bytes_response(&ct, bytes);
        }
        Ok(None) => {}
        Err(e) => return map_hex_error_response(e),
    }

    // 2. Fallback to built-in embedded UI assets
    let Some(manifest) = find_builtin_manifest(&plugin_id) else {
        return api_err(
            StatusCode::NOT_FOUND,
            format!("未找到内置插件: {plugin_id}"),
        );
    };

    let mime = mime_for_ui_asset(&clean_path);
    let body = match clean_path.as_str() {
        "index.html" => {
            if plugin_id == "dian115" {
                DIAN115_SANDBOX_HTML.to_owned()
            } else {
                render_generic_plugin_sandbox_html(&manifest)
            }
        }
        "app.js" => {
            if plugin_id == "dian115" {
                DIAN115_SANDBOX_JS.to_owned()
            } else {
                GENERIC_SANDBOX_JS.to_owned()
            }
        }
        "style.css" => SANDBOX_COMMON_CSS.to_owned(),
        "icon.svg" => SANDBOX_ICON_SVG.to_owned(),
        "manifest.json" => serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".into()),
        _ => {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("ui asset not found: {clean_path}"),
            );
        }
    };

    build_sandbox_bytes_response(mime, body.into_bytes())
}

async fn serve_ui_asset_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<UiAssetQuery>,
) -> Response {
    serve_plugin_ui_asset_inner(&state, &id, "", &q.ticket).await
}

async fn serve_ui_asset(
    State(state): State<AppState>,
    Path((id, filepath)): Path<(String, String)>,
    Query(q): Query<UiAssetQuery>,
) -> Response {
    serve_plugin_ui_asset_inner(&state, &id, &filepath, &q.ticket).await
}

async fn serve_third_party_plugin_asset_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<UiAssetQuery>,
) -> Response {
    serve_plugin_ui_asset_inner(&state, &id, "", &q.ticket).await
}

async fn serve_third_party_plugin_asset(
    State(state): State<AppState>,
    Path((id, filepath)): Path<(String, String)>,
    Query(q): Query<UiAssetQuery>,
) -> Response {
    serve_plugin_ui_asset_inner(&state, &id, &filepath, &q.ticket).await
}

fn find_plugin_instance_index(
    cfg: &HexgateConfig,
    plugin_id: &str,
    instance_id: &str,
) -> Option<usize> {
    let norm = normalize_plugin_type(plugin_id);
    let iid = instance_id.trim();
    if norm.is_empty() || iid.is_empty() {
        return None;
    }
    cfg.plugins
        .instances
        .iter()
        .position(|i| i.id == iid && normalize_plugin_type(&i.plugin_type) == norm)
        .or_else(|| cfg.plugins.instances.iter().position(|i| i.id == iid))
        .or_else(|| {
            cfg.plugins.instances.iter().position(|i| {
                normalize_plugin_type(&i.plugin_type) == norm && i.name.eq_ignore_ascii_case(iid)
            })
        })
}

fn manifest_declares_secret_key(manifest: &Value, clean_lower: &str) -> bool {
    let field_is_secret_match = |f: &Value| {
        let fkey = f
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_sec = f.get("secret").and_then(Value::as_bool).unwrap_or(false)
            || f.get("type").and_then(Value::as_str) == Some("password");
        is_sec && fkey == clean_lower
    };

    if let Some(fields) = manifest
        .pointer("/config_schema/fields")
        .and_then(Value::as_array)
        && fields.iter().any(field_is_secret_match)
    {
        return true;
    }
    if let Some(sections) = manifest
        .pointer("/settings_schema/sections")
        .and_then(Value::as_array)
    {
        for sec in sections {
            if let Some(fields) = sec.get("fields").and_then(Value::as_array)
                && fields.iter().any(field_is_secret_match)
            {
                return true;
            }
        }
    }
    false
}

fn is_ui_config_secret_key(state: &AppState, key: &str, plugin_id: &str) -> bool {
    let clean = key
        .trim()
        .strip_prefix("extra.")
        .unwrap_or(key.trim())
        .to_ascii_lowercase();
    if clean.is_empty() || clean == "token_obtained_at" || clean == "expires_in" {
        return false;
    }
    if matches!(
        clean.as_str(),
        "password"
            | "token"
            | "passkey"
            | "api_key"
            | "apikey"
            | "api_hash"
            | "secret"
            | "client_secret"
            | "cookie"
            | "cookies"
            | "access_token"
            | "refresh_token"
            | "turnstile_solver_key"
            | "accounts"
            | "accounts_text"
            | "authorization"
            | "pwd"
    ) || clean.contains("secret")
        || clean.contains("password")
        || clean.contains("passwd")
        || clean.contains("passkey")
        || clean.contains("token")
        || clean.contains("sendkey")
        || clean.contains("send_key")
        || clean.contains("api_key")
        || clean.contains("apikey")
        || clean.contains("api_hash")
        || clean.contains("private_key")
        || clean.contains("access_key")
        || clean.contains("signing_key")
        || clean.ends_with("_cookie")
        || clean.ends_with("_cookies")
    {
        return true;
    }
    let norm = normalize_plugin_type(plugin_id);
    if let Some(ext) = state.plugin_host.get_known_external_plugin(&norm)
        && manifest_declares_secret_key(&ext.manifest, &clean)
    {
        return true;
    }
    if let Some(manifest) = find_builtin_manifest(&norm)
        && manifest_declares_secret_key(&manifest, &clean)
    {
        return true;
    }
    false
}

fn mask_plugin_instance_with_bullets(
    state: &AppState,
    raw_inst: &PluginInstanceConfig,
    mut masked_inst: PluginInstanceConfig,
) -> PluginInstanceConfig {
    let norm = normalize_plugin_type(&raw_inst.plugin_type);
    if !raw_inst.password.trim().is_empty() || is_secret_mask_sentinel(&masked_inst.password) {
        masked_inst.password = BULLET_SECRET_SENTINEL.to_owned();
    }
    if !raw_inst.token.trim().is_empty() || is_secret_mask_sentinel(&masked_inst.token) {
        masked_inst.token = BULLET_SECRET_SENTINEL.to_owned();
    }
    for (k, v) in &raw_inst.extra {
        if is_ui_config_secret_key(state, k, &norm) {
            if yaml_value_is_non_empty(v) {
                masked_inst.extra.insert(
                    k.clone(),
                    serde_yaml_ng::Value::String(BULLET_SECRET_SENTINEL.to_owned()),
                );
            } else {
                masked_inst
                    .extra
                    .insert(k.clone(), serde_yaml_ng::Value::String(String::new()));
            }
        }
    }
    for v in masked_inst.extra.values_mut() {
        if v.as_str().is_some_and(is_secret_mask_sentinel) {
            *v = serde_yaml_ng::Value::String(BULLET_SECRET_SENTINEL.to_owned());
        }
    }
    for v in masked_inst.unknown_fields.values_mut() {
        if v.as_str().is_some_and(is_secret_mask_sentinel) {
            *v = serde_yaml_ng::Value::String(BULLET_SECRET_SENTINEL.to_owned());
        }
    }
    masked_inst
}

fn yaml_value_is_non_empty(v: &serde_yaml_ng::Value) -> bool {
    match v {
        serde_yaml_ng::Value::Null => false,
        serde_yaml_ng::Value::String(s) => !s.trim().is_empty(),
        serde_yaml_ng::Value::Sequence(seq) => !seq.is_empty(),
        serde_yaml_ng::Value::Mapping(m) => !m.is_empty(),
        _ => !yaml_scalar_to_string(v).trim().is_empty(),
    }
}

fn mask_plugin_instance_for_ui(
    state: &AppState,
    cfg: &HexgateConfig,
    idx: usize,
    plugin_id: &str,
) -> (Value, Vec<String>) {
    let raw_inst = &cfg.plugins.instances[idx];
    let mut masked_inst = cfg.masked_for_api().plugins.instances[idx].clone();
    let mut secret_fields_set = Vec::new();

    if !raw_inst.password.trim().is_empty() {
        masked_inst.password = PLUGIN_SECRET_MASK.into();
        secret_fields_set.push("password".into());
    }
    if !raw_inst.token.trim().is_empty() {
        masked_inst.token = PLUGIN_SECRET_MASK.into();
        secret_fields_set.push("token".into());
    }
    for (k, v) in &raw_inst.extra {
        if is_ui_config_secret_key(state, k, plugin_id) {
            if yaml_value_is_non_empty(v) {
                masked_inst.extra.insert(
                    k.clone(),
                    serde_yaml_ng::Value::String(PLUGIN_SECRET_MASK.into()),
                );
                secret_fields_set.push(k.clone());
            } else {
                masked_inst
                    .extra
                    .insert(k.clone(), serde_yaml_ng::Value::String(String::new()));
            }
        }
    }
    // Normalize any star-masked values produced by `masked_for_api()` to canonical 8-bullet sentinel
    for (k, v) in masked_inst.extra.iter_mut() {
        if v.as_str().is_some_and(|s| s.trim() == "********") {
            *v = serde_yaml_ng::Value::String(PLUGIN_SECRET_MASK.into());
            if !secret_fields_set.iter().any(|existing| existing == k) {
                secret_fields_set.push(k.clone());
            }
        }
    }

    let masked_val = serde_json::to_value(&masked_inst).unwrap_or_else(|_| json!({}));
    (masked_val, secret_fields_set)
}

fn is_forbidden_ui_bridge_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "enabled" | "host_policy" | "permissions" | "category" | "type" | "plugin_type" | "id"
    )
}

async fn get_instance_ui_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, instance_id)): Path<(String, String)>,
) -> Response {
    let norm = normalize_plugin_type(&plugin_id);
    let iid = instance_id.trim();
    if norm.is_empty() || iid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 和实例 ID 不能为空");
    }

    let cfg = state.config.read().clone();
    let Some(idx) = find_plugin_instance_index(&cfg, &norm, iid) else {
        return api_err(StatusCode::NOT_FOUND, format!("未找到插件实例: {iid}"));
    };

    let (masked, secret_fields_set) = mask_plugin_instance_for_ui(&state, &cfg, idx, &norm);
    let mut resp = api_ok(json!({
        "config": masked,
        "data": masked,
        "secret_fields_set": secret_fields_set,
    }));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    resp
}

async fn patch_instance_ui_config(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path((plugin_id, instance_id)): Path<(String, String)>,
    Json(patch): Json<Value>,
) -> Response {
    let norm = normalize_plugin_type(&plugin_id);
    let iid = instance_id.trim();
    if norm.is_empty() || iid.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "插件 ID 和实例 ID 不能为空");
    }

    let Some(obj) = patch.as_object() else {
        return api_err(StatusCode::BAD_REQUEST, "请求体必须是 JSON 对象");
    };

    for k in obj.keys() {
        if is_forbidden_ui_bridge_key(k) {
            return api_err(
                StatusCode::FORBIDDEN,
                format!(
                    "插件 UI Bridge 禁止修改受保护字段 \"{k}\"（enabled/权限策略/实例标识仅限宿主管理）"
                ),
            );
        }
    }
    if let Some(extra_obj) = obj.get("extra").and_then(Value::as_object) {
        for k in extra_obj.keys() {
            if is_forbidden_ui_bridge_key(k) {
                return api_err(
                    StatusCode::FORBIDDEN,
                    format!("插件 UI Bridge 禁止通过 extra 修改受保护字段 \"{k}\""),
                );
            }
        }
    }

    let old_cfg = state.config.read().clone();
    let Some(idx) = find_plugin_instance_index(&old_cfg, &norm, iid) else {
        return api_err(StatusCode::NOT_FOUND, format!("未找到插件实例: {iid}"));
    };

    let mut next = old_cfg.clone();
    {
        let target = &mut next.plugins.instances[idx];
        if let Some(v) = obj.get("name").and_then(Value::as_str) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                target.name = trimmed.to_owned();
            }
        }
        if let Some(v) = obj.get("base_url").and_then(Value::as_str) {
            target.base_url = v.trim().to_owned();
        }
        if let Some(v) = obj.get("root_path").and_then(Value::as_str) {
            target.root_path = v.trim().to_owned();
        }
        if let Some(v) = obj.get("username").and_then(Value::as_str) {
            target.username = v.trim().to_owned();
        }
        if let Some(v) = obj.get("stream_mode").and_then(Value::as_str) {
            target.stream_mode = v.trim().to_owned();
        }
        if let Some(v) = obj.get("insecure_tls").and_then(Value::as_bool) {
            target.insecure_tls = v;
        }
        if let Some(v) = obj.get("use_proxy").and_then(Value::as_bool) {
            target.use_proxy = v;
        }
        if let Some(v) = obj.get("password").and_then(Value::as_str) {
            if v == "__CLEAR__" {
                target.password.clear();
            } else if !v.is_empty() && !is_secret_mask_sentinel(v) {
                target.password = v.to_owned();
            }
        }
        if let Some(v) = obj.get("token").and_then(Value::as_str) {
            if v == "__CLEAR__" {
                target.token.clear();
            } else if !v.is_empty() && !is_secret_mask_sentinel(v) {
                target.token = v.to_owned();
            }
        }
        if let Some(extra_obj) = obj.get("extra").and_then(Value::as_object) {
            for (k, v) in extra_obj {
                if is_ui_config_secret_key(&state, k, &norm) {
                    if let Some(s) = v.as_str() {
                        if s == "__CLEAR__" {
                            target.extra.remove(k);
                            continue;
                        }
                        if s.is_empty() || is_secret_mask_sentinel(s) {
                            continue;
                        }
                    } else if v.is_null() {
                        continue;
                    }
                }
                if v.is_null() {
                    target.extra.remove(k);
                } else if let Ok(yv) = serde_yaml_ng::to_value(v) {
                    target.extra.insert(k.clone(), yv);
                }
            }
        }
    }

    if let Err(e) = state.persist_config(None, next.clone()) {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    state.after_config_saved(&old_cfg, &next).await;

    let updated_id = next.plugins.instances[idx].id.clone();
    let updated_enabled = next.plugins.instances[idx].enabled;
    if updated_enabled && norm == "pt" {
        let _ = auto_fill_pt_rss_for_instance(&state, &updated_id, false).await;
    }

    let latest_cfg = state.config.read().clone();
    let latest_idx = find_plugin_instance_index(&latest_cfg, &norm, &updated_id).unwrap_or(idx);
    let updated_inst = &latest_cfg.plugins.instances[latest_idx];
    if updated_inst.enabled
        && let Ok((client, _)) = state.plugin_host.ensure_client(&norm).await
    {
        let cfg_json =
            build_remote_instance_config_json(&state, updated_inst, &updated_inst.id, &norm);
        let _ = client.upsert_instance(&updated_inst.id, &cfg_json).await;
    }

    let (masked, secret_fields_set) =
        mask_plugin_instance_for_ui(&state, &latest_cfg, latest_idx, &norm);
    state.emit_topic_event(
        "config",
        json!({
            "scope": "plugin_ui_config",
            "plugin_id": norm,
            "instance_id": updated_inst.id,
        }),
    );

    api_ok(json!({
        "ok": true,
        "saved": true,
        "config": masked,
        "data": masked,
        "secret_fields_set": secret_fields_set,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::http::{Request, header};
    use hexgate_db::Database;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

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

    async fn send_req(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req_body = if let Some(v) = body {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        } else {
            Body::empty()
        };
        let resp = app
            .clone()
            .oneshot(builder.body(req_body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (status, headers, text)
    }

    async fn spawn_mock_http<F>(handler: F) -> (String, Arc<Mutex<Vec<(String, String, String)>>>)
    where
        F: Fn(&str, &str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let rec_clone = recorded.clone();
        let h = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = h.clone();
                let rec = rec_clone.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let hdr = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let mut lines = hdr.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_owned();
                    let path = parts.next().unwrap_or("/").to_owned();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < header_end + content_len {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_len).min(buf.len())],
                    )
                    .into_owned();
                    rec.lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), body.clone()));
                    let (status, ct, resp_body) = h(&method, &path, &body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        404 => "Not Found",
                        _ => "Status",
                    };
                    let raw = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = socket.write_all(raw.as_bytes()).await;
                    let _ = socket.write_all(resp_body.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), recorded)
    }

    #[tokio::test]
    async fn oauth_csrf_state_validation_real_token_exchange_and_config_persistence() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let (mock_base, recorded) = spawn_mock_http(|_method, path, body| {
            if path == "/oauth/access_token" {
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let code = parsed["code"].as_str().unwrap_or("");
                let verifier = parsed["code_verifier"].as_str().unwrap_or("");
                if code == "auth_code_xyz" && !verifier.is_empty() {
                    return (
                        200,
                        "application/json",
                        json!({
                            "access_token": "ali_access_live_999",
                            "refresh_token": "ali_refresh_live_888",
                            "expires_in": 7200
                        })
                        .to_string(),
                    );
                }
            }
            (
                400,
                "application/json",
                json!({"error": "invalid_grant"}).to_string(),
            )
        })
        .await;

        // Seed an Alipan plugin instance in config
        {
            let mut cfg = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "client_id".into(),
                serde_yaml_ng::Value::String("cid-ali".into()),
            );
            extra.insert(
                "client_secret".into(),
                serde_yaml_ng::Value::String("sec-ali".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "alipan-main".into(),
                name: "AliMain".into(),
                category: "storage".into(),
                plugin_type: "alipan".into(),
                enabled: true,
                base_url: mock_base.clone(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        // 1. CSRF checks: missing state -> 400; unknown state -> 400
        let (st_missing, _, body_missing) = send_req(
            &app,
            "GET",
            "/api/plugins/alipan/oauth/callback?code=auth_code_xyz",
            None,
            None,
        )
        .await;
        assert_eq!(st_missing, StatusCode::BAD_REQUEST);
        assert!(body_missing.contains("state"));

        let (st_bad_state, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/alipan/oauth/callback?code=auth_code_xyz&state=forged_csrf_state",
            None,
            None,
        )
        .await;
        assert_eq!(st_bad_state, StatusCode::BAD_REQUEST);

        // 2. Start OAuth flow -> returns real authorize_url & stores PKCE pending state
        let (st_start, _, body_start) = send_req(
            &app,
            "POST",
            "/api/plugins/alipan/oauth/start",
            Some(&tok),
            Some(json!({
                "instance_id": "alipan-main",
                "redirect_uri": "http://127.0.0.1:2084/api/plugins/alipan/oauth/callback"
            })),
        )
        .await;
        assert_eq!(st_start, StatusCode::OK, "body={body_start}");
        let start_val: Value = serde_json::from_str(&body_start).unwrap();
        let oauth_state = start_val["state"].as_str().unwrap().to_owned();
        assert!(!oauth_state.is_empty());
        assert!(
            start_val["authorize_url"]
                .as_str()
                .unwrap()
                .contains("/oauth/authorize?")
        );
        assert!(state.plugin_oauth_states.contains_key(&oauth_state));

        // 3. Mismatched plugin path on callback -> rejected with 400 (state consumed safely)
        let (st_start2, _, body_start2) = send_req(
            &app,
            "POST",
            "/api/plugins/alipan/oauth/start",
            Some(&tok),
            Some(json!({ "instance_id": "alipan-main" })),
        )
        .await;
        assert_eq!(st_start2, StatusCode::OK);
        let state_for_mismatch = serde_json::from_str::<Value>(&body_start2).unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st_mis, _, _) = send_req(
            &app,
            "GET",
            &format!(
                "/api/plugins/123pan/oauth/callback?code=auth_code_xyz&state={state_for_mismatch}"
            ),
            None,
            None,
        )
        .await;
        assert_eq!(st_mis, StatusCode::BAD_REQUEST);

        // 4. Valid callback -> exchanges real code + PKCE verifier, persists tokens, renders postMessage HTML
        let (st_cb, hdr_cb, html_cb) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/alipan/oauth/callback?code=auth_code_xyz&state={oauth_state}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_cb, StatusCode::OK, "html={html_cb}");
        assert_eq!(hdr_cb.get(CACHE_CONTROL).unwrap(), "no-store");
        assert!(html_cb.contains("hexgate:oauth_callback"));
        assert!(html_cb.contains("window.close()"));

        // Verify mock token endpoint received PKCE code_verifier & client_secret
        {
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].1, "/oauth/access_token");
            let sent_json: Value = serde_json::from_str(&reqs[0].2).unwrap();
            assert_eq!(sent_json["client_id"], "cid-ali");
            assert_eq!(sent_json["client_secret"], "sec-ali");
            assert_eq!(sent_json["code"], "auth_code_xyz");
            assert!(!sent_json["code_verifier"].as_str().unwrap_or("").is_empty());
        }

        // Verify config.yaml & runtime state persisted the exchanged tokens
        let updated_cfg = state.config.read().clone();
        let inst = updated_cfg
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "alipan-main")
            .unwrap();
        assert_eq!(inst.token, "ali_access_live_999");
        assert_eq!(extra_str(inst, "access_token"), "ali_access_live_999");
        assert_eq!(extra_str(inst, "refresh_token"), "ali_refresh_live_888");
        assert!(extra_u64(inst, "expires_at", 0) > 0);
        let disk_yaml = std::fs::read_to_string(&state.config_path).unwrap();
        assert!(disk_yaml.contains("ali_refresh_live_888"));

        // 5. Replaying the same state must fail with 400 (single-use CSRF token!)
        let (st_replay, _, _) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/alipan/oauth/callback?code=auth_code_xyz&state={oauth_state}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_replay, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sandbox_ui_assets_serve_real_content_mimes_tickets_and_reject_traversal() {
        let (_dir, _state, app, tok) = test_app_and_token().await;

        // 1. Issue one-time UI ticket for dian115
        let (st_tk, _, body_tk) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/ui-ticket",
            Some(&tok),
            Some(json!({ "instance_id": "d115-1" })),
        )
        .await;
        assert_eq!(st_tk, StatusCode::OK, "body={body_tk}");
        let tk_val: Value = serde_json::from_str(&body_tk).unwrap();
        let ticket = tk_val["ticket"].as_str().unwrap().to_owned();
        let entry_url = tk_val["entry_url"].as_str().unwrap().to_owned();
        assert!(entry_url.starts_with("/api/plugins/dian115/ui-assets/index.html?ticket="));

        // 2. First load with ticket succeeds with HTML MIME & sandbox CSP headers
        let (st_html, hdr_html, html_body) = send_req(&app, "GET", &entry_url, None, None).await;
        assert_eq!(st_html, StatusCode::OK);
        assert!(
            hdr_html
                .get(CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert!(
            hdr_html
                .get(CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("connect-src 'none'")
        );
        assert_eq!(hdr_html.get(X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(hdr_html.get(X_FRAME_OPTIONS).unwrap(), "SAMEORIGIN");
        assert!(html_body.contains("颠影"));

        // Reusing the same single-use ticket MUST be rejected with 401
        let (st_reuse, _, _) = send_req(&app, "GET", &entry_url, None, None).await;
        assert_eq!(st_reuse, StatusCode::UNAUTHORIZED);

        // Bare AdminAuth JWT without a UI ticket MUST be rejected with 401
        let (st_jwt_only, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/ui-assets/app.js",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_jwt_only, StatusCode::UNAUTHORIZED);

        // Plugins without `ui_entry` MUST return 404 when requesting a UI ticket
        let (st_no_ui, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/alipan/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_no_ui, StatusCode::NOT_FOUND);

        // Helper to mint a fresh single-use ticket for dian115
        let mint_dian115_ticket = || async {
            let (st, _, b) = send_req(
                &app,
                "POST",
                "/api/plugins/dian115/ui-ticket",
                Some(&tok),
                Some(json!({ "instance_id": "d115-1" })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "body={b}");
            serde_json::from_str::<Value>(&b).unwrap()["ticket"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        // 3. Static JS, CSS, SVG and /third-party-tools/plugin/* route return 200 with exact MIME types when a valid single-use UI ticket is presented
        let tk_js = mint_dian115_ticket().await;
        let (st_js, hdr_js, js_body) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/dian115/ui-assets/app.js?ticket={tk_js}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_js, StatusCode::OK);
        assert!(
            hdr_js
                .get(CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("application/javascript")
        );
        assert!(js_body.contains("hexgate-plugin-bridge"));

        let tk_css = mint_dian115_ticket().await;
        let (st_css, hdr_css, _) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/dian115/ui-assets/style.css?ticket={tk_css}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_css, StatusCode::OK);
        assert!(
            hdr_css
                .get(CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/css")
        );

        let tk_svg = mint_dian115_ticket().await;
        let (st_svg, hdr_svg, _) = send_req(
            &app,
            "GET",
            &format!("/third-party-tools/plugin/dian115/icon.svg?ticket={tk_svg}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_svg, StatusCode::OK);
        assert_eq!(hdr_svg.get(CONTENT_TYPE).unwrap(), "image/svg+xml");

        // 4. Path traversal attempts MUST be rejected with 400 Bad Request (even with a valid ticket)
        for bad_uri in [
            "/api/plugins/dian115/ui-assets/..%2F..%2Fetc%2Fpasswd",
            "/api/plugins/dian115/ui-assets/sub/../../secret.txt",
            "/third-party-tools/plugin/dian115/%2e%2e/config.yaml",
            "/api/plugins/dian115/ui-assets/index.html%00.png",
        ] {
            let tk_bad = mint_dian115_ticket().await;
            let (st_bad, _, _) = send_req(
                &app,
                "GET",
                &format!("{bad_uri}?ticket={tk_bad}"),
                None,
                None,
            )
            .await;
            assert!(
                st_bad == StatusCode::BAD_REQUEST || st_bad == StatusCode::FORBIDDEN,
                "expected 400/403 for traversal URI {bad_uri}, got {st_bad}"
            );
        }
        let _ = ticket;
    }

    #[tokio::test]
    async fn packages_readiness_and_action_parity_for_tg_pt_115_and_dian115() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // 1. Plugin packages readiness: all built-in plugins ready & running with real host mode
        let (st_pkg, _, body_pkg) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st_pkg, StatusCode::OK);
        let pkg_json: Value = serde_json::from_str(&body_pkg).unwrap();
        let expected_mode = if state.plugin_installer.host_info().install_enabled {
            "hybrid_uds"
        } else {
            "builtin_static"
        };
        assert_eq!(pkg_json["host"]["mode"], expected_mode);
        let pkgs = pkg_json["packages"].as_array().unwrap();
        assert!(
            pkgs.len() >= 14,
            "expected >= 14 builtin packages, got {}",
            pkgs.len()
        );
        for p in pkgs {
            assert_eq!(p["host"], expected_mode);
            assert_eq!(p["source"], "builtin");
            assert_eq!(p["running"], true);
            assert_eq!(p["ready"], true);
            assert_eq!(p["installed"], true);
            assert!(!p["version"].as_str().unwrap_or("").is_empty());
            assert!(!p["category"].as_str().unwrap_or("").is_empty());
            assert!(p["manifest"].is_object());
        }

        // 2. 115 coplay_* actions wired to state.pool115
        let (st_cp, _, body_cp) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/coplay_status",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_cp, StatusCode::OK, "body={body_cp}");
        let cp_val: Value = serde_json::from_str(&body_cp).unwrap();
        assert_eq!(cp_val["ok"], true);
        assert!(cp_val["data"]["active_sessions"].is_u64());

        let (st_cl, _, body_cl) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/coplay_cleanup",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_cl, StatusCode::OK, "body={body_cl}");
        assert_eq!(serde_json::from_str::<Value>(&body_cl).unwrap()["ok"], true);

        let (st_rs, _, body_rs) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/coplay_reset",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_rs, StatusCode::OK, "body={body_rs}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_rs).unwrap()["data"]["reset"],
            true
        );

        // 3. TG all 7+ FTS5 actions wired to TgChannelSource::execute_action + mounted state.tg_history
        let (tg_mock, _) = spawn_mock_http(|_m, path, _b| {
            if path.contains("demochan") {
                let html = r#"<html><body>
                <div class="tgme_widget_message_wrap">
                  <div class="tgme_widget_message" data-post="demochan/101">
                    <div class="tgme_widget_message_text">片名：流浪地球 4K HDR<br/>https://115cdn.com/s/sw99999?password=abcd</div>
                    <time datetime="2026-12-20T08:00:00+00:00"></time>
                  </div>
                </div>
                </body></html>"#;
                (200, "text/html; charset=utf-8", html.to_owned())
            } else {
                (404, "text/plain", "not found".into())
            }
        })
        .await;

        // 4. PT discover_rss + discover_passkey alias wired to PtSource::execute_action
        let (pt_mock, _) = spawn_mock_http(|_m, path, _b| {
            if path.contains("usercp.php") {
                let html = r#"<html><body>Passkey: 0123456789abcdef0123456789abcdef</body></html>"#;
                (200, "text/html; charset=utf-8", html.to_owned())
            } else {
                (200, "text/html; charset=utf-8", "<html>ok</html>".into())
            }
        })
        .await;

        // Seed TG, PT, and Dian115 instances
        {
            let mut cfg = state.config.read().clone();
            let mut tg_extra = BTreeMap::new();
            tg_extra.insert(
                "channels".into(),
                serde_yaml_ng::Value::String("demochan".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "tg-main".into(),
                name: "TGMain".into(),
                category: "source".into(),
                plugin_type: "tg".into(),
                enabled: true,
                base_url: tg_mock.clone(),
                extra: tg_extra,
                ..Default::default()
            });

            let mut pt_extra = BTreeMap::new();
            pt_extra.insert(
                "site_id".into(),
                serde_yaml_ng::Value::String("hdsky".into()),
            );
            pt_extra.insert(
                "driver".into(),
                serde_yaml_ng::Value::String("nexusphp".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "pt-main".into(),
                name: "PTMain".into(),
                category: "source".into(),
                plugin_type: "pt".into(),
                enabled: true,
                base_url: pt_mock.clone(),
                token: "c_secure_uid=123; c_secure_pass=abc".into(),
                extra: pt_extra,
                ..Default::default()
            });

            let mut d115_extra = BTreeMap::new();
            d115_extra.insert(
                "accounts".into(),
                serde_yaml_ng::Value::String("u1@example.com|pass1|portal_token=tok1\nu2@example.com|pass2|portal_token=tok2".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-main".into(),
                name: "Dian115".into(),
                category: "source".into(),
                plugin_type: "dian115".into(),
                enabled: true,
                extra: d115_extra,
                ..Default::default()
            });

            state.persist_config(None, cfg).unwrap();
        }

        // Verify Dian115 multi-account parsing from canonical `accounts` field & manifest schema/actions
        let d115_manifest = find_builtin_manifest("dian115").unwrap();
        let d115_fields = d115_manifest["config_schema"]["fields"].as_array().unwrap();
        assert!(d115_fields.iter().any(|f| f["key"] == "accounts"));
        let d115_actions = d115_manifest["actions"].as_array().unwrap();
        for expected_act in ["daily_signin", "account_status", "unlock_resource"] {
            assert!(
                d115_actions.iter().any(|a| a["id"] == expected_act),
                "dian115 manifest missing action {expected_act}"
            );
        }
        let d115_inst = state
            .config
            .read()
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "dian115-main")
            .unwrap()
            .clone();
        let d115_src = build_dian115_source(&state, &d115_inst).unwrap();
        assert_eq!(d115_src.account_count(), 2);
        // When the live cached Dian115Source matches the fingerprint, `build_dian115_source` reuses it
        // without rebuilding, and unsaved test edits do not overwrite the live cache.
        let cached_d115 = state.get_or_build_dian115_source(&d115_inst).unwrap();
        let reused_d115 = build_dian115_source(&state, &d115_inst).unwrap();
        assert!(std::sync::Arc::ptr_eq(&cached_d115, &reused_d115));
        let mut unsaved_d115 = d115_inst.clone();
        unsaved_d115.base_url = "https://alt.dian115.example".into();
        let ephemeral_d115 = build_dian115_source(&state, &unsaved_d115).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&cached_d115, &ephemeral_d115));
        assert!(std::sync::Arc::ptr_eq(
            &cached_d115,
            &state.get_live_dian115_source("dian115-main").unwrap()
        ));

        // Exercise all 7+ TG actions end-to-end against mounted FTS5 state.tg_history!
        let (st_sync, _, body_sync) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/instances/tg-main/actions/sync_latest",
            Some(&tok),
            Some(json!({ "max_pages": 1 })),
        )
        .await;
        assert_eq!(st_sync, StatusCode::OK, "sync_latest body={body_sync}");

        let (st_sh, _, body_sh) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/instances/tg-main/actions/search_history",
            Some(&tok),
            Some(json!({ "query": "流浪地球" })),
        )
        .await;
        assert_eq!(st_sh, StatusCode::OK, "search_history body={body_sh}");
        let sh_val: Value = serde_json::from_str(&body_sh).unwrap();
        assert!(sh_val["data"]["count"].as_u64().unwrap_or(0) >= 1);

        for act in [
            "history_status",
            "index_stats",
            "rebuild_fts",
            "list_channels",
            "status",
            "realtime_status",
            "stop_backfill",
            "clear_history",
        ] {
            let (st_a, _, body_a) = send_req(
                &app,
                "POST",
                &format!("/api/plugins/tg/instances/tg-main/actions/{act}"),
                Some(&tok),
                Some(json!({})),
            )
            .await;
            assert_eq!(st_a, StatusCode::OK, "TG action {act} failed: {body_a}");
            assert_eq!(
                serde_json::from_str::<Value>(&body_a).unwrap()["ok"],
                true,
                "TG action {act} not ok: {body_a}"
            );
        }

        // Exercise PT discover_rss + discover_passkey alias + list_site_catalog
        let (st_cat, _, body_cat) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/actions/list_site_catalog",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_cat, StatusCode::OK, "body={body_cat}");
        assert!(
            serde_json::from_str::<Value>(&body_cat).unwrap()["data"]["total"]
                .as_u64()
                .unwrap_or(0)
                >= 20
        );

        let (st_rss, _, body_rss) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-main/actions/discover_rss",
            Some(&tok),
            Some(json!({ "force": true })),
        )
        .await;
        assert_eq!(st_rss, StatusCode::OK, "discover_rss body={body_rss}");
        let rss_val: Value = serde_json::from_str(&body_rss).unwrap();
        assert_eq!(rss_val["ok"], true);
        assert_eq!(
            rss_val["data"]["passkey"],
            "0123456789abcdef0123456789abcdef"
        );
        assert!(
            rss_val["data"]["effective_rss_url"]
                .as_str()
                .unwrap()
                .contains("0123456789abcdef0123456789abcdef")
        );

        let (st_pk, _, body_pk) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-main/actions/discover_passkey",
            Some(&tok),
            Some(json!({ "force": true })),
        )
        .await;
        assert_eq!(st_pk, StatusCode::OK, "discover_passkey body={body_pk}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_pk).unwrap()["data"]["found"],
            true
        );
    }

    #[tokio::test]
    async fn tg_manifest_exposes_all_go_fields_presets_and_omits_settings_schema() {
        let (_dir, _state, app, tok) = test_app_and_token().await;

        let (st, _, body) = send_req(&app, "GET", "/api/plugins", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        let val: Value = serde_json::from_str(&body).unwrap();
        let plugins = val["plugins"].as_array().unwrap();

        let tg = plugins
            .iter()
            .find(|p| p["id"] == "tg")
            .expect("tg descriptor must be present");

        // Drawer double-render fix: `tg` must NOT have `settings_schema` on descriptor or manifest
        assert!(
            tg.get("settings_schema").is_none(),
            "tg descriptor must omit settings_schema"
        );
        assert!(
            tg["manifest"].get("settings_schema").is_none(),
            "tg manifest must omit settings_schema"
        );

        // Other built-ins still retain `settings_schema`
        let webdav = plugins
            .iter()
            .find(|p| p["id"] == "webdav")
            .expect("webdav descriptor must be present");
        assert!(webdav["manifest"].get("settings_schema").is_some());

        // Verify all Go TG fields + 3 channel presets
        let fields = tg["manifest"]["config_schema"]["fields"]
            .as_array()
            .expect("tg config_schema.fields");
        assert!(
            fields.len() >= 16,
            "expected at least 16 TG fields, got {}",
            fields.len()
        );
        let expected_keys = [
            "channels",
            "fetch_mode",
            "cloud_types",
            "enable_history_index",
            "search_pages",
            "enable_global_search",
            "enable_realtime_monitor",
            "realtime_scope",
            "history_backfill_pages",
            "history_sync_interval_sec",
            "concurrency",
            "api_id",
            "api_hash",
            "token",
            "base_url",
            "proxy_url",
            "timeout_sec",
        ];
        for key in expected_keys {
            assert!(
                fields.iter().any(|f| f["key"] == key),
                "tg manifest missing field {key}"
            );
        }

        let channels_field = fields.iter().find(|f| f["key"] == "channels").unwrap();
        let presets = channels_field["presets"]
            .as_array()
            .expect("channels presets");
        assert_eq!(presets.len(), 3);
        assert!(
            channels_field["default"]
                .as_str()
                .unwrap_or("")
                .contains("Lsp115")
        );

        let api_hash_field = fields.iter().find(|f| f["key"] == "api_hash").unwrap();
        assert_eq!(api_hash_field["type"], "text");

        let actions = tg["manifest"]["actions"].as_array().unwrap();
        assert!(actions.iter().any(|a| a["id"] == "submit_2fa"));
        assert!(actions.iter().any(|a| a["id"] == "list_channels"));
        assert!(actions.iter().any(|a| a["id"] == "start_backfill"));
        assert!(actions.iter().any(|a| a["id"] == "stop_backfill"));
    }

    #[tokio::test]
    async fn tg_qr_login_validation_masked_secret_hydration_and_submit_2fa() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // 1. Seed a saved TG instance with real api_id, api_hash, token + global system proxy
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
            let mut extra = BTreeMap::new();
            extra.insert(
                "channels".into(),
                serde_yaml_ng::Value::String("Lsp115".into()),
            );
            extra.insert(
                "api_id".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(246810)),
            );
            extra.insert(
                "api_hash".into(),
                serde_yaml_ng::Value::String("deadbeef0123456789abcdef01234567".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "tg-saved".into(),
                name: "Saved TG".into(),
                category: "source".into(),
                plugin_type: "tg".into(),
                enabled: false,
                token: "saved_session_token_b64".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        // 2. Unit-verify `hydrate_tg_credentials` resolves masked api_hash/token,
        //    defaults to direct when use_proxy=false, inherits system.proxy when use_proxy=true,
        //    and preserves explicit direct override.
        let (hid, hhash, htok, hproxy_default) = hydrate_tg_credentials(
            &state,
            &json!({
                "params": {
                    "api_id": 246810,
                    "api_hash": "********",
                    "token": "********",
                    "proxy_url": ""
                }
            }),
        );
        assert_eq!(hid, 246810);
        assert_eq!(hhash, "deadbeef0123456789abcdef01234567");
        assert_eq!(htok, "saved_session_token_b64");
        assert_eq!(hproxy_default, "");

        let (_, _, _, hproxy_opt_in) = hydrate_tg_credentials(
            &state,
            &json!({
                "params": {
                    "api_id": 246810,
                    "api_hash": "********",
                    "token": "********",
                    "use_proxy": true,
                    "proxy_url": ""
                }
            }),
        );
        assert_eq!(hproxy_opt_in, "http://127.0.0.1:7890");

        let (_, hhash2, _, hproxy_direct) = hydrate_tg_credentials(
            &state,
            &json!({
                "params": {
                    "instance_id": "tg-saved",
                    "api_hash": "",
                    "use_proxy": true,
                    "proxy_url": "direct"
                }
            }),
        );
        assert_eq!(hhash2, "deadbeef0123456789abcdef01234567");
        assert_eq!(hproxy_direct, "direct");

        // 3. HTTP POST /api/plugins/tg/auth/qr_login/start validation: missing api_id/api_hash -> 400
        let (st_empty, _, body_empty) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/auth/qr_login/start",
            Some(&tok),
            Some(json!({ "params": { "api_id": 0, "api_hash": "" } })),
        )
        .await;
        assert_eq!(st_empty, StatusCode::BAD_REQUEST, "body={body_empty}");
        assert!(body_empty.contains("API ID"));

        // 4. Masked api_hash hydrates from saved TG instance -> advances past api_hash check to proxy validation -> 400 invalid proxy (not missing api_hash!)
        let (st_masked, _, body_masked) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/auth/qr_login/start",
            Some(&tok),
            Some(json!({
                "params": {
                    "api_id": 246810,
                    "api_hash": "********",
                    "proxy_url": "not-a-valid-proxy-scheme"
                }
            })),
        )
        .await;
        assert_eq!(st_masked, StatusCode::BAD_REQUEST, "body={body_masked}");
        assert!(
            !body_masked.contains("API ID"),
            "masked api_hash should have hydrated before proxy validation: {body_masked}"
        );

        // 5. Poll unknown qr_login session returns expired status cleanly
        let (st_poll, _, body_poll) = send_req(
            &app,
            "GET",
            "/api/plugins/tg/auth/qr_login/status?session_id=nonexistent_sid",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_poll, StatusCode::OK, "body={body_poll}");
        let poll_json: Value = serde_json::from_str(&body_poll).unwrap();
        assert_eq!(poll_json["status"], "expired");

        // 6. POST /api/plugins/tg/actions/submit_2fa handles empty params (400) and unknown session (404)
        let (st_2fa_bad, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/actions/submit_2fa",
            Some(&tok),
            Some(json!({ "params": { "session_id": "", "password": "" } })),
        )
        .await;
        assert_eq!(st_2fa_bad, StatusCode::BAD_REQUEST);

        let (st_2fa_nf, _, body_2fa_nf) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/actions/submit_2fa",
            Some(&tok),
            Some(json!({ "params": { "session_id": "unknown-session-id", "password": "secret-2fa" } })),
        )
        .await;
        assert_eq!(st_2fa_nf, StatusCode::NOT_FOUND, "body={body_2fa_nf}");

        // 7. Plugin-level pre-save list_channels with no saved TG instance & no creds returns 400
        {
            let mut cfg = state.config.read().clone();
            cfg.plugins.instances.clear();
            state.persist_config(None, cfg).unwrap();
        }
        let (st_lc, _, body_lc) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/actions/list_channels",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_lc, StatusCode::BAD_REQUEST, "body={body_lc}");
        assert!(body_lc.contains("api_id"));
    }

    #[tokio::test]
    async fn tg_instance_actions_reuse_live_source_and_match_frontend_history_schema() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let (tg_mock, _) = spawn_mock_http(|_m, path, _b| {
            if path.contains("livechan") {
                let html = r#"<html><body>
                <div class="tgme_widget_message_wrap">
                  <div class="tgme_widget_message" data-post="livechan/501">
                    <div class="tgme_widget_message_text">片名：三体 4K<br/>https://115cdn.com/s/sw77777?password=wxyz</div>
                    <time datetime="2026-12-22T10:00:00+00:00"></time>
                  </div>
                </div>
                </body></html>"#;
                (200, "text/html; charset=utf-8", html.to_owned())
            } else {
                (404, "text/plain", "not found".into())
            }
        })
        .await;

        {
            let mut cfg = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "channels".into(),
                serde_yaml_ng::Value::String("livechan".into()),
            );
            extra.insert(
                "enable_history_index".into(),
                serde_yaml_ng::Value::Bool(true),
            );
            extra.insert(
                "history_backfill_pages".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(15)),
            );
            extra.insert(
                "history_sync_interval_sec".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(0)),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "tg-live".into(),
                name: "TG Live".into(),
                category: "source".into(),
                plugin_type: "tg".into(),
                enabled: true,
                base_url: tg_mock.clone(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        let live_before = state
            .get_live_tg_source("tg-live")
            .expect("live TG source must be registered in state.tg_sources");

        // 1. history_status returns exact frontend HistoryStatusPayload schema
        let (st_hs, _, body_hs) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/instances/tg-live/actions/history_status",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_hs, StatusCode::OK, "body={body_hs}");
        let hs: Value = serde_json::from_str(&body_hs).unwrap();
        assert_eq!(hs["ok"], true);
        let data = &hs["data"];
        assert_eq!(data["enabled"], true);
        assert_eq!(data["default_backfill_pages"], 15);
        assert_eq!(data["configured_channels"], 1);
        assert!(data["stats"].is_object());
        assert!(data["backfill"].is_object());
        assert!(data["realtime"].is_object());
        assert!(data["sync"].is_object());

        // 2. start_backfill with flat JSON body runs asynchronously on the live source
        let (st_bf, _, body_bf) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/instances/tg-live/actions/start_backfill",
            Some(&tok),
            Some(json!({ "max_pages": 1, "reset": false })),
        )
        .await;
        assert_eq!(st_bf, StatusCode::OK, "body={body_bf}");
        let bf: Value = serde_json::from_str(&body_bf).unwrap();
        assert_eq!(bf["ok"], true);
        assert_eq!(bf["data"]["started"], true);
        assert_eq!(bf["data"]["backfill"]["max_pages_per_channel"], 1);
        assert_eq!(bf["data"]["backfill"]["total_channels"], 1);

        // 3. stop_backfill with flat JSON body succeeds on the exact same live Arc<TgChannelSource>
        let (st_stop, _, body_stop) = send_req(
            &app,
            "POST",
            "/api/plugins/tg/instances/tg-live/actions/stop_backfill",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_stop, StatusCode::OK, "body={body_stop}");
        let stop_val: Value = serde_json::from_str(&body_stop).unwrap();
        assert_eq!(stop_val["ok"], true);
        assert!(stop_val["data"]["backfill"].is_object());

        let live_after = state
            .get_live_tg_source("tg-live")
            .expect("live TG source must remain registered");
        assert!(
            Arc::ptr_eq(&live_before, &live_after),
            "TG instance actions must reuse the long-lived Arc<TgChannelSource> in state.tg_sources"
        );

        state.shutdown_runtime_plugins().await;
    }

    #[tokio::test]
    async fn packages_host_metadata_inspect_url_and_multipart_upload_validation() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // 1. GET /api/plugins/packages exposes real host metadata & package fields
        let (st_pkg, _, body_pkg) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st_pkg, StatusCode::OK, "body={body_pkg}");
        let pkg_val: Value = serde_json::from_str(&body_pkg).unwrap();
        let host = &pkg_val["host"];
        assert_eq!(host["os"], crate::pluginhost::host_os());
        assert_eq!(host["arch"], crate::pluginhost::host_arch());
        assert_eq!(host["platform"], crate::pluginhost::host_platform());
        assert!(host["install_enabled"].is_boolean());
        assert!(!host["install_root"].as_str().unwrap_or("").is_empty());

        let pkgs = pkg_val["packages"].as_array().unwrap();
        assert!(pkgs.len() >= 14);
        let first = &pkgs[0];
        for key in [
            "id",
            "category",
            "display_name",
            "name",
            "version",
            "api_version",
            "source",
            "running",
            "ready",
            "removable",
            "has_builtin_fallback",
            "binary_path",
            "manifest",
        ] {
            assert!(first.get(key).is_some(), "package view missing key {key}");
        }

        // 2. POST /api/plugins/packages/inspect-url against local mock hexgate.plugin.v1 manifest
        let host_plat = crate::pluginhost::host_platform();
        let manifest_body = json!({
            "schema": crate::pluginhost::PLUGIN_PACKAGE_SCHEMA_V1,
            "id": "demo-ext",
            "category": "source",
            "display_name": "Demo External Source",
            "version": "1.4.2",
            "api_version": "vfs.v1",
            "description": "Test external manifest",
            "artifacts": {
                host_plat.clone(): {
                    "url": "./hexgate-source-demo-ext.tar.gz",
                    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "size": 1024
                }
            }
        })
        .to_string();
        let (mock_base, _) = spawn_mock_http(move |_m, path, _b| {
            if path == "/manifest.json" {
                (200, "application/json", manifest_body.clone())
            } else {
                (404, "text/plain", "not found".into())
            }
        })
        .await;

        let (st_insp, _, body_insp) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/inspect-url",
            Some(&tok),
            Some(json!({
                "url": format!("{mock_base}/manifest.json"),
                "use_proxy": false
            })),
        )
        .await;
        assert_eq!(st_insp, StatusCode::OK, "inspect-url body={body_insp}");
        let insp_val: Value = serde_json::from_str(&body_insp).unwrap();
        assert_eq!(insp_val["kind"], "manifest");
        assert_eq!(insp_val["platform_supported"], true);
        assert_eq!(insp_val["host_platform"], host_plat);
        assert_eq!(insp_val["manifest"]["id"], "demo-ext");
        assert_eq!(insp_val["manifest"]["version"], "1.4.2");
        assert!(
            insp_val["matched_artifact"]["url"]
                .as_str()
                .unwrap()
                .ends_with("/hexgate-source-demo-ext.tar.gz")
        );

        // 3. POST /api/plugins/packages/install/upload rejects non-executable file cleanly with 400 (never 413/501)
        let boundary = "----HexgateTestBoundary789";
        let multipart_body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"not-a-binary.txt\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\
             plain text definitely not an ELF or Mach-O executable\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"allow_overwrite\"\r\n\r\n\
             false\r\n\
             --{boundary}--\r\n"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/api/plugins/packages/install/upload")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(multipart_body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let st_up = resp.status();
        let up_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let up_text = String::from_utf8_lossy(&up_bytes);
        if state.plugin_installer.host_info().install_enabled {
            assert_eq!(
                st_up,
                StatusCode::BAD_REQUEST,
                "invalid binary upload should return 400, got {st_up}: {up_text}"
            );
        } else {
            assert_eq!(st_up, StatusCode::FORBIDDEN);
        }
        assert_ne!(st_up, StatusCode::NOT_IMPLEMENTED);
        assert_ne!(st_up, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn instance_ui_config_reads_updates_masks_secrets_and_rejects_nested_forbidden_keys() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // 1. Unknown instance returns 404
        let (st_nf, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/instances/does-not-exist/ui-config",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_nf, StatusCode::NOT_FOUND);

        // 2. Seed real plugin instance in state.config with secrets
        {
            let mut cfg = state.config.read().clone();
            let mut extra = BTreeMap::new();
            extra.insert(
                "api_key".into(),
                serde_yaml_ng::Value::String("super-secret-api-key".into()),
            );
            extra.insert(
                "daily_point_budget".into(),
                serde_yaml_ng::Value::Number(serde_yaml_ng::Number::from(30)),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "d115-ui".into(),
                name: "Dian115 UI".into(),
                category: "source".into(),
                plugin_type: "dian115".into(),
                enabled: true,
                base_url: "https://m.dian115.com".into(),
                username: "user@example.com".into(),
                password: "real-login-pass".into(),
                token: "real-portal-token".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        // 3. GET masks secrets, returns secret_fields_set, and never leaks plaintext
        let (st_get, hdr_get, body_get) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/instances/d115-ui/ui-config",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_get, StatusCode::OK, "body={body_get}");
        assert_eq!(hdr_get.get(CACHE_CONTROL).unwrap(), "no-store, private");
        assert!(!body_get.contains("real-login-pass"));
        assert!(!body_get.contains("real-portal-token"));
        assert!(!body_get.contains("super-secret-api-key"));
        let get_val: Value = serde_json::from_str(&body_get).unwrap();
        assert_eq!(get_val["config"]["password"], PLUGIN_SECRET_MASK);
        assert_eq!(get_val["config"]["token"], PLUGIN_SECRET_MASK);
        assert_eq!(get_val["config"]["extra"]["api_key"], PLUGIN_SECRET_MASK);
        assert_eq!(get_val["config"]["extra"]["daily_point_budget"], 30);
        let secret_set: Vec<&str> = get_val["secret_fields_set"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(secret_set.contains(&"password"));
        assert!(secret_set.contains(&"token"));
        assert!(secret_set.contains(&"api_key"));

        // 4. PATCH rejects top-level AND nested extra forbidden keys with 403
        for bad_patch in [
            json!({ "enabled": false }),
            json!({ "permissions": ["all"] }),
            json!({ "host_policy": { "max_concurrent": 99 } }),
            json!({ "extra": { "permissions": ["admin"] } }),
            json!({ "extra": { "host_policy": { "api_qps": 999 } } }),
            json!({ "extra": { "enabled": false } }),
        ] {
            let (st_f, _, body_f) = send_req(
                &app,
                "PATCH",
                "/api/plugins/dian115/instances/d115-ui/ui-config",
                Some(&tok),
                Some(bad_patch.clone()),
            )
            .await;
            assert_eq!(
                st_f,
                StatusCode::FORBIDDEN,
                "expected 403 for {bad_patch}, got {st_f}: {body_f}"
            );
        }

        // 5. Valid PATCH updates safe fields in real config.yaml while preserving BOTH "••••••••" AND "********" masked secrets
        let (st_patch, _, body_patch) = send_req(
            &app,
            "PATCH",
            "/api/plugins/dian115/instances/d115-ui/ui-config",
            Some(&tok),
            Some(json!({
                "name": "Dian115 Updated",
                "password": "••••••••",
                "token": "",
                "extra": {
                    "api_key": "********",
                    "daily_point_budget": 50
                }
            })),
        )
        .await;
        assert_eq!(st_patch, StatusCode::OK, "body={body_patch}");
        assert!(!body_patch.contains("real-login-pass"));
        assert!(!body_patch.contains("super-secret-api-key"));
        let patch_val: Value = serde_json::from_str(&body_patch).unwrap();
        assert_eq!(patch_val["saved"], true);
        assert_eq!(patch_val["config"]["name"], "Dian115 Updated");
        assert_eq!(patch_val["config"]["password"], PLUGIN_SECRET_MASK);
        assert_eq!(patch_val["config"]["token"], PLUGIN_SECRET_MASK);
        assert_eq!(patch_val["config"]["extra"]["api_key"], PLUGIN_SECRET_MASK);
        assert_eq!(patch_val["config"]["extra"]["daily_point_budget"], 50);

        let updated = state
            .config
            .read()
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "d115-ui")
            .unwrap()
            .clone();
        assert_eq!(updated.name, "Dian115 Updated");
        assert_eq!(updated.password, "real-login-pass");
        assert_eq!(updated.token, "real-portal-token");
        assert_eq!(extra_str(&updated, "api_key"), "super-secret-api-key");
        assert_eq!(extra_u64(&updated, "daily_point_budget", 0), 50);
    }

    #[tokio::test]
    async fn pt_custom_script_driver_wired_into_connectivity_test() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let (mock_base, _) = spawn_mock_http(|_m, path, _b| {
            if path == "/api/latest" {
                (
                    200,
                    "application/json",
                    json!([
                        { "id": "t1", "title": "Dune.2021.2160p.WEB-DL", "size": 123456 }
                    ])
                    .to_string(),
                )
            } else {
                (404, "text/plain", "not found".into())
            }
        })
        .await;

        let pkg_json = json!({
            "format_version": 1,
            "id": "mock_custom_pt",
            "name": "Mock Custom PT",
            "version": "1.0.0",
            "domains": ["127.0.0.1"],
            "operations": ["latest", "search"],
            "script": "function latest(ctx) { var r = http_get(ctx.base_url + '/api/latest'); var arr = json_parse(r.body); return arr.map(function(x){ return { torrent_id: x.id, title: x.title, size_bytes: x.size }; }); } function search(ctx) { return latest(ctx); }"
        })
        .to_string();

        let (st, _, body) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/test",
            Some(&tok),
            Some(json!({
                "id": "pt-custom-test",
                "name": "Custom PT Test",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": mock_base,
                "extra": {
                    "site_id": "mock_custom_pt",
                    "driver": ptcatalog::DRIVER_CUSTOM_SCRIPT,
                    "custom_adapter_json": pkg_json
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "custom_script PT test failed: {body}");
        let val: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(val["ok"], true);
        let _ = state;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_uds_plugin_merges_catalog_packages_and_forwards_routes() {
        use tokio::net::UnixListener;

        let (dir, state, app, tok) = test_app_and_token().await;
        let sock_path = dir.path().join("mock_ext_src.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (ct, body) = if first_line.starts_with("GET /v1/health") {
                        (
                            "application/json",
                            json!({
                                "status": "ok",
                                "plugin_id": "mockext",
                                "api_version": "vfs.v1",
                                "boot_id": "boot-mockext-1"
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/manifest") {
                        (
                            "application/json",
                            json!({
                                "id": "mockext",
                                "category": "source",
                                "display_name": "Mock External Source",
                                "version": "2.1.0",
                                "api_version": "vfs.v1",
                                "description": "External UDS source",
                                "ui_entry": {
                                    "enabled": true,
                                    "entry_path": "index.html"
                                }
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("POST /v1/form-options") {
                        (
                            "application/json",
                            json!({
                                "ok": true,
                                "field_key": "region",
                                "options": [{ "value": "us", "label": "US" }]
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("POST /v1/auth/qr_demo/start") {
                        (
                            "application/json",
                            json!({
                                "session_id": "ext-sid-1",
                                "status": "pending",
                                "qrcode_url": "https://example.com/qr"
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/auth/qr_demo/status") {
                        (
                            "application/json",
                            json!({
                                "session_id": "ext-sid-1",
                                "status": "completed"
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("POST /v1/actions/ping") {
                        (
                            "application/json",
                            json!({ "ok": true, "message": "pong-from-uds" }).to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/ui-assets/index.html") {
                        ("text/html; charset=utf-8", "<h1>MockExt UI</h1>".to_owned())
                    } else {
                        ("application/json", json!({ "ok": true }).to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("mockext", &sock_path)
            .await
            .expect("attach mock UDS socket");

        // 1. GET /api/plugins?category=source includes mockext with source="external"
        let (st_list, _, body_list) = send_req(
            &app,
            "GET",
            "/api/plugins?category=source",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_list, StatusCode::OK, "body={body_list}");
        let list_val: Value = serde_json::from_str(&body_list).unwrap();
        let ext_desc = list_val["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "mockext")
            .expect("mockext must appear in GET /api/plugins?category=source");
        assert_eq!(ext_desc["source"], "external");
        assert_eq!(ext_desc["version"], "2.1.0");
        assert_eq!(ext_desc["running"], true);
        assert_eq!(ext_desc["ready"], true);

        // Category filter excludes mockext from storage list
        let (st_st, _, body_st) = send_req(
            &app,
            "GET",
            "/api/plugins?category=storage",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_st, StatusCode::OK);
        let st_val: Value = serde_json::from_str(&body_st).unwrap();
        assert!(
            !st_val["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "mockext")
        );

        // 2. GET /api/plugins/packages includes mockext
        let (st_pk, _, body_pk) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st_pk, StatusCode::OK);
        let pk_val: Value = serde_json::from_str(&body_pk).unwrap();
        let ext_pkg = pk_val["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "mockext")
            .expect("mockext must appear in GET /api/plugins/packages");
        assert_eq!(ext_pkg["source"], "socket");
        assert_eq!(ext_pkg["running"], true);
        assert_eq!(ext_pkg["version"], "2.1.0");

        // 3. POST /api/plugins/mockext/form-options forwards over UDS
        let (st_fo, _, body_fo) = send_req(
            &app,
            "POST",
            "/api/plugins/mockext/form-options",
            Some(&tok),
            Some(json!({ "field_key": "region" })),
        )
        .await;
        assert_eq!(st_fo, StatusCode::OK, "body={body_fo}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_fo).unwrap()["options"][0]["value"],
            "us"
        );

        // 4. Auth start/poll & plugin action forward over UDS
        let (st_as, _, body_as) = send_req(
            &app,
            "POST",
            "/api/plugins/mockext/auth/qr_demo/start",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_as, StatusCode::OK, "body={body_as}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_as).unwrap()["session_id"],
            "ext-sid-1"
        );

        let (st_ap, _, body_ap) = send_req(
            &app,
            "GET",
            "/api/plugins/mockext/auth/qr_demo/status?session_id=ext-sid-1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_ap, StatusCode::OK, "body={body_ap}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_ap).unwrap()["status"],
            "completed"
        );

        let (st_act, _, body_act) = send_req(
            &app,
            "POST",
            "/api/plugins/mockext/actions/ping",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_act, StatusCode::OK, "body={body_act}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_act).unwrap()["message"],
            "pong-from-uds"
        );

        // 5. Connectivity test forwards over UDS
        let (st_tst, _, body_tst) = send_req(
            &app,
            "POST",
            "/api/plugins/mockext/instances/test",
            Some(&tok),
            Some(json!({ "name": "ExtInst", "plugin_type": "mockext" })),
        )
        .await;
        assert_eq!(st_tst, StatusCode::OK, "body={body_tst}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_tst).unwrap()["ok"],
            true
        );

        // 6. UI ticket + UDS UI asset serves with strict sandbox CSP
        let (st_tk, _, body_tk) = send_req(
            &app,
            "POST",
            "/api/plugins/mockext/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_tk, StatusCode::OK, "body={body_tk}");
        let entry_url = serde_json::from_str::<Value>(&body_tk).unwrap()["entry_url"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st_ui, hdr_ui, body_ui) = send_req(&app, "GET", &entry_url, None, None).await;
        assert_eq!(st_ui, StatusCode::OK, "body={body_ui}");
        assert_eq!(body_ui, "<h1>MockExt UI</h1>");
        assert!(
            hdr_ui
                .get(CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("connect-src 'none'")
        );

        state.shutdown_runtime_plugins().await;
    }

    #[tokio::test]
    async fn p0_2_ui_assets_reject_unauthenticated_empty_ticket_and_enforce_ticket_or_admin_auth() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        let user_tok =
            crate::auth::issue_user_token(&state.jwt_secret(), "u1", "guest", 1).unwrap();

        // (a) No auth & missing/empty ?ticket= MUST be rejected with 401 on ALL UI asset routes
        for uri in [
            "/api/plugins/dian115/ui-assets",
            "/api/plugins/dian115/ui-assets/index.html",
            "/api/plugins/dian115/ui-assets/index.html?ticket=",
            "/api/plugins/dian115/ui-assets/index.html?ticket=%20%20",
            "/third-party-tools/plugin/dian115",
            "/third-party-tools/plugin/dian115/index.html",
            "/third-party-tools/plugin/115/icon.svg?ticket=",
        ] {
            let (st, hdr, _) = send_req(&app, "GET", uri, None, None).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "expected 401 for {uri}");
            assert_eq!(hdr.get(CACHE_CONTROL).unwrap(), "no-store");
        }
        // Non-admin user JWT without ticket is also rejected with 401
        let (st_user, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/ui-assets/index.html",
            Some(&user_tok),
            None,
        )
        .await;
        assert_eq!(st_user, StatusCode::UNAUTHORIZED);

        // (b) Invalid ticket & wrong-plugin ticket MUST be rejected with 401
        let (st_inv, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/ui-assets/index.html?ticket=bogus-ticket-123",
            None,
            None,
        )
        .await;
        assert_eq!(st_inv, StatusCode::UNAUTHORIZED);

        let (st_tk, _, body_tk) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_tk, StatusCode::OK, "body={body_tk}");
        let ticket = serde_json::from_str::<Value>(&body_tk).unwrap()["ticket"]
            .as_str()
            .unwrap()
            .to_owned();

        // Wrong plugin ID with dian115's ticket -> 401 (and does NOT consume dian115's ticket!)
        let (st_wrong, _, _) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/alipan/ui-assets/index.html?ticket={ticket}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_wrong, StatusCode::UNAUTHORIZED);

        // (c) Valid ticket on matching plugin -> 200 OK (single-use: second reuse -> 401)
        let (st_ok, _, body_ok) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/dian115/ui-assets/index.html?ticket={ticket}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert!(body_ok.contains("颠影资源与权益"));

        let (st_reuse, _, _) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/dian115/ui-assets/index.html?ticket={ticket}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_reuse, StatusCode::UNAUTHORIZED);

        // (d) Valid AdminAuth WITHOUT ?ticket= MUST be rejected with 401 (strict ticket-only isolation)
        let (st_adm1, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/dian115/ui-assets/index.html",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_adm1, StatusCode::UNAUTHORIZED);

        let (st_adm2, _, _) = send_req(
            &app,
            "GET",
            "/third-party-tools/plugin/dian115/icon.svg",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_adm2, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn p0_3_115_cookie_qr_png_url_empty_kid_account_name_and_auto_complete() {
        let sess = QRCodeSession {
            uid: "q_uid+123/abc".into(),
            sign: "sig99".into(),
            time: 1_700_000_000,
            qrcode: "https://115.com/scan/dg-xyz".into(),
        };
        let start = build_p115_cookie_qr_start_payload(&sess);
        assert_eq!(
            start["qrcode_url"],
            "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid=q_uid%2B123%2Fabc"
        );
        assert_eq!(start["qrcode_content"], "https://115.com/scan/dg-xyz");
        assert_eq!(start["scan_url"], "https://115.com/scan/dg-xyz");
        assert_eq!(start["result"]["qrcode"], "https://115.com/scan/dg-xyz");
        assert_eq!(start["status"], "pending");

        // Empty KID must NOT emit trailing `; KID=` or `"KID": ""`
        let cred_no_kid = Credential {
            uid: "12345_A1_1700".into(),
            cid: "cid_abc".into(),
            seid: "seid_def".into(),
            kid: String::new(),
        };
        let (hdr_no_kid, parts_no_kid) = format_p115_cookie_header_and_parts(&cred_no_kid);
        assert_eq!(hdr_no_kid, "UID=12345_A1_1700; CID=cid_abc; SEID=seid_def");
        assert!(!hdr_no_kid.contains("KID="));
        assert!(parts_no_kid.get("KID").is_none());

        // Non-empty KID IS included cleanly
        let cred_with_kid = Credential {
            uid: "12345_A1_1700".into(),
            cid: "cid_abc".into(),
            seid: "seid_def".into(),
            kid: "kid_777".into(),
        };
        let (hdr_kid, parts_kid) = format_p115_cookie_header_and_parts(&cred_with_kid);
        assert_eq!(
            hdr_kid,
            "UID=12345_A1_1700; CID=cid_abc; SEID=seid_def; KID=kid_777"
        );
        assert_eq!(parts_kid["KID"], "kid_777");

        // Completion payload & result payload include user_name and account_name
        let comp =
            build_p115_cookie_qr_completion_payload("sid-1", 2, "ok", &cred_no_kid, "Alice115");
        assert_eq!(comp["status"], "completed");
        assert_eq!(comp["result"]["user_name"], "Alice115");
        assert_eq!(comp["result"]["account_name"], "Alice115");
        assert_eq!(
            comp["result"]["cookie"],
            "UID=12345_A1_1700; CID=cid_abc; SEID=seid_def"
        );
        assert!(comp["result"]["cookie_parts"].get("KID").is_none());

        let res_payload = build_p115_cookie_qr_result_payload("qandroid", &cred_no_kid, "Alice115");
        assert_eq!(res_payload["ok"], true);
        assert_eq!(res_payload["data"]["user_name"], "Alice115");
        assert_eq!(res_payload["data"]["account_name"], "Alice115");
        assert_eq!(
            res_payload["data"]["cookie_str"],
            "UID=12345_A1_1700; CID=cid_abc; SEID=seid_def"
        );
        assert!(res_payload["data"]["cookie"].get("KID").is_none());

        // auto_complete option parsing: default true, honors nested & top-level false + app
        assert_eq!(parse_cookie_qr_start_opts(&json!({})), (true, "web".into()));
        assert_eq!(
            parse_cookie_qr_start_opts(
                &json!({ "params": { "auto_complete": false, "app": "qandroid" } })
            ),
            (false, "qandroid".into())
        );
        assert_eq!(
            parse_cookie_qr_start_opts(&json!({ "auto_complete": false, "app": "tv" })),
            (false, "tv".into())
        );
    }

    #[test]
    fn p1_07_open115_qrcode_unwraps_nested_params_and_defaults_client_id() {
        let mut cfg = HexgateConfig::default();
        cfg.open_platform.client_id.clear();

        // 1. Nested params.client_id (PluginAuthModal.tsx shape)
        assert_eq!(
            resolve_open115_qr_client_id(&json!({ "params": { "client_id": "nested_999" } }), &cfg),
            "nested_999"
        );
        // 2. Top-level client_id
        assert_eq!(
            resolve_open115_qr_client_id(&json!({ "client_id": "top_888" }), &cfg),
            "top_888"
        );
        // 3. Blank/omitted with empty config -> defaults to 100195135 (never 400!)
        assert_eq!(
            resolve_open115_qr_client_id(&json!({ "params": {} }), &cfg),
            "100195135"
        );
        assert_eq!(
            resolve_open115_qr_client_id(&json!({ "params": { "client_id": "   " } }), &cfg),
            "100195135"
        );
        // 4. Config fallback when request omits client_id
        cfg.open_platform.client_id = "cfg_cid_777".into();
        assert_eq!(
            resolve_open115_qr_client_id(&json!({ "params": {} }), &cfg),
            "cfg_cid_777"
        );
    }

    #[tokio::test]
    async fn p1_08_115_share_list_and_share_transfer_actions_end_to_end() {
        // 1. Unit verify share link parser formats
        assert_eq!(
            parse_115_share_link_with_fallback("https://115.com/s/sw3abc?password=ab12", "", "")
                .unwrap(),
            ("sw3abc".into(), "ab12".into())
        );
        assert_eq!(
            parse_115_share_link_with_fallback("https://115cdn.com/s/sw9xyz#9988", "", "").unwrap(),
            ("sw9xyz".into(), "9988".into())
        );
        assert_eq!(
            parse_115_share_link_with_fallback("115.com/s/sw7kkk 提取码：z1x2", "", "").unwrap(),
            ("sw7kkk".into(), "z1x2".into())
        );
        assert_eq!(
            parse_115_share_link_with_fallback("", "swDirect", "rc99").unwrap(),
            ("swDirect".into(), "rc99".into())
        );
        assert!(parse_115_share_link_with_fallback("not-a-link", "", "").is_err());

        // 2. End-to-end HTTP test via mock 115 share_snap + share_receive + dir endpoints
        let (_dir, state, app, tok) = test_app_and_token().await;
        let receive_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let receive_calls_srv = receive_calls.clone();

        let (mock_base, recorded) = spawn_mock_http(move |_method, path, _body| {
            if path.starts_with("/share/snap") {
                if path.contains("cid=dir100") {
                    return (
                        200,
                        "application/json",
                        json!({
                            "state": true,
                            "data": {
                                "count": 1,
                                "list": [
                                    { "fid": "f200", "pid": "dir100", "n": "Ep01.mkv", "s": 4096, "fc": 1, "sha": "SHA200" }
                                ]
                            }
                        })
                        .to_string(),
                    );
                }
                return (
                    200,
                    "application/json",
                    json!({
                        "state": true,
                        "data": {
                            "count": 2,
                            "shareinfo": { "share_title": "Test Share" },
                            "list": [
                                { "cid": "dir100", "pid": "0", "n": "Season 01", "s": 0, "fc": 0 },
                                { "fid": "f101", "pid": "0", "n": "Movie.mkv", "s": 2048, "fc": 1, "sha": "SHA101" }
                            ]
                        }
                    })
                    .to_string(),
                );
            }
            if path.starts_with("/files/getid") {
                return (
                    200,
                    "application/json",
                    json!({ "state": true, "id": "dst999" }).to_string(),
                );
            }
            if path.starts_with("/share/receive") {
                let n = receive_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    return (200, "application/json", json!({ "state": true }).to_string());
                }
                return (
                    200,
                    "application/json",
                    json!({ "state": false, "errno": 4200045, "error": "文件已接收" }).to_string(),
                );
            }
            (404, "application/json", json!({ "state": false }).to_string())
        })
        .await;

        // Seed 115 cookie account in config & re-point driver endpoints to mock server
        {
            let mut cfg = state.config.read().clone();
            cfg.cookies
                .main_cookies
                .push(hexgate_core::config::CookieAccount {
                    name: "main-test".into(),
                    cookie: "UID=1001_A1_1700; CID=cid1; SEID=seid1".into(),
                    enabled: true,
                    ..Default::default()
                });
            state.persist_config(None, cfg).unwrap();
            state.sync_runtime_from_config().unwrap();
        }
        let drv = state
            .pool115
            .primary_driver()
            .expect("115 primary driver must be active");
        let mut eps = drv.client().api_endpoints();
        eps.share_snap = format!("{mock_base}/share/snap");
        eps.share_receive = format!("{mock_base}/share/receive");
        eps.dir_name_2_cid = format!("{mock_base}/files/getid");
        drv.client().set_api_endpoints(eps);

        // Missing link -> 400
        let (st_bad, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/share_list",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST);

        // share_list returns recursive items
        let (st_list, _, body_list) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/share_list",
            Some(&tok),
            Some(json!({
                "params": {
                    "link": "https://115.com/s/swtest1?password=abcd",
                    "max_depth": 4
                }
            })),
        )
        .await;
        assert_eq!(st_list, StatusCode::OK, "share_list body={body_list}");
        let list_val: Value = serde_json::from_str(&body_list).unwrap();
        assert_eq!(list_val["ok"], true);
        assert_eq!(list_val["data"]["share_code"], "swtest1");
        assert_eq!(list_val["data"]["receive_code"], "abcd");
        assert_eq!(list_val["data"]["share_title"], "Test Share");
        let files = list_val["data"]["files"].as_array().unwrap();
        assert_eq!(
            files.len(),
            3,
            "expected root dir + root file + nested file: {files:?}"
        );
        assert!(
            files
                .iter()
                .any(|f| f["id"] == "f200" && f["path"] == "/Season 01/Ep01.mkv")
        );

        // share_transfer transfers root items into /待整理 -> dst999
        let (st_tr1, _, body_tr1) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/share_transfer",
            Some(&tok),
            Some(json!({
                "params": {
                    "link": "https://115.com/s/swtest1?password=abcd",
                    "save_path": "/待整理"
                }
            })),
        )
        .await;
        assert_eq!(st_tr1, StatusCode::OK, "share_transfer body={body_tr1}");
        let tr1: Value = serde_json::from_str(&body_tr1).unwrap();
        assert_eq!(tr1["ok"], true);
        assert_eq!(tr1["data"]["dst_dir_id"], "dst999");
        assert_eq!(tr1["data"]["already_received"], false);
        assert_eq!(tr1["data"]["requested_files"], 2);
        let top: Vec<&str> = tr1["data"]["top_level"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(top, vec!["Movie.mkv", "Season 01"]);

        // Second share_transfer hitting 4200045 -> ok=true with already_received=true
        let (st_tr2, _, body_tr2) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/share_transfer",
            Some(&tok),
            Some(json!({
                "params": {
                    "share_code": "swtest1",
                    "receive_code": "abcd",
                    "save_path": "/待整理",
                    "file_ids": ["f101"],
                    "file_names": ["Movie.mkv"]
                }
            })),
        )
        .await;
        assert_eq!(st_tr2, StatusCode::OK, "share_transfer 2 body={body_tr2}");
        let tr2: Value = serde_json::from_str(&body_tr2).unwrap();
        assert_eq!(tr2["ok"], true);
        assert_eq!(tr2["data"]["already_received"], true);
        assert_eq!(tr2["data"]["top_level"], json!(["Movie.mkv"]));
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p, _)| p.starts_with("/share/receive"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_28_oauth_poll_result_failed_status_uds_callback_and_persist_extra() {
        use tokio::net::UnixListener;

        let (dir, state, app, tok) = test_app_and_token().await;

        // Seed built-in alipan instance + external mockoauth instance
        {
            let mut cfg = state.config.read().clone();
            let mut ali_extra = BTreeMap::new();
            ali_extra.insert(
                "client_id".into(),
                serde_yaml_ng::Value::String("cid-1".into()),
            );
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "ali-p28".into(),
                name: "Ali P28".into(),
                category: "storage".into(),
                plugin_type: "alipan".into(),
                enabled: true,
                extra: ali_extra,
                ..Default::default()
            });
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "ext-oauth-1".into(),
                name: "Ext OAuth".into(),
                category: "storage".into(),
                plugin_type: "mockoauth".into(),
                enabled: true,
                extra: BTreeMap::new(),
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        // (a)+(b) Built-in OAuth start -> pending poll -> failed callback -> poll MUST return "failed" (never "completed") + top-level `result`
        let (st_s, _, body_s) = send_req(
            &app,
            "POST",
            "/api/plugins/alipan/oauth/start",
            Some(&tok),
            Some(json!({ "instance_id": "ali-p28" })),
        )
        .await;
        assert_eq!(st_s, StatusCode::OK, "body={body_s}");
        let st_tok = serde_json::from_str::<Value>(&body_s).unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned();

        let (st_pend, _, body_pend) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/alipan/auth/oauth/status?session_id={st_tok}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_pend, StatusCode::OK, "body={body_pend}");
        assert_eq!(
            serde_json::from_str::<Value>(&body_pend).unwrap()["status"],
            "pending"
        );

        let (st_err_cb, _, _) = send_req(
            &app,
            "GET",
            &format!(
                "/api/plugins/alipan/oauth/callback?state={st_tok}&error=access_denied&error_description=User%20cancelled"
            ),
            None,
            None,
        )
        .await;
        assert_eq!(st_err_cb, StatusCode::BAD_REQUEST);

        let (st_fail_poll, _, body_fail_poll) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/alipan/auth/oauth/status?session_id={st_tok}"),
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_fail_poll, StatusCode::OK, "body={body_fail_poll}");
        let fail_json: Value = serde_json::from_str(&body_fail_poll).unwrap();
        assert_eq!(fail_json["status"], "failed");
        assert_eq!(fail_json["result"]["ok"], false);
        assert_eq!(fail_json["result"]["error"], "access_denied");
        assert!(
            fail_json["message"]
                .as_str()
                .unwrap()
                .contains("User cancelled")
        );

        // (c)+(d) External UDS plugin OAuth callback forwarding + automatic persist_extra persistence
        let sock_path = dir.path().join("mock_oauth.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let cb_received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let cb_rec_srv = cb_received.clone();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let rec = cb_rec_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let body_val: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let resp_body = if first_line.starts_with("GET /v1/health") {
                        json!({
                            "status": "ok",
                            "plugin_id": "mockoauth",
                            "api_version": "vfs.v1",
                            "boot_id": "boot-mockoauth-1"
                        })
                    } else if first_line.starts_with("GET /v1/manifest") {
                        json!({
                            "id": "mockoauth",
                            "category": "storage",
                            "display_name": "Mock OAuth Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "auth_flows": [
                                {
                                    "id": "web_oauth",
                                    "title": "Web OAuth",
                                    "kind": "oauth",
                                    "callback_action": "finish_custom_oauth"
                                }
                            ],
                            "config_schema": {
                                "fields": [
                                    { "key": "oauth_token", "label": "OAuth Token", "type": "password", "secret": true },
                                    { "key": "accounts", "label": "Extra Accounts", "type": "hidden", "secret": true, "hidden": true },
                                    { "key": "account_uid", "label": "Account UID", "type": "text" }
                                ]
                            }
                        })
                    } else if first_line.starts_with("POST /v1/actions/finish_custom_oauth") {
                        rec.lock().unwrap().push(body_val.clone());
                        json!({
                            "ok": true,
                            "message": "外置插件 OAuth 完成",
                            "data": {
                                "instance_id": "ext-oauth-1",
                                "oauth_token": "ext_live_tok_555",
                                "persist_extra": {
                                    "oauth_token": "ext_live_tok_555",
                                    "accounts": "二号 (#2002):ext_live_tok_666",
                                    "account_uid": "uid_42",
                                    "disallowed_field": "should_be_ignored"
                                }
                            }
                        })
                    } else if first_line.starts_with("GET /v1/auth/web_oauth/status") {
                        json!({
                            "session_id": "uds-sess-1",
                            "status": "completed",
                            "result": {
                                "instance_id": "ext-oauth-1",
                                "oauth_token": "ext_live_tok_555",
                                "persist_extra": {
                                    "account_uid": "uid_polled_99"
                                }
                            }
                        })
                    } else {
                        json!({ "ok": true })
                    }
                    .to_string();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("mockoauth", &sock_path)
            .await
            .unwrap();

        // Hit external OAuth callback URL with session path param & query aliases
        let (st_uds_cb, _, html_uds) = send_req(
            &app,
            "GET",
            "/api/plugins/mockoauth/oauth/callback/uds-sess-1?code=ext_code&token=qtok&user_id=u42",
            None,
            None,
        )
        .await;
        assert_eq!(st_uds_cb, StatusCode::OK, "html={html_uds}");
        assert!(html_uds.contains("外置插件 OAuth 完成"));
        assert!(html_uds.contains("自动回传并保存"));

        // Verify UDS plugin received forwarded callback with normalized aliases
        {
            let got = cb_received.lock().unwrap();
            assert_eq!(got.len(), 1);
            let params = &got[0]["params"];
            assert_eq!(params["session_id"], "uds-sess-1");
            assert_eq!(params["code"], "ext_code");
            assert_eq!(params["access_token"], "qtok");
            assert_eq!(params["userid"], "u42");
        }

        // Verify persist_extra persisted allowed fields into config.yaml and filtered unknown keys
        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "ext-oauth-1")
                .unwrap();
            assert_eq!(extra_str(inst, "oauth_token"), "ext_live_tok_555");
            assert_eq!(extra_str(inst, "accounts"), "二号 (#2002):ext_live_tok_666");
            assert_eq!(extra_str(inst, "account_uid"), "uid_42");
            assert!(
                extra_str(inst, "disallowed_field").is_empty(),
                "disallowed_field must not be persisted outside manifest schema"
            );
            let disk_yaml = std::fs::read_to_string(&state.config_path).unwrap();
            assert!(disk_yaml.contains("ext_live_tok_555"));
        }

        // Verify UDS auth poll also returns top-level `result` and auto-persists `persist_extra`
        let (st_uds_poll, _, body_uds_poll) = send_req(
            &app,
            "GET",
            "/api/plugins/mockoauth/auth/web_oauth/status?session_id=uds-sess-1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_uds_poll, StatusCode::OK, "body={body_uds_poll}");
        let uds_poll: Value = serde_json::from_str(&body_uds_poll).unwrap();
        assert_eq!(uds_poll["status"], "completed");
        assert_eq!(uds_poll["result"]["persisted"], true);
        let cfg_after_poll = state.config.read().clone();
        let inst_after = cfg_after_poll
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "ext-oauth-1")
            .unwrap();
        assert_eq!(extra_str(inst_after, "account_uid"), "uid_polled_99");

        state.shutdown_runtime_plugins().await;
    }

    #[tokio::test]
    async fn p1_29_package_check_update_and_upgrade_use_live_system_proxy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (_dir, state, app, tok) = test_app_and_token().await;
        let public_manifest_url = "https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/hexgate/dian115/manifest.json";
        let local_manifest_url = "http://127.0.0.1:18080/manifest.json";

        // 1. Verify resolve_package_proxy_opts:
        //    - When system.proxy is empty, omitted/None stays direct for all URLs.
        //    - When system.proxy is configured, omitted/None inherits it for public URLs
        //      and keeps private/local URLs direct.
        //    - Explicit Some(true) / Some(false) always override auto selection.
        assert_eq!(
            resolve_package_proxy_opts(&state, None, None),
            (false, None)
        );
        assert_eq!(
            resolve_package_proxy_opts(&state, None, Some(public_manifest_url)),
            (false, None)
        );
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = "http://127.0.0.1:19999".into();
            state.persist_config(None, cfg).unwrap();
        }
        assert_eq!(
            resolve_package_proxy_opts(&state, None, None),
            (false, None)
        );
        assert_eq!(
            resolve_package_proxy_opts(&state, None, Some(local_manifest_url)),
            (false, None)
        );
        assert_eq!(
            resolve_package_proxy_opts(&state, None, Some(public_manifest_url)),
            (true, Some("http://127.0.0.1:19999".into()))
        );
        assert_eq!(
            resolve_package_proxy_opts(&state, Some(true), Some(local_manifest_url)),
            (true, Some("http://127.0.0.1:19999".into()))
        );
        assert_eq!(
            resolve_package_proxy_opts(&state, Some(false), Some(public_manifest_url)),
            (false, None)
        );
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = "direct".into();
            state.persist_config(None, cfg).unwrap();
        }
        assert_eq!(
            resolve_package_proxy_opts(&state, None, Some(public_manifest_url)),
            (false, None)
        );
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy.clear();
            state.persist_config(None, cfg).unwrap();
        }

        // 2. Seed an installed.json manifest_url record for a local URL and verify
        //    check-update keeps local URLs direct by default while honoring explicit use_proxy=true.
        let host_plat = crate::pluginhost::host_platform();
        let manifest_json = json!({
            "schema": crate::pluginhost::PLUGIN_PACKAGE_SCHEMA_V1,
            "id": "demo-live-proxy",
            "category": "source",
            "display_name": "Demo Live Proxy",
            "version": "2.0.0",
            "api_version": "vfs.v1",
            "artifacts": {
                host_plat.clone(): {
                    "url": "./demo.bin",
                    "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "size": 128
                }
            }
        })
        .to_string();
        let (mock_base, _) = spawn_mock_http(move |_m, path, _b| {
            if path == "/manifest.json" {
                (200, "application/json", manifest_json.clone())
            } else {
                (404, "text/plain", "not found".into())
            }
        })
        .await;

        let install_root =
            std::path::PathBuf::from(state.plugin_installer.host_info().install_root);
        std::fs::create_dir_all(&install_root).unwrap();
        let installed_meta = json!({
            "version": 1,
            "plugins": {
                "demo-live-proxy": {
                    "id": "demo-live-proxy",
                    "category": "source",
                    "display_name": "Demo Live Proxy",
                    "version": "1.0.0",
                    "api_version": "vfs.v1",
                    "binary_name": "hexgate-source-demo-live-proxy",
                    "binary_path": install_root.join("sources/demo-live-proxy").to_string_lossy(),
                    "sha256": "aaa",
                    "source_url": format!("{mock_base}/manifest.json"),
                    "install_method": "manifest_url",
                    "installed_at": "2026-12-26T00:00:00Z",
                    "updated_at": "2026-12-26T00:00:00Z"
                },
                "demo-public-proxy": {
                    "id": "demo-public-proxy",
                    "category": "source",
                    "display_name": "Demo Public Proxy",
                    "version": "1.0.0",
                    "api_version": "vfs.v1",
                    "binary_name": "hexgate-source-demo-public-proxy",
                    "binary_path": install_root.join("sources/demo-public-proxy").to_string_lossy(),
                    "sha256": "bbb",
                    "source_url": "http://plugin-proxy-test.invalid/manifest.json",
                    "install_method": "manifest_url",
                    "installed_at": "2026-12-26T00:00:00Z",
                    "updated_at": "2026-12-26T00:00:00Z"
                }
            }
        });
        std::fs::write(
            install_root.join("installed.json"),
            serde_json::to_string_pretty(&installed_meta).unwrap(),
        )
        .unwrap();

        // With use_proxy=false (direct), check-update succeeds against local mock manifest
        let (st_direct, _, body_direct) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-live-proxy/check-update",
            Some(&tok),
            Some(json!({ "use_proxy": false })),
        )
        .await;
        assert_eq!(st_direct, StatusCode::OK, "body={body_direct}");
        let direct_val: Value = serde_json::from_str(&body_direct).unwrap();
        assert_eq!(direct_val["has_update"], true);
        assert_eq!(direct_val["latest_version"], "2.0.0");

        // With live invalid proxy URL in config.system.proxy:
        // - local URL with omitted use_proxy stays direct and succeeds against local mock manifest
        // - explicit use_proxy=true MUST attempt live proxy and fail rather than ignoring config.system.proxy!
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = "http://127.0.0.1:1".into();
            state.persist_config(None, cfg).unwrap();
        }
        let (st_default_direct, _, body_default_direct) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-live-proxy/check-update",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(
            st_default_direct,
            StatusCode::OK,
            "local source_url with omitted use_proxy must stay direct even when system.proxy is set: {body_default_direct}"
        );
        let (st_proxied, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-live-proxy/check-update",
            Some(&tok),
            Some(json!({ "use_proxy": true })),
        )
        .await;
        assert_ne!(
            st_proxied,
            StatusCode::OK,
            "check-update with use_proxy=true must honor live config.system.proxy instead of silently bypassing it"
        );

        // 3. Public source_url with omitted use_proxy (`{}`) MUST inherit live config.system.proxy
        //    for both check-update and upgrade (manifest + artifact fetch), while explicit
        //    use_proxy=false bypasses the proxy.
        let proxy_manifest_hits = Arc::new(AtomicUsize::new(0));
        let proxy_artifact_hits = Arc::new(AtomicUsize::new(0));
        let mh = proxy_manifest_hits.clone();
        let ah = proxy_artifact_hits.clone();
        let plat_for_proxy = host_plat.clone();

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_url = format!("http://{proxy_addr}");

        let proxy_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let mh = mh.clone();
                let ah = ah.clone();
                let p = plat_for_proxy.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, content_type, body) = if first_line.contains("/manifest.json") {
                        mh.fetch_add(1, Ordering::SeqCst);
                        let manifest = json!({
                            "schema": crate::pluginhost::PLUGIN_PACKAGE_SCHEMA_V1,
                            "id": "demo-public-proxy",
                            "category": "source",
                            "display_name": "Demo Public Proxy",
                            "version": "2.0.0",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": "http://plugin-proxy-test.invalid/pkg/demo-public-proxy.bin",
                                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                                }
                            }
                        })
                        .to_string();
                        ("200 OK", "application/json", manifest.into_bytes())
                    } else if first_line.contains("/pkg/demo-public-proxy.bin") {
                        ah.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            "application/octet-stream",
                            b"fake-payload-for-sha-mismatch".to_vec(),
                        )
                    } else {
                        ("404 Not Found", "text/plain", b"not found".into())
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = proxy_url;
            state.persist_config(None, cfg).unwrap();
        }

        // 3a. Omitted use_proxy on public check-update routes via system.proxy and succeeds
        let (st_pub_check, _, body_pub_check) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-public-proxy/check-update",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_pub_check, StatusCode::OK, "body={body_pub_check}");
        let pub_check_val: Value = serde_json::from_str(&body_pub_check).unwrap();
        assert_eq!(pub_check_val["has_update"], true);
        assert_eq!(pub_check_val["latest_version"], "2.0.0");
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 1);

        // 3b. Omitted use_proxy on public upgrade routes BOTH manifest and artifact via system.proxy
        //     (stops cleanly at SHA-256 mismatch with 400 rather than 502 network error)
        let (st_pub_upgrade, _, body_pub_upgrade) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-public-proxy/upgrade",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(
            st_pub_upgrade,
            StatusCode::BAD_REQUEST,
            "expected SHA-256 validation error after proxied download, got {st_pub_upgrade}: {body_pub_upgrade}"
        );
        assert!(
            body_pub_upgrade.contains("SHA-256"),
            "expected SHA-256 error message, got: {body_pub_upgrade}"
        );
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 2);
        assert_eq!(proxy_artifact_hits.load(Ordering::SeqCst), 1);

        // 3c. Explicit use_proxy=false bypasses system.proxy (does not hit mock proxy)
        let (st_pub_direct, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/demo-public-proxy/check-update",
            Some(&tok),
            Some(json!({ "use_proxy": false })),
        )
        .await;
        assert_eq!(st_pub_direct, StatusCode::BAD_GATEWAY);
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 2);

        proxy_task.abort();
    }

    #[tokio::test]
    async fn p1_29b_package_list_and_descriptor_prefer_installed_record_version() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let snap = ExternalPluginSnapshot {
            id: "dian115".into(),
            category: "source".into(),
            binary_path: "/plugins/sources/hexgate-source-dian115".into(),
            socket_path: "/run/dian115.sock".into(),
            boot_id: "boot-1".into(),
            source: "external".into(),
            removable: true,
            has_builtin_fallback: false,
            running: true,
            manifest: json!({
                "id": "dian115",
                "category": "source",
                "display_name": "颠影 115",
                "version": "0.1.0",
                "api_version": "vfs.v1"
            }),
        };
        let desc = wrap_external_plugin_descriptor(&snap, "external", json!([]), Some("0.2.2"));
        assert_eq!(desc["version"], "0.2.2");
        assert_eq!(desc["manifest"]["version"], "0.2.2");

        let fallback_desc = wrap_external_plugin_descriptor(&snap, "external", json!([]), None);
        assert_eq!(fallback_desc["version"], "0.1.0");
        assert_eq!(fallback_desc["manifest"]["version"], "0.1.0");

        let install_root =
            std::path::PathBuf::from(state.plugin_installer.host_info().install_root);
        std::fs::create_dir_all(&install_root).unwrap();
        let installed_meta = json!({
            "version": 1,
            "plugins": {
                "dian115": {
                    "id": "dian115",
                    "category": "source",
                    "display_name": "颠影 115",
                    "version": "0.2.2",
                    "api_version": "vfs.v1",
                    "binary_name": "hexgate-source-dian115",
                    "binary_path": install_root.join("sources/hexgate-source-dian115").to_string_lossy(),
                    "sha256": "5dd5c216",
                    "source_url": "https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/hexgate/dian115/manifest.json",
                    "install_method": "manifest_url",
                    "installed_at": "2026-12-28T12:31:32Z",
                    "updated_at": "2026-12-30T05:51:11Z"
                }
            }
        });
        std::fs::write(
            install_root.join("installed.json"),
            serde_json::to_vec_pretty(&installed_meta).unwrap(),
        )
        .unwrap();

        let (st, _, body) = send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        let payload: Value = serde_json::from_str(&body).unwrap();
        let pkg = payload["packages"]
            .as_array()
            .and_then(|arr| arr.iter().find(|item| item["id"] == "dian115"))
            .expect("dian115 package entry");
        assert_eq!(pkg["version"], "0.2.2");
        assert_eq!(pkg["manifest"]["version"], "0.2.2");
        assert_eq!(pkg["can_upgrade"], true);
    }

    #[tokio::test]
    async fn p1_30_dian115_full_ui_and_normalized_console_actions() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // 1. Embedded dian115 UI is the complete 1,117-line Go console (ticket-gated)
        let (st_tk, _, body_tk) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_tk, StatusCode::OK, "ticket={body_tk}");
        let entry_url = serde_json::from_str::<Value>(&body_tk).unwrap()["entry_url"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st_ui, _, html_ui) = send_req(&app, "GET", &entry_url, None, None).await;
        assert_eq!(st_ui, StatusCode::OK);
        assert!(
            html_ui.lines().count() >= 1100,
            "expected full 1117-line Go dian115 UI, got {} lines",
            html_ui.lines().count()
        );
        for marker in [
            "list_big_packages",
            "big_package_detail",
            "list_collections",
            "collection_detail",
            "unlock_share",
            "create_subscription",
            "submit_link",
            "media_summary",
            "total_big_package_remaining",
        ] {
            assert!(html_ui.contains(marker), "dian115 UI missing {marker}");
        }

        // 2. Mock MADREEL portal API (including browser-challenge + Set-Cookie browser-session) to exercise ALL console actions end-to-end
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_base = format!("http://{addr}");
        let recorded = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let rec_clone = recorded.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let rec = rec_clone.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let hdr = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let mut lines = hdr.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_owned();
                    let path = parts.next().unwrap_or("/").to_owned();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < header_end + content_len {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_len).min(buf.len())],
                    )
                    .into_owned();
                    rec.lock()
                        .unwrap()
                        .push((method.clone(), path.clone(), body));

                    let (status, extra_hdr, resp_body) = if path
                        == "/api/portal/auth/browser-challenge"
                    {
                        (
                            200,
                            "",
                            json!({ "code": "ok", "proof": "mock-browser-proof", "ttl": 300 })
                                .to_string(),
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            200,
                            "Set-Cookie: __Host-portal_browser=mock_browser_sess; Path=/\r\n",
                            json!({ "code": "ok", "session_id": "bs-1", "ttl": 300 }).to_string(),
                        )
                    } else if path == "/api/portal/auth/policy" || path == "/api/portal/policy" {
                        (
                            200,
                            "",
                            json!({ "code": "ok", "turnstile_enabled": false }).to_string(),
                        )
                    } else if path == "/api/portal/me" {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "unlock_count": 12,
                                "user": { "id": 7, "username": "neo", "nickname": "Neo", "points": 250, "vip": true, "consecutive_signin": 5 }
                            })
                            .to_string(),
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "entitlements": {
                                    "membership": "member",
                                    "growth": { "level": 4, "name": "影迷", "xp": 320, "elder": false, "signin_days": 20, "age_days": 100 },
                                    "benefits": { "unlock_daily": 20, "big_package_daily": 2, "api_daily": 500, "api_minute": 30 },
                                    "usage": { "date": "2026-12-26", "unlocks": 5, "big_package_unlocks": 1, "api_calls": 10 },
                                    "remaining": { "unlock_daily": 15, "big_package_daily": 1, "api_daily": 490 },
                                    "resets_at": "2026-12-27T00:00:00+08:00"
                                }
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/api/portal/resources?") {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "total": 1,
                                "page": 1,
                                "size": 16,
                                "items": [{
                                    "has_chn_sub": true,
                                    "is_unlocked": false,
                                    "max_size_bytes": 536870912000_i64,
                                    "max_size_human": "500 GB",
                                    "min_unlock_cost": 120,
                                    "share_count": 2,
                                    "resource": {
                                        "id": 88,
                                        "title": "Studio Ghibli Complete 4K",
                                        "description": "Remux Pack",
                                        "poster_url": "https://img/ghibli.jpg",
                                        "unlock_count": 42,
                                        "view_count": 300
                                    }
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/api/portal/resource-detail") {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "resource": {
                                    "id": 88,
                                    "kind": "big_package",
                                    "title": "Studio Ghibli Complete 4K",
                                    "description": "Remux Pack",
                                    "default_unlock_cost": 120,
                                    "unlock_count": 42,
                                    "view_count": 300
                                },
                                "shares": [{
                                    "id": 501,
                                    "resource_id": 88,
                                    "status": "active",
                                    "share_kind": "115",
                                    "title_override": "Ghibli 4K Pack",
                                    "unlock_cost": 120,
                                    "is_unlocked": false,
                                    "total_size_human": "500 GB",
                                    "has_chinese_subtitle": true,
                                    "subtitle_label": "简繁中字"
                                }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/api/portal/collections?") {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "total": 1,
                                "page": 1,
                                "size": 30,
                                "items": [{
                                    "id": 7,
                                    "title": "Top Sci-Fi 4K",
                                    "description": "Curated Sci-Fi",
                                    "item_count": 2,
                                    "unlock_count": 99,
                                    "follower_count": 33,
                                    "owner_nickname": "Curator"
                                }]
                            })
                            .to_string(),
                        )
                    } else if path == "/api/portal/collections/7" {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "collection": {
                                    "id": 7,
                                    "title": "Top Sci-Fi 4K",
                                    "description": "Curated Sci-Fi",
                                    "item_count": 2,
                                    "unlock_count": 99,
                                    "follower_count": 33,
                                    "owner_nickname": "Curator"
                                }
                            })
                            .to_string(),
                        )
                    } else if path == "/api/portal/collections/7/items" {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "items": [
                                    {
                                        "item_id": 1,
                                        "resource_id": 201,
                                        "share_id": 901,
                                        "tmdb_id": 438631,
                                        "media_type": "movie",
                                        "resource_title": "Dune",
                                        "resource_year": 2021,
                                        "file_name": "Dune.2021.2160p.mkv",
                                        "size_human": "60 GB",
                                        "unlock_cost": 10,
                                        "is_unlocked": false,
                                        "status": "active"
                                    },
                                    {
                                        "item_id": 2,
                                        "resource_id": 202,
                                        "share_id": 902,
                                        "tmdb_id": 1396,
                                        "media_type": "tv",
                                        "resource_title": "Breaking Bad",
                                        "resource_year": 2008,
                                        "season": 1,
                                        "seasons": [1, 2],
                                        "title_override": "Breaking Bad S01-S02 4K",
                                        "unlock_cost": 5,
                                        "is_unlocked": false,
                                        "status": "active"
                                    }
                                ]
                            })
                            .to_string(),
                        )
                    } else if path == "/api/portal/unlock" {
                        (
                            200,
                            "",
                            json!({
                                "code": "ok",
                                "payload": {
                                    "url_115": "https://115cdn.com/s/swghibli?password=9999",
                                    "receive_code": "9999",
                                    "share_kind": "115"
                                },
                                "unlock": { "cost_points": 120, "already": false }
                            })
                            .to_string(),
                        )
                    } else {
                        (404, "", json!({ "code": "not_found" }).to_string())
                    };
                    let raw = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = socket.write_all(raw.as_bytes()).await;
                    let _ = socket.write_all(resp_body.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        {
            let mut cfg = state.config.read().clone();
            cfg.plugins.instances.push(PluginInstanceConfig {
                id: "dian115-ui-test".into(),
                name: "Dian115 Console".into(),
                category: "source".into(),
                plugin_type: "dian115".into(),
                enabled: true,
                base_url: mock_base.clone(),
                token: "portal_token=test_tok".into(),
                ..Default::default()
            });
            state.persist_config(None, cfg).unwrap();
        }

        // account_info populates last_known_points on the cached long-lived Dian115Source
        let (st_ai, _, body_ai) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/account_info",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_ai, StatusCode::OK, "account_info={body_ai}");
        assert!(
            state.get_live_dian115_source("dian115-ui-test").is_some(),
            "dian115 action must cache and reuse a long-lived Dian115Source"
        );

        let before_ent_me_calls = recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p == "/api/portal/me")
            .count();
        let before_ent_calls = recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p == "/api/portal/me/entitlements")
            .count();

        // entitlements reuses cached points without duplicate account_info / entitlements upstream calls
        let (st_e, _, body_e) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/entitlements",
            Some(&tok),
            Some(json!({ "params": { "force": true } })),
        )
        .await;
        assert_eq!(st_e, StatusCode::OK, "entitlements={body_e}");
        let ev: Value = serde_json::from_str(&body_e).unwrap();
        assert_eq!(ev["data"]["total_points"], 250);
        assert_eq!(ev["data"]["total_unlock_remaining"], 15);
        assert_eq!(ev["data"]["total_unlock_limit"], 20);
        assert_eq!(ev["data"]["total_big_package_remaining"], 1);
        assert_eq!(ev["data"]["total_big_package_limit"], 2);
        assert_eq!(ev["data"]["accounts"][0]["in_risk_cooldown"], false);
        assert_eq!(
            ev["data"]["accounts"][0]["entitlements"]["level_name"],
            "影迷"
        );
        assert_eq!(
            ev["data"]["accounts"][0]["entitlements"]["unlock_daily_remaining"],
            15
        );
        let after_ent_me_calls = recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p == "/api/portal/me")
            .count();
        let after_ent_calls = recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p == "/api/portal/me/entitlements")
            .count();
        assert_eq!(
            after_ent_me_calls,
            before_ent_me_calls + 1,
            "entitlements aligns with Go handleEntitlementsAction by refreshing /api/portal/me once per account"
        );
        assert_eq!(
            after_ent_calls,
            before_ent_calls + 1,
            "entitlements MUST hit /api/portal/me/entitlements exactly once"
        );

        // list_big_packages (including cost_range & size_range translation + flattened resource fields)
        let (st_bp, _, body_bp) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/list_big_packages",
            Some(&tok),
            Some(json!({ "params": { "q": "Ghibli", "cost_range": "100-199", "size_range": "500-1024" } })),
        )
        .await;
        assert_eq!(st_bp, StatusCode::OK, "list_big_packages={body_bp}");
        let bpv: Value = serde_json::from_str(&body_bp).unwrap();
        assert_eq!(bpv["data"]["total"], 1);
        assert_eq!(bpv["data"]["items"][0]["resource_id"], 88);
        assert_eq!(
            bpv["data"]["items"][0]["title"],
            "Studio Ghibli Complete 4K"
        );
        assert_eq!(bpv["data"]["items"][0]["min_unlock_cost"], 120);
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p, _)| p.contains("min_cost=100")
                    && p.contains("max_cost=199")
                    && p.contains("min_size_gb=500"))
        );

        // big_package_detail (resource.resource_id + shares[*].share_id & title)
        let (st_bpd, _, body_bpd) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/big_package_detail",
            Some(&tok),
            Some(json!({ "params": { "resource_id": 88 } })),
        )
        .await;
        assert_eq!(st_bpd, StatusCode::OK, "big_package_detail={body_bpd}");
        let bpdv: Value = serde_json::from_str(&body_bpd).unwrap();
        assert_eq!(bpdv["data"]["resource"]["resource_id"], 88);
        assert_eq!(bpdv["data"]["shares"][0]["share_id"], 501);
        assert_eq!(
            bpdv["data"]["shares"][0]["title"],
            "Ghibli 4K Pack [简繁中字]"
        );
        assert_eq!(bpdv["data"]["shares"][0]["is_big_package"], true);

        // list_collections (items_range translation)
        let (st_lc, _, body_lc) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/list_collections",
            Some(&tok),
            Some(json!({ "params": { "items_range": "1-9" } })),
        )
        .await;
        assert_eq!(st_lc, StatusCode::OK, "list_collections={body_lc}");
        let lcv: Value = serde_json::from_str(&body_lc).unwrap();
        assert_eq!(lcv["data"]["items"][0]["id"], 7);
        assert_eq!(lcv["data"]["items"][0]["title"], "Top Sci-Fi 4K");

        // collection_detail (unwrapped collection + items + deduplicated media_summary for batch subscribe)
        let (st_cd, _, body_cd) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/collection_detail",
            Some(&tok),
            Some(json!({ "params": { "collection_id": 7 } })),
        )
        .await;
        assert_eq!(st_cd, StatusCode::OK, "collection_detail={body_cd}");
        let cdv: Value = serde_json::from_str(&body_cd).unwrap();
        assert_eq!(cdv["data"]["collection"]["title"], "Top Sci-Fi 4K");
        assert_eq!(cdv["data"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(
            cdv["data"]["items"][0]["display_title"],
            "Dune.2021.2160p.mkv"
        );
        let summary = cdv["data"]["media_summary"].as_array().unwrap();
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0]["tmdb_id"], 438631);
        assert_eq!(summary[0]["media_type"], "movie");
        assert_eq!(summary[1]["tmdb_id"], 1396);
        assert_eq!(summary[1]["media_type"], "tv");
        assert_eq!(summary[1]["seasons"], json!([1, 2]));

        // unlock_share
        let (st_u, _, body_u) = send_req(
            &app,
            "POST",
            "/api/plugins/dian115/instances/dian115-ui-test/actions/unlock_share",
            Some(&tok),
            Some(
                json!({ "params": { "share_id": 501, "resource_id": 88, "is_big_package": true } }),
            ),
        )
        .await;
        assert_eq!(st_u, StatusCode::OK, "unlock_share={body_u}");
        let uv: Value = serde_json::from_str(&body_u).unwrap();
        assert_eq!(uv["ok"], true);
        assert!(uv["data"]["url"].as_str().unwrap().contains("swghibli"));
    }

    #[tokio::test]
    async fn p1_32_pt_save_and_cookie_sync_trigger_rss_discovery() {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let (pt_mock, _) = spawn_mock_http(|_m, path, _b| {
            if path.contains("usercp.php") {
                (
                    200,
                    "text/html; charset=utf-8",
                    "<html><body>Passkey: abcdef0123456789abcdef0123456789</body></html>".into(),
                )
            } else {
                (200, "text/html; charset=utf-8", "<html>ok</html>".into())
            }
        })
        .await;

        // 1. Creating an enabled NexusPHP PT instance with Cookie automatically triggers RSS discovery
        let (st_create, _, body_create) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances",
            Some(&tok),
            Some(json!({
                "id": "pt-auto-create",
                "name": "PT Auto Create",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": pt_mock,
                "token": "c_secure_uid=10; c_secure_pass=xyz",
                "extra": {
                    "site_id": "hdsky",
                    "driver": "nexusphp"
                }
            })),
        )
        .await;
        assert_eq!(st_create, StatusCode::OK, "create body={body_create}");
        let cfg_after_create = state.config.read().clone();
        let created = cfg_after_create
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "pt-auto-create")
            .unwrap();
        assert_eq!(
            extra_str(created, "passkey"),
            "abcdef0123456789abcdef0123456789"
        );
        assert!(
            extra_str(created, "auto_rss_url").contains("passkey=abcdef0123456789abcdef0123456789")
        );

        // 2. Updating a PT instance (adding Cookie when passkey/auto_rss_url blank) triggers RSS discovery
        let (st_seed, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances",
            Some(&tok),
            Some(json!({
                "id": "pt-auto-update",
                "name": "PT Auto Update",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": pt_mock,
                "token": "",
                "extra": {
                    "site_id": "hdsky",
                    "driver": "nexusphp"
                }
            })),
        )
        .await;
        assert_eq!(st_seed, StatusCode::OK);
        assert!(
            extra_str(
                state
                    .config
                    .read()
                    .plugins
                    .instances
                    .iter()
                    .find(|i| i.id == "pt-auto-update")
                    .unwrap(),
                "auto_rss_url"
            )
            .is_empty()
        );

        let (st_upd, _, body_upd) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-auto-update",
            Some(&tok),
            Some(json!({
                "id": "pt-auto-update",
                "name": "PT Auto Update",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": pt_mock,
                "token": "c_secure_uid=20; c_secure_pass=uvw",
                "extra": {
                    "site_id": "hdsky",
                    "driver": "nexusphp"
                }
            })),
        )
        .await;
        assert_eq!(st_upd, StatusCode::OK, "update body={body_upd}");
        let updated = state
            .config
            .read()
            .plugins
            .instances
            .iter()
            .find(|i| i.id == "pt-auto-update")
            .unwrap()
            .clone();
        assert_eq!(
            extra_str(&updated, "passkey"),
            "abcdef0123456789abcdef0123456789"
        );
        assert!(
            extra_str(&updated, "auto_rss_url")
                .contains("passkey=abcdef0123456789abcdef0123456789")
        );

        // 3. PT sync_cookie plugin action saves cookie and triggers RSS discovery
        let (st_seed3, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances",
            Some(&tok),
            Some(json!({
                "id": "pt-auto-sync",
                "name": "PT Auto Sync",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": pt_mock,
                "token": "",
                "extra": {
                    "site_id": "hdsky",
                    "driver": "nexusphp"
                }
            })),
        )
        .await;
        assert_eq!(st_seed3, StatusCode::OK);

        let (st_sync, _, body_sync) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-auto-sync/actions/sync_cookie",
            Some(&tok),
            Some(json!({ "params": { "cookie": "c_secure_uid=30; c_secure_pass=kkk" } })),
        )
        .await;
        assert_eq!(st_sync, StatusCode::OK, "sync_cookie body={body_sync}");
        let sync_val: Value = serde_json::from_str(&body_sync).unwrap();
        assert_eq!(sync_val["data"]["synced"], true);
        assert_eq!(sync_val["data"]["rss_discovered"], true);
        assert!(
            sync_val["data"]["auto_rss_url"]
                .as_str()
                .unwrap()
                .contains("passkey=abcdef0123456789abcdef0123456789")
        );
    }

    #[tokio::test]
    async fn w17_p0_5_update_plugin_instance_preserves_secrets_on_empty_or_mask_and_clears_only_on_sentinel()
     {
        let (_dir, state, app, tok) = test_app_and_token().await;

        // Seed a source plugin instance with password, token, and secret extra fields
        let (st_create, _, body_create) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances",
            Some(&tok),
            Some(json!({
                "id": "pt-secret-keep",
                "name": "PT Secret Keep",
                "plugin_type": "pt",
                "enabled": true,
                "base_url": "https://tracker.example.com",
                "password": "orig-password-1",
                "token": "c_secure_uid=99; c_secure_pass=orig",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": "pk_original_12345",
                    "api_key": "ak_original_67890"
                }
            })),
        )
        .await;
        assert_eq!(st_create, StatusCode::OK, "create={body_create}");
        let created_val: Value = serde_json::from_str(&body_create).unwrap();
        assert_eq!(created_val["instance"]["password"], BULLET_SECRET_SENTINEL);
        assert_eq!(created_val["instance"]["token"], BULLET_SECRET_SENTINEL);
        assert_eq!(
            created_val["instance"]["extra"]["passkey"],
            BULLET_SECRET_SENTINEL
        );

        // 1. Toggle enabled=false while omitting/blanking password, token, passkey, api_key -> MUST preserve all secrets
        let (st_toggle, _, body_toggle) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-secret-keep",
            Some(&tok),
            Some(json!({
                "id": "pt-secret-keep",
                "name": "PT Secret Keep",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": "",
                "token": "",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": ""
                }
            })),
        )
        .await;
        assert_eq!(st_toggle, StatusCode::OK, "toggle={body_toggle}");
        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-secret-keep")
                .unwrap();
            assert!(!inst.enabled);
            assert_eq!(inst.password, "orig-password-1");
            assert_eq!(inst.token, "c_secure_uid=99; c_secure_pass=orig");
            assert_eq!(extra_str(inst, "passkey"), "pk_original_12345");
            assert_eq!(extra_str(inst, "api_key"), "ak_original_67890");
        }

        // 2. Echoing BOTH bullet sentinel ("••••••••") and star sentinel ("********") MUST preserve all secrets
        let (st_mask, _, body_mask) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-secret-keep",
            Some(&tok),
            Some(json!({
                "id": "pt-secret-keep",
                "name": "PT Secret Keep",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": BULLET_SECRET_SENTINEL,
                "token": "********",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": BULLET_SECRET_SENTINEL,
                    "api_key": "********"
                }
            })),
        )
        .await;
        assert_eq!(st_mask, StatusCode::OK, "mask={body_mask}");
        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-secret-keep")
                .unwrap();
            assert_eq!(inst.password, "orig-password-1");
            assert_eq!(inst.token, "c_secure_uid=99; c_secure_pass=orig");
            assert_eq!(extra_str(inst, "passkey"), "pk_original_12345");
            assert_eq!(extra_str(inst, "api_key"), "ak_original_67890");
        }

        // 3. Explicit CLEAR_SECRET_SENTINEL ("__CLEAR__") clears ONLY the targeted secrets
        let (st_clear, _, body_clear) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-secret-keep",
            Some(&tok),
            Some(json!({
                "id": "pt-secret-keep",
                "name": "PT Secret Keep",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": CLEAR_SECRET_SENTINEL,
                "token": "",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": CLEAR_SECRET_SENTINEL,
                    "api_key": ""
                }
            })),
        )
        .await;
        assert_eq!(st_clear, StatusCode::OK, "clear={body_clear}");
        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-secret-keep")
                .unwrap();
            assert_eq!(inst.password, "");
            assert_eq!(inst.token, "c_secure_uid=99; c_secure_pass=orig");
            assert_eq!(extra_str(inst, "passkey"), "");
            assert_eq!(extra_str(inst, "api_key"), "ak_original_67890");
        }
    }

    #[tokio::test]
    async fn w17_p1_11_cookie_qr_account_name_uses_isolated_client_without_mutating_shared_client()
    {
        let (_dir, state, _app, _tok) = test_app_and_token().await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_user_info_url = format!("http://{addr}/user_info");

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let cookie_line = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                        .unwrap_or("");
                    let body = if cookie_line.contains("UID=111_A1_1") {
                        json!({
                            "state": true,
                            "data": { "user_id": 111, "user_name": "Alice" }
                        })
                        .to_string()
                    } else if cookie_line.contains("UID=222_A1_2") {
                        json!({
                            "state": true,
                            "data": { "user_id": 222, "user_name": "Bob" }
                        })
                        .to_string()
                    } else {
                        json!({ "state": false, "error": "unknown cookie" }).to_string()
                    };
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(raw.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let shared = state.shared_qr_pan_client().unwrap();
        let mut eps = shared.api_endpoints();
        eps.user_info = mock_user_info_url;
        shared.set_api_endpoints(eps);
        assert!(shared.credential().is_none());

        let cred_a = Credential {
            uid: "111_A1_1".into(),
            cid: "cid-a".into(),
            seid: "seid-a".into(),
            kid: "kid-a".into(),
        };
        let cred_b = Credential {
            uid: "222_A1_2".into(),
            cid: "cid-b".into(),
            seid: "seid-b".into(),
            kid: "kid-b".into(),
        };

        let (name_a, name_b) = tokio::join!(
            resolve_p115_cookie_account_name(&state, &shared, &cred_a, "fallback-a"),
            resolve_p115_cookie_account_name(&state, &shared, &cred_b, "fallback-b"),
        );
        assert_eq!(name_a, "Alice");
        assert_eq!(name_b, "Bob");
        assert!(
            shared.credential().is_none(),
            "shared_qr_pan_client must NEVER be mutated with a user credential"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn w17_p1_26_bullet_masking_across_crud_and_external_uds_secret_reveal() {
        use tokio::net::UnixListener;

        let (dir, state, app, tok) = test_app_and_token().await;
        let sock_path = dir.path().join("mock_extsec.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.starts_with("GET /v1/health") {
                        json!({
                            "status": "ok",
                            "plugin_id": "extsec",
                            "api_version": "vfs.v1",
                            "boot_id": "boot-extsec-1"
                        })
                        .to_string()
                    } else if first_line.starts_with("GET /v1/manifest") {
                        json!({
                            "id": "extsec",
                            "category": "source",
                            "display_name": "External Secret Schema Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "settings_schema": {
                                "version": 1,
                                "sections": [
                                    {
                                        "id": "vault",
                                        "title": "Vault",
                                        "fields": [
                                            { "key": "vault_passphrase", "label": "Vault Passphrase", "type": "password", "secret": true },
                                            { "key": "vault_region", "label": "Region", "type": "text" }
                                        ]
                                    }
                                ]
                            }
                        })
                        .to_string()
                    } else {
                        json!({ "ok": true }).to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("extsec", &sock_path)
            .await
            .unwrap();

        // 1. Create instance with custom UDS manifest secret key -> masked as BULLET_SECRET_SENTINEL
        let (st_c, _, body_c) = send_req(
            &app,
            "POST",
            "/api/plugins/extsec/instances",
            Some(&tok),
            Some(json!({
                "id": "extsec-1",
                "name": "ExtSec 1",
                "plugin_type": "extsec",
                "enabled": false,
                "password": "pw-1",
                "token": "tk-1",
                "extra": {
                    "vault_passphrase": "my-custom-uds-secret",
                    "vault_region": "ap-east"
                }
            })),
        )
        .await;
        assert_eq!(st_c, StatusCode::OK, "create={body_c}");
        let cv: Value = serde_json::from_str(&body_c).unwrap();
        assert_eq!(cv["instance"]["password"], BULLET_SECRET_SENTINEL);
        assert_eq!(cv["instance"]["token"], BULLET_SECRET_SENTINEL);
        assert_eq!(
            cv["instance"]["extra"]["vault_passphrase"],
            BULLET_SECRET_SENTINEL
        );
        assert_eq!(cv["instance"]["extra"]["vault_region"], "ap-east");

        // 2. GET /api/plugins returns BULLET_SECRET_SENTINEL (never "********")
        let (st_l, _, body_l) = send_req(&app, "GET", "/api/plugins", Some(&tok), None).await;
        assert_eq!(st_l, StatusCode::OK, "list={body_l}");
        let lv: Value = serde_json::from_str(&body_l).unwrap();
        let inst_l = lv["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == "extsec-1")
            .unwrap();
        assert_eq!(inst_l["password"], BULLET_SECRET_SENTINEL);
        assert_eq!(inst_l["token"], BULLET_SECRET_SENTINEL);
        assert_eq!(inst_l["extra"]["vault_passphrase"], BULLET_SECRET_SENTINEL);

        // 3. PUT update leaving UDS manifest secret empty preserves it AND returns BULLET_SECRET_SENTINEL
        let (st_u, _, body_u) = send_req(
            &app,
            "PUT",
            "/api/plugins/extsec/instances/extsec-1",
            Some(&tok),
            Some(json!({
                "id": "extsec-1",
                "name": "ExtSec 1 Updated",
                "plugin_type": "extsec",
                "enabled": false,
                "extra": {
                    "vault_passphrase": "",
                    "vault_region": "us-west"
                }
            })),
        )
        .await;
        assert_eq!(st_u, StatusCode::OK, "update={body_u}");
        let uv: Value = serde_json::from_str(&body_u).unwrap();
        assert_eq!(
            uv["instance"]["extra"]["vault_passphrase"],
            BULLET_SECRET_SENTINEL
        );
        assert_eq!(uv["instance"]["extra"]["vault_region"], "us-west");

        // 4. GET /api/plugins/extsec/secrets/vault_passphrase succeeds (200) and reveals plaintext,
        //    while non-secret field `vault_region` is rejected with 403
        let (st_sec, _, body_sec) = send_req(
            &app,
            "GET",
            "/api/plugins/extsec/secrets/vault_passphrase?instance_id=extsec-1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_sec, StatusCode::OK, "secret={body_sec}");
        let sv: Value = serde_json::from_str(&body_sec).unwrap();
        assert_eq!(sv["value"], "my-custom-uds-secret");

        let (st_nonsec, _, _) = send_req(
            &app,
            "GET",
            "/api/plugins/extsec/secrets/vault_region?instance_id=extsec-1",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_nonsec, StatusCode::FORBIDDEN);

        state.shutdown_runtime_plugins().await;
    }

    #[test]
    fn w17_p1_27_generic_sandbox_html_inlines_css_and_js_without_external_subresources() {
        let manifest = find_builtin_manifest("alipan").expect("alipan manifest must exist");
        let html = render_generic_plugin_sandbox_html(&manifest);
        assert!(html.contains("<style>"), "expected inline <style> block");
        assert!(
            html.contains("--bg:"),
            "expected SANDBOX_COMMON_CSS inlined"
        );
        assert!(html.contains("<script>"), "expected inline <script> block");
        assert!(
            html.contains("hexgate-plugin-bridge"),
            "expected GENERIC_SANDBOX_JS inlined"
        );
        assert!(
            !html.contains("./style.css"),
            "generic sandbox HTML must not reference external ./style.css"
        );
        assert!(
            !html.contains("./app.js"),
            "generic sandbox HTML must not reference external ./app.js"
        );
    }

    #[tokio::test]
    async fn w17_p1_28_build_pt_source_delegates_custom_adapter_id_and_fails_fast_when_missing() {
        let (_dir, state, _app, _tok) = test_app_and_token().await;

        let pkg_json = json!({
            "format_version": 1,
            "id": "custom_alpha",
            "name": "Custom Alpha",
            "version": "1.0.0",
            "domains": ["alpha.example.com"],
            "operations": ["latest", "search"],
            "script": "function latest(ctx) { return []; } function search(ctx) { return []; }"
        })
        .to_string();
        let pkg = hexgate_sources::ptadapter::parse_package_json(pkg_json.as_bytes()).unwrap();
        state
            .custom_pt_adapters_cache
            .write()
            .insert("custom_alpha".into(), (pkg, BTreeMap::new()));

        // 1. `custom_adapter_id` takes priority over `site_id`
        let mut extra_ok = BTreeMap::new();
        extra_ok.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("other_site".into()),
        );
        extra_ok.insert(
            "custom_adapter_id".into(),
            serde_yaml_ng::Value::String("custom_alpha".into()),
        );
        let inst_ok = PluginInstanceConfig {
            id: "pt-custom-alpha".into(),
            name: "PT Custom Alpha".into(),
            category: "source".into(),
            plugin_type: "pt".into(),
            enabled: true,
            base_url: "https://alpha.example.com".into(),
            extra: extra_ok,
            ..Default::default()
        };
        assert!(
            build_pt_source(&state, &inst_ok).is_ok(),
            "build_pt_source must resolve custom_adapter_id from state cache"
        );

        // 2. Missing `custom_adapter_id` MUST fail fast (no silent fallback)
        let mut extra_missing = BTreeMap::new();
        extra_missing.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("hdsky".into()),
        );
        extra_missing.insert(
            "custom_adapter_id".into(),
            serde_yaml_ng::Value::String("nonexistent_adapter".into()),
        );
        let inst_missing = PluginInstanceConfig {
            id: "pt-missing-custom".into(),
            name: "PT Missing Custom".into(),
            category: "source".into(),
            plugin_type: "pt".into(),
            enabled: true,
            base_url: "https://missing.example.com".into(),
            extra: extra_missing,
            ..Default::default()
        };
        assert!(
            build_pt_source(&state, &inst_missing).is_err(),
            "build_pt_source must fail fast when custom_adapter_id is missing"
        );

        // 3. Explicit `driver = custom_script` without matching adapter MUST fail fast
        let mut extra_drv = BTreeMap::new();
        extra_drv.insert(
            "site_id".into(),
            serde_yaml_ng::Value::String("uninstalled_site".into()),
        );
        extra_drv.insert(
            "driver".into(),
            serde_yaml_ng::Value::String(ptcatalog::DRIVER_CUSTOM_SCRIPT.into()),
        );
        let inst_drv = PluginInstanceConfig {
            id: "pt-missing-drv".into(),
            name: "PT Missing Driver".into(),
            category: "source".into(),
            plugin_type: "pt".into(),
            enabled: true,
            base_url: "https://uninstalled.example.com".into(),
            extra: extra_drv,
            ..Default::default()
        };
        assert!(
            build_pt_source(&state, &inst_drv).is_err(),
            "build_pt_source must fail fast when custom_script adapter is absent"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn w17_p1_31_uds_auth_start_injects_system_proxy_and_pt_catalog_includes_sites() {
        use tokio::net::UnixListener;

        let (dir, state, app, tok) = test_app_and_token().await;
        {
            let mut cfg = state.config.read().clone();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
            state.persist_config(None, cfg).unwrap();
        }

        let sock_path = dir.path().join("mock_proxysrc.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cap = captured_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let body_val: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let resp_body = if first_line.starts_with("GET /v1/health") {
                        json!({
                            "status": "ok",
                            "plugin_id": "proxysrc",
                            "api_version": "vfs.v1",
                            "boot_id": "boot-proxysrc-1"
                        })
                    } else if first_line.starts_with("GET /v1/manifest") {
                        json!({
                            "id": "proxysrc",
                            "category": "source",
                            "display_name": "Proxy Source",
                            "version": "1.0.0",
                            "api_version": "vfs.v1"
                        })
                    } else if first_line.starts_with("POST /v1/auth/qr_proxy/start") {
                        cap.lock().unwrap().push(body_val);
                        json!({ "session_id": "ps-1", "status": "pending" })
                    } else {
                        json!({ "ok": true })
                    }
                    .to_string();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("proxysrc", &sock_path)
            .await
            .unwrap();

        // 1a. External UDS auth flow start defaults to direct (no system.proxy injection)
        let (st_auth_dir, _, body_auth_dir) = send_req(
            &app,
            "POST",
            "/api/plugins/proxysrc/auth/qr_proxy/start",
            Some(&tok),
            Some(json!({ "params": {} })),
        )
        .await;
        assert_eq!(st_auth_dir, StatusCode::OK, "auth_start={body_auth_dir}");
        {
            let got = captured.lock().unwrap();
            assert_eq!(got.len(), 1);
            assert!(got[0]["params"].get("proxy_url").is_none());
            assert!(got[0]["params"].get("_proxy_source").is_none());
        }

        // 1b. With use_proxy=true, external UDS auth flow start injects system.proxy into params
        let (st_auth, _, body_auth) = send_req(
            &app,
            "POST",
            "/api/plugins/proxysrc/auth/qr_proxy/start",
            Some(&tok),
            Some(json!({ "params": { "use_proxy": true } })),
        )
        .await;
        assert_eq!(st_auth, StatusCode::OK, "auth_start={body_auth}");
        {
            let got = captured.lock().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(got[1]["params"]["proxy_url"], "http://127.0.0.1:7890");
            assert_eq!(got[1]["params"]["_proxy_source"], "system");
        }

        // 2. PT site catalog response includes `data.sites` aligned with Go/frontend
        let (st_cat, _, body_cat) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/actions/list_site_catalog",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_cat, StatusCode::OK, "catalog={body_cat}");
        let cat_val: Value = serde_json::from_str(&body_cat).unwrap();
        let sites = cat_val["data"]["sites"]
            .as_array()
            .expect("data.sites must be an array");
        assert!(
            sites.len() >= 20,
            "expected >= 20 sites, got {}",
            sites.len()
        );
        assert_eq!(
            cat_val["data"]["total"].as_u64().unwrap() as usize,
            sites.len()
        );

        state.shutdown_runtime_plugins().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn w17_p2_open115_status_ttl_share_retry_ui_ticket_404_and_generic_oauth_uds_forward() {
        use tokio::net::UnixListener;

        // 1. Open115 QR status -2 maps to "expired"
        assert_eq!(map_open115_qr_status(0), "pending");
        assert_eq!(map_open115_qr_status(1), "scanned");
        assert_eq!(map_open115_qr_status(-1), "expired");
        assert_eq!(map_open115_qr_status(-2), "expired");

        // 2. 15-minute TTL pruning for OPEN115_AUTH_SESSIONS & OAUTH_CALLBACK_RESULTS
        let fresh_open_key = format!("w17-open-fresh-{}", Uuid::now_v7().simple());
        let expired_open_key = format!("w17-open-expired-{}", Uuid::now_v7().simple());
        let fresh_cb_key = format!("w17-cb-fresh-{}", Uuid::now_v7().simple());
        let expired_cb_key = format!("w17-cb-expired-{}", Uuid::now_v7().simple());
        OPEN115_AUTH_SESSIONS.insert(
            fresh_open_key.clone(),
            Open115AuthEntry {
                client_id: "cid".into(),
                session: OpenDeviceCodeSession {
                    uid: fresh_open_key.clone(),
                    time: 1,
                    qrcode: "qr".into(),
                    sign: "sig".into(),
                    code_verifier: "ver".into(),
                },
                created_at: Instant::now(),
            },
        );
        record_oauth_callback_result(fresh_cb_key.clone(), json!({ "ok": true }));
        if let Some(old_ts) =
            Instant::now().checked_sub(OPEN115_AUTH_SESSION_TTL + Duration::from_secs(5))
        {
            OPEN115_AUTH_SESSIONS.insert(
                expired_open_key.clone(),
                Open115AuthEntry {
                    client_id: "cid".into(),
                    session: OpenDeviceCodeSession {
                        uid: expired_open_key.clone(),
                        time: 1,
                        qrcode: "qr".into(),
                        sign: "sig".into(),
                        code_verifier: "ver".into(),
                    },
                    created_at: old_ts,
                },
            );
            OAUTH_CALLBACK_RESULTS.insert(
                expired_cb_key.clone(),
                OAuthCallbackResultEntry {
                    payload: json!({ "ok": false }),
                    created_at: old_ts,
                },
            );
            prune_expired_open115_auth_sessions();
            prune_expired_oauth_callback_results();
            assert!(!OPEN115_AUTH_SESSIONS.contains_key(&expired_open_key));
            assert!(!OAUTH_CALLBACK_RESULTS.contains_key(&expired_cb_key));
        }
        assert!(OPEN115_AUTH_SESSIONS.contains_key(&fresh_open_key));
        assert!(OAUTH_CALLBACK_RESULTS.contains_key(&fresh_cb_key));
        OPEN115_AUTH_SESSIONS.remove(&fresh_open_key);
        OAUTH_CALLBACK_RESULTS.remove(&fresh_cb_key);

        let (dir, state, app, tok) = test_app_and_token().await;

        // 3. issue_ui_ticket returns 404 when plugin has no ui_entry
        let (st_404, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/webdav/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_404, StatusCode::NOT_FOUND);

        // 4. share_transfer root snap retry recovers after transient empty snapshot
        let snap_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let snap_calls_srv = snap_calls.clone();
        let (mock_base, _) = spawn_mock_http(move |_m, path, _b| {
            if path.starts_with("/share/snap") {
                let n = snap_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // First two calls (cid="0" + cid="" fallback on attempt 1) return empty; retry succeeds
                if n < 2 {
                    return (
                        200,
                        "application/json",
                        json!({ "state": true, "data": { "count": 0, "list": [] } }).to_string(),
                    );
                }
                return (
                    200,
                    "application/json",
                    json!({
                        "state": true,
                        "data": {
                            "count": 1,
                            "list": [
                                { "fid": "f777", "pid": "0", "n": "Recovered.mkv", "s": 1024, "fc": 1 }
                            ]
                        }
                    })
                    .to_string(),
                );
            }
            (404, "application/json", json!({ "state": false }).to_string())
        })
        .await;
        {
            let mut cfg = state.config.read().clone();
            cfg.cookies
                .main_cookies
                .push(hexgate_core::config::CookieAccount {
                    name: "retry-main".into(),
                    cookie: "UID=2002_A1_1700; CID=c2; SEID=s2".into(),
                    enabled: true,
                    ..Default::default()
                });
            state.persist_config(None, cfg).unwrap();
            state.sync_runtime_from_config().unwrap();
        }
        let drv = state.pool115.primary_driver().unwrap();
        let mut eps = drv.client().api_endpoints();
        eps.share_snap = format!("{mock_base}/share/snap");
        drv.client().set_api_endpoints(eps);
        let (root_files, ids) =
            fetch_root_share_snap_with_retry(&drv, "swretry", "abcd", 3, Duration::from_millis(10))
                .await
                .expect("retry should recover after transient empty snap");
        assert_eq!(ids, vec!["f777".to_owned()]);
        assert_eq!(root_files.len(), 1);
        assert!(snap_calls.load(std::sync::atomic::Ordering::SeqCst) >= 3);

        // 5. Generic `/api/plugins/oauth/callback` forwards to external UDS plugin (with and without plugin_id query param)
        let sock_path = dir.path().join("mock_genoauth.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let cb_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cb_hits_srv = cb_hits.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = cb_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let resp_body = if first_line.starts_with("GET /v1/health") {
                        json!({
                            "status": "ok",
                            "plugin_id": "mockgenoauth",
                            "api_version": "vfs.v1",
                            "boot_id": "boot-mockgenoauth-1"
                        })
                    } else if first_line.starts_with("GET /v1/manifest") {
                        json!({
                            "id": "mockgenoauth",
                            "category": "storage",
                            "display_name": "Mock Generic OAuth",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "auth_flows": [
                                {
                                    "id": "web_oauth",
                                    "title": "Web OAuth",
                                    "kind": "oauth",
                                    "callback_action": "complete_oauth_callback"
                                }
                            ]
                        })
                    } else if first_line.starts_with("POST /v1/actions/complete_oauth_callback") {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        json!({
                            "ok": true,
                            "message": "通用回调已转发外置插件",
                            "data": {}
                        })
                    } else {
                        json!({ "ok": true })
                    }
                    .to_string();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("mockgenoauth", &sock_path)
            .await
            .unwrap();

        let (st_g1, _, html_g1) = send_req(
            &app,
            "GET",
            "/api/plugins/oauth/callback?plugin_id=mockgenoauth&code=c1&state=gen-s1",
            None,
            None,
        )
        .await;
        assert_eq!(st_g1, StatusCode::OK, "html_g1={html_g1}");
        assert!(html_g1.contains("通用回调已转发外置插件"));

        let (st_g2, _, html_g2) = send_req(
            &app,
            "GET",
            "/api/plugins/oauth/callback?code=c2&state=gen-s2",
            None,
            None,
        )
        .await;
        assert_eq!(st_g2, StatusCode::OK, "html_g2={html_g2}");
        assert!(html_g2.contains("通用回调已转发外置插件"));
        assert_eq!(cb_hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        state.shutdown_runtime_plugins().await;
    }

    #[test]
    fn w18_d4_p1_1_dian115_big_package_and_collection_detail_emit_canonical_parseable_external_id()
    {
        // 1. big_package_detail: explicit resource_id + fallback to outer resource_id
        let bp_raw = json!({
            "resource": {
                "id": 500,
                "title": "Demo Pack"
            },
            "shares": [
                {
                    "share_id": 12345,
                    "resource_id": 67890,
                    "title": "Part A"
                },
                {
                    "id": 22222,
                    "title": "Part B"
                }
            ]
        });
        let bp_norm =
            dian115_normalize_big_package_detail_data(&bp_raw, 500, "https://dian115.example");
        let bp_shares = bp_norm["shares"].as_array().unwrap();
        assert_eq!(bp_shares.len(), 2);
        let ext_a = bp_shares[0]["external_id"].as_str().unwrap();
        assert_eq!(ext_a, "dian115:12345:67890");
        assert_eq!(
            hexgate_sources::dian115::parse_external_id(ext_a),
            Some((12345, 67890))
        );
        let ext_b = bp_shares[1]["external_id"].as_str().unwrap();
        assert_eq!(ext_b, "dian115:22222:500");
        assert_eq!(
            hexgate_sources::dian115::parse_external_id(ext_b),
            Some((22222, 500))
        );

        // big_package_detail without resource_id -> canonical "dian115:{share_id}"
        let bp_no_res_raw = json!({
            "resource": { "title": "No Res Pack" },
            "shares": [{ "share_id": 33333, "title": "Bare" }]
        });
        let bp_no_res =
            dian115_normalize_big_package_detail_data(&bp_no_res_raw, 0, "https://dian115.example");
        let ext_c = bp_no_res["shares"][0]["external_id"].as_str().unwrap();
        assert_eq!(ext_c, "dian115:33333");
        assert_eq!(
            hexgate_sources::dian115::parse_external_id(ext_c),
            Some((33333, 0))
        );

        // 2. collection_detail: share_id+resource_id, share_id-only, and missing share_id
        let col_raw = json!({
            "collection": {
                "id": 9,
                "title": "Top Picks"
            },
            "items": [
                {
                    "item_id": 1,
                    "share_id": 888,
                    "resource_id": 999,
                    "resource_title": "Movie"
                },
                {
                    "item_id": 2,
                    "share_id": 777,
                    "resource_id": 0,
                    "resource_title": "Bare Share"
                },
                {
                    "item_id": 3,
                    "share_id": 0,
                    "resource_id": 555,
                    "resource_title": "Unlinked"
                }
            ]
        });
        let col_norm =
            dian115_normalize_collection_detail_data(&col_raw, "https://dian115.example");
        let col_items = col_norm["items"].as_array().unwrap();
        assert_eq!(col_items.len(), 3);
        let col_ext_0 = col_items[0]["external_id"].as_str().unwrap();
        assert_eq!(col_ext_0, "dian115:888:999");
        assert_eq!(
            hexgate_sources::dian115::parse_external_id(col_ext_0),
            Some((888, 999))
        );
        let col_ext_1 = col_items[1]["external_id"].as_str().unwrap();
        assert_eq!(col_ext_1, "dian115:777");
        assert_eq!(
            hexgate_sources::dian115::parse_external_id(col_ext_1),
            Some((777, 0))
        );
        assert_eq!(col_items[2]["external_id"].as_str().unwrap(), "");
    }

    #[tokio::test]
    async fn w18_d4_p1_3_update_plugin_instance_removes_omitted_non_secret_extra_while_preserving_secrets()
     {
        let (_dir, state, app, tok) = test_app_and_token().await;

        let (st_create, _, body_create) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances",
            Some(&tok),
            Some(json!({
                "id": "pt-extra-prune",
                "name": "PT Extra Prune",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": "pw-initial",
                "token": "cookie-initial",
                "extra": {
                    "site_id": "hdsky",
                    "proxy_url": "http://127.0.0.1:7890",
                    "rss_url": "https://tracker.example.com/rss.php?key=1",
                    "passkey": "pk-initial-secret",
                    "api_key": "ak-initial-secret"
                }
            })),
        )
        .await;
        assert_eq!(st_create, StatusCode::OK, "create={body_create}");

        // PUT omitting non-secret optional extra keys (`proxy_url`, `rss_url`) while
        // echoing masked sentinels for secrets and omitting `api_key`.
        let (st_put, _, body_put) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-extra-prune",
            Some(&tok),
            Some(json!({
                "id": "pt-extra-prune",
                "name": "PT Extra Prune",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": BULLET_SECRET_SENTINEL,
                "token": "********",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": BULLET_SECRET_SENTINEL
                }
            })),
        )
        .await;
        assert_eq!(st_put, StatusCode::OK, "put={body_put}");
        let put_val: Value = serde_json::from_str(&body_put).unwrap();
        let resp_extra = put_val["instance"]["extra"].as_object().unwrap();
        assert!(!resp_extra.contains_key("proxy_url"));
        assert!(!resp_extra.contains_key("rss_url"));
        assert_eq!(resp_extra["site_id"], "hdsky");
        assert_eq!(resp_extra["passkey"], BULLET_SECRET_SENTINEL);
        assert_eq!(resp_extra["api_key"], BULLET_SECRET_SENTINEL);

        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-extra-prune")
                .unwrap();
            assert!(!inst.extra.contains_key("proxy_url"));
            assert!(!inst.extra.contains_key("rss_url"));
            assert_eq!(extra_str(inst, "site_id"), "hdsky");
            assert_eq!(inst.password, "pw-initial");
            assert_eq!(inst.token, "cookie-initial");
            assert_eq!(extra_str(inst, "passkey"), "pk-initial-secret");
            assert_eq!(extra_str(inst, "api_key"), "ak-initial-secret");
        }

        // Explicit CLEAR_SECRET_SENTINEL still clears ONLY the targeted secret while
        // keeping removed non-secret keys absent and other secrets intact.
        let (st_clear, _, body_clear) = send_req(
            &app,
            "PUT",
            "/api/plugins/pt/instances/pt-extra-prune",
            Some(&tok),
            Some(json!({
                "id": "pt-extra-prune",
                "name": "PT Extra Prune",
                "plugin_type": "pt",
                "enabled": false,
                "base_url": "https://tracker.example.com",
                "password": "",
                "token": "",
                "extra": {
                    "site_id": "hdsky",
                    "passkey": BULLET_SECRET_SENTINEL,
                    "api_key": CLEAR_SECRET_SENTINEL
                }
            })),
        )
        .await;
        assert_eq!(st_clear, StatusCode::OK, "clear={body_clear}");
        {
            let cfg = state.config.read().clone();
            let inst = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "pt-extra-prune")
                .unwrap();
            assert!(!inst.extra.contains_key("proxy_url"));
            assert!(!inst.extra.contains_key("rss_url"));
            assert_eq!(inst.password, "pw-initial");
            assert_eq!(inst.token, "cookie-initial");
            assert_eq!(extra_str(inst, "passkey"), "pk-initial-secret");
            assert_eq!(extra_str(inst, "api_key"), "");
        }
    }

    #[tokio::test]
    async fn w18_d4_p1_6_p115_offline_actions_support_array_urls_and_list_delete_clear() {
        // 1. Unit-verify offline URL parsing across JSON array, comma/newline string, and single `url`
        assert_eq!(
            parse_p115_offline_urls(&json!({
                "urls": [
                    "  magnet:?xt=urn:btih:aaa  ",
                    "magnet:?xt=urn:btih:bbb\r\nmagnet:?xt=urn:btih:ccc",
                    "   "
                ]
            })),
            vec![
                "magnet:?xt=urn:btih:aaa".to_owned(),
                "magnet:?xt=urn:btih:bbb".to_owned(),
                "magnet:?xt=urn:btih:ccc".to_owned(),
            ]
        );
        assert_eq!(
            parse_p115_offline_urls(&json!({
                "urls": "magnet:?xt=1, https://example.com/a.torrent\n  magnet:?xt=2  "
            })),
            vec![
                "magnet:?xt=1".to_owned(),
                "https://example.com/a.torrent".to_owned(),
                "magnet:?xt=2".to_owned(),
            ]
        );
        assert_eq!(
            parse_p115_offline_urls(&json!({ "url": "  magnet:?xt=onlyone  " })),
            vec!["magnet:?xt=onlyone".to_owned()]
        );
        assert!(parse_p115_offline_urls(&json!({ "urls": [" ", ""] })).is_empty());

        // 2. End-to-end HTTP dispatch against mock 115 offline endpoints
        let (_dir, state, app, tok) = test_app_and_token().await;
        let (mock_base, recorded) = spawn_mock_http(move |_method, path, _body| {
            if path.starts_with("/offline/space") {
                return (
                    200,
                    "application/json",
                    json!({ "state": true, "sign": "mock-sign", "time": "1700000115" }).to_string(),
                );
            }
            if path.starts_with("/offline/add_batch") {
                return (
                    200,
                    "application/json",
                    json!({
                        "state": true,
                        "result": [
                            { "state": true, "info_hash": "hash_arr_1" },
                            { "state": true, "info_hash": "hash_arr_2" }
                        ]
                    })
                    .to_string(),
                );
            }
            if path.starts_with("/offline/add_single") {
                return (
                    200,
                    "application/json",
                    json!({ "state": true, "info_hash": "hash_single_1" }).to_string(),
                );
            }
            if path.starts_with("/offline/list") {
                return (
                    200,
                    "application/json",
                    json!({
                        "state": true,
                        "page": 2,
                        "page_count": 3,
                        "page_row": 10,
                        "count": 21,
                        "total": 100,
                        "quota": 80,
                        "tasks": [
                            {
                                "info_hash": "hash_arr_1",
                                "name": "Sample.mkv",
                                "size": 4096,
                                "url": "magnet:?xt=urn:btih:aaa",
                                "status": 2,
                                "percentDone": 100.0,
                                "file_id": "fid1",
                                "wp_path_id": "999"
                            }
                        ]
                    })
                    .to_string(),
                );
            }
            if path.starts_with("/offline/del") || path.starts_with("/offline/clear") {
                return (
                    200,
                    "application/json",
                    json!({ "state": true }).to_string(),
                );
            }
            (
                404,
                "application/json",
                json!({ "state": false }).to_string(),
            )
        })
        .await;

        {
            let mut cfg = state.config.read().clone();
            cfg.cookies
                .main_cookies
                .push(hexgate_core::config::CookieAccount {
                    name: "offline-main".into(),
                    cookie: "UID=3003_A1_1700; CID=c3; SEID=s3".into(),
                    enabled: true,
                    ..Default::default()
                });
            state.persist_config(None, cfg).unwrap();
            state.sync_runtime_from_config().unwrap();
        }
        let drv = state.pool115.primary_driver().unwrap();
        let mut eps = drv.client().api_endpoints();
        eps.offline_space = format!("{mock_base}/offline/space");
        eps.offline_add_single = format!("{mock_base}/offline/add_single");
        eps.offline_add_batch = format!("{mock_base}/offline/add_batch");
        eps.offline_list = format!("{mock_base}/offline/list");
        eps.offline_del = format!("{mock_base}/offline/del");
        eps.offline_clear = format!("{mock_base}/offline/clear");
        drv.client().set_api_endpoints(eps);

        // offline_add with JSON array `urls`
        let (st_add, _, body_add) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/offline_add",
            Some(&tok),
            Some(json!({
                "urls": ["magnet:?xt=urn:btih:aaa", "magnet:?xt=urn:btih:bbb"],
                "dir_id": "999"
            })),
        )
        .await;
        assert_eq!(st_add, StatusCode::OK, "offline_add={body_add}");
        let add_val: Value = serde_json::from_str(&body_add).unwrap();
        assert_eq!(add_val["ok"], true);
        assert_eq!(
            add_val["data"]["hashes"],
            json!(["hash_arr_1", "hash_arr_2"])
        );

        // offline_add with empty array -> 400
        let (st_empty, _, _) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/offline_add",
            Some(&tok),
            Some(json!({ "urls": ["  "] })),
        )
        .await;
        assert_eq!(st_empty, StatusCode::BAD_REQUEST);

        // offline_list
        let (st_list, _, body_list) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/offline_list",
            Some(&tok),
            Some(json!({ "page": 2 })),
        )
        .await;
        assert_eq!(st_list, StatusCode::OK, "offline_list={body_list}");
        let list_val: Value = serde_json::from_str(&body_list).unwrap();
        assert_eq!(list_val["ok"], true);
        assert_eq!(list_val["data"]["page"], 2);
        assert_eq!(list_val["data"]["count"], 21);
        assert_eq!(list_val["data"]["tasks"][0]["info_hash"], "hash_arr_1");
        assert_eq!(list_val["data"]["tasks"][0]["name"], "Sample.mkv");

        // offline_delete
        let (st_del, _, body_del) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/offline_delete",
            Some(&tok),
            Some(json!({
                "hashes": ["hash_arr_1", "hash_arr_2"],
                "delete_files": true
            })),
        )
        .await;
        assert_eq!(st_del, StatusCode::OK, "offline_delete={body_del}");
        let del_val: Value = serde_json::from_str(&body_del).unwrap();
        assert_eq!(del_val["ok"], true);
        assert_eq!(del_val["data"]["deleted"], 2);
        assert_eq!(del_val["data"]["delete_files"], true);

        // offline_clear
        let (st_clr, _, body_clr) = send_req(
            &app,
            "POST",
            "/api/plugins/115/actions/offline_clear",
            Some(&tok),
            Some(json!({ "clear_flag": 4 })),
        )
        .await;
        assert_eq!(st_clr, StatusCode::OK, "offline_clear={body_clr}");
        let clr_val: Value = serde_json::from_str(&body_clr).unwrap();
        assert_eq!(clr_val["ok"], true);
        assert_eq!(clr_val["data"]["clear_flag"], 4);

        let reqs = recorded.lock().unwrap();
        assert!(reqs.iter().any(|(_, p, b)| {
            p.starts_with("/offline/add_batch")
                && b.contains("wp_path_id=999")
                && b.contains("url%5B0%5D=")
                && b.contains("url%5B1%5D=")
        }));
        assert!(reqs.iter().any(|(_, p, _)| p == "/offline/list?page=2"));
        assert!(reqs.iter().any(|(_, p, b)| {
            p.starts_with("/offline/del")
                && b.contains("hash%5B0%5D=hash_arr_1")
                && b.contains("hash%5B1%5D=hash_arr_2")
                && b.contains("flag=1")
        }));
        assert!(
            reqs.iter()
                .any(|(_, p, b)| p.starts_with("/offline/clear") && b.contains("flag=4"))
        );
    }

    #[tokio::test]
    async fn w18_d4_p2_6_ui_asset_root_serves_ticket_custom_entry_path() {
        use tokio::net::UnixListener;

        let (dir, state, app, tok) = test_app_and_token().await;
        let sock_path = dir.path().join("mock_customui.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let (status_line, ct, body) = if first_line.starts_with("GET /v1/health") {
                        (
                            "200 OK",
                            "application/json",
                            json!({
                                "status": "ok",
                                "plugin_id": "customui",
                                "api_version": "vfs.v1",
                                "boot_id": "boot-customui-1"
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/manifest") {
                        (
                            "200 OK",
                            "application/json",
                            json!({
                                "id": "customui",
                                "category": "source",
                                "display_name": "Custom UI Plugin",
                                "version": "1.0.0",
                                "api_version": "vfs.v1",
                                "ui_entry": {
                                    "enabled": true,
                                    "entry_path": "/app/panel.html"
                                }
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/ui-assets/app/panel.html") {
                        (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "<h1>Custom Panel Entry</h1>".to_owned(),
                        )
                    } else if first_line.starts_with("GET /v1/ui-assets/app/sub.js") {
                        (
                            "200 OK",
                            "application/javascript; charset=utf-8",
                            "console.log('custom-sub');".to_owned(),
                        )
                    } else {
                        (
                            "404 Not Found",
                            "application/json",
                            json!({ "error": format!("unexpected asset: {first_line}") })
                                .to_string(),
                        )
                    };
                    let raw = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                });
            }
        });

        state
            .plugin_host
            .attach_socket("customui", &sock_path)
            .await
            .expect("attach customui socket");

        // Mint ticket #1 and hit `/api/plugins/customui/ui-assets?ticket=...` root URL
        let (st_t1, _, body_t1) = send_req(
            &app,
            "POST",
            "/api/plugins/customui/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_t1, StatusCode::OK, "t1={body_t1}");
        let v_t1: Value = serde_json::from_str(&body_t1).unwrap();
        assert_eq!(v_t1["entry_path"], "app/panel.html");
        assert!(
            v_t1["entry_url"]
                .as_str()
                .unwrap()
                .starts_with("/api/plugins/customui/ui-assets/app/panel.html?ticket=")
        );
        let tk1 = v_t1["ticket"].as_str().unwrap();

        let (st_root, hdr_root, body_root) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/customui/ui-assets?ticket={tk1}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_root, StatusCode::OK, "root={body_root}");
        assert!(
            hdr_root
                .get(CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert!(body_root.contains("<h1>Custom Panel Entry</h1>"));

        // Mint ticket #2 and hit `/third-party-tools/plugin/customui?ticket=...` root URL
        let (st_t2, _, body_t2) = send_req(
            &app,
            "POST",
            "/api/plugins/customui/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_t2, StatusCode::OK, "t2={body_t2}");
        let tk2 = serde_json::from_str::<Value>(&body_t2).unwrap()["ticket"]
            .as_str()
            .unwrap()
            .to_owned();

        let (st_tp, _, body_tp) = send_req(
            &app,
            "GET",
            &format!("/third-party-tools/plugin/customui?ticket={tk2}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_tp, StatusCode::OK, "third_party_root={body_tp}");
        assert!(body_tp.contains("<h1>Custom Panel Entry</h1>"));

        // Mint ticket #3 and verify explicit sub-asset still resolves directly
        let (st_t3, _, body_t3) = send_req(
            &app,
            "POST",
            "/api/plugins/customui/ui-ticket",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_t3, StatusCode::OK, "t3={body_t3}");
        let tk3 = serde_json::from_str::<Value>(&body_t3).unwrap()["ticket"]
            .as_str()
            .unwrap()
            .to_owned();

        let (st_sub, _, body_sub) = send_req(
            &app,
            "GET",
            &format!("/api/plugins/customui/ui-assets/app/sub.js?ticket={tk3}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_sub, StatusCode::OK, "sub={body_sub}");
        assert!(body_sub.contains("console.log('custom-sub');"));

        state.shutdown_runtime_plugins().await;
    }

    #[test]
    fn d6_p2_3_plugin_auth_sessions_prune_expired_and_cap_capacity() {
        let now = Instant::now();
        let ttl = PLUGIN_AUTH_SESSION_TTL;

        // 1. GuangyaAuthEntry: TTL pruning + capacity cap (256)
        let gy_map: DashMap<String, GuangyaAuthEntry> = DashMap::new();
        let mk_gy = |created_at: Instant| GuangyaAuthEntry {
            cfg: GuangyaConfig::default(),
            code: GuangyaDeviceCode {
                device_code: "dc".into(),
                user_code: "uc".into(),
                expires_in: 600,
                interval: 5,
                verification_url: "https://example.invalid".into(),
                verification_uri_complete: "https://example.invalid?c=uc".into(),
                device_id: "dev1".into(),
            },
            created_at,
        };
        gy_map.insert(
            "gy-expired".into(),
            mk_gy(now - (ttl + Duration::from_secs(10))),
        );
        gy_map.insert("gy-active".into(), mk_gy(now - Duration::from_secs(60)));
        prune_and_insert_timed_session(
            &gy_map,
            "gy-fresh".into(),
            mk_gy(now),
            now,
            ttl,
            MAX_PLUGIN_AUTH_SESSIONS,
            |v| v.created_at,
        );
        assert!(!gy_map.contains_key("gy-expired"));
        assert!(gy_map.contains_key("gy-active"));
        assert!(gy_map.contains_key("gy-fresh"));

        for i in 0..260u64 {
            let t = now + Duration::from_millis(i + 1);
            prune_and_insert_timed_session(
                &gy_map,
                format!("gy-cap-{i:03}"),
                mk_gy(t),
                t,
                ttl,
                MAX_PLUGIN_AUTH_SESSIONS,
                |v| v.created_at,
            );
        }
        assert_eq!(gy_map.len(), MAX_PLUGIN_AUTH_SESSIONS);
        assert!(!gy_map.contains_key("gy-active"));
        assert!(!gy_map.contains_key("gy-cap-003"));
        assert!(gy_map.contains_key("gy-cap-004"));
        assert!(gy_map.contains_key("gy-cap-259"));

        // 2. CookieQrMeta: TTL pruning + capacity cap (shared helper used by CLOUD189/COOKIE_QR_META)
        let meta_map: DashMap<String, CookieQrMeta> = DashMap::new();
        let mk_meta = |created_at: Instant| CookieQrMeta {
            auto_complete: true,
            app: "web".into(),
            created_at,
        };
        meta_map.insert(
            "meta-expired".into(),
            mk_meta(now - (ttl + Duration::from_secs(10))),
        );
        meta_map.insert("meta-active".into(), mk_meta(now - Duration::from_secs(30)));
        prune_and_insert_timed_session(
            &meta_map,
            "meta-fresh".into(),
            mk_meta(now),
            now,
            COOKIE_QR_META_TTL,
            4,
            |v| v.created_at,
        );
        assert!(!meta_map.contains_key("meta-expired"));
        assert!(meta_map.contains_key("meta-active"));
        assert!(meta_map.contains_key("meta-fresh"));
        for i in 0..5u64 {
            let t = now + Duration::from_millis(i + 1);
            prune_and_insert_timed_session(
                &meta_map,
                format!("meta-cap-{i}"),
                mk_meta(t),
                t,
                COOKIE_QR_META_TTL,
                4,
                |v| v.created_at,
            );
        }
        assert_eq!(meta_map.len(), 4);
        assert!(!meta_map.contains_key("meta-active"));
        assert!(!meta_map.contains_key("meta-cap-0"));
        assert!(meta_map.contains_key("meta-cap-1"));
        assert!(meta_map.contains_key("meta-cap-4"));

        // 3. AlipanAuthEntry: TTL pruning + capacity cap
        let ali_map: DashMap<String, AlipanAuthEntry> = DashMap::new();
        let mk_ali = |created_at: Instant| AlipanAuthEntry {
            cfg: AlipanConfig::default(),
            session: AlipanQrSession {
                sid: "sid1".into(),
                qr_code_url: "https://example.invalid/ali".into(),
                base_url: "https://openapi.alipan.com".into(),
                client_id: "cid".into(),
                client_secret: "csec".into(),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(15),
            },
            created_at,
        };
        ali_map.insert(
            "ali-expired".into(),
            mk_ali(now - (ttl + Duration::from_secs(10))),
        );
        ali_map.insert("ali-active".into(), mk_ali(now - Duration::from_secs(30)));
        prune_and_insert_timed_session(
            &ali_map,
            "ali-fresh".into(),
            mk_ali(now),
            now,
            ttl,
            4,
            |v| v.created_at,
        );
        assert!(!ali_map.contains_key("ali-expired"));
        assert!(ali_map.contains_key("ali-active"));
        assert!(ali_map.contains_key("ali-fresh"));
        for i in 0..5u64 {
            let t = now + Duration::from_millis(i + 1);
            prune_and_insert_timed_session(
                &ali_map,
                format!("ali-cap-{i}"),
                mk_ali(t),
                t,
                ttl,
                4,
                |v| v.created_at,
            );
        }
        assert_eq!(ali_map.len(), 4);
        assert!(!ali_map.contains_key("ali-active"));
        assert!(!ali_map.contains_key("ali-cap-0"));
        assert!(ali_map.contains_key("ali-cap-1"));
        assert!(ali_map.contains_key("ali-cap-4"));
    }

    #[tokio::test]
    async fn wave21_b2_d4_p2_1_remote_instance_config_delegates_unified_proxy_rules() {
        let (_dir, state, _app, _tok) = test_app_and_token().await;
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
        }

        // 1a. Empty string `proxy_url: ""` with use_proxy=false stays direct (no system.proxy injection)
        let mut extra_empty = BTreeMap::new();
        extra_empty.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
        let src_public = PluginInstanceConfig {
            id: "src-pub".into(),
            name: "Public Source".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://tracker.example.org".into(),
            extra: extra_empty,
            ..Default::default()
        };
        let out_pub_default =
            build_remote_instance_config_json(&state, &src_public, "src-pub", "pt");
        assert_eq!(out_pub_default["extra"]["proxy_url"], "");
        assert!(out_pub_default["extra"].get("_proxy_source").is_none());

        // 1b. With use_proxy=true, public source plugin inherits system.proxy
        let src_public_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..src_public
        };
        let out_pub =
            build_remote_instance_config_json(&state, &src_public_proxied, "src-pub", "pt");
        assert_eq!(out_pub["extra"]["proxy_url"], "http://127.0.0.1:7890");
        assert_eq!(out_pub["extra"]["_proxy_source"], "system");

        // 2. Private `base_url` with use_proxy=false does NOT inherit system.proxy
        let mut extra_lan = BTreeMap::new();
        extra_lan.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
        let src_lan = PluginInstanceConfig {
            id: "src-lan".into(),
            name: "LAN Source".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://192.168.1.50:8888".into(),
            extra: extra_lan,
            ..Default::default()
        };
        let out_lan = build_remote_instance_config_json(&state, &src_lan, "src-lan", "pansou");
        assert_eq!(out_lan["extra"]["proxy_url"], "");
        assert!(out_lan["extra"].get("_proxy_source").is_none());

        // 3. Storage plugin defaults to direct (use_proxy=false), and opts in when use_proxy=true
        let storage_inst = PluginInstanceConfig {
            id: "stor-1".into(),
            name: "WebDAV".into(),
            plugin_type: "webdav".into(),
            category: "storage".into(),
            enabled: true,
            base_url: "https://dav.example.org".into(),
            ..Default::default()
        };
        let out_stor = build_remote_instance_config_json(&state, &storage_inst, "stor-1", "webdav");
        assert!(out_stor["extra"].get("proxy_url").is_none());
        assert!(out_stor["extra"].get("_proxy_source").is_none());

        let storage_inst_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..storage_inst
        };
        let out_stor_proxied =
            build_remote_instance_config_json(&state, &storage_inst_proxied, "stor-1", "webdav");
        assert_eq!(
            out_stor_proxied["extra"]["proxy_url"],
            "http://127.0.0.1:7890"
        );
        assert_eq!(out_stor_proxied["extra"]["_proxy_source"], "system");
    }

    #[test]
    fn wave21_b2_d6_p2_1_oauth_callback_results_enforces_256_hard_cap() {
        let prefix = format!("wave21-b2-oauth-cb-{}-", Uuid::now_v7().simple());
        let now = Instant::now();
        // Use timestamps strictly older than `now` for the test flood so oldest entries are
        // deterministic and never evict any unrelated concurrent test's fresh entries.
        let base_ts = now - Duration::from_secs(600);
        let mut inserted_keys = Vec::new();

        // Insert 1 expired entry (> 15 min TTL)
        let expired_key = format!("{prefix}expired");
        OAUTH_CALLBACK_RESULTS.insert(
            expired_key.clone(),
            OAuthCallbackResultEntry {
                payload: json!({ "ok": false }),
                created_at: now - (OAUTH_CALLBACK_RESULT_TTL + Duration::from_secs(30)),
            },
        );
        inserted_keys.push(expired_key.clone());

        // Insert MAX_PLUGIN_AUTH_SESSIONS + 10 entries with monotonically increasing timestamps
        let total = MAX_PLUGIN_AUTH_SESSIONS + 10;
        for i in 0..total {
            let key = format!("{prefix}{i:04}");
            let ts = base_ts + Duration::from_millis(i as u64 + 1);
            record_oauth_callback_result_at(key.clone(), json!({ "idx": i }), ts);
            inserted_keys.push(key);
        }

        // Also invoke the real `record_oauth_callback_result` entrypoint to verify it enforces
        // both TTL pruning and the MAX_PLUGIN_AUTH_SESSIONS hard cap.
        let newest_key = format!("{prefix}newest");
        record_oauth_callback_result(newest_key.clone(), json!({ "ok": true }));
        inserted_keys.push(newest_key.clone());

        assert!(
            OAUTH_CALLBACK_RESULTS.len() <= MAX_PLUGIN_AUTH_SESSIONS,
            "OAUTH_CALLBACK_RESULTS len {} exceeded hard cap {}",
            OAUTH_CALLBACK_RESULTS.len(),
            MAX_PLUGIN_AUTH_SESSIONS
        );
        assert!(
            !OAUTH_CALLBACK_RESULTS.contains_key(&expired_key),
            "expired OAuth callback entry must be pruned"
        );
        // The oldest 11 test entries (0000..=0010) must have been evicted to stay within 256
        for i in 0..11 {
            let old_key = format!("{prefix}{i:04}");
            assert!(
                !OAUTH_CALLBACK_RESULTS.contains_key(&old_key),
                "oldest OAuth callback key {old_key} must be evicted once >256 entries are stored"
            );
        }
        assert!(
            OAUTH_CALLBACK_RESULTS.contains_key(&newest_key),
            "newest OAuth callback key must be retained"
        );

        // Cleanup all test keys from global static map
        for k in inserted_keys {
            OAUTH_CALLBACK_RESULTS.remove(&k);
        }
    }

    #[tokio::test]
    async fn wave23_b4_pt_direct_actions_persist_keepalive_and_checkin_status() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, state, app, tok) = test_app_and_token().await;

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
                        "<html><body>Welcome back, <a href=\"userdetails.php?id=99\">DirectActionUser</a> | <a href=\"logout.php\">Logout</a></body></html>"
                    }
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = ck_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>这是您的第 7 次签到，已连续签到 7 天，本次签到获得 25 魔力值</body></html>"
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });
        let base_url = format!("http://{addr}");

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
                id: "pt-direct-act".into(),
                name: "DirectActionPT".into(),
                plugin_type: "pt".into(),
                category: "source".into(),
                enabled: true,
                base_url,
                token: "c_secure_uid=99; c_secure_pass=xyz".into(),
                extra,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        // 1. Direct `keepalive` action must persist into `pt_keepalive_status` and advance `next_keepalive_at`.
        let (st, _, raw) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-direct-act/actions/keepalive",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "keepalive raw={raw}");
        let body: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["ok"], true, "keepalive body={body}");
        assert_eq!(ka_hits.load(Ordering::SeqCst), 1);

        let persisted_after_ka = crate::scheduler::load_pt_keepalive_persisted_state(&state).await;
        let rec_ka = persisted_after_ka
            .sites
            .get("pt-direct-act")
            .expect("pt-direct-act persisted after direct keepalive");
        assert_eq!(rec_ka.last_keepalive_status, "ok");
        assert!(!rec_ka.last_keepalive_at.is_empty());
        assert!(!rec_ka.next_keepalive_at.is_empty());
        assert_eq!(rec_ka.total_keepalives, 1);

        // 2. Direct `checkin` action must persist into `pt_keepalive_status` and advance `last_checkin_date` / `next_checkin_at`.
        let (st, _, raw) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-direct-act/actions/checkin",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "checkin raw={raw}");
        let body: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(body["ok"], true, "checkin body={body}");
        assert_eq!(ck_hits.load(Ordering::SeqCst), 1);

        let persisted_after_ck = crate::scheduler::load_pt_keepalive_persisted_state(&state).await;
        let rec_ck = persisted_after_ck
            .sites
            .get("pt-direct-act")
            .expect("pt-direct-act persisted after direct checkin");
        assert!(
            matches!(rec_ck.last_checkin_status.as_str(), "ok" | "already_signed"),
            "unexpected checkin status: {}",
            rec_ck.last_checkin_status
        );
        assert!(!rec_ck.last_checkin_date.is_empty());
        assert!(!rec_ck.next_checkin_at.is_empty());
        assert_eq!(rec_ck.total_checkins, 1);
        assert_eq!(rec_ck.total_keepalives, 1);
        assert_eq!(rec_ck.last_keepalive_status, "ok");
    }

    #[tokio::test]
    async fn wave23_b4_third_party_storage_cfg_inherits_global_proxy_and_lan_direct() {
        let (_dir, state, _app, _tok) = test_app_and_token().await;
        let sys_proxy = "http://127.0.0.1:7890";
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = sys_proxy.into();
        }

        // 1. Third-party cloud storage builders default to direct when use_proxy=false,
        //    inherit global `system.proxy` when use_proxy=true, and preserve explicit `"direct"` or custom proxy overrides.
        let mk_inst = |kind: &str, base_url: &str, use_proxy: bool, proxy: Option<&str>| {
            let mut extra = BTreeMap::new();
            if let Some(p) = proxy {
                extra.insert("proxy_url".into(), serde_yaml_ng::Value::String(p.into()));
            }
            PluginInstanceConfig {
                id: format!("inst-{kind}"),
                name: format!("Inst {kind}"),
                plugin_type: kind.into(),
                category: "storage".into(),
                enabled: true,
                use_proxy,
                base_url: base_url.into(),
                extra,
                ..Default::default()
            }
        };

        assert_eq!(
            build_alipan_cfg(&state, &mk_inst("alipan", "", false, None)).proxy_url,
            ""
        );
        assert_eq!(
            build_alipan_cfg(&state, &mk_inst("alipan", "", true, None)).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_alipan_cfg(&state, &mk_inst("alipan", "", true, Some("direct"))).proxy_url,
            "direct"
        );
        assert_eq!(
            build_alipan_cfg(
                &state,
                &mk_inst("alipan", "", false, Some("http://10.0.0.2:8080"))
            )
            .proxy_url,
            "http://10.0.0.2:8080"
        );

        assert_eq!(
            build_pan123_cfg(&state, &mk_inst("123pan", "", false, None)).proxy_url,
            ""
        );
        assert_eq!(
            build_pan123_cfg(&state, &mk_inst("123pan", "", true, None)).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_pan123_cfg(&state, &mk_inst("123pan", "", true, Some("direct"))).proxy_url,
            "direct"
        );

        assert_eq!(
            build_cloud189_cfg(&state, &mk_inst("cloud189", "", false, None)).proxy_url,
            ""
        );
        assert_eq!(
            build_cloud189_cfg(&state, &mk_inst("cloud189", "", true, None)).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_cloud189_cfg(&state, &mk_inst("cloud189", "", true, Some("direct"))).proxy_url,
            "direct"
        );

        assert_eq!(
            build_guangya_cfg(&state, &mk_inst("guangyapan", "", false, None)).proxy_url,
            ""
        );
        assert_eq!(
            build_guangya_cfg(&state, &mk_inst("guangyapan", "", true, None)).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_guangya_cfg(&state, &mk_inst("guangyapan", "", true, Some("direct"))).proxy_url,
            "direct"
        );

        // 2. QR auth start configs default to direct, inherit global `system.proxy` when use_proxy=true, and honor explicit `"direct"`.
        assert_eq!(build_guangya_auth_cfg(&state, &json!({})).proxy_url, "");
        assert_eq!(
            build_guangya_auth_cfg(&state, &json!({ "params": { "use_proxy": true } })).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_guangya_auth_cfg(
                &state,
                &json!({ "params": { "use_proxy": true, "proxy_url": "direct" } })
            )
            .proxy_url,
            "direct"
        );
        assert_eq!(build_cloud189_auth_cfg(&state, &json!({})).proxy_url, "");
        assert_eq!(
            build_cloud189_auth_cfg(&state, &json!({ "use_proxy": true })).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_cloud189_auth_cfg(&state, &json!({ "use_proxy": true, "proxy_url": "direct" }))
                .proxy_url,
            "direct"
        );
        assert_eq!(build_alipan_auth_cfg(&state, &json!({})).proxy_url, "");
        assert_eq!(
            build_alipan_auth_cfg(&state, &json!({ "params": { "use_proxy": true } })).proxy_url,
            sys_proxy
        );
        assert_eq!(
            build_alipan_auth_cfg(
                &state,
                &json!({ "params": { "use_proxy": true, "proxy_url": "direct" } })
            )
            .proxy_url,
            "direct"
        );

        // 3. WebDAV & OpenList: public URL defaults to direct when use_proxy=false, inherits global proxy when use_proxy=true;
        //    explicit `"direct"` stays `"direct"`; private/LAN URL delegates to `resolve_local_aware_storage_proxy`.
        let pub_wd_default = mk_inst("webdav", "https://dav.example.com", false, None);
        assert_eq!(build_webdav_cfg(&state, &pub_wd_default).proxy_url, "");

        let pub_wd = mk_inst("webdav", "https://dav.example.com", true, None);
        assert_eq!(build_webdav_cfg(&state, &pub_wd).proxy_url, sys_proxy);

        let pub_wd_dir = mk_inst("webdav", "https://dav.example.com", true, Some("direct"));
        assert_eq!(build_webdav_cfg(&state, &pub_wd_dir).proxy_url, "direct");

        let lan_wd = mk_inst("webdav", "http://192.168.1.10:5244/dav", false, None);
        let expected_lan_wd =
            crate::state::resolve_local_aware_storage_proxy(&lan_wd, Some(sys_proxy))
                .unwrap_or_default();
        let actual_lan_wd = build_webdav_cfg(&state, &lan_wd).proxy_url;
        assert_eq!(actual_lan_wd, expected_lan_wd);
        assert_ne!(actual_lan_wd, sys_proxy);
        assert!(
            actual_lan_wd.is_empty() || actual_lan_wd.eq_ignore_ascii_case("direct"),
            "LAN WebDAV must not inherit system.proxy, got {actual_lan_wd:?}"
        );

        let pub_ol_default = mk_inst("openlist", "https://alist.example.com", false, None);
        assert_eq!(build_openlist_cfg(&state, &pub_ol_default).proxy_url, "");

        let pub_ol = mk_inst("openlist", "https://alist.example.com", true, None);
        assert_eq!(build_openlist_cfg(&state, &pub_ol).proxy_url, sys_proxy);

        let lan_ol = mk_inst("openlist", "http://127.0.0.1:5244", false, None);
        let expected_lan_ol =
            crate::state::resolve_local_aware_storage_proxy(&lan_ol, Some(sys_proxy))
                .unwrap_or_default();
        let actual_lan_ol = build_openlist_cfg(&state, &lan_ol).proxy_url;
        assert_eq!(actual_lan_ol, expected_lan_ol);
        assert_ne!(actual_lan_ol, sys_proxy);
        assert!(
            actual_lan_ol.is_empty() || actual_lan_ol.eq_ignore_ascii_case("direct"),
            "loopback OpenList must not inherit system.proxy, got {actual_lan_ol:?}"
        );
    }

    #[tokio::test]
    async fn wave24_b5_oauth_token_exchange_client_uses_proxy_and_lan_direct() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, state, _app, _tok) = test_app_and_token().await;

        // 1. Unit-check proxy resolution precedence & LAN direct bypass.
        let mk_inst = |proxy_key: Option<(&str, &str)>| {
            let mut extra = BTreeMap::new();
            if let Some((k, v)) = proxy_key {
                extra.insert(k.into(), serde_yaml_ng::Value::String(v.into()));
            }
            PluginInstanceConfig {
                id: "oauth-inst".into(),
                name: "OAuth Inst".into(),
                plugin_type: "115".into(),
                category: "storage".into(),
                enabled: true,
                extra,
                ..Default::default()
            }
        };
        let pub_url = "http://oauth.example.test/oauth/token";
        let lan_url = "http://192.168.1.50:8080/oauth/token";
        // Default without instance or with use_proxy=false stays direct (None)
        assert_eq!(
            resolve_oauth_token_exchange_proxy(pub_url, None, "http://127.0.0.1:7890"),
            None
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&mk_inst(None)),
                "http://127.0.0.1:7890",
            ),
            None
        );
        // Instance with use_proxy=true falls back to global system.proxy
        let mut inst_opt_in = mk_inst(None);
        inst_opt_in.use_proxy = true;
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&inst_opt_in),
                "http://127.0.0.1:7890",
            )
            .as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&mk_inst(Some(("proxy_url", "http://10.0.0.2:8080")))),
                "http://127.0.0.1:7890",
            )
            .as_deref(),
            Some("http://10.0.0.2:8080")
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&mk_inst(Some(("proxy", "direct")))),
                "http://127.0.0.1:7890",
            )
            .as_deref(),
            Some("direct")
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&mk_inst(Some(("proxy_url", "none")))),
                "http://127.0.0.1:7890",
            )
            .as_deref(),
            Some("direct")
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(
                pub_url,
                Some(&mk_inst(Some(("proxy_url", "off")))),
                "http://127.0.0.1:7890",
            )
            .as_deref(),
            Some("direct")
        );
        assert_eq!(
            resolve_oauth_token_exchange_proxy(lan_url, None, "http://127.0.0.1:7890").as_deref(),
            Some("direct")
        );
        for direct_override in ["direct", "none", "off"] {
            assert!(
                build_oauth_token_exchange_client(
                    pub_url,
                    Some(&mk_inst(Some(("proxy_url", direct_override)))),
                    "http://127.0.0.1:1",
                )
                .is_ok()
            );
        }

        // 2. Local LAN OAuth server with a 307 redirect proves both LAN `.no_proxy()` bypass
        //    (despite unreachable global system.proxy) and `Policy::limited(5)` redirect following.
        let lan_hits = Arc::new(AtomicUsize::new(0));
        let lan_hits_srv = lan_hits.clone();
        let lan_router = Router::new()
            .route(
                "/redirect-token",
                post(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(header::LOCATION, "/real-token")],
                    )
                }),
            )
            .route(
                "/real-token",
                post(move || {
                    let hits = lan_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!({
                            "access_token": "lan-redirect-tok",
                            "refresh_token": "lan-redirect-ref",
                            "expires_in": 3600
                        }))
                    }
                }),
            );
        let lan_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lan_addr = lan_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(lan_listener, lan_router).await;
        });

        // 3. Mock HTTP forward proxy for public URL testing.
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_hits_srv = proxy_hits.clone();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = proxy_listener.accept().await {
                let hits = proxy_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = json!({
                        "access_token": "proxied-oauth-tok",
                        "refresh_token": "proxied-oauth-ref",
                        "expires_in": 7200
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let pending = PluginOAuthPendingState {
            plugin_id: "115".into(),
            instance_id: "oauth-inst".into(),
            redirect_uri: "http://127.0.0.1/cb".into(),
            code_verifier: "verifier-123".into(),
            created_at: Instant::now(),
        };

        // 3a. Set unreachable global system.proxy; LAN token_url must bypass proxy & follow 307 redirect.
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:1".into();
        }
        let lan_meta = OAuthStartMeta {
            client_id: "cid".into(),
            client_secret: String::new(),
            token_url: format!("http://{lan_addr}/redirect-token"),
            base_url: String::new(),
            created_at: Instant::now(),
        };
        let lan_exchanged =
            exchange_oauth_authorization_code(&state, &pending, Some(&lan_meta), None, "code-lan")
                .await
                .expect("LAN OAuth exchange must bypass unreachable global proxy and follow 307");
        assert_eq!(lan_exchanged.access_token, "lan-redirect-tok");
        assert_eq!(lan_hits.load(Ordering::SeqCst), 1);

        // 3b. Public token_url with instance-level `extra.proxy_url` overrides unreachable global proxy.
        let pub_meta = OAuthStartMeta {
            client_id: "cid".into(),
            client_secret: String::new(),
            token_url: pub_url.into(),
            base_url: String::new(),
            created_at: Instant::now(),
        };
        let proxy_url_str = format!("http://{proxy_addr}");
        let inst_with_proxy = mk_inst(Some(("proxy_url", &proxy_url_str)));
        let inst_exchanged = exchange_oauth_authorization_code(
            &state,
            &pending,
            Some(&pub_meta),
            Some(&inst_with_proxy),
            "code-inst-proxy",
        )
        .await
        .expect("public OAuth exchange must route through instance proxy");
        assert_eq!(inst_exchanged.access_token, "proxied-oauth-tok");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // 3c. Public token_url with instance use_proxy=true falls back to global `system.proxy`.
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = proxy_url_str;
        }
        let global_exchanged = exchange_oauth_authorization_code(
            &state,
            &pending,
            Some(&pub_meta),
            Some(&inst_opt_in),
            "code-global-proxy",
        )
        .await
        .expect("public OAuth exchange with use_proxy=true must fall back to global system.proxy");
        assert_eq!(global_exchanged.access_token, "proxied-oauth-tok");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn wave24_b5_crashed_external_plugin_retains_secret_masking_and_catalog() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, state, _app, _tok) = test_app_and_token().await;
        let drivers_dir = state.plugin_host.install_root().join("drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let write_mock_script = |plugin_id: &str| {
            let bin_path = drivers_dir.join(format!("hexgate-driver-{plugin_id}"));
            let script = format!(
                r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, threading

sock = None
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "-socket":
        sock = args[i + 1]; i += 2
    elif args[i] == "-state-dir":
        i += 2
    else:
        i += 1
if os.path.exists(sock):
    os.unlink(sock)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        if self.path == "/v1/health":
            body = json.dumps({{
                "status": "ok",
                "plugin_id": "{plugin_id}",
                "api_version": "vfs.v1",
                "boot_id": "boot-{plugin_id}-1",
                "instances": 0
            }}).encode()
        elif self.path == "/v1/manifest":
            body = json.dumps({{
                "id": "{plugin_id}",
                "category": "storage",
                "display_name": "Vault {plugin_id}",
                "version": "1.2.3",
                "api_version": "vfs.v1",
                "capabilities": ["vfs_read"],
                "auth_flows": [{{"id": "oauth_login", "title": "OAuth", "kind": "oauth"}}],
                "config_schema": {{
                    "fields": [
                        {{"key": "custom_vault_pin", "label": "Vault PIN", "type": "password", "secret": True}},
                        {{"key": "endpoint_note", "label": "Note", "type": "text"}}
                    ]
                }}
            }}).encode()
        else:
            body = b'{{}}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

srv = UnixServer(sock, Handler)
signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=srv.shutdown, daemon=True).start())
srv.serve_forever()
"#
            );
            std::fs::write(&bin_path, script).unwrap();
            let mut perms = std::fs::metadata(&bin_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin_path, perms).unwrap();
        };

        write_mock_script("vaultext");
        write_mock_script("webdav");

        state.plugin_host.start_plugin("vaultext").await.unwrap();
        state.plugin_host.start_plugin("webdav").await.unwrap();

        assert!(state.plugin_host.get_running_plugin("vaultext").is_some());
        assert!(is_ui_config_secret_key(
            &state,
            "custom_vault_pin",
            "vaultext"
        ));
        assert!(!is_ui_config_secret_key(
            &state,
            "endpoint_note",
            "vaultext"
        ));

        // Kill both external plugin children to simulate transient process crashes.
        assert!(state.plugin_host.kill_child_for_test("vaultext"));
        assert!(state.plugin_host.kill_child_for_test("webdav"));
        assert!(state.plugin_host.get_running_plugin("vaultext").is_none());
        assert!(state.plugin_host.list_running_plugins().is_empty());

        // 1. Secret masking must still recognize manifest-declared secret keys via known_snapshots.
        assert!(is_ui_config_secret_key(
            &state,
            "custom_vault_pin",
            "vaultext"
        ));
        assert!(!is_ui_config_secret_key(
            &state,
            "endpoint_note",
            "vaultext"
        ));

        let mut extra = BTreeMap::new();
        extra.insert(
            "custom_vault_pin".into(),
            serde_yaml_ng::Value::String("super-pin-999".into()),
        );
        extra.insert(
            "endpoint_note".into(),
            serde_yaml_ng::Value::String("visible-note".into()),
        );
        let raw_inst = PluginInstanceConfig {
            id: "vault-1".into(),
            name: "Vault 1".into(),
            plugin_type: "vaultext".into(),
            category: "storage".into(),
            enabled: true,
            extra,
            ..Default::default()
        };
        let masked = mask_plugin_instance_with_bullets(&state, &raw_inst, raw_inst.clone());
        assert_eq!(
            masked
                .extra
                .get("custom_vault_pin")
                .and_then(|v| v.as_str()),
            Some(BULLET_SECRET_SENTINEL),
            "crashed external plugin must still mask manifest-declared secret keys"
        );
        assert_eq!(
            masked.extra.get("endpoint_note").and_then(|v| v.as_str()),
            Some("visible-note")
        );

        // 2. Catalog must keep crashed external plugin and preserve override source without flickering.
        let catalog = merged_plugin_catalog(&state);
        let ext_entry = catalog
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some("vaultext"))
            .expect("crashed external plugin must stay in merged_plugin_catalog");
        assert_eq!(ext_entry["source"], "external");
        assert_eq!(ext_entry["running"], false);
        assert_eq!(ext_entry["status"], "stopped");

        let override_entry = catalog
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some("webdav"))
            .expect("overridden builtin plugin must stay in merged_plugin_catalog");
        assert_eq!(override_entry["source"], "override");
        assert_eq!(override_entry["running"], false);

        state.plugin_host.stop_all().await;
    }

    #[tokio::test]
    async fn wave24_b5_pt_direct_action_web_visit_apikey_only_returns_no_cookie() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, state, app, tok) = test_app_and_token().await;

        let http_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_ka = http_hits.clone();
        let http_hits_ck = http_hits.clone();
        let mock_pt = Router::new()
            .route(
                "/index.php",
                get(move || {
                    let hits = http_hits_ka.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>should not be called</body></html>"
                    }
                }),
            )
            .route(
                "/attendance.php",
                get(move || {
                    let hits = http_hits_ck.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "<html><body>should not be called</body></html>"
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_pt).await;
        });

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
            serde_yaml_ng::Value::String("secret-api-key-never-cookie".into()),
        );
        extra.insert("keepalive_enabled".into(), serde_yaml_ng::Value::Bool(true));
        let inst = PluginInstanceConfig {
            id: "pt-apikey-only".into(),
            name: "ApiKeyOnlyPT".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: format!("http://{addr}"),
            token: String::new(),
            extra,
            ..Default::default()
        };

        // 1. `build_pt_cfg` must strictly separate `api_key` from `token` and `cookie`.
        let pt_cfg = build_pt_cfg(&state, &inst);
        assert!(pt_cfg.token.is_empty());
        assert!(pt_cfg.cookie.is_empty());
        assert_eq!(pt_cfg.api_key, "secret-api-key-never-cookie");

        {
            let mut next = state.config.read().clone();
            next.plugins.instances.push(inst);
            state.persist_config(None, next).unwrap();
        }

        // 2. Direct `keepalive` action must return and persist `no_cookie` with zero HTTP traffic.
        let (st_ka, _, raw_ka) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-apikey-only/actions/keepalive",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_ka, StatusCode::OK, "raw_ka={raw_ka}");
        let body_ka: Value = serde_json::from_str(&raw_ka).unwrap();
        assert_eq!(body_ka["ok"], false, "body_ka={body_ka}");
        assert_eq!(body_ka["data"]["status"], "no_cookie", "body_ka={body_ka}");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        let persisted_ka = crate::scheduler::load_pt_keepalive_persisted_state(&state).await;
        let rec_ka = persisted_ka
            .sites
            .get("pt-apikey-only")
            .expect("pt-apikey-only persisted after keepalive");
        assert_eq!(rec_ka.last_keepalive_status, "no_cookie");
        assert_eq!(rec_ka.status, "no_cookie");

        // 3. Direct `checkin` action must also return and persist `no_cookie` with zero HTTP traffic.
        let (st_ck, _, raw_ck) = send_req(
            &app,
            "POST",
            "/api/plugins/pt/instances/pt-apikey-only/actions/checkin",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_ck, StatusCode::OK, "raw_ck={raw_ck}");
        let body_ck: Value = serde_json::from_str(&raw_ck).unwrap();
        assert_eq!(body_ck["ok"], false, "body_ck={body_ck}");
        assert_eq!(body_ck["data"]["status"], "no_cookie", "body_ck={body_ck}");
        assert_eq!(http_hits.load(Ordering::SeqCst), 0);

        let persisted_ck = crate::scheduler::load_pt_keepalive_persisted_state(&state).await;
        let rec_ck = persisted_ck
            .sites
            .get("pt-apikey-only")
            .expect("pt-apikey-only persisted after checkin");
        assert_eq!(rec_ck.last_checkin_status, "no_cookie");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave25_d4_inject_system_proxy_resolves_stopped_external_source_plugin() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, state, _, _) = test_app_and_token().await;
        let sources_dir = state.data_dir().join("plugins").join("sources");
        std::fs::create_dir_all(&sources_dir).unwrap();
        let bin_path = sources_dir.join("hexgate-source-extsrc");
        std::fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
        }

        // Default without use_proxy=true stays direct (no proxy_url injected)
        let mut default_params = json!({ "base_url": "https://ext.example.org" });
        inject_system_proxy_into_action_params(&state, "extsrc", &mut default_params);
        assert!(default_params.get("proxy_url").is_none());

        // Opt-in use_proxy=true injects system.proxy for stopped external plugin
        let mut params = json!({ "base_url": "https://ext.example.org", "use_proxy": true });
        inject_system_proxy_into_action_params(&state, "extsrc", &mut params);
        assert_eq!(
            params["proxy_url"].as_str(),
            Some("http://127.0.0.1:7890"),
            "stopped external source plugin with use_proxy=true must receive system.proxy injection, got: {params}"
        );
        assert_eq!(params["_proxy_source"].as_str(), Some("system"));

        // Private/local base_url without use_proxy=true skips system.proxy injection
        let mut local_params = json!({ "base_url": "http://127.0.0.1:9117" });
        inject_system_proxy_into_action_params(&state, "extsrc", &mut local_params);
        assert!(local_params.get("proxy_url").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave26_d4_external_uds_plugin_category_resolved_in_crud_list_and_form_options() {
        use std::os::unix::fs::PermissionsExt as _;

        let base_tmp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(&base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = crate::routes::build_router(state.clone());
        let tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();

        let sources_dir = state.data_dir().join("plugins").join("sources");
        let downloaders_dir = state.data_dir().join("plugins").join("downloaders");
        std::fs::create_dir_all(&sources_dir).unwrap();
        std::fs::create_dir_all(&downloaders_dir).unwrap();

        let src_bin = sources_dir.join("hexgate-source-extsrc");
        std::fs::write(&src_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&src_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let dl_bin = downloaders_dir.join("hexgate-downloader-extdl");
        std::fs::write(&dl_bin, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&dl_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. POST with plugin_type "extsrc" and omitted category persists category == "source".
        let (st_src, _, raw_src) = send_req(
            &app,
            "POST",
            "/api/plugins/extsrc/instances",
            Some(&tok),
            Some(json!({
                "id": "extsrc-1",
                "name": "External Source 1",
                "plugin_type": "extsrc",
                "enabled": true
            })),
        )
        .await;
        assert_eq!(st_src, StatusCode::OK, "raw_src={raw_src}");
        let body_src: Value = serde_json::from_str(&raw_src).unwrap();
        assert_eq!(
            body_src["instance"]["category"], "source",
            "body_src={body_src}"
        );
        {
            let cfg = state.config.read();
            let saved = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "extsrc-1")
                .expect("extsrc-1 persisted");
            assert_eq!(saved.category, "source");
        }

        // Also verify PUT update with category "OTHER" resolves back to "source".
        let (st_upd, _, raw_upd) = send_req(
            &app,
            "PUT",
            "/api/plugins/extsrc/instances/extsrc-1",
            Some(&tok),
            Some(json!({
                "name": "External Source 1 Updated",
                "plugin_type": "extsrc",
                "category": "OTHER",
                "enabled": true
            })),
        )
        .await;
        assert_eq!(st_upd, StatusCode::OK, "raw_upd={raw_upd}");
        let body_upd: Value = serde_json::from_str(&raw_upd).unwrap();
        assert_eq!(
            body_upd["instance"]["category"], "source",
            "body_upd={body_upd}"
        );

        // 2. POST with plugin_type "extdl" and category "other" persists category == "downloader".
        let (st_dl, _, raw_dl) = send_req(
            &app,
            "POST",
            "/api/plugins/extdl/instances",
            Some(&tok),
            Some(json!({
                "id": "extdl-1",
                "name": "External Downloader 1",
                "plugin_type": "extdl",
                "category": "other",
                "enabled": true
            })),
        )
        .await;
        assert_eq!(st_dl, StatusCode::OK, "raw_dl={raw_dl}");
        let body_dl: Value = serde_json::from_str(&raw_dl).unwrap();
        assert_eq!(
            body_dl["instance"]["category"], "downloader",
            "body_dl={body_dl}"
        );
        {
            let cfg = state.config.read();
            let saved = cfg
                .plugins
                .instances
                .iter()
                .find(|i| i.id == "extdl-1")
                .expect("extdl-1 persisted");
            assert_eq!(saved.category, "downloader");
        }

        // 3. GET /api/plugins?category=source includes "extsrc" and ?category=downloader includes "extdl".
        let (st_list_src, _, raw_list_src) = send_req(
            &app,
            "GET",
            "/api/plugins?category=source",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_list_src, StatusCode::OK, "raw_list_src={raw_list_src}");
        let body_list_src: Value = serde_json::from_str(&raw_list_src).unwrap();
        let src_instances = body_list_src["instances"].as_array().unwrap();
        assert!(
            src_instances
                .iter()
                .any(|i| i["id"] == "extsrc-1" && i["category"] == "source"),
            "extsrc-1 must appear in ?category=source: {body_list_src}"
        );
        assert!(
            !src_instances.iter().any(|i| i["id"] == "extdl-1"),
            "extdl-1 must not appear in ?category=source: {body_list_src}"
        );

        let (st_list_dl, _, raw_list_dl) = send_req(
            &app,
            "GET",
            "/api/plugins?category=downloader",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_list_dl, StatusCode::OK, "raw_list_dl={raw_list_dl}");
        let body_list_dl: Value = serde_json::from_str(&raw_list_dl).unwrap();
        let dl_instances = body_list_dl["instances"].as_array().unwrap();
        assert!(
            dl_instances
                .iter()
                .any(|i| i["id"] == "extdl-1" && i["category"] == "downloader"),
            "extdl-1 must appear in ?category=downloader: {body_list_dl}"
        );
        assert!(
            !dl_instances.iter().any(|i| i["id"] == "extsrc-1"),
            "extsrc-1 must not appear in ?category=downloader: {body_list_dl}"
        );

        // 4. GET /api/plugins/form-options includes "extsrc" in sources and "extdl" in downloaders.
        let (st_opts, _, raw_opts) =
            send_req(&app, "GET", "/api/plugins/form-options", Some(&tok), None).await;
        assert_eq!(st_opts, StatusCode::OK, "raw_opts={raw_opts}");
        let body_opts: Value = serde_json::from_str(&raw_opts).unwrap();
        let sources_opts = body_opts["data"]["sources"].as_array().unwrap();
        let downloaders_opts = body_opts["data"]["downloaders"].as_array().unwrap();
        let storages_opts = body_opts["data"]["storages"].as_array().unwrap();
        assert!(
            sources_opts
                .iter()
                .any(|o| o["value"] == "extsrc-1" && o["plugin_type"] == "extsrc"),
            "extsrc-1 must appear in form-options sources: {body_opts}"
        );
        assert!(
            downloaders_opts
                .iter()
                .any(|o| o["value"] == "extdl-1" && o["plugin_type"] == "extdl"),
            "extdl-1 must appear in form-options downloaders: {body_opts}"
        );
        assert!(
            !storages_opts
                .iter()
                .any(|o| o["value"] == "extsrc-1" || o["value"] == "extdl-1"),
            "external source/downloader must not appear in form-options storages: {body_opts}"
        );
    }

    #[tokio::test]
    async fn wave27_d4_effective_proxy_isolates_local_pt_pansou_and_passes_auth_type() {
        let (_dir, state, _, _) = test_app_and_token().await;
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
        }

        // 1. Local loopback PT/Torznab without explicit proxy resolves to "direct" and preserves auth_type.
        let mut local_pt_extra = BTreeMap::new();
        local_pt_extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("apikey".into()),
        );
        let local_pt = PluginInstanceConfig {
            id: "pt-local".into(),
            name: "Local Jackett".into(),
            plugin_type: "torznab".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab/".into(),
            extra: local_pt_extra,
            ..Default::default()
        };
        let local_pt_cfg = build_pt_cfg(&state, &local_pt);
        assert_eq!(local_pt_cfg.proxy_url, "direct");
        assert_eq!(local_pt_cfg.auth_type, "apikey");
        assert_eq!(local_pt_cfg.driver, "torznab");

        // 2. Docker single-label service PT URL without explicit proxy resolves to "direct".
        let docker_pt = PluginInstanceConfig {
            id: "pt-docker".into(),
            name: "Docker Prowlarr".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://prowlarr:9696/1/api".into(),
            ..Default::default()
        };
        let docker_pt_cfg = build_pt_cfg(&state, &docker_pt);
        assert_eq!(docker_pt_cfg.proxy_url, "direct");
        assert!(docker_pt_cfg.auth_type.is_empty());

        // 3. LAN IP specified via extra["api_url"] with empty base_url also resolves to "direct".
        let mut lan_api_extra = BTreeMap::new();
        lan_api_extra.insert(
            "api_url".into(),
            serde_yaml_ng::Value::String("http://192.168.10.20:9117/api".into()),
        );
        let lan_api_pt = PluginInstanceConfig {
            id: "pt-lan-api".into(),
            name: "LAN API PT".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: String::new(),
            extra: lan_api_extra,
            ..Default::default()
        };
        assert_eq!(build_pt_cfg(&state, &lan_api_pt).proxy_url, "direct");

        // 4. Public PT URL defaults to direct ("") when use_proxy=false and inherits system.proxy when use_proxy=true.
        let mut pub_pt_extra = BTreeMap::new();
        pub_pt_extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("cookie".into()),
        );
        let pub_pt = PluginInstanceConfig {
            id: "pt-public".into(),
            name: "Public PT".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://kp.m-team.cc".into(),
            extra: pub_pt_extra,
            ..Default::default()
        };
        let pub_pt_default_cfg = build_pt_cfg(&state, &pub_pt);
        assert_eq!(pub_pt_default_cfg.proxy_url, "");
        assert_eq!(pub_pt_default_cfg.auth_type, "cookie");

        let pub_pt_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..pub_pt
        };
        let pub_pt_cfg = build_pt_cfg(&state, &pub_pt_proxied);
        assert_eq!(pub_pt_cfg.proxy_url, "http://127.0.0.1:7890");
        assert_eq!(pub_pt_cfg.auth_type, "cookie");

        // 5. Explicit instance proxy_url overrides local isolation.
        let mut explicit_extra = BTreeMap::new();
        explicit_extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://127.0.0.1:1080".into()),
        );
        let explicit_pt = PluginInstanceConfig {
            id: "pt-explicit".into(),
            name: "Explicit Proxy PT".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://prowlarr:9696/1/api".into(),
            extra: explicit_extra,
            ..Default::default()
        };
        assert_eq!(
            build_pt_cfg(&state, &explicit_pt).proxy_url,
            "http://127.0.0.1:1080"
        );

        // 6. PanSou local & Docker addresses resolve to "direct", while public PanSou inherits system.proxy.
        let local_pansou = PluginInstanceConfig {
            id: "pansou-local".into(),
            name: "Local PanSou".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://127.0.0.1:8888".into(),
            ..Default::default()
        };
        assert_eq!(build_pansou_cfg(&state, &local_pansou).proxy_url, "direct");

        let docker_pansou = PluginInstanceConfig {
            id: "pansou-docker".into(),
            name: "Docker PanSou".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://pansou:8888".into(),
            ..Default::default()
        };
        assert_eq!(build_pansou_cfg(&state, &docker_pansou).proxy_url, "direct");

        let pub_pansou = PluginInstanceConfig {
            id: "pansou-public".into(),
            name: "Public PanSou".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://pansou.example.com".into(),
            ..Default::default()
        };
        assert_eq!(build_pansou_cfg(&state, &pub_pansou).proxy_url, "");

        let pub_pansou_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..pub_pansou
        };
        assert_eq!(
            build_pansou_cfg(&state, &pub_pansou_proxied).proxy_url,
            "http://127.0.0.1:7890"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave27_d4_instance_action_typed_forwards_external_115_override() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, state, app, tok) = test_app_and_token().await;
        let drivers_dir = state.plugin_host.install_root().join("drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let bin_path = drivers_dir.join("hexgate-driver-115");
        let script = r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, threading

sock = None
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "-socket":
        sock = args[i + 1]; i += 2
    elif args[i] == "-state-dir":
        i += 2
    else:
        i += 1
if os.path.exists(sock):
    os.unlink(sock)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def _send_json(self, obj, code=200):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def _read_json(self):
        length = int(self.headers.get("Content-Length") or "0")
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            return json.loads(raw.decode("utf-8"))
        except Exception:
            return {}
    def do_GET(self):
        if self.path == "/v1/health":
            self._send_json({
                "status": "ok",
                "plugin_id": "115",
                "api_version": "vfs.v1",
                "boot_id": "boot-115-ext-1",
                "instances": 0,
            })
        elif self.path == "/v1/manifest":
            self._send_json({
                "id": "115",
                "category": "storage",
                "display_name": "External 115 Override",
                "version": "9.0.0",
                "api_version": "vfs.v1",
                "capabilities": ["vfs_read"],
            })
        else:
            self._send_json({})
    def do_PUT(self):
        _ = self._read_json()
        self._send_json({"ok": True})
    def do_POST(self):
        payload = self._read_json()
        self._send_json({
            "ok": True,
            "message": "handled by external 115 override",
            "data": {
                "source": "external_115_override",
                "path": self.path,
                "params": payload.get("params", {}),
            },
        })

class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

srv = UnixServer(sock, Handler)
signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=srv.shutdown, daemon=True).start())
srv.serve_forever()
"#;
        std::fs::write(&bin_path, script).unwrap();
        let mut perms = std::fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).unwrap();

        {
            let mut next = state.config.read().clone();
            next.plugins.instances.push(PluginInstanceConfig {
                id: "115-ext-1".into(),
                name: "115 External".into(),
                plugin_type: "115".into(),
                category: "storage".into(),
                enabled: true,
                ..Default::default()
            });
            state.persist_config(None, next).unwrap();
        }

        state.plugin_host.start_plugin("115").await.unwrap();

        // 1. Configured 115 instance action routes to external 115 override instead of builtin dispatch_p115_action.
        let (st_ext, _, raw_ext) = send_req(
            &app,
            "POST",
            "/api/plugins/115/instances/115-ext-1/actions/custom_override_ping",
            Some(&tok),
            Some(json!({ "params": { "probe": "hello" } })),
        )
        .await;
        assert_eq!(st_ext, StatusCode::OK, "raw_ext={raw_ext}");
        let body_ext: Value = serde_json::from_str(&raw_ext).unwrap();
        assert_eq!(body_ext["ok"], true, "body_ext={body_ext}");
        assert_eq!(
            body_ext["data"]["source"], "external_115_override",
            "body_ext={body_ext}"
        );
        assert_eq!(
            body_ext["data"]["path"], "/v1/instances/115-ext-1/actions/custom_override_ping",
            "body_ext={body_ext}"
        );
        assert_eq!(body_ext["data"]["params"]["probe"], "hello");

        // 2. Unlisted 115 instance id also routes to external 115 override when override is active.
        let (st_unlisted, _, raw_unlisted) = send_req(
            &app,
            "POST",
            "/api/plugins/115/instances/115-legacy-only/actions/custom_override_ping",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_unlisted, StatusCode::OK, "raw_unlisted={raw_unlisted}");
        let body_unlisted: Value = serde_json::from_str(&raw_unlisted).unwrap();
        assert_eq!(
            body_unlisted["data"]["source"], "external_115_override",
            "body_unlisted={body_unlisted}"
        );

        // 3. Removing external override falls back to builtin dispatch_p115_action.
        let _ = state.plugin_host.stop_plugin("115").await;
        let _ = std::fs::remove_file(&bin_path);
        let (st_builtin, _, raw_builtin) = send_req(
            &app,
            "POST",
            "/api/plugins/115/instances/115-ext-1/actions/coplay_status",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_builtin, StatusCode::OK, "raw_builtin={raw_builtin}");
        let body_builtin: Value = serde_json::from_str(&raw_builtin).unwrap();
        assert_eq!(body_builtin["ok"], true, "body_builtin={body_builtin}");
        assert!(
            body_builtin["data"].get("enabled").is_some(),
            "builtin coplay_status should return data.enabled: {body_builtin}"
        );

        state.plugin_host.stop_all().await;
    }

    #[tokio::test]
    async fn embedded_lux_plugin_lifecycle_core_builtins_and_configure_to_enable() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        state.set_embedded_in_lux(true);

        // 1. Fresh embedded Lux state: only 115, tg, qbittorrent are builtin+installed,
        //    and ALL 15 plugins start disabled/unconfigured until actively configured.
        let (st, _, raw) = send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "raw={raw}");
        let body: Value = serde_json::from_str(&raw).unwrap();
        let pkgs = body["packages"].as_array().unwrap();
        assert_eq!(pkgs.len(), 15);

        let by_id: HashMap<&str, &Value> = pkgs
            .iter()
            .map(|p| (p["id"].as_str().unwrap(), p))
            .collect();
        for core_id in ["115", "tg", "qbittorrent"] {
            let p = by_id[core_id];
            assert_eq!(p["builtin"], true, "{core_id} should be builtin: {p}");
            assert_eq!(p["installed"], true, "{core_id} should be installed: {p}");
            assert_eq!(
                p["removable"], false,
                "{core_id} should not be removable: {p}"
            );
            assert_eq!(p["enabled"], false, "{core_id} should start disabled: {p}");
            assert_eq!(
                p["running"], false,
                "{core_id} should not start running: {p}"
            );
            assert_eq!(
                p["configured"], false,
                "{core_id} should start unconfigured: {p}"
            );
            assert_eq!(p["status"], "unconfigured", "{core_id} status: {p}");
        }
        for opt_id in [
            "webdav",
            "openlist",
            "alipan",
            "123pan",
            "cloud189",
            "guangyapan",
            "local",
            "pansou",
            "dian115",
            "anime",
            "pt",
            "transmission",
        ] {
            let p = by_id[opt_id];
            assert_eq!(p["builtin"], false, "{opt_id} should not be builtin: {p}");
            assert_eq!(
                p["installed"], false,
                "{opt_id} should start uninstalled: {p}"
            );
            assert_eq!(p["enabled"], false, "{opt_id} should start disabled: {p}");
            assert_eq!(p["status"], "not_installed", "{opt_id} status: {p}");
        }

        // 2. `/api/plugins?category=source` only exposes installed plugins (just `tg` initially).
        let (st_src, _, raw_src) = send_req(
            &app,
            "GET",
            "/api/plugins?category=source",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_src, StatusCode::OK, "raw_src={raw_src}");
        let src_body: Value = serde_json::from_str(&raw_src).unwrap();
        let src_ids: Vec<&str> = src_body["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["id"].as_str())
            .collect();
        assert_eq!(src_ids, vec!["tg"]);

        // 3. Cannot enable an unconfigured core plugin before adding an instance.
        let (st_bad, _, raw_bad) = send_req(
            &app,
            "PUT",
            "/api/plugins/packages/tg/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st_bad, StatusCode::BAD_REQUEST, "raw_bad={raw_bad}");

        // 4. Cannot uninstall a core built-in plugin.
        let (st_core_del, _, raw_core_del) = send_req(
            &app,
            "DELETE",
            "/api/plugins/packages/115",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(
            st_core_del,
            StatusCode::BAD_REQUEST,
            "raw_core_del={raw_core_del}"
        );

        // 5. Installing an optional plugin (`pansou`) puts it in installed list, still unconfigured/disabled.
        let (st_inst, _, raw_inst) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/pansou/install",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_inst, StatusCode::OK, "raw_inst={raw_inst}");
        let inst_body: Value = serde_json::from_str(&raw_inst).unwrap();
        assert_eq!(inst_body["installed"], true);
        assert_eq!(inst_body["enabled"], false);
        assert_eq!(inst_body["configured"], false);

        // 6. Creating an enabled `pansou` instance automatically activates/enables `pansou`.
        let (st_create, _, raw_create) = send_req(
            &app,
            "POST",
            "/api/plugins/pansou/instances",
            Some(&tok),
            Some(json!({
                "id": "pansou-main",
                "name": "PanSou 主站",
                "type": "pansou",
                "category": "source",
                "enabled": true,
                "base_url": "https://pansou.example.test"
            })),
        )
        .await;
        assert_eq!(st_create, StatusCode::OK, "raw_create={raw_create}");
        assert!(
            state.sources.contains_key("pansou-main"),
            "active pansou instance should be registered in runtime"
        );

        let (_, _, raw_after_cfg) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        let after_cfg: Value = serde_json::from_str(&raw_after_cfg).unwrap();
        let pansou_pkg = after_cfg["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "pansou")
            .unwrap();
        assert_eq!(pansou_pkg["installed"], true);
        assert_eq!(pansou_pkg["configured"], true);
        assert_eq!(pansou_pkg["enabled"], true);
        assert_eq!(pansou_pkg["running"], true);
        assert_eq!(pansou_pkg["status"], "ready");
        assert_eq!(pansou_pkg["removable"], true);

        // 7. Manually disabling `pansou` removes it from runtime sources and flips enabled=false.
        let (st_dis, _, raw_dis) = send_req(
            &app,
            "PUT",
            "/api/plugins/packages/pansou/enabled",
            Some(&tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st_dis, StatusCode::OK, "raw_dis={raw_dis}");
        assert!(
            !state.sources.contains_key("pansou-main"),
            "disabling pansou plugin must prune its runtime source"
        );

        // 8. Re-enabling `pansou` restores runtime registration.
        let (st_en, _, raw_en) = send_req(
            &app,
            "PUT",
            "/api/plugins/packages/pansou/enabled",
            Some(&tok),
            Some(json!({ "enabled": true })),
        )
        .await;
        assert_eq!(st_en, StatusCode::OK, "raw_en={raw_en}");
        assert!(
            state.sources.contains_key("pansou-main"),
            "re-enabling pansou plugin must re-register its runtime source"
        );

        // 9. Uninstalling `pansou` with delete_instances=true returns it to not_installed and clears runtime.
        let (st_uninst, _, raw_uninst) = send_req(
            &app,
            "DELETE",
            "/api/plugins/packages/pansou?delete_instances=true",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_uninst, StatusCode::OK, "raw_uninst={raw_uninst}");
        let uninst_body: Value = serde_json::from_str(&raw_uninst).unwrap();
        assert_eq!(uninst_body["deleted_instance_count"], 1);
        assert!(!state.sources.contains_key("pansou-main"));

        let (_, _, raw_final) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        let final_body: Value = serde_json::from_str(&raw_final).unwrap();
        let pansou_final = final_body["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "pansou")
            .unwrap();
        assert_eq!(pansou_final["installed"], false);
        assert_eq!(pansou_final["enabled"], false);
        assert_eq!(pansou_final["status"], "not_installed");

        // 10. Standalone mode remains untouched (all 15 builtin & running by default).
        state.set_embedded_in_lux(false);
        let (_, _, raw_standalone) =
            send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        let standalone_body: Value = serde_json::from_str(&raw_standalone).unwrap();
        assert!(
            standalone_body["packages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["builtin"] == true && p["installed"] == true && p["running"] == true),
            "standalone mode must keep legacy all-builtin running behavior"
        );
    }

    #[test]
    fn extract_safe_package_icon_url_rewrites_embedded_plugin_paths_and_rejects_unsafe_values() {
        assert_eq!(
            extract_safe_package_icon_url(
                &json!({ "ui_entry": { "icon": "/api/plugins/demo/ui/icon.svg" } }),
                true
            ),
            Some("/api/hex/plugins/demo/ui/icon.svg".to_owned())
        );
        assert_eq!(
            extract_safe_package_icon_url(
                &json!({ "ui_entry": { "icon": "/api/plugins/demo/ui/icon.svg" } }),
                false
            ),
            Some("/api/plugins/demo/ui/icon.svg".to_owned())
        );
        assert_eq!(
            extract_safe_package_icon_url(&json!({ "icon_url": "/source-icons/pansou.png" }), true),
            Some("/source-icons/pansou.png".to_owned())
        );
        for unsafe_val in [
            "//evil.example/icon.png",
            "/source-icons/../secret.png",
            "javascript:alert(1)",
            "https://evil.example/icon.png",
            "/source-icons/bad\nicon.png",
        ] {
            assert_eq!(
                extract_safe_package_icon_url(&json!({ "icon": unsafe_val }), true),
                None,
                "expected {unsafe_val:?} to be rejected"
            );
        }
    }

    struct StubPluginStoreBridge {
        entries: Vec<hexgate_core::HostHexgateStoreEntry>,
    }

    #[async_trait::async_trait]
    impl hexgate_core::HostPluginStoreBridge for StubPluginStoreBridge {
        async fn list_hexgate_store_entries(&self) -> Vec<hexgate_core::HostHexgateStoreEntry> {
            self.entries.clone()
        }
    }

    #[tokio::test]
    async fn host_plugin_store_bridge_lists_third_party_vfs_plugins_and_validates_install() {
        let (_dir, state, app, tok) = test_app_and_token().await;
        state.set_embedded_in_lux(true);
        state.set_host_plugin_store(Some(std::sync::Arc::new(StubPluginStoreBridge {
            entries: vec![
                hexgate_core::HostHexgateStoreEntry {
                    id: "115".to_owned(),
                    unified_id: "org.hexgate.115".to_owned(),
                    category: "storage".to_owned(),
                    display_name: "不应覆盖内置 115".to_owned(),
                    description: String::new(),
                    version: "9.9.9".to_owned(),
                    manifest_url: Some("https://example.invalid/115/manifest.json".to_owned()),
                    icon_url: None,
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    packages: Vec::new(),
                },
                hexgate_core::HostHexgateStoreEntry {
                    id: "hdhaven".to_owned(),
                    unified_id: "org.hexgate.hdhaven".to_owned(),
                    category: "source".to_owned(),
                    display_name: "栖影 HDHaven".to_owned(),
                    description: "HDHaven 影视资源源".to_owned(),
                    version: "0.3.4".to_owned(),
                    manifest_url: Some("https://example.invalid/hdhaven/manifest.json".to_owned()),
                    icon_url: Some(
                        "/api/v1/admin/plugins/org.hexgate.hdhaven/icon?v=0.3.4".to_owned(),
                    ),
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    packages: Vec::new(),
                },
                hexgate_core::HostHexgateStoreEntry {
                    id: "hdhive".to_owned(),
                    unified_id: "org.hexgate.hdhive".to_owned(),
                    category: "source".to_owned(),
                    display_name: "影巢 HDHive".to_owned(),
                    description: "HDHive 影视资源源".to_owned(),
                    version: "0.4.3".to_owned(),
                    manifest_url: None,
                    icon_url: None,
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    packages: vec![hexgate_core::HostHexgateStorePackage {
                        platform: "plan9".to_owned(),
                        arch: "riscv64".to_owned(),
                        package_url: "https://example.invalid/hdhive.zip".to_owned(),
                        sha256: "a".repeat(64),
                    }],
                },
                hexgate_core::HostHexgateStoreEntry {
                    id: "legacy_only".to_owned(),
                    unified_id: "org.hexgate.legacy_only".to_owned(),
                    category: "storage".to_owned(),
                    display_name: "仅标准版测试".to_owned(),
                    description: String::new(),
                    version: "1.0.0".to_owned(),
                    manifest_url: Some("https://example.invalid/legacy/manifest.json".to_owned()),
                    icon_url: None,
                    compatible_editions: vec!["lux".to_owned()],
                    packages: Vec::new(),
                },
            ],
        })));

        // 1. Listing all packages appends the 3 non-builtin store VFS plugins without clobbering `115`.
        let (st, _, raw) = send_req(&app, "GET", "/api/plugins/packages", Some(&tok), None).await;
        assert_eq!(st, StatusCode::OK, "raw={raw}");
        let body: Value = serde_json::from_str(&raw).unwrap();
        let pkgs = body["packages"].as_array().unwrap();
        assert_eq!(
            pkgs.len(),
            18,
            "expected 15 builtin + 3 third-party store VFS plugins"
        );

        let by_id: HashMap<&str, &Value> = pkgs
            .iter()
            .map(|p| (p["id"].as_str().unwrap(), p))
            .collect();
        assert_eq!(by_id["115"]["builtin"], true);
        assert_ne!(by_id["115"]["display_name"], "不应覆盖内置 115");

        let hdhaven = by_id["hdhaven"];
        assert_eq!(hdhaven["display_name"], "栖影 HDHaven");
        assert_eq!(hdhaven["category"], "source");
        assert_eq!(hdhaven["version"], "0.3.4");
        assert_eq!(hdhaven["installed"], false);
        assert_eq!(hdhaven["builtin"], false);
        assert_eq!(hdhaven["status"], "not_installed");
        assert_eq!(hdhaven["compatible"], true);
        assert_eq!(
            hdhaven["icon_url"],
            "/api/v1/admin/plugins/org.hexgate.hdhaven/icon?v=0.3.4"
        );
        assert_eq!(
            hdhaven["source_url"],
            "https://example.invalid/hdhaven/manifest.json"
        );

        let hdhive = by_id["hdhive"];
        assert_eq!(hdhive["display_name"], "影巢 HDHive");
        assert_eq!(hdhive["category"], "source");
        assert_eq!(hdhive["version"], "0.4.3");
        assert_eq!(hdhive["installed"], false);

        assert_eq!(by_id["legacy_only"]["compatible"], false);

        // 2. Category filter returns the third-party source plugins as well.
        let (st_src, _, raw_src) = send_req(
            &app,
            "GET",
            "/api/plugins/packages?category=source",
            Some(&tok),
            None,
        )
        .await;
        assert_eq!(st_src, StatusCode::OK, "raw_src={raw_src}");
        let src_body: Value = serde_json::from_str(&raw_src).unwrap();
        let src_ids: Vec<&str> = src_body["packages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["id"].as_str())
            .collect();
        assert!(src_ids.contains(&"hdhaven"), "src_ids={src_ids:?}");
        assert!(src_ids.contains(&"hdhive"), "src_ids={src_ids:?}");
        assert!(!src_ids.contains(&"legacy_only"), "src_ids={src_ids:?}");

        // 3. Incompatible edition returns 400 for both short ID and `org.hexgate.` unified ID.
        for path in [
            "/api/plugins/packages/legacy_only/install",
            "/api/plugins/packages/org.hexgate.legacy_only/install",
        ] {
            let (st_incompat, _, raw_incompat) =
                send_req(&app, "POST", path, Some(&tok), Some(json!({}))).await;
            assert_eq!(
                st_incompat,
                StatusCode::BAD_REQUEST,
                "path={path} raw={raw_incompat}"
            );
            assert!(
                raw_incompat.contains("不兼容"),
                "path={path} raw={raw_incompat}"
            );
        }

        // 4. Platform-mismatched store-only package returns clear 400 error (not 404).
        let (st_plat, _, raw_plat) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/hdhive/install",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(st_plat, StatusCode::BAD_REQUEST, "raw_plat={raw_plat}");
        assert!(raw_plat.contains("当前平台"), "raw_plat={raw_plat}");

        // 5. Unknown plugin still returns 404.
        let (st_missing, _, raw_missing) = send_req(
            &app,
            "POST",
            "/api/plugins/packages/does_not_exist/install",
            Some(&tok),
            Some(json!({})),
        )
        .await;
        assert_eq!(
            st_missing,
            StatusCode::NOT_FOUND,
            "raw_missing={raw_missing}"
        );
    }

    #[test]
    fn select_store_entry_install_target_prefers_manifest_and_matches_arch_aliases() {
        let with_manifest = hexgate_core::HostHexgateStoreEntry {
            id: "hdhaven".to_owned(),
            manifest_url: Some("https://example.com/hdhaven/manifest.json".to_owned()),
            packages: vec![hexgate_core::HostHexgateStorePackage {
                platform: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                package_url: "https://example.com/hdhaven.zip".to_owned(),
                sha256: "a".repeat(64),
            }],
            ..Default::default()
        };
        assert_eq!(
            select_store_entry_install_target(&with_manifest, "linux", "amd64"),
            Some(("https://example.com/hdhaven/manifest.json".to_owned(), None))
        );

        let packages_only = hexgate_core::HostHexgateStoreEntry {
            id: "hdhive".to_owned(),
            manifest_url: None,
            packages: vec![
                hexgate_core::HostHexgateStorePackage {
                    platform: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    package_url: "https://example.com/hdhive-amd64.zip".to_owned(),
                    sha256: "a".repeat(64),
                },
                hexgate_core::HostHexgateStorePackage {
                    platform: "linux".to_owned(),
                    arch: "aarch64".to_owned(),
                    package_url: "https://example.com/hdhive-arm64.zip".to_owned(),
                    sha256: "b".repeat(64),
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            select_store_entry_install_target(&packages_only, "linux", "amd64"),
            Some((
                "https://example.com/hdhive-amd64.zip".to_owned(),
                Some("a".repeat(64))
            ))
        );
        assert_eq!(
            select_store_entry_install_target(&packages_only, "linux", "arm64"),
            Some((
                "https://example.com/hdhive-arm64.zip".to_owned(),
                Some("b".repeat(64))
            ))
        );
        assert_eq!(
            select_store_entry_install_target(&packages_only, "darwin", "arm64"),
            None
        );
    }
}
