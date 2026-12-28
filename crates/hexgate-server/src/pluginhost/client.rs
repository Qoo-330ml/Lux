//! `vfs.v1` Unix Domain Socket (UDS) HTTP/1.1 RPC client.
//!
//! Speaks the exact wire protocol implemented by Go's `pkg/vfsplugin/{types,client,server}.go`,
//! allowing `hexgate-rs` to host external Go or Rust plugin binaries seamlessly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt as _;
use hexgate_core::{HexError, Result};
use hexgate_sources::{
    DownloaderFile, DownloaderLimits, DownloaderPeer, DownloaderTask, DownloaderTracker,
    SourceDiagnoseResult, SourceItem, SourcePayload,
};
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

/// Wire protocol version between Hexgate core and external `vfs.v1` plugins.
pub const VFS_API_VERSION: &str = "vfs.v1";

/// Unified `lux-uds.v1` protocol identifier reported in `/v1/health`.
pub const LUX_UDS_PROTOCOL: &str = "lux-uds.v1";

/// Environment variable injected by the supervisor when spawning external plugin binaries.
pub const PLUGIN_MAGIC_ENV: &str = "HEXGATE_PLUGIN_MAGIC";

/// Expected value of [`PLUGIN_MAGIC_ENV`].
pub const PLUGIN_MAGIC_VALUE: &str = "hexgate.vfs.v1";

/// Unified Lux UDS plugin magic env var injected alongside [`PLUGIN_MAGIC_ENV`].
pub const LUX_PLUGIN_MAGIC_ENV: &str = "LUX_PLUGIN_MAGIC";

/// Expected value of [`LUX_PLUGIN_MAGIC_ENV`].
pub const LUX_PLUGIN_MAGIC_VALUE: &str = "lux.uds.v1";

/// Maximum size of a single UI asset fetched over UDS or from disk (10 MiB).
pub const MAX_UI_ASSET_BYTES: usize = 10 * 1024 * 1024;

const META_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// ============================================================================
// Wire Types (1:1 with Go `pkg/vfsplugin`)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginHealth {
    #[serde(default)]
    pub status: String,
    #[serde(default, alias = "pluginId")]
    pub plugin_id: String,
    #[serde(default, alias = "apiVersion")]
    pub api_version: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default, alias = "bootId")]
    pub boot_id: String,
    #[serde(default)]
    pub instances: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub parent_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default)]
    pub mod_time: i64,
    #[serde(default)]
    pub create_time: i64,
    #[serde(default)]
    pub hash: String,
    #[serde(default, rename = "ref")]
    pub entry_ref: String,
    #[serde(default)]
    pub thumb_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSpaceInfo {
    #[serde(default)]
    pub total_size: i64,
    #[serde(default)]
    pub used_size: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginStreamRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance_id: String,
    #[serde(default, rename = "ref")]
    pub entry_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pick_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_ip: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_key: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_refresh: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginStreamResolution {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub file_size: i64,
    #[serde(default, rename = "ref")]
    pub entry_ref: String,
    /// Go's `http.Header` serializes as `map[string][]string`; we also accept `map[string]string`.
    #[serde(default, deserialize_with = "deserialize_flexible_headers")]
    pub header: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub cache_ttl_sec: i32,
    #[serde(default)]
    pub lease_id: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub driver_type: String,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub trace: String,
    #[serde(default)]
    pub disabled_instances: Vec<String>,
}

impl PluginStreamResolution {
    /// Flattens multi-value HTTP headers into a single-value map (`", "` joined).
    pub fn flat_headers(&self) -> HashMap<String, String> {
        let mut out = HashMap::with_capacity(self.header.len());
        for (k, vals) in &self.header {
            let joined: Vec<&str> = vals
                .iter()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .collect();
            if !joined.is_empty() {
                out.insert(k.clone(), joined.join(", "));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSourceSearchRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub query: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub tmdb_id: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub douban_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub year: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub season: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub episode: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub limit: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSourceFeedRequest {
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub limit: i32,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub since_unix: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cursor: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSourceDetailRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail_url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSourcePayloadRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_url: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_paid_unlock: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginSourceItemsResponse {
    #[serde(default)]
    pub items: Vec<SourceItem>,
    #[serde(default)]
    pub next_cursor: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderStatusResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub free_space_bytes: i64,
    #[serde(default)]
    pub default_save_path: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderSubmitRequest {
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payload_b64: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub magnet: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub info_hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub save_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_layout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_tmm: Option<bool>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub upload_limit: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub download_limit: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderSubmitResponse {
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub already_exists: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderGetRequest {
    pub info_hash: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_files: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_trackers: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_peers: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderListRequest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_files: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderTask {
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub root_name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub progress: f64,
    #[serde(default)]
    pub total_size: i64,
    #[serde(default)]
    pub downloaded_bytes: i64,
    #[serde(default)]
    pub uploaded_bytes: i64,
    #[serde(default)]
    pub download_speed: i64,
    #[serde(default)]
    pub upload_speed: i64,
    #[serde(default)]
    pub eta: i64,
    #[serde(default)]
    pub num_seeds: i32,
    #[serde(default)]
    pub num_leechs: i32,
    #[serde(default)]
    pub ratio: f64,
    #[serde(default)]
    pub seeding_time_sec: i64,
    #[serde(default)]
    pub save_path: String,
    #[serde(default)]
    pub content_path: String,
    #[serde(default)]
    pub category: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tracker: String,
    #[serde(default)]
    pub download_limit: i64,
    #[serde(default)]
    pub upload_limit: i64,
    #[serde(default)]
    pub queue_position: i32,
    #[serde(default)]
    pub force_start: bool,
    #[serde(default)]
    pub sequential_download: bool,
    #[serde(default)]
    pub first_last_piece_prio: bool,
    #[serde(default)]
    pub super_seeding: bool,
    #[serde(default)]
    pub auto_tmm: bool,
    #[serde(default)]
    pub ratio_limit: Option<f64>,
    #[serde(default)]
    pub seeding_time_limit_min: Option<i64>,
    #[serde(default)]
    pub added_at: i64,
    #[serde(default)]
    pub completed_at: i64,
    #[serde(default)]
    pub error_message: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub files: Vec<DownloaderFile>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub trackers: Vec<DownloaderTracker>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub peers: Vec<DownloaderPeer>,
}

impl From<PluginDownloaderTask> for DownloaderTask {
    fn from(t: PluginDownloaderTask) -> Self {
        DownloaderTask {
            hash: t.info_hash.clone(),
            name: t.name,
            state: t.state,
            progress: t.progress,
            total_size: t.total_size,
            downloaded: t.downloaded_bytes,
            dlspeed: t.download_speed,
            upspeed: t.upload_speed,
            save_path: t.save_path,
            category: t.category,
            info_hash: t.info_hash,
            root_name: t.root_name,
            content_path: t.content_path,
            downloaded_bytes: t.downloaded_bytes,
            uploaded_bytes: t.uploaded_bytes,
            download_speed: t.download_speed,
            upload_speed: t.upload_speed,
            eta: t.eta,
            num_seeds: t.num_seeds,
            num_leechs: t.num_leechs,
            ratio: t.ratio,
            seeding_time_sec: t.seeding_time_sec,
            tags: t.tags,
            tracker: t.tracker,
            download_limit: t.download_limit,
            upload_limit: t.upload_limit,
            queue_position: t.queue_position,
            force_start: t.force_start,
            sequential_download: t.sequential_download,
            first_last_piece_prio: t.first_last_piece_prio,
            super_seeding: t.super_seeding,
            auto_tmm: t.auto_tmm,
            ratio_limit: t.ratio_limit,
            seeding_time_limit_min: t.seeding_time_limit_min,
            added_at: t.added_at,
            completed_at: t.completed_at,
            error_message: t.error_message,
            files: t.files,
            trackers: t.trackers,
            peers: t.peers,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginDownloaderListResponse {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub tasks: Vec<PluginDownloaderTask>,
}

#[derive(Debug, Clone, Deserialize)]
struct ErrorEnvelope {
    error: PluginRpcError,
}

#[derive(Debug, Clone, Deserialize)]
struct PluginRpcError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    #[allow(dead_code)]
    details: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct EntriesResponse {
    #[serde(default)]
    entries: Vec<PluginEntry>,
}

#[derive(Debug, Deserialize)]
struct EntryResponse {
    entry: Option<PluginEntry>,
}

#[derive(Debug, Deserialize)]
struct ExportTreeFrame {
    #[serde(default)]
    entry: Option<PluginEntry>,
    #[serde(default)]
    error: Option<PluginRpcError>,
}

#[derive(Debug, Deserialize)]
struct SourceDetailResponse {
    #[serde(default)]
    item: Option<SourceItem>,
}

#[derive(Debug, Deserialize)]
struct DownloaderGetResponse {
    #[serde(default)]
    task: Option<PluginDownloaderTask>,
}

// ============================================================================
// UDS RPC Client
// ============================================================================

/// HTTP/1.1 client speaking `vfs.v1` over a Unix Domain Socket.
#[derive(Debug, Clone)]
pub struct UdsPluginClient {
    socket_path: PathBuf,
    meta_client: reqwest::Client,
    stream_client: reqwest::Client,
}

impl UdsPluginClient {
    /// Creates a new `vfs.v1` UDS RPC client targeting `socket_path`.
    #[cfg(unix)]
    pub fn new(socket_path: impl Into<PathBuf>) -> Result<Self> {
        let socket_path = socket_path.into();
        let meta_client = reqwest::Client::builder()
            .unix_socket(socket_path.clone())
            .timeout(META_REQUEST_TIMEOUT)
            .no_proxy()
            .build()
            .map_err(|e| HexError::Network(format!("build UDS meta client: {e}")))?;
        let stream_client = reqwest::Client::builder()
            .unix_socket(socket_path.clone())
            .no_proxy()
            .build()
            .map_err(|e| HexError::Network(format!("build UDS stream client: {e}")))?;
        Ok(Self {
            socket_path,
            meta_client,
            stream_client,
        })
    }

    #[cfg(not(unix))]
    pub fn new(_socket_path: impl Into<PathBuf>) -> Result<Self> {
        Err(HexError::Unsupported(
            "Unix Domain Socket external plugins are only supported on Unix platforms".into(),
        ))
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn endpoint(&self, path: &str) -> String {
        format!("http://localhost{path}")
    }

    fn instance_path(id: &str, op: &str) -> String {
        let enc_id = urlencoding::encode(id);
        if op.is_empty() {
            format!("/v1/instances/{enc_id}")
        } else {
            format!("/v1/instances/{enc_id}/{op}")
        }
    }

    async fn do_json<B: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<R> {
        let resp = self.send_json_raw(client, method, path, body).await?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("read UDS response body: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| HexError::Serialization(format!("decode vfs.v1 JSON ({path}): {e}")))
    }

    async fn do_json_empty<B: Serialize + ?Sized>(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<()> {
        let resp = self.send_json_raw(client, method, path, body).await?;
        let _ = resp.bytes().await;
        Ok(())
    }

    async fn send_json_raw<B: Serialize + ?Sized>(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<reqwest::Response> {
        let mut req = client.request(method, self.endpoint(path));
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req.send().await.map_err(map_transport_error)?;
        if resp.status().is_client_error() || resp.status().is_server_error() {
            return Err(decode_error_response(resp).await);
        }
        Ok(resp)
    }

    // ---- System Endpoints ----

    pub async fn health(&self) -> Result<PluginHealth> {
        self.do_json::<Value, PluginHealth>(
            &self.meta_client,
            reqwest::Method::GET,
            "/v1/health",
            None,
        )
        .await
    }

    pub async fn manifest(&self) -> Result<Value> {
        self.do_json::<Value, Value>(
            &self.meta_client,
            reqwest::Method::GET,
            "/v1/manifest",
            None,
        )
        .await
    }

    /// Sends a best-effort `lux-uds.v1` graceful shutdown notification (`POST /v1/lifecycle/shutdown`).
    pub async fn lifecycle_shutdown(&self, call_timeout: Duration) -> Result<()> {
        let req = self
            .meta_client
            .post(self.endpoint("/v1/lifecycle/shutdown"))
            .timeout(call_timeout)
            .json(&json!({}));
        let resp = req.send().await.map_err(map_transport_error)?;
        if resp.status().is_client_error() || resp.status().is_server_error() {
            return Err(decode_error_response(resp).await);
        }
        let _ = resp.bytes().await;
        Ok(())
    }

    pub async fn form_options(&self, req: &Value) -> Result<Value> {
        match self
            .do_json::<Value, Value>(
                &self.meta_client,
                reqwest::Method::POST,
                "/v1/form-options",
                Some(req),
            )
            .await
        {
            Ok(val) => Ok(val),
            Err(HexError::NotFound(_)) | Err(HexError::Unsupported(_)) => {
                // Fallback to legacy plugin action "form_options" (matches Go client.go)
                let act = self
                    .execute_plugin_action("form_options", req.clone())
                    .await?;
                let field_key = req
                    .get("field_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let options = act
                    .get("data")
                    .and_then(|d| d.get("options"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                Ok(json!({
                    "ok": act.get("ok").and_then(Value::as_bool).unwrap_or(true),
                    "field_key": field_key,
                    "options": options,
                    "message": act.get("message").and_then(Value::as_str).unwrap_or_default(),
                }))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn ui_asset(&self, path: &str) -> Result<(Vec<u8>, String)> {
        let clean = sanitize_ui_asset_path(path, "index.html")?;
        let encoded_path = clean
            .split('/')
            .map(|seg| urlencoding::encode(seg).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let resp = self
            .meta_client
            .get(self.endpoint(&format!("/v1/ui-assets/{encoded_path}")))
            .send()
            .await
            .map_err(map_transport_error)?;
        if resp.status().is_client_error() || resp.status().is_server_error() {
            return Err(decode_error_response(resp).await);
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();

        let mut data = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| HexError::Network(format!("read UI asset chunk: {e}")))?;
            if data.len() + chunk.len() > MAX_UI_ASSET_BYTES {
                return Err(HexError::InvalidInput(format!(
                    "ui asset exceeds size limit ({MAX_UI_ASSET_BYTES} bytes)"
                )));
            }
            data.extend_from_slice(&chunk);
        }
        Ok((data, content_type))
    }

    // ---- Plugin-Level Endpoints ----

    pub async fn start_auth_flow(&self, flow: &str, params: Value) -> Result<Value> {
        let path = format!("/v1/auth/{}/start", urlencoding::encode(flow));
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "params": params })),
        )
        .await
    }

    pub async fn poll_auth_flow(&self, flow: &str, session_id: &str) -> Result<Value> {
        let path = format!(
            "/v1/auth/{}/status?session_id={}",
            urlencoding::encode(flow),
            urlencoding::encode(session_id)
        );
        self.do_json::<Value, Value>(&self.meta_client, reqwest::Method::GET, &path, None)
            .await
    }

    pub async fn execute_plugin_action(&self, action: &str, params: Value) -> Result<Value> {
        let path = format!("/v1/actions/{}", urlencoding::encode(action));
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "params": params })),
        )
        .await
    }

    // ---- Stream Pool Endpoints ----

    pub async fn sync_stream_pool(&self, cfg: &Value) -> Result<()> {
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::PUT,
            "/v1/stream/config",
            Some(cfg),
        )
        .await
    }

    pub async fn resolve_pool_stream(
        &self,
        req: &PluginStreamRequest,
    ) -> Result<PluginStreamResolution> {
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            "/v1/stream/resolve",
            Some(req),
        )
        .await
    }

    pub async fn invalidate_stream_cache(&self, req: &Value) -> Result<Value> {
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            "/v1/stream/invalidate",
            Some(req),
        )
        .await
    }

    pub async fn touch_stream_lease(&self, req: &Value) -> Result<Value> {
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            "/v1/stream/lease/touch",
            Some(req),
        )
        .await
    }

    // ---- Instance Lifecycle Endpoints ----

    pub async fn upsert_instance(&self, id: &str, cfg_json: &Value) -> Result<()> {
        let path = Self::instance_path(id, "");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::PUT,
            &path,
            Some(cfg_json),
        )
        .await
    }

    pub async fn delete_instance(&self, id: &str) -> Result<()> {
        let path = Self::instance_path(id, "");
        self.do_json_empty::<Value>(
            &self.meta_client,
            reqwest::Method::DELETE,
            &path,
            None,
        )
        .await
    }

    pub async fn test_instance(&self, id: &str) -> Result<()> {
        let path = Self::instance_path(id, "test");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({})),
        )
        .await
    }

    pub async fn execute_instance_action(
        &self,
        id: &str,
        action: &str,
        params: Value,
    ) -> Result<Value> {
        let op = format!("actions/{}", urlencoding::encode(action));
        let path = Self::instance_path(id, &op);
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "params": params })),
        )
        .await
    }

    pub async fn execute_instance_action_long(
        &self,
        id: &str,
        action: &str,
        params: Value,
    ) -> Result<Value> {
        let op = format!("actions/{}", urlencoding::encode(action));
        let path = Self::instance_path(id, &op);
        self.do_json(
            &self.stream_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "params": params })),
        )
        .await
    }

    // ---- Storage VFS Endpoints ----

    pub async fn list(&self, id: &str, dir_ref: &str) -> Result<Vec<PluginEntry>> {
        let path = Self::instance_path(id, "list");
        let resp: EntriesResponse = self
            .do_json(
                &self.meta_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({ "dir_ref": dir_ref })),
            )
            .await?;
        Ok(resp.entries)
    }

    pub async fn stat_path(&self, id: &str, clean_path: &str) -> Result<PluginEntry> {
        let path = Self::instance_path(id, "stat-path");
        let resp: EntryResponse = self
            .do_json(
                &self.meta_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({ "path": clean_path })),
            )
            .await?;
        resp.entry
            .ok_or_else(|| HexError::NotFound(format!("path not found: {clean_path}")))
    }

    pub async fn stat_id(&self, id: &str, entry_id: &str) -> Result<PluginEntry> {
        let path = Self::instance_path(id, "stat-id");
        let resp: EntryResponse = self
            .do_json(
                &self.meta_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({ "dir_ref": entry_id })),
            )
            .await?;
        resp.entry
            .ok_or_else(|| HexError::NotFound(format!("entry id not found: {entry_id}")))
    }

    pub async fn mkdir(
        &self,
        id: &str,
        parent_ref: &str,
        dir_name: &str,
    ) -> Result<PluginEntry> {
        let path = Self::instance_path(id, "mkdir");
        let resp: EntryResponse = self
            .do_json(
                &self.meta_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({ "parent_ref": parent_ref, "dir_name": dir_name })),
            )
            .await?;
        resp.entry.ok_or_else(|| {
            HexError::Serialization("mkdir response missing entry payload".into())
        })
    }

    pub async fn move_entry(&self, id: &str, dst_dir_ref: &str, refs: &[String]) -> Result<()> {
        let path = Self::instance_path(id, "move");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "dst_dir_ref": dst_dir_ref, "refs": refs })),
        )
        .await
    }

    pub async fn copy_entry(&self, id: &str, dst_dir_ref: &str, refs: &[String]) -> Result<()> {
        let path = Self::instance_path(id, "copy");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "dst_dir_ref": dst_dir_ref, "refs": refs })),
        )
        .await
    }

    pub async fn rename_entry(&self, id: &str, entry_ref: &str, new_name: &str) -> Result<()> {
        let path = Self::instance_path(id, "rename");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "ref": entry_ref, "new_name": new_name })),
        )
        .await
    }

    pub async fn delete_entry(&self, id: &str, refs: &[String]) -> Result<()> {
        let path = Self::instance_path(id, "delete");
        self.do_json_empty(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({ "refs": refs })),
        )
        .await
    }

    pub async fn search(
        &self,
        id: &str,
        keyword: &str,
        dir_ref: &str,
    ) -> Result<Vec<PluginEntry>> {
        let path = Self::instance_path(id, "search");
        let resp: EntriesResponse = self
            .do_json(
                &self.meta_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({ "keyword": keyword, "dir_ref": dir_ref })),
            )
            .await?;
        Ok(resp.entries)
    }

    pub async fn space(&self, id: &str) -> Result<PluginSpaceInfo> {
        let path = Self::instance_path(id, "space");
        self.do_json::<Value, PluginSpaceInfo>(
            &self.meta_client,
            reqwest::Method::GET,
            &path,
            None,
        )
        .await
    }

    pub async fn resolve_stream(
        &self,
        id: &str,
        req: &PluginStreamRequest,
    ) -> Result<PluginStreamResolution> {
        let path = Self::instance_path(id, "stream/resolve");
        let mut payload = req.clone();
        payload.instance_id = id.to_owned();
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&payload),
        )
        .await
    }

    /// Streams NDJSON tree entries from `POST /v1/instances/{id}/export-tree` using the unbounded
    /// streaming client.
    pub async fn export_tree(
        &self,
        id: &str,
        dir_ref: &str,
        root_path: &str,
        timeout_ms: i64,
    ) -> Result<Vec<PluginEntry>> {
        let path = Self::instance_path(id, "export-tree");
        let resp = self
            .send_json_raw(
                &self.stream_client,
                reqwest::Method::POST,
                &path,
                Some(&json!({
                    "dir_ref": dir_ref,
                    "root_path": root_path,
                    "timeout_ms": timeout_ms,
                })),
            )
            .await?;

        let mut entries = Vec::new();
        let mut buf = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| HexError::Network(format!("read export-tree stream: {e}")))?;
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line = buf.drain(..=pos).collect::<Vec<u8>>();
                process_export_tree_line(&line, &mut entries)?;
            }
        }
        if !buf.is_empty() {
            process_export_tree_line(&buf, &mut entries)?;
        }
        Ok(entries)
    }

    /// Uploads raw bytes via `PUT /v1/instances/{id}/upload` using the unbounded streaming client.
    pub async fn upload_bytes(
        &self,
        id: &str,
        dst_dir_ref: &str,
        file_name: &str,
        data: Vec<u8>,
    ) -> Result<()> {
        let file_size = data.len() as u64;
        let path = format!(
            "{}?dir_ref={}&file_name={}&file_size={}",
            Self::instance_path(id, "upload"),
            urlencoding::encode(dst_dir_ref),
            urlencoding::encode(file_name),
            file_size
        );
        let resp = self
            .stream_client
            .put(self.endpoint(&path))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, file_size)
            .body(data)
            .send()
            .await
            .map_err(map_transport_error)?;
        if resp.status().is_client_error() || resp.status().is_server_error() {
            return Err(decode_error_response(resp).await);
        }
        let _ = resp.bytes().await;
        Ok(())
    }

    /// Streams a local file from disk to `PUT /v1/instances/{id}/upload` without buffering the whole
    /// file in memory.
    pub async fn upload_file(
        &self,
        id: &str,
        dst_dir_ref: &str,
        file_name: &str,
        local_path: &Path,
    ) -> Result<()> {
        let file = tokio::fs::File::open(local_path).await?;
        let file_size = file.metadata().await?.len();
        let path = format!(
            "{}?dir_ref={}&file_name={}&file_size={}",
            Self::instance_path(id, "upload"),
            urlencoding::encode(dst_dir_ref),
            urlencoding::encode(file_name),
            file_size
        );
        let reader_stream = tokio_util::io::ReaderStream::new(file);
        let resp = self
            .stream_client
            .put(self.endpoint(&path))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, file_size)
            .body(reqwest::Body::wrap_stream(reader_stream))
            .send()
            .await
            .map_err(map_transport_error)?;
        if resp.status().is_client_error() || resp.status().is_server_error() {
            return Err(decode_error_response(resp).await);
        }
        let _ = resp.bytes().await;
        Ok(())
    }

    // ---- Source Domain Endpoints ----

    pub async fn source_search(
        &self,
        id: &str,
        req: &PluginSourceSearchRequest,
    ) -> Result<PluginSourceItemsResponse> {
        let path = Self::instance_path(id, "source/search");
        self.do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await
    }

    pub async fn source_feed(
        &self,
        id: &str,
        req: &PluginSourceFeedRequest,
    ) -> Result<PluginSourceItemsResponse> {
        let path = Self::instance_path(id, "source/feed");
        self.do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await
    }

    pub async fn source_detail(
        &self,
        id: &str,
        req: &PluginSourceDetailRequest,
    ) -> Result<Option<SourceItem>> {
        let path = Self::instance_path(id, "source/detail");
        let resp: SourceDetailResponse = self
            .do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await?;
        Ok(resp.item)
    }

    pub async fn source_payload(
        &self,
        id: &str,
        req: &PluginSourcePayloadRequest,
    ) -> Result<SourcePayload> {
        let path = Self::instance_path(id, "source/payload");
        self.do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await
    }

    pub async fn source_diagnose(&self, id: &str) -> Result<SourceDiagnoseResult> {
        let path = Self::instance_path(id, "source/diagnose");
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(&json!({})),
        )
        .await
    }

    // ---- Downloader Domain Endpoints ----

    pub async fn downloader_status(&self, id: &str) -> Result<PluginDownloaderStatusResponse> {
        let path = Self::instance_path(id, "downloader/status");
        self.do_json::<Value, PluginDownloaderStatusResponse>(
            &self.meta_client,
            reqwest::Method::GET,
            &path,
            None,
        )
        .await
    }

    pub async fn downloader_limits_get(&self, id: &str) -> Result<DownloaderLimits> {
        let path = Self::instance_path(id, "downloader/limits");
        self.do_json::<Value, DownloaderLimits>(
            &self.meta_client,
            reqwest::Method::GET,
            &path,
            None,
        )
        .await
    }

    pub async fn downloader_limits_set(
        &self,
        id: &str,
        limits: &DownloaderLimits,
    ) -> Result<DownloaderLimits> {
        let path = Self::instance_path(id, "downloader/limits");
        self.do_json(
            &self.meta_client,
            reqwest::Method::POST,
            &path,
            Some(limits),
        )
        .await
    }

    pub async fn downloader_submit(
        &self,
        id: &str,
        req: &PluginDownloaderSubmitRequest,
    ) -> Result<PluginDownloaderSubmitResponse> {
        let path = Self::instance_path(id, "downloader/submit");
        self.do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await
    }

    pub async fn downloader_get(
        &self,
        id: &str,
        req: &PluginDownloaderGetRequest,
    ) -> Result<Option<PluginDownloaderTask>> {
        let path = Self::instance_path(id, "downloader/get");
        let resp: DownloaderGetResponse = self
            .do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await?;
        Ok(resp.task)
    }

    pub async fn downloader_list(
        &self,
        id: &str,
        req: &PluginDownloaderListRequest,
    ) -> Result<PluginDownloaderListResponse> {
        let path = Self::instance_path(id, "downloader/list");
        self.do_json(&self.meta_client, reqwest::Method::POST, &path, Some(req))
            .await
    }

    /// Invokes a downloader mutation endpoint under `/v1/instances/{id}/downloader/{endpoint}`
    /// (covering `select-files`, `resume`, `recheck`, `move`, `delete`, `pause`, `resume-batch`,
    /// `reannounce`, `category`, `tags`, `task-limits`, `task-options`, `queue`, `share-limits`,
    /// `trackers`, `trackers-replace`).
    pub async fn downloader_action(
        &self,
        id: &str,
        endpoint: &str,
        payload: &Value,
    ) -> Result<Value> {
        let clean_ep = endpoint.trim().trim_start_matches('/');
        if clean_ep.is_empty() || clean_ep.contains("..") {
            return Err(HexError::InvalidInput(format!(
                "invalid downloader action endpoint: {endpoint:?}"
            )));
        }
        let op = format!("downloader/{clean_ep}");
        let path = Self::instance_path(id, &op);
        let resp = self
            .send_json_raw(&self.meta_client, reqwest::Method::POST, &path, Some(payload))
            .await?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("read downloader action response: {e}")))?;
        if bytes.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_slice(&bytes).map_err(|e| {
            HexError::Serialization(format!("decode downloader action response ({clean_ep}): {e}"))
        })
    }
}

// ============================================================================
// Helpers: Error Decoding, NDJSON Framing, Path Sanitization
// ============================================================================

fn map_rpc_error(err: PluginRpcError, status: u16) -> HexError {
    let msg = if err.message.trim().is_empty() {
        format!("plugin RPC error (status {status})")
    } else {
        err.message
    };
    match err.code.trim().to_ascii_lowercase().as_str() {
        "bad_request" => HexError::InvalidInput(msg),
        "not_found" => HexError::NotFound(msg),
        "unauthorized" => HexError::Auth(msg),
        "rate_limited" => HexError::RateLimited(msg),
        "risk_blocked" => HexError::RiskBlocked(msg),
        "unsupported" => HexError::Unsupported(msg),
        "timeout" => HexError::Network(format!("timeout: {msg}")),
        "canceled" => HexError::Network(format!("canceled: {msg}")),
        "internal" => HexError::Other(msg),
        _ => match status {
            400 => HexError::InvalidInput(msg),
            401 => HexError::Auth(msg),
            403 => HexError::RiskBlocked(msg),
            404 => HexError::NotFound(msg),
            429 => HexError::RateLimited(msg),
            501 => HexError::Unsupported(msg),
            504 => HexError::Network(format!("timeout: {msg}")),
            _ => HexError::Other(msg),
        },
    }
}

async fn decode_error_response(resp: reqwest::Response) -> HexError {
    let status = resp.status();
    let status_u16 = status.as_u16();
    let raw = resp.bytes().await.unwrap_or_default();
    let capped = &raw[..raw.len().min(64 * 1024)];
    if let Ok(env) = serde_json::from_slice::<ErrorEnvelope>(capped)
        && (!env.error.message.trim().is_empty() || !env.error.code.trim().is_empty())
    {
        return map_rpc_error(env.error, status_u16);
    }
    let text = String::from_utf8_lossy(capped).trim().to_owned();
    let msg = if text.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("plugin RPC error")
            .to_owned()
    } else {
        text
    };
    map_rpc_error(
        PluginRpcError {
            code: String::new(),
            message: msg,
            details: None,
        },
        status_u16,
    )
}

fn map_transport_error(err: reqwest::Error) -> HexError {
    if err.is_timeout() {
        HexError::Network(format!("plugin RPC timeout: {err}"))
    } else {
        HexError::Network(format!("plugin UDS transport error: {err}"))
    }
}

fn process_export_tree_line(line: &[u8], entries: &mut Vec<PluginEntry>) -> Result<()> {
    let trimmed = std::str::from_utf8(line)
        .map_err(|e| HexError::Serialization(format!("invalid UTF-8 in export-tree frame: {e}")))?
        .trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let frame: ExportTreeFrame = serde_json::from_str(trimmed)
        .map_err(|e| HexError::Serialization(format!("decode export-tree frame: {e}")))?;
    if let Some(err) = frame.error {
        return Err(map_rpc_error(err, 500));
    }
    if let Some(entry) = frame.entry {
        entries.push(entry);
    }
    Ok(())
}

/// Validates and normalizes a relative plugin UI asset path, rejecting traversal segments (`..`),
/// backslashes, NUL bytes, and hidden dot-segments (1:1 with Go `vfsplugin.SanitizeUIAssetPath`).
pub fn sanitize_ui_asset_path(raw: &str, default_entry: &str) -> Result<String> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(HexError::InvalidInput("invalid ui asset path".into()));
    }
    let mut trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        trimmed = default_entry.trim().trim_start_matches('/');
    }
    if trimmed.is_empty() {
        trimmed = "index.html";
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(HexError::InvalidInput("invalid ui asset path".into()));
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') {
            return Err(HexError::InvalidInput(format!(
                "invalid ui asset path segment: {seg:?}"
            )));
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(HexError::InvalidInput("invalid ui asset path".into()));
    }
    Ok(segments.join("/"))
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_flexible_headers<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<HashMap<String, Value>> = Option::deserialize(deserializer)?;
    let Some(map) = raw else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::with_capacity(map.len());
    for (k, v) in map {
        match v {
            Value::Array(arr) => {
                let mut vals = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Some(s) = item.as_str() {
                        vals.push(s.to_owned());
                    }
                }
                out.insert(k, vals);
            }
            Value::String(s) => {
                out.insert(k, vec![s]);
            }
            Value::Null => {}
            other => {
                return Err(de::Error::custom(format!(
                    "expected header value string or array, got {other}"
                )));
            }
        }
    }
    Ok(out)
}
