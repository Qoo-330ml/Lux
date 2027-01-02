//! Production-grade qBittorrent WebUI v2 & Transmission JSON-RPC downloader clients,
//! full 14+ task management APIs, `.torrent` binary upload, real speed/queue limits,
//! and 3-layer Docker/host path auto-detection (`detect_path_mapping`)
//! (aligned with Go `downloaders/{qbittorrent,transmission}/main.go` and `pt_path_detect.go`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use hexgate_core::{HexError, Result};
use rand::RngCore as _;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::bencode::{
    ProbeTorrentFile, build_probe_file_payload, build_probe_torrent, extract_magnet_info_hash,
    parse_torrent_metadata,
};

// ============================================================================
// Data Models
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderFile {
    pub index: usize,
    pub name: String,
    pub size: i64,
    pub progress: f64,
    pub priority: i32,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderTracker {
    pub url: String,
    pub status: String,
    pub num_peers: i32,
    pub num_seeds: i32,
    pub num_leeches: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderPeer {
    pub ip: String,
    pub port: i32,
    #[serde(default)]
    pub client: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country_code: String,
    pub progress: f64,
    pub download_speed: i64,
    pub upload_speed: i64,
    #[serde(default)]
    pub downloaded: i64,
    #[serde(default)]
    pub uploaded: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flags: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub connection: String,
}

/// Downloader task snapshot. Keeps all original fields (`hash`, `dlspeed`, `upspeed`, `downloaded`)
/// and mirrors canonical Go/frontend JSON fields (`info_hash`, `download_speed`, `upload_speed`,
/// `downloaded_bytes`, `ratio`, `seeding_time_sec`, `eta`, `tracker`, `content_path`, `root_name`,
/// `tags`, `error_message`, `completed_at`, `files`, `trackers`, `peers`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderTask {
    pub hash: String,
    pub name: String,
    pub state: String,
    pub progress: f64,
    pub total_size: i64,
    pub downloaded: i64,
    pub dlspeed: i64,
    pub upspeed: i64,
    pub save_path: String,
    pub category: String,

    // Canonical Go/frontend extended fields (all #[serde(default)] for backwards compatibility)
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub root_name: String,
    #[serde(default)]
    pub content_path: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeding_time_limit_min: Option<i64>,
    #[serde(default)]
    pub added_at: i64,
    #[serde(default)]
    pub completed_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<DownloaderFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trackers: Vec<DownloaderTracker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<DownloaderPeer>,
}

/// Submission options for adding a `.torrent` binary or magnet URL.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddTorrentOptions {
    #[serde(default)]
    pub save_path: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    /// `"original"` | `"no_subfolder"`
    #[serde(default)]
    pub content_layout: Option<String>,
    #[serde(default)]
    pub auto_tmm: Option<bool>,
    #[serde(default)]
    pub upload_limit: Option<i64>,
    #[serde(default)]
    pub download_limit: Option<i64>,
}

/// Outcome of submitting a `.torrent` or magnet URI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubmitTorrentResult {
    pub info_hash: String,
    pub name: String,
    pub already_exists: bool,
}

/// Downloader daemon version, free space, and default save directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderStatus {
    pub ok: bool,
    pub version: String,
    pub free_space_bytes: i64,
    pub default_save_path: String,
    pub message: String,
}

/// Global downloader speed & queue limits (bytes/sec for speeds, 0 = unlimited).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_bps: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_bps: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_speed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_downloads: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_uploads: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_torrents: Option<i32>,
}

/// Per-task speed limits (bytes/sec, 0 = unlimited).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderTaskLimits {
    pub download_bps: Option<i64>,
    pub upload_bps: Option<i64>,
}

/// Per-task boolean options.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderTaskOptions {
    pub force_start: Option<bool>,
    pub sequential_download: Option<bool>,
    pub first_last_piece_prio: Option<bool>,
    pub super_seeding: Option<bool>,
    pub auto_tmm: Option<bool>,
}

/// Per-task seeding share limits (`-2` = global, `-1` = unlimited, `>= 0` = custom).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderShareLimits {
    pub ratio_limit: Option<f64>,
    pub seeding_time_limit_min: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TagUpdateMode {
    Add,
    Remove,
    Set,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloaderQueueAction {
    Top,
    Up,
    Down,
    Bottom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum TrackerAction {
    Add { urls: Vec<String> },
    Remove { urls: Vec<String> },
    Edit { old_url: String, new_url: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderReplaceTrackerResult {
    pub matched_tasks: usize,
    pub updated_trackers: usize,
    pub skipped_tasks: usize,
}

// ============================================================================
// DownloaderClient Trait (backwards-compatible + rich default methods)
// ============================================================================

#[async_trait]
pub trait DownloaderClient: Send + Sync {
    fn id(&self) -> &str;
    fn kind(&self) -> &str;
    async fn list_tasks(&self) -> Result<Vec<DownloaderTask>>;
    async fn add_url(
        &self,
        url: &str,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<()>;
    async fn pause(&self, hashes: &[String]) -> Result<()>;
    async fn resume(&self, hashes: &[String]) -> Result<()>;
    async fn delete(&self, hashes: &[String], delete_files: bool) -> Result<()>;

    // ---- Extended methods (default to Unsupported so existing mocks keep compiling) ----

    async fn add_torrent_bytes(
        &self,
        _torrent_bytes: &[u8],
        _opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support add_torrent_bytes",
            self.kind()
        )))
    }

    async fn add_url_with_options(
        &self,
        url: &str,
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        self.add_url(url, opts.save_path.as_deref(), opts.category.as_deref())
            .await?;
        Ok(SubmitTorrentResult {
            info_hash: extract_magnet_info_hash(url).unwrap_or_default(),
            name: String::new(),
            already_exists: false,
        })
    }

    async fn get_limits(&self) -> Result<DownloaderLimits> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support get_limits",
            self.kind()
        )))
    }

    async fn set_limits(&self, _limits: &DownloaderLimits) -> Result<DownloaderLimits> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_limits",
            self.kind()
        )))
    }

    async fn get_version_and_free_space(&self) -> Result<DownloaderStatus> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support get_version_and_free_space",
            self.kind()
        )))
    }

    async fn get_task_detail(
        &self,
        hash: &str,
        _include_files: bool,
        _include_trackers: bool,
        _include_peers: bool,
    ) -> Result<Option<DownloaderTask>> {
        let target = hash.trim().to_ascii_lowercase();
        let list = self.list_tasks().await?;
        Ok(list.into_iter().find(|t| {
            t.hash.eq_ignore_ascii_case(&target) || t.info_hash.eq_ignore_ascii_case(&target)
        }))
    }

    async fn recheck(&self, _hashes: &[String]) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support recheck",
            self.kind()
        )))
    }

    async fn reannounce(&self, _hashes: &[String]) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support reannounce",
            self.kind()
        )))
    }

    async fn move_location(&self, _hashes: &[String], _save_path: &str) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support move_location",
            self.kind()
        )))
    }

    async fn set_file_selection(&self, _hash: &str, _selected_indices: &[usize]) -> Result<bool> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_file_selection",
            self.kind()
        )))
    }

    async fn set_category(&self, _hashes: &[String], _category: &str) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_category",
            self.kind()
        )))
    }

    async fn update_tags(
        &self,
        _hashes: &[String],
        _tags: &[String],
        _mode: TagUpdateMode,
    ) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support update_tags",
            self.kind()
        )))
    }

    async fn set_task_limits(
        &self,
        _hashes: &[String],
        _limits: &DownloaderTaskLimits,
    ) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_task_limits",
            self.kind()
        )))
    }

    async fn set_task_options(
        &self,
        _hashes: &[String],
        _opts: &DownloaderTaskOptions,
    ) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_task_options",
            self.kind()
        )))
    }

    async fn queue_action(&self, _hashes: &[String], _action: DownloaderQueueAction) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support queue_action",
            self.kind()
        )))
    }

    async fn set_share_limits(
        &self,
        _hashes: &[String],
        _limits: &DownloaderShareLimits,
    ) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support set_share_limits",
            self.kind()
        )))
    }

    async fn manage_trackers(&self, _hash: &str, _action: &TrackerAction) -> Result<()> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support manage_trackers",
            self.kind()
        )))
    }

    async fn replace_trackers(
        &self,
        _hashes: &[String],
        _find: &str,
        _replace: &str,
    ) -> Result<DownloaderReplaceTrackerResult> {
        Err(HexError::Unsupported(format!(
            "downloader {} does not support replace_trackers",
            self.kind()
        )))
    }
}

fn normalize_hashes(hashes: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(hashes.len());
    for h in hashes {
        let n = h.trim().to_ascii_lowercase();
        if !n.is_empty() && seen.insert(n.clone()) {
            out.push(n);
        }
    }
    out
}

// ============================================================================
// qBittorrent WebUI API v2 Client
// ============================================================================

/// qBittorrent WebUI API v2 client with cached session login (`auth_epoch`),
/// mandatory `Referer` header, automatic 403 single-retry re-login, `.torrent` multipart
/// upload, real limits, and full v4/v5 management APIs.
pub struct QBittorrentClient {
    id: String,
    base_url: String,
    username: String,
    password: String,
    default_save_path: String,
    default_category: String,
    insecure_tls: bool,
    proxy_url: Option<String>,
    http: reqwest::Client,
    auth_epoch: AtomicU64,
    auth_mu: AsyncMutex<()>,
    use_legacy_pause_resume: AtomicBool,
    sync_rid: AtomicI64,
    cached_free_space: AtomicI64,
    sync_mu: AsyncMutex<()>,
}

/// Read an HTTP response body with a strict upper bound in bytes to prevent OOM on
/// huge upstream payloads (e.g. qBittorrent `sync/maindata` or Transmission RPC responses).
async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(HexError::Parse(format!(
            "响应体过大 ({len} bytes > {max_bytes} bytes)"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| HexError::Network(e.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HexError::Parse(format!(
                "响应体超过上限 ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn check_qb_http_status(status: u16, context: &str) -> Result<()> {
    if status == 401 || status == 403 {
        return Err(HexError::Auth(format!(
            "qBittorrent {context} 认证失败: HTTP {status}"
        )));
    }
    if status >= 400 {
        return Err(HexError::upstream(format!(
            "qBittorrent {context} failed: HTTP {status}"
        )));
    }
    Ok(())
}

/// Alias matching camelCase spelling requested in stage spec.
pub type QbittorrentClient = QBittorrentClient;

impl QBittorrentClient {
    /// Backwards-compatible constructor.
    pub fn new(
        id: impl Into<String>,
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        let http =
            crate::configure_http_client(25, Some("direct"), false, None, true).unwrap_or_default();
        Self {
            id: id.into(),
            base_url: base_url.into().trim().trim_end_matches('/').to_owned(),
            username: username.into().trim().to_owned(),
            password: password.into(),
            default_save_path: String::new(),
            default_category: String::new(),
            insecure_tls: false,
            proxy_url: None,
            http,
            auth_epoch: AtomicU64::new(0),
            auth_mu: AsyncMutex::new(()),
            use_legacy_pause_resume: AtomicBool::new(false),
            sync_rid: AtomicI64::new(0),
            cached_free_space: AtomicI64::new(0),
            sync_mu: AsyncMutex::new(()),
        }
    }

    fn rebuild_http(&mut self) {
        let eff_proxy = self.proxy_url.as_deref().or(Some("direct"));
        match crate::configure_http_client(25, eff_proxy, self.insecure_tls, None, true) {
            Ok(c) => self.http = c,
            Err(e) => {
                tracing::warn!(
                    downloader = %self.id,
                    proxy = ?self.proxy_url,
                    error = %e,
                    "qBittorrent 代理配置无效，回退直连并保留 TLS/Cookie 设置"
                );
                if let Ok(fallback) =
                    crate::configure_http_client(25, Some("direct"), self.insecure_tls, None, true)
                {
                    self.http = fallback;
                }
            }
        }
    }

    pub fn with_defaults(
        mut self,
        default_save_path: impl Into<String>,
        default_category: impl Into<String>,
        insecure_tls: bool,
    ) -> Self {
        self.default_save_path = default_save_path.into().trim().to_owned();
        self.default_category = default_category.into().trim().to_owned();
        self.insecure_tls = insecure_tls;
        self.rebuild_http();
        self
    }

    /// Configure an optional HTTP/SOCKS5 proxy URL (or `"direct"` to bypass env proxies).
    pub fn with_proxy(mut self, proxy_url: Option<&str>) -> Self {
        self.proxy_url = proxy_url
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        self.rebuild_http();
        self
    }

    /// Cached login: lock-free fast path when `auth_epoch > 0` and not recovering from HTTP 403.
    async fn ensure_login(&self, failed_epoch: u64) -> Result<()> {
        if self.username.is_empty() && self.password.is_empty() {
            return Ok(());
        }
        if failed_epoch == 0 && self.auth_epoch.load(Ordering::Acquire) > 0 {
            return Ok(());
        }
        let _guard = self.auth_mu.lock().await;
        let cur = self.auth_epoch.load(Ordering::Acquire);
        if failed_epoch == 0 && cur > 0 {
            return Ok(());
        }
        if failed_epoch > 0 && cur != failed_epoch {
            return Ok(());
        }

        let resp = self
            .http
            .post(format!("{}/api/v2/auth/login", self.base_url))
            .header("Referer", &self.base_url)
            .form(&[
                ("username", self.username.as_str()),
                ("password", self.password.as_str()),
            ])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("连接 qBittorrent 失败: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if !status.is_success() || !body.trim().to_ascii_lowercase().contains("ok") {
            return Err(HexError::Auth(format!(
                "qBittorrent 登录失败: HTTP {status} {}",
                body.trim()
            )));
        }
        self.auth_epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Execute an authenticated qBittorrent request with `Referer` header and single 403 re-login retry.
    async fn send_authed<F>(&self, build: F) -> Result<reqwest::Response>
    where
        F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    {
        self.ensure_login(0).await?;
        let epoch = self.auth_epoch.load(Ordering::Acquire);
        let resp = build(&self.http)
            .header("Referer", &self.base_url)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("请求 qBittorrent 失败: {e}")))?;

        if resp.status().as_u16() == 403 && (!self.username.is_empty() || !self.password.is_empty())
        {
            self.ensure_login(epoch).await?;
            return build(&self.http)
                .header("Referer", &self.base_url)
                .send()
                .await
                .map_err(|e| HexError::Network(format!("重试请求 qBittorrent 失败: {e}")));
        }
        Ok(resp)
    }

    async fn post_form_owned(&self, path: &str, pairs: Vec<(String, String)>) -> Result<()> {
        let url = format!("{}{path}", self.base_url);
        let resp = self.send_authed(|c| c.post(&url).form(&pairs)).await?;
        let status = resp.status();
        let code = status.as_u16();
        if code == 401 || code == 403 {
            return Err(HexError::Auth(format!(
                "qBittorrent {path} 认证失败: HTTP {status}"
            )));
        }
        if code >= 400 {
            let body = resp.text().await.unwrap_or_default();
            return Err(HexError::upstream(format!(
                "qBittorrent {path} failed: HTTP {status} {}",
                body.trim()
            )));
        }
        Ok(())
    }

    async fn post_hashes_endpoints(&self, hashes: &[String], endpoints: &[&str]) -> Result<usize> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let joined = norm.join("|");
        for (idx, ep) in endpoints.iter().enumerate() {
            let url = format!("{}{ep}", self.base_url);
            let resp = self
                .send_authed(|c| c.post(&url).form(&[("hashes", joined.as_str())]))
                .await?;
            let status = resp.status().as_u16();
            if status == 404 {
                continue;
            }
            check_qb_http_status(status, ep)?;
            return Ok(idx);
        }
        Err(HexError::NotFound("qBittorrent 接口或任务不存在".into()))
    }

    async fn fetch_files(&self, hash: &str) -> Result<Vec<DownloaderFile>> {
        let url = format!(
            "{}/api/v2/torrents/files?hash={}",
            self.base_url,
            urlencoding::encode(hash)
        );
        let resp = self.send_authed(|c| c.get(&url)).await?;
        let code = resp.status().as_u16();
        if code == 404 {
            return Ok(Vec::new());
        }
        check_qb_http_status(code, "/api/v2/torrents/files")?;
        let arr: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        Ok(arr
            .into_iter()
            .enumerate()
            .map(|(i, f)| {
                let idx = f
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(i);
                let prio = f.get("priority").and_then(Value::as_i64).unwrap_or(0) as i32;
                DownloaderFile {
                    index: if idx == 0 && i > 0 { i } else { idx },
                    name: f
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    size: f.get("size").and_then(Value::as_i64).unwrap_or(0),
                    progress: f.get("progress").and_then(Value::as_f64).unwrap_or(0.0),
                    priority: prio,
                    selected: prio > 0,
                }
            })
            .collect())
    }

    async fn fetch_trackers(&self, hash: &str) -> Result<Vec<DownloaderTracker>> {
        let url = format!(
            "{}/api/v2/torrents/trackers?hash={}",
            self.base_url,
            urlencoding::encode(hash)
        );
        let resp = self.send_authed(|c| c.get(&url)).await?;
        let code = resp.status().as_u16();
        if code == 404 {
            return Ok(Vec::new());
        }
        check_qb_http_status(code, "/api/v2/torrents/trackers")?;
        let arr: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        Ok(arr
            .into_iter()
            .map(|tr| {
                let status = match tr.get("status").and_then(Value::as_i64).unwrap_or(-1) {
                    0 => "disabled",
                    1 => "not_contacted",
                    2 => "working",
                    3 => "updating",
                    4 => "error",
                    _ => "unknown",
                };
                DownloaderTracker {
                    url: tr
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    status: status.into(),
                    num_peers: tr.get("num_peers").and_then(Value::as_i64).unwrap_or(0) as i32,
                    num_seeds: tr.get("num_seeds").and_then(Value::as_i64).unwrap_or(0) as i32,
                    num_leeches: tr.get("num_leeches").and_then(Value::as_i64).unwrap_or(0) as i32,
                    message: tr
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                }
            })
            .collect())
    }

    async fn fetch_peers(&self, hash: &str) -> Result<Vec<DownloaderPeer>> {
        let url = format!(
            "{}/api/v2/sync/torrentPeers?hash={}&rid=0",
            self.base_url,
            urlencoding::encode(hash)
        );
        let resp = self.send_authed(|c| c.get(&url)).await?;
        let code = resp.status().as_u16();
        if code == 404 {
            return Ok(Vec::new());
        }
        check_qb_http_status(code, "/api/v2/sync/torrentPeers")?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(map) = val.get("peers").and_then(Value::as_object) {
            for p in map.values() {
                out.push(DownloaderPeer {
                    ip: p.get("ip").and_then(Value::as_str).unwrap_or("").to_owned(),
                    port: p.get("port").and_then(Value::as_i64).unwrap_or(0) as i32,
                    client: p
                        .get("client")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    country: p
                        .get("country")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    country_code: p
                        .get("country_code")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_uppercase(),
                    progress: p.get("progress").and_then(Value::as_f64).unwrap_or(0.0),
                    download_speed: p.get("dl_speed").and_then(Value::as_i64).unwrap_or(0),
                    upload_speed: p.get("up_speed").and_then(Value::as_i64).unwrap_or(0),
                    downloaded: p.get("downloaded").and_then(Value::as_i64).unwrap_or(0),
                    uploaded: p.get("uploaded").and_then(Value::as_i64).unwrap_or(0),
                    flags: p
                        .get("flags")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    connection: p
                        .get("connection")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                });
            }
        }
        out.sort_by(|a, b| {
            (b.download_speed + b.upload_speed)
                .cmp(&(a.download_speed + a.upload_speed))
                .then_with(|| a.ip.cmp(&b.ip))
        });
        Ok(out)
    }

    async fn get_alt_speed_mode(&self) -> Result<bool> {
        let url = format!("{}/api/v2/transfer/speedLimitsMode", self.base_url);
        let resp = self.send_authed(|c| c.get(&url)).await?;
        check_qb_http_status(resp.status().as_u16(), "/api/v2/transfer/speedLimitsMode")?;
        let text = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        match text.trim() {
            "1" => Ok(true),
            "0" => Ok(false),
            other => Err(HexError::Parse(format!(
                "qBittorrent speedLimitsMode 返回异常: {other}"
            ))),
        }
    }

    async fn list_tasks_filtered(&self, hashes: Option<&[String]>) -> Result<Vec<DownloaderTask>> {
        let mut url = format!("{}/api/v2/torrents/info", self.base_url);
        if let Some(hs) = hashes {
            let norm = normalize_hashes(hs);
            if !norm.is_empty() {
                url.push_str(&format!("?hashes={}", urlencoding::encode(&norm.join("|"))));
            }
        }
        let resp = self.send_authed(|c| c.get(&url)).await?;
        check_qb_http_status(resp.status().as_u16(), "/api/v2/torrents/info")?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for t in arr {
                out.push(parse_qb_task(t));
            }
        }
        Ok(out)
    }

    async fn submit_multipart(
        &self,
        torrent_bytes: Option<&[u8]>,
        magnet_url: Option<&str>,
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        let (info_hash, parsed_name) = if let Some(raw) = torrent_bytes {
            let meta = parse_torrent_metadata(raw)?;
            (meta.info_hash, meta.name)
        } else if let Some(u) = magnet_url {
            (
                extract_magnet_info_hash(u).unwrap_or_default(),
                String::new(),
            )
        } else {
            return Err(HexError::InvalidInput("必须提供种子字节或链接".into()));
        };

        // Idempotent pre-check via info_hash
        if !info_hash.is_empty()
            && let Ok(existing) = self
                .list_tasks_filtered(Some(std::slice::from_ref(&info_hash)))
                .await
            && let Some(task) = existing.into_iter().next()
        {
            return Ok(SubmitTorrentResult {
                info_hash: task.info_hash,
                name: task.name,
                already_exists: true,
            });
        }

        let save_path = opts
            .save_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_save_path)
            .to_owned();
        let category = opts
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if opts.auto_tmm.is_none() {
                    self.default_category.clone()
                } else {
                    String::new()
                }
            });

        let add_url = format!("{}/api/v2/torrents/add", self.base_url);
        let raw_owned = torrent_bytes.map(|b| b.to_vec());
        let magnet_owned = magnet_url.map(|s| s.trim().to_owned());
        let opts_owned = opts.clone();

        let resp = self
            .send_authed(|c| {
                let mut form = reqwest::multipart::Form::new();
                if let Some(ref bytes) = raw_owned {
                    let part = reqwest::multipart::Part::bytes(bytes.clone())
                        .file_name("hexgate.torrent")
                        .mime_str("application/x-bittorrent")
                        .unwrap();
                    form = form.part("torrents", part);
                } else if let Some(ref u) = magnet_owned {
                    form = form.text("urls", u.clone());
                }
                if !save_path.is_empty() {
                    form = form.text("savepath", save_path.clone());
                }
                if !category.is_empty() {
                    form = form.text("category", category.clone());
                }
                if !opts_owned.tags.is_empty() {
                    form = form.text("tags", opts_owned.tags.join(","));
                }
                if opts_owned.paused {
                    form = form.text("paused", "true").text("stopped", "true");
                }
                if let Some(ref cl) = opts_owned.content_layout {
                    match cl.trim().to_ascii_lowercase().as_str() {
                        "original" => {
                            form = form
                                .text("contentLayout", "Original")
                                .text("root_folder", "true");
                        }
                        "no_subfolder" => {
                            form = form
                                .text("contentLayout", "NoSubfolder")
                                .text("root_folder", "false");
                        }
                        _ => {}
                    }
                }
                if let Some(auto) = opts_owned.auto_tmm {
                    form = form.text("autoTMM", if auto { "true" } else { "false" });
                }
                if let Some(up) = opts_owned.upload_limit
                    && up > 0
                {
                    form = form.text("upLimit", up.to_string());
                }
                if let Some(dl) = opts_owned.download_limit
                    && dl > 0
                {
                    form = form.text("dlLimit", dl.to_string());
                }
                c.post(&add_url).multipart(form)
            })
            .await?;

        let status = resp.status();
        let code = status.as_u16();
        if code == 401 || code == 403 {
            return Err(HexError::Auth(format!(
                "qBittorrent 添加任务认证失败: HTTP {status}"
            )));
        }
        let body = resp.text().await.unwrap_or_default();
        if code >= 400 || body.to_ascii_lowercase().contains("fails") {
            return Err(HexError::upstream(format!(
                "qBittorrent 添加任务失败: HTTP {status} {}",
                body.trim()
            )));
        }

        let mut name = parsed_name;
        // Always confirm session registration in qBittorrent whenever `info_hash` is known
        // (both `.torrent` uploads and magnets). `/api/v2/torrents/add` returns `200 Ok.`
        // asynchronously before libtorrent registers the torrent, so immediate follow-up calls
        // like `recheck` or `set_file_selection` would otherwise be silently ignored.
        if !info_hash.is_empty() {
            for attempt in 0..5 {
                if let Ok(tasks) = self
                    .list_tasks_filtered(Some(std::slice::from_ref(&info_hash)))
                    .await
                    && let Some(task) = tasks.into_iter().next()
                {
                    if !task.name.is_empty() {
                        name = task.name;
                    }
                    break;
                }
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }

        Ok(SubmitTorrentResult {
            info_hash,
            name,
            already_exists: false,
        })
    }
}

pub fn normalize_qb_state(raw: &str, progress: f64) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "downloading" | "forceddl" | "metadl" | "forcedmetadl" | "allocating" => "downloading",
        "stalleddl" => "stalled",
        "uploading" | "forcedup" | "stalledup" | "queuedup" => "seeding",
        "pauseddl" | "stoppeddl" | "pausedup" | "stoppedup" => {
            if progress >= 0.9999 {
                "completed"
            } else {
                "paused"
            }
        }
        "checkingdl" | "checkingup" | "checkingresumedata" | "moving" => "checking",
        "queueddl" => "queued",
        "error" | "missingfiles" => "error",
        _ => {
            if progress >= 0.9999 {
                "completed"
            } else {
                "unknown"
            }
        }
    }
    .into()
}

fn parse_qb_task(t: &Value) -> DownloaderTask {
    let hash = t
        .get("hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let name = t
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let progress = t.get("progress").and_then(Value::as_f64).unwrap_or(0.0);
    let raw_state = t.get("state").and_then(Value::as_str).unwrap_or("");
    let total_size = t
        .get("total_size")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .unwrap_or_else(|| t.get("size").and_then(Value::as_i64).unwrap_or(0));
    let downloaded = t
        .get("downloaded")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .unwrap_or_else(|| t.get("completed").and_then(Value::as_i64).unwrap_or(0));
    let dlspeed = t.get("dlspeed").and_then(Value::as_i64).unwrap_or(0);
    let upspeed = t.get("upspeed").and_then(Value::as_i64).unwrap_or(0);
    let raw_eta = t.get("eta").and_then(Value::as_i64).unwrap_or(-1);
    let eta = if raw_eta >= 8_640_000 { -1 } else { raw_eta };
    let tags: Vec<String> = t
        .get("tags")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    DownloaderTask {
        hash: hash.clone(),
        info_hash: hash,
        name: name.clone(),
        root_name: name,
        state: normalize_qb_state(raw_state, progress),
        progress,
        total_size,
        downloaded,
        downloaded_bytes: downloaded,
        uploaded_bytes: t.get("uploaded").and_then(Value::as_i64).unwrap_or(0),
        dlspeed,
        download_speed: dlspeed,
        upspeed,
        upload_speed: upspeed,
        eta,
        num_seeds: t.get("num_seeds").and_then(Value::as_i64).unwrap_or(0) as i32,
        num_leechs: t.get("num_leechs").and_then(Value::as_i64).unwrap_or(0) as i32,
        ratio: t.get("ratio").and_then(Value::as_f64).unwrap_or(0.0),
        seeding_time_sec: t.get("seeding_time").and_then(Value::as_i64).unwrap_or(0),
        save_path: t
            .get("save_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        content_path: t
            .get("content_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        category: t
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        tags,
        tracker: t
            .get("tracker")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        download_limit: t
            .get("dl_limit")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        upload_limit: t
            .get("up_limit")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        queue_position: t.get("priority").and_then(Value::as_i64).unwrap_or(0) as i32,
        force_start: t
            .get("force_start")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sequential_download: t.get("seq_dl").and_then(Value::as_bool).unwrap_or(false),
        first_last_piece_prio: t
            .get("f_l_piece_prio")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        super_seeding: t
            .get("super_seeding")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        auto_tmm: t.get("auto_tmm").and_then(Value::as_bool).unwrap_or(false),
        ratio_limit: t.get("ratio_limit").and_then(Value::as_f64),
        seeding_time_limit_min: t.get("seeding_time_limit").and_then(Value::as_i64),
        added_at: t.get("added_on").and_then(Value::as_i64).unwrap_or(0),
        completed_at: t.get("completion_on").and_then(Value::as_i64).unwrap_or(0),
        error_message: String::new(),
        files: Vec::new(),
        trackers: Vec::new(),
        peers: Vec::new(),
    }
}

#[async_trait]
impl DownloaderClient for QBittorrentClient {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "qbittorrent"
    }

    async fn list_tasks(&self) -> Result<Vec<DownloaderTask>> {
        self.list_tasks_filtered(None).await
    }

    async fn add_url(
        &self,
        url: &str,
        save_path: Option<&str>,
        category: Option<&str>,
    ) -> Result<()> {
        let opts = AddTorrentOptions {
            save_path: save_path.map(str::to_owned),
            category: category.map(str::to_owned),
            ..Default::default()
        };
        self.submit_multipart(None, Some(url), &opts).await?;
        Ok(())
    }

    async fn add_torrent_bytes(
        &self,
        torrent_bytes: &[u8],
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        self.submit_multipart(Some(torrent_bytes), None, opts).await
    }

    async fn add_url_with_options(
        &self,
        url: &str,
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        self.submit_multipart(None, Some(url), opts).await
    }

    async fn pause(&self, hashes: &[String]) -> Result<()> {
        let legacy_first = self.use_legacy_pause_resume.load(Ordering::Relaxed);
        let endpoints = if legacy_first {
            ["/api/v2/torrents/pause", "/api/v2/torrents/stop"]
        } else {
            ["/api/v2/torrents/stop", "/api/v2/torrents/pause"]
        };
        let used = self.post_hashes_endpoints(hashes, &endpoints).await?;
        if used == 1 {
            self.use_legacy_pause_resume
                .store(!legacy_first, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn resume(&self, hashes: &[String]) -> Result<()> {
        let legacy_first = self.use_legacy_pause_resume.load(Ordering::Relaxed);
        let endpoints = if legacy_first {
            ["/api/v2/torrents/resume", "/api/v2/torrents/start"]
        } else {
            ["/api/v2/torrents/start", "/api/v2/torrents/resume"]
        };
        let used = self.post_hashes_endpoints(hashes, &endpoints).await?;
        if used == 1 {
            self.use_legacy_pause_resume
                .store(!legacy_first, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn delete(&self, hashes: &[String], delete_files: bool) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Ok(());
        }
        self.post_form_owned(
            "/api/v2/torrents/delete",
            vec![
                ("hashes".into(), norm.join("|")),
                (
                    "deleteFiles".into(),
                    if delete_files { "true" } else { "false" }.into(),
                ),
            ],
        )
        .await
    }

    async fn get_limits(&self) -> Result<DownloaderLimits> {
        let url = format!("{}/api/v2/app/preferences", self.base_url);
        let resp = self.send_authed(|c| c.get(&url)).await?;
        check_qb_http_status(resp.status().as_u16(), "/api/v2/app/preferences")?;
        let pref: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;
        let alt = self.get_alt_speed_mode().await.ok();
        Ok(DownloaderLimits {
            download_bps: pref.get("dl_limit").and_then(Value::as_i64),
            upload_bps: pref.get("up_limit").and_then(Value::as_i64),
            alt_speed: alt,
            max_active_downloads: pref
                .get("max_active_downloads")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            max_active_uploads: pref
                .get("max_active_uploads")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
            max_active_torrents: pref
                .get("max_active_torrents")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
        })
    }

    async fn set_limits(&self, limits: &DownloaderLimits) -> Result<DownloaderLimits> {
        let mut patch = serde_json::Map::new();
        if let Some(v) = limits.download_bps {
            patch.insert("dl_limit".into(), json!(v));
        }
        if let Some(v) = limits.upload_bps {
            patch.insert("up_limit".into(), json!(v));
        }
        if let Some(v) = limits.max_active_downloads {
            patch.insert("max_active_downloads".into(), json!(v));
        }
        if let Some(v) = limits.max_active_uploads {
            patch.insert("max_active_uploads".into(), json!(v));
        }
        if let Some(v) = limits.max_active_torrents {
            patch.insert("max_active_torrents".into(), json!(v));
        }
        if !patch.is_empty() {
            let raw_json = serde_json::to_string(&Value::Object(patch))
                .map_err(|e| HexError::Serialization(e.to_string()))?;
            self.post_form_owned(
                "/api/v2/app/setPreferences",
                vec![("json".into(), raw_json)],
            )
            .await?;
        }
        if let Some(want_alt) = limits.alt_speed {
            let cur_alt = self.get_alt_speed_mode().await?;
            if cur_alt != want_alt {
                let url = format!("{}/api/v2/transfer/toggleSpeedLimitsMode", self.base_url);
                let resp = self.send_authed(|c| c.post(&url)).await?;
                resp.error_for_status()
                    .map_err(|e| HexError::upstream(e.to_string()))?;
            }
        }
        self.get_limits().await
    }

    async fn get_version_and_free_space(&self) -> Result<DownloaderStatus> {
        let ver_url = format!("{}/api/v2/app/version", self.base_url);
        let ver_resp = self.send_authed(|c| c.get(&ver_url)).await?;
        let status = ver_resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HexError::Auth("qBittorrent 鉴权失败".into()));
        }
        let version = ver_resp
            .error_for_status()
            .map_err(|e| HexError::upstream(e.to_string()))?
            .text()
            .await
            .unwrap_or_default()
            .trim()
            .to_owned();

        let mut default_save_path = self.default_save_path.clone();
        if default_save_path.is_empty() {
            let pref_url = format!("{}/api/v2/app/preferences", self.base_url);
            if let Ok(pr) = self.send_authed(|c| c.get(&pref_url)).await
                && pr.status().is_success()
                && let Ok(val) = pr.json::<Value>().await
            {
                default_save_path = val
                    .get("save_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
            }
        }

        let free_space_bytes = {
            let _sync_guard = self.sync_mu.lock().await;
            let rid = self.sync_rid.load(Ordering::Acquire).max(0);
            let sync_url = format!("{}/api/v2/sync/maindata?rid={rid}", self.base_url);
            let mut updated = false;
            if let Ok(sr) = self.send_authed(|c| c.get(&sync_url)).await
                && sr.status().is_success()
                && let Ok(bytes) = read_bounded_bytes(sr, 64 * 1024 * 1024).await
                && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            {
                if let Some(next_rid) = val.get("rid").and_then(Value::as_i64) {
                    self.sync_rid.store(next_rid.max(0), Ordering::Release);
                }
                if let Some(fs) = val
                    .pointer("/server_state/free_space_on_disk")
                    .and_then(Value::as_i64)
                {
                    self.cached_free_space.store(fs, Ordering::Release);
                }
                updated = true;
            }
            if !updated {
                self.sync_rid.store(0, Ordering::Release);
            }
            self.cached_free_space.load(Ordering::Acquire)
        };

        Ok(DownloaderStatus {
            ok: true,
            message: format!("qBittorrent {version} 连接正常"),
            version,
            free_space_bytes,
            default_save_path,
        })
    }

    async fn get_task_detail(
        &self,
        hash: &str,
        include_files: bool,
        include_trackers: bool,
        include_peers: bool,
    ) -> Result<Option<DownloaderTask>> {
        let h = hash.trim().to_ascii_lowercase();
        if h.is_empty() {
            return Err(HexError::InvalidInput("info_hash 不能为空".into()));
        }
        let tasks = self
            .list_tasks_filtered(Some(std::slice::from_ref(&h)))
            .await?;
        let Some(mut task) = tasks.into_iter().next() else {
            return Ok(None);
        };
        if include_files {
            task.files = self.fetch_files(&task.info_hash).await?;
        }
        if include_trackers && let Ok(t) = self.fetch_trackers(&task.info_hash).await {
            task.trackers = t;
        }
        if include_peers && let Ok(p) = self.fetch_peers(&task.info_hash).await {
            task.peers = p;
        }
        Ok(Some(task))
    }

    async fn recheck(&self, hashes: &[String]) -> Result<()> {
        self.post_hashes_endpoints(hashes, &["/api/v2/torrents/recheck"])
            .await?;
        Ok(())
    }

    async fn reannounce(&self, hashes: &[String]) -> Result<()> {
        self.post_hashes_endpoints(hashes, &["/api/v2/torrents/reannounce"])
            .await?;
        Ok(())
    }

    async fn move_location(&self, hashes: &[String], save_path: &str) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        self.post_form_owned(
            "/api/v2/torrents/setLocation",
            vec![
                ("hashes".into(), norm.join("|")),
                ("location".into(), save_path.trim().to_owned()),
            ],
        )
        .await
    }

    async fn set_file_selection(&self, hash: &str, selected_indices: &[usize]) -> Result<bool> {
        let h = hash.trim().to_ascii_lowercase();
        if h.is_empty() {
            return Err(HexError::InvalidInput("info_hash 不能为空".into()));
        }
        let files = self.fetch_files(&h).await?;
        if files.is_empty() {
            return Ok(false);
        }
        let want: HashSet<usize> = selected_indices.iter().copied().collect();
        let mut enable_ids = Vec::new();
        let mut disable_ids = Vec::new();
        for f in &files {
            let should = want.contains(&f.index);
            if should && !f.selected {
                enable_ids.push(f.index.to_string());
            } else if !should && f.selected {
                disable_ids.push(f.index.to_string());
            }
        }
        let mut changed = false;
        if !disable_ids.is_empty() {
            self.post_form_owned(
                "/api/v2/torrents/filePrio",
                vec![
                    ("hash".into(), h.clone()),
                    ("id".into(), disable_ids.join("|")),
                    ("priority".into(), "0".into()),
                ],
            )
            .await?;
            changed = true;
        }
        if !enable_ids.is_empty() {
            self.post_form_owned(
                "/api/v2/torrents/filePrio",
                vec![
                    ("hash".into(), h),
                    ("id".into(), enable_ids.join("|")),
                    ("priority".into(), "1".into()),
                ],
            )
            .await?;
            changed = true;
        }
        Ok(changed)
    }

    async fn set_category(&self, hashes: &[String], category: &str) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let cat = category.trim();
        let joined = norm.join("|");
        let url = format!("{}/api/v2/torrents/setCategory", self.base_url);
        let resp = self
            .send_authed(|c| {
                c.post(&url)
                    .form(&[("hashes", joined.as_str()), ("category", cat)])
            })
            .await?;
        let mut status = resp.status().as_u16();
        if status == 409 && !cat.is_empty() {
            let _ = self
                .post_form_owned(
                    "/api/v2/torrents/createCategory",
                    vec![
                        ("category".into(), cat.to_owned()),
                        ("savePath".into(), String::new()),
                    ],
                )
                .await;
            let resp2 = self
                .send_authed(|c| {
                    c.post(&url)
                        .form(&[("hashes", joined.as_str()), ("category", cat)])
                })
                .await?;
            status = resp2.status().as_u16();
        }
        if status == 401 || status == 403 {
            return Err(HexError::Auth(format!("修改分类认证失败: HTTP {status}")));
        }
        if status >= 400 {
            return Err(HexError::upstream(format!("修改分类失败: HTTP {status}")));
        }
        Ok(())
    }

    async fn update_tags(
        &self,
        hashes: &[String],
        tags: &[String],
        mode: TagUpdateMode,
    ) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let clean: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        let joined_h = norm.join("|");
        match mode {
            TagUpdateMode::Add => {
                if !clean.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/addTags",
                        vec![
                            ("hashes".into(), joined_h),
                            ("tags".into(), clean.join(",")),
                        ],
                    )
                    .await?;
                }
            }
            TagUpdateMode::Remove => {
                if !clean.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/removeTags",
                        vec![
                            ("hashes".into(), joined_h),
                            ("tags".into(), clean.join(",")),
                        ],
                    )
                    .await?;
                }
            }
            TagUpdateMode::Set => {
                let keep: HashSet<&str> = clean.iter().map(String::as_str).collect();
                let cur = self.list_tasks_filtered(Some(&norm)).await?;
                let to_remove: Vec<String> = cur
                    .into_iter()
                    .flat_map(|t| t.tags)
                    .filter(|tg| !keep.contains(tg.as_str()))
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                if !to_remove.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/removeTags",
                        vec![
                            ("hashes".into(), joined_h.clone()),
                            ("tags".into(), to_remove.join(",")),
                        ],
                    )
                    .await?;
                }
                if !clean.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/addTags",
                        vec![
                            ("hashes".into(), joined_h),
                            ("tags".into(), clean.join(",")),
                        ],
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn set_task_limits(
        &self,
        hashes: &[String],
        limits: &DownloaderTaskLimits,
    ) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let joined = norm.join("|");
        if let Some(dl) = limits.download_bps {
            self.post_form_owned(
                "/api/v2/torrents/setDownloadLimit",
                vec![
                    ("hashes".into(), joined.clone()),
                    ("limit".into(), dl.max(0).to_string()),
                ],
            )
            .await?;
        }
        if let Some(up) = limits.upload_bps {
            self.post_form_owned(
                "/api/v2/torrents/setUploadLimit",
                vec![
                    ("hashes".into(), joined),
                    ("limit".into(), up.max(0).to_string()),
                ],
            )
            .await?;
        }
        Ok(())
    }

    async fn set_task_options(
        &self,
        hashes: &[String],
        opts: &DownloaderTaskOptions,
    ) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let joined = norm.join("|");
        if let Some(v) = opts.force_start {
            self.post_form_owned(
                "/api/v2/torrents/setForceStart",
                vec![
                    ("hashes".into(), joined.clone()),
                    ("value".into(), v.to_string()),
                ],
            )
            .await?;
        }
        if let Some(v) = opts.super_seeding {
            self.post_form_owned(
                "/api/v2/torrents/setSuperSeeding",
                vec![
                    ("hashes".into(), joined.clone()),
                    ("value".into(), v.to_string()),
                ],
            )
            .await?;
        }
        if let Some(v) = opts.auto_tmm {
            self.post_form_owned(
                "/api/v2/torrents/setAutoManagement",
                vec![
                    ("hashes".into(), joined.clone()),
                    ("enable".into(), v.to_string()),
                ],
            )
            .await?;
        }
        if opts.sequential_download.is_some() || opts.first_last_piece_prio.is_some() {
            let cur = self.list_tasks_filtered(Some(&norm)).await?;
            if let Some(want) = opts.sequential_download {
                let to_toggle: Vec<String> = cur
                    .iter()
                    .filter(|t| t.sequential_download != want)
                    .map(|t| t.info_hash.clone())
                    .collect();
                if !to_toggle.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/toggleSequentialDownload",
                        vec![("hashes".into(), to_toggle.join("|"))],
                    )
                    .await?;
                }
            }
            if let Some(want) = opts.first_last_piece_prio {
                let to_toggle: Vec<String> = cur
                    .iter()
                    .filter(|t| t.first_last_piece_prio != want)
                    .map(|t| t.info_hash.clone())
                    .collect();
                if !to_toggle.is_empty() {
                    self.post_form_owned(
                        "/api/v2/torrents/toggleFirstLastPiecePrio",
                        vec![("hashes".into(), to_toggle.join("|"))],
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn queue_action(&self, hashes: &[String], action: DownloaderQueueAction) -> Result<()> {
        let ep = match action {
            DownloaderQueueAction::Top => "/api/v2/torrents/topPrio",
            DownloaderQueueAction::Up => "/api/v2/torrents/increasePrio",
            DownloaderQueueAction::Down => "/api/v2/torrents/decreasePrio",
            DownloaderQueueAction::Bottom => "/api/v2/torrents/bottomPrio",
        };
        self.post_hashes_endpoints(hashes, &[ep]).await?;
        Ok(())
    }

    async fn set_share_limits(
        &self,
        hashes: &[String],
        limits: &DownloaderShareLimits,
    ) -> Result<()> {
        let norm = normalize_hashes(hashes);
        if norm.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let ratio = limits.ratio_limit.unwrap_or(-2.0);
        let seed_min = limits.seeding_time_limit_min.unwrap_or(-2);
        self.post_form_owned(
            "/api/v2/torrents/setShareLimits",
            vec![
                ("hashes".into(), norm.join("|")),
                ("ratioLimit".into(), ratio.to_string()),
                ("seedingTimeLimit".into(), seed_min.to_string()),
                ("inactiveSeedingTimeLimit".into(), "-2".into()),
            ],
        )
        .await
    }

    async fn manage_trackers(&self, hash: &str, action: &TrackerAction) -> Result<()> {
        let h = hash.trim().to_ascii_lowercase();
        if h.is_empty() {
            return Err(HexError::InvalidInput("info_hash 不能为空".into()));
        }
        match action {
            TrackerAction::Add { urls } => {
                let clean: Vec<&str> = urls
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                if clean.is_empty() {
                    return Err(HexError::InvalidInput("tracker URL 列表不能为空".into()));
                }
                self.post_form_owned(
                    "/api/v2/torrents/addTrackers",
                    vec![("hash".into(), h), ("urls".into(), clean.join("\n"))],
                )
                .await
            }
            TrackerAction::Remove { urls } => {
                let clean: Vec<&str> = urls
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                if clean.is_empty() {
                    return Err(HexError::InvalidInput("tracker URL 列表不能为空".into()));
                }
                self.post_form_owned(
                    "/api/v2/torrents/removeTrackers",
                    vec![("hash".into(), h), ("urls".into(), clean.join("|"))],
                )
                .await
            }
            TrackerAction::Edit { old_url, new_url } => {
                let old_u = old_url.trim();
                let new_u = new_url.trim();
                if old_u.is_empty() || new_u.is_empty() {
                    return Err(HexError::InvalidInput(
                        "原 Tracker URL 和新 URL 均不能为空".into(),
                    ));
                }
                self.post_form_owned(
                    "/api/v2/torrents/editTracker",
                    vec![
                        ("hash".into(), h),
                        ("origUrl".into(), old_u.to_owned()),
                        ("newUrl".into(), new_u.to_owned()),
                    ],
                )
                .await
            }
        }
    }

    async fn replace_trackers(
        &self,
        hashes: &[String],
        find: &str,
        replace: &str,
    ) -> Result<DownloaderReplaceTrackerResult> {
        let find = find.trim();
        if find.is_empty() {
            return Err(HexError::InvalidInput("匹配关键字不能为空".into()));
        }
        if find == replace {
            return Ok(DownloaderReplaceTrackerResult::default());
        }
        let filter = (!hashes.is_empty()).then_some(hashes);
        let tasks = self.list_tasks_filtered(filter).await?;
        let mut out = DownloaderReplaceTrackerResult::default();
        for task in tasks {
            let Ok(trackers) = self.fetch_trackers(&task.info_hash).await else {
                out.skipped_tasks += 1;
                continue;
            };
            let mut matched = false;
            for tr in trackers {
                let u = tr.url.trim();
                if u.is_empty() || u.starts_with("**[") || !u.contains(find) {
                    continue;
                }
                let next_url = u.replace(find, replace);
                if next_url == u {
                    continue;
                }
                if self
                    .post_form_owned(
                        "/api/v2/torrents/editTracker",
                        vec![
                            ("hash".into(), task.info_hash.clone()),
                            ("origUrl".into(), u.to_owned()),
                            ("newUrl".into(), next_url),
                        ],
                    )
                    .await
                    .is_ok()
                {
                    matched = true;
                    out.updated_trackers += 1;
                } else {
                    out.skipped_tasks += 1;
                }
            }
            if matched {
                out.matched_tasks += 1;
            }
        }
        Ok(out)
    }
}

// ============================================================================
// Transmission JSON-RPC Client
// ============================================================================

/// Normalize a Transmission RPC URL, appending `/transmission/rpc` (or `/rpc`) when missing.
pub fn normalize_transmission_rpc_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("/transmission/web") {
        let prefix = &trimmed[..trimmed.len() - "/web".len()];
        format!("{prefix}/rpc")
    } else if lower.ends_with("/transmission") {
        format!("{trimmed}/rpc")
    } else if !lower.ends_with("/rpc") {
        format!("{trimmed}/transmission/rpc")
    } else {
        trimmed.to_owned()
    }
}

/// Map Transmission integer status 0–6 + percentDone + errorString to canonical state strings.
pub fn normalize_tr_state(status: i64, percent_done: f64, err_msg: &str) -> String {
    if !err_msg.trim().is_empty() {
        return "error".into();
    }
    match status {
        0 => {
            if percent_done >= 0.9999 {
                "completed"
            } else {
                "paused"
            }
        }
        1 | 2 => "checking",
        3 => "queued",
        4 => "downloading",
        5 | 6 => "seeding",
        _ => "unknown",
    }
    .into()
}

/// Transmission JSON-RPC client with automatic `/transmission/rpc` normalization,
/// `X-Transmission-Session-Id` 409 handshake, `.torrent` metainfo upload, real limits,
/// canonical state mapping, and full management APIs.
pub struct TransmissionClient {
    id: String,
    rpc_url: String,
    username: String,
    password: String,
    default_save_path: String,
    insecure_tls: bool,
    proxy_url: Option<String>,
    session_id: RwLock<String>,
    http: reqwest::Client,
}

impl TransmissionClient {
    /// Backwards-compatible constructor (automatically appends `/transmission/rpc` when omitted).
    pub fn new(
        id: impl Into<String>,
        rpc_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        let http = crate::configure_http_client(25, Some("direct"), false, None, false)
            .unwrap_or_default();
        let raw_url = rpc_url.into();
        Self {
            id: id.into(),
            rpc_url: normalize_transmission_rpc_url(&raw_url),
            username: username.into().trim().to_owned(),
            password: password.into(),
            default_save_path: String::new(),
            insecure_tls: false,
            proxy_url: None,
            session_id: RwLock::new(String::new()),
            http,
        }
    }

    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    fn rebuild_http(&mut self) {
        let eff_proxy = self.proxy_url.as_deref().or(Some("direct"));
        match crate::configure_http_client(25, eff_proxy, self.insecure_tls, None, false) {
            Ok(c) => self.http = c,
            Err(e) => {
                tracing::warn!(
                    downloader = %self.id,
                    proxy = ?self.proxy_url,
                    error = %e,
                    "Transmission 代理配置无效，回退直连并保留 TLS 设置"
                );
                if let Ok(fallback) =
                    crate::configure_http_client(25, Some("direct"), self.insecure_tls, None, false)
                {
                    self.http = fallback;
                }
            }
        }
    }

    pub fn with_defaults(
        mut self,
        default_save_path: impl Into<String>,
        insecure_tls: bool,
    ) -> Self {
        self.default_save_path = default_save_path.into().trim().to_owned();
        self.insecure_tls = insecure_tls;
        self.rebuild_http();
        self
    }

    /// Configure an optional HTTP/SOCKS5 proxy URL (or `"direct"` to bypass env proxies).
    pub fn with_proxy(mut self, proxy_url: Option<&str>) -> Self {
        self.proxy_url = proxy_url
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        self.rebuild_http();
        self
    }

    async fn rpc(&self, method: &str, arguments: Value) -> Result<Value> {
        let payload = json!({ "method": method, "arguments": arguments });
        for _ in 0..2 {
            let sid = self
                .session_id
                .read()
                .map(|s| s.clone())
                .unwrap_or_default();
            let mut req = self.http.post(&self.rpc_url).json(&payload);
            if !sid.is_empty() {
                req = req.header("X-Transmission-Session-Id", sid);
            }
            if !self.username.is_empty() || !self.password.is_empty() {
                let raw = format!("{}:{}", self.username, self.password);
                req = req.header(
                    "Authorization",
                    format!(
                        "Basic {}",
                        base64::engine::general_purpose::STANDARD.encode(raw)
                    ),
                );
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            let status = resp.status().as_u16();
            if status == 409 {
                let new_sid = resp
                    .headers()
                    .get("X-Transmission-Session-Id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .unwrap_or("");
                if new_sid.is_empty() {
                    return Err(HexError::upstream(
                        "Transmission 409 响应缺少 X-Transmission-Session-Id",
                    ));
                }
                if let Ok(mut w) = self.session_id.write() {
                    *w = new_sid.to_owned();
                }
                continue;
            }
            if status == 401 || status == 403 {
                return Err(HexError::Auth(format!(
                    "Transmission 认证失败: HTTP {status}"
                )));
            }
            let resp = resp
                .error_for_status()
                .map_err(|e| HexError::upstream(e.to_string()))?;
            let bytes = read_bounded_bytes(resp, 16 * 1024 * 1024).await?;
            let val: Value =
                serde_json::from_slice(&bytes).map_err(|e| HexError::Parse(e.to_string()))?;
            let rpc_res = val.get("result").and_then(Value::as_str).unwrap_or("");
            if rpc_res != "success" {
                return Err(HexError::upstream(format!(
                    "transmission rpc {method} failed: {}",
                    if rpc_res.is_empty() {
                        "unknown error"
                    } else {
                        rpc_res
                    }
                )));
            }
            return Ok(val);
        }
        Err(HexError::upstream("transmission 409 handshake failed"))
    }

    async fn fetch_torrents(
        &self,
        hashes: Option<&[String]>,
        include_files: bool,
        include_trackers: bool,
        include_peers: bool,
    ) -> Result<Vec<DownloaderTask>> {
        let mut fields = vec![
            "id",
            "hashString",
            "name",
            "status",
            "percentDone",
            "totalSize",
            "downloadedEver",
            "uploadedEver",
            "rateDownload",
            "rateUpload",
            "eta",
            "peersSendingToUs",
            "peersGettingFromUs",
            "uploadRatio",
            "secondsSeeding",
            "downloadDir",
            "downloadLimited",
            "downloadLimit",
            "uploadLimited",
            "uploadLimit",
            "queuePosition",
            "sequentialDownload",
            "seedRatioMode",
            "seedRatioLimit",
            "seedIdleMode",
            "seedIdleLimit",
            "labels",
            "addedDate",
            "doneDate",
            "error",
            "errorString",
            "trackers",
        ];
        if include_files {
            fields.push("files");
            fields.push("fileStats");
        }
        if include_trackers {
            fields.push("trackerStats");
        }
        if include_peers {
            fields.push("peers");
        }
        let mut args = json!({ "fields": fields });
        if let Some(hs) = hashes {
            let norm = normalize_hashes(hs);
            if !norm.is_empty() {
                args["ids"] = json!(norm);
            }
        }
        let val = self.rpc("torrent-get", args).await?;
        let mut out = Vec::new();
        if let Some(arr) = val.pointer("/arguments/torrents").and_then(Value::as_array) {
            for t in arr {
                out.push(parse_tr_task(
                    t,
                    include_files,
                    include_trackers,
                    include_peers,
                ));
            }
        }
        Ok(out)
    }

    async fn submit_tr(
        &self,
        torrent_bytes: Option<&[u8]>,
        magnet_url: Option<&str>,
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        let mut args = serde_json::Map::new();
        let info_hash = if let Some(raw) = torrent_bytes {
            let meta = parse_torrent_metadata(raw)?;
            args.insert(
                "metainfo".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(raw)),
            );
            meta.info_hash
        } else if let Some(u) = magnet_url {
            args.insert("filename".into(), json!(u.trim()));
            extract_magnet_info_hash(u).unwrap_or_default()
        } else {
            return Err(HexError::InvalidInput("必须提供种子字节或链接".into()));
        };

        let save_path = opts
            .save_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_save_path);
        if !save_path.is_empty() {
            args.insert("download-dir".into(), json!(save_path));
        }
        if opts.paused {
            args.insert("paused".into(), json!(true));
        }
        if !opts.tags.is_empty() {
            args.insert("labels".into(), json!(opts.tags));
        }

        let val = self.rpc("torrent-add", Value::Object(args)).await?;
        if let Some(dup) = val.pointer("/arguments/torrent-duplicate") {
            return Ok(SubmitTorrentResult {
                info_hash: dup
                    .get("hashString")
                    .and_then(Value::as_str)
                    .unwrap_or(&info_hash)
                    .to_ascii_lowercase(),
                name: dup
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                already_exists: true,
            });
        }
        if let Some(added) = val.pointer("/arguments/torrent-added") {
            let hash = added
                .get("hashString")
                .and_then(Value::as_str)
                .unwrap_or(&info_hash)
                .to_ascii_lowercase();
            let name = added
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // Apply post-add per-torrent limits / labels if needed
            let mut set_args = serde_json::Map::new();
            let mut has_patch = false;
            if let Some(id) = added.get("id").and_then(Value::as_i64) {
                set_args.insert("ids".into(), json!([id]));
            } else if !hash.is_empty() {
                set_args.insert("ids".into(), json!([hash]));
            }
            if !opts.tags.is_empty() {
                set_args.insert("labels".into(), json!(opts.tags));
                has_patch = true;
            }
            if let Some(dl) = opts.download_limit
                && dl > 0
            {
                set_args.insert("downloadLimited".into(), json!(true));
                set_args.insert("downloadLimit".into(), json!((dl / 1000).max(1)));
                has_patch = true;
            }
            if let Some(up) = opts.upload_limit
                && up > 0
            {
                set_args.insert("uploadLimited".into(), json!(true));
                set_args.insert("uploadLimit".into(), json!((up / 1000).max(1)));
                has_patch = true;
            }
            if has_patch {
                self.rpc("torrent-set", Value::Object(set_args))
                    .await
                    .map_err(|e| {
                        HexError::upstream(format!("提交种子成功但应用标签/限速失败: {e}"))
                    })?;
            }
            return Ok(SubmitTorrentResult {
                info_hash: hash,
                name,
                already_exists: false,
            });
        }
        Ok(SubmitTorrentResult {
            info_hash,
            name: String::new(),
            already_exists: false,
        })
    }
}

fn parse_tr_task(
    t: &Value,
    include_files: bool,
    include_trackers: bool,
    include_peers: bool,
) -> DownloaderTask {
    let hash = t
        .get("hashString")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let name = t
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let status_int = t.get("status").and_then(Value::as_i64).unwrap_or(0);
    let progress = t.get("percentDone").and_then(Value::as_f64).unwrap_or(0.0);
    let err_code = t.get("error").and_then(Value::as_i64);
    let err_str = t
        .get("errorString")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    // Transmission error codes: 0=OK, 1=TRACKER_WARNING, 2=TRACKER_ERROR, 3=LOCAL_ERROR.
    // Only local errors (3) — or payloads omitting `error` with non-empty `errorString` —
    // should override the task state to `"error"`; transient tracker warnings/errors keep
    // `error_message` for UI visibility without aborting active downloading/seeding state.
    let fatal_err = if err_code == Some(3) || (err_code.is_none() && !err_str.trim().is_empty()) {
        err_str.as_str()
    } else {
        ""
    };
    let download_dir = t
        .get("downloadDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let downloaded = t.get("downloadedEver").and_then(Value::as_i64).unwrap_or(0);
    let dlspeed = t.get("rateDownload").and_then(Value::as_i64).unwrap_or(0);
    let upspeed = t.get("rateUpload").and_then(Value::as_i64).unwrap_or(0);
    let dl_lim = if t
        .get("downloadLimited")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        t.get("downloadLimit")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0)
            * 1000
    } else {
        0
    };
    let up_lim = if t
        .get("uploadLimited")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        t.get("uploadLimit")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0)
            * 1000
    } else {
        0
    };
    let primary_tracker = t
        .get("trackers")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|tr| tr.get("announce"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let tags: Vec<String> = t
        .get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let content_path = if download_dir.is_empty() {
        name.clone()
    } else {
        let base = download_dir.trim_end_matches(['/', '\\']);
        let sep = if download_dir.contains('\\') && !download_dir.contains('/') {
            '\\'
        } else {
            '/'
        };
        format!("{base}{sep}{name}")
    };
    let ratio_limit = match t.get("seedRatioMode").and_then(Value::as_i64).unwrap_or(0) {
        1 => t.get("seedRatioLimit").and_then(Value::as_f64),
        2 => Some(-1.0),
        _ => Some(-2.0),
    };
    let seed_idle_limit = match t.get("seedIdleMode").and_then(Value::as_i64).unwrap_or(0) {
        1 => t.get("seedIdleLimit").and_then(Value::as_i64),
        2 => Some(-1),
        _ => Some(-2),
    };

    let mut files = Vec::new();
    if include_files && let Some(raw_files) = t.get("files").and_then(Value::as_array) {
        let stats = t.get("fileStats").and_then(Value::as_array);
        for (i, f) in raw_files.iter().enumerate() {
            let len = f.get("length").and_then(Value::as_i64).unwrap_or(0);
            let done = f.get("bytesCompleted").and_then(Value::as_i64).unwrap_or(0);
            let prog = if len > 0 {
                done as f64 / len as f64
            } else {
                0.0
            };
            let st = stats.and_then(|s| s.get(i));
            let wanted = st
                .and_then(|s| s.get("wanted"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let prio = st
                .and_then(|s| s.get("priority"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            files.push(DownloaderFile {
                index: i,
                name: f
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                size: len,
                progress: prog,
                priority: prio,
                selected: wanted,
            });
        }
    }

    let mut trackers = Vec::new();
    if include_trackers && let Some(raw_ts) = t.get("trackerStats").and_then(Value::as_array) {
        for ts in raw_ts {
            let ok = ts
                .get("lastAnnounceSucceeded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res_msg = ts
                .get("lastAnnounceResult")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let ann_state = ts.get("announceState").and_then(Value::as_i64).unwrap_or(0);
            let status = if ok {
                "working"
            } else if !res_msg.is_empty() {
                "error"
            } else if ann_state == 2 || ann_state == 3 {
                "updating"
            } else {
                "not_contacted"
            };
            trackers.push(DownloaderTracker {
                url: ts
                    .get("announce")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                status: status.into(),
                num_peers: ts
                    .get("lastAnnouncePeerCount")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32,
                num_seeds: ts.get("seederCount").and_then(Value::as_i64).unwrap_or(0) as i32,
                num_leeches: ts.get("leecherCount").and_then(Value::as_i64).unwrap_or(0) as i32,
                message: res_msg.to_owned(),
            });
        }
    }

    let mut peers = Vec::new();
    if include_peers && let Some(raw_peers) = t.get("peers").and_then(Value::as_array) {
        for p in raw_peers {
            let mut conn = if p.get("isUTP").and_then(Value::as_bool).unwrap_or(false) {
                "uTP".to_owned()
            } else {
                "TCP".to_owned()
            };
            if p.get("isEncrypted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                conn.push_str(" (Enc)");
            }
            peers.push(DownloaderPeer {
                ip: p
                    .get("address")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                port: p.get("port").and_then(Value::as_i64).unwrap_or(0) as i32,
                client: p
                    .get("clientName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                progress: p.get("progress").and_then(Value::as_f64).unwrap_or(0.0),
                download_speed: p.get("rateToClient").and_then(Value::as_i64).unwrap_or(0),
                upload_speed: p.get("rateToPeer").and_then(Value::as_i64).unwrap_or(0),
                flags: p
                    .get("flagStr")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                connection: conn,
                ..Default::default()
            });
        }
        peers.sort_by(|a, b| {
            (b.download_speed + b.upload_speed)
                .cmp(&(a.download_speed + a.upload_speed))
                .then_with(|| a.ip.cmp(&b.ip))
        });
    }

    DownloaderTask {
        hash: hash.clone(),
        info_hash: hash,
        name: name.clone(),
        root_name: name,
        state: normalize_tr_state(status_int, progress, fatal_err),
        progress,
        total_size: t.get("totalSize").and_then(Value::as_i64).unwrap_or(0),
        downloaded,
        downloaded_bytes: downloaded,
        uploaded_bytes: t.get("uploadedEver").and_then(Value::as_i64).unwrap_or(0),
        dlspeed,
        download_speed: dlspeed,
        upspeed,
        upload_speed: upspeed,
        eta: t.get("eta").and_then(Value::as_i64).unwrap_or(-1).max(-1),
        num_seeds: t
            .get("peersSendingToUs")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        num_leechs: t
            .get("peersGettingFromUs")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        ratio: t.get("uploadRatio").and_then(Value::as_f64).unwrap_or(0.0),
        seeding_time_sec: t.get("secondsSeeding").and_then(Value::as_i64).unwrap_or(0),
        save_path: download_dir,
        content_path,
        category: String::new(),
        tags,
        tracker: primary_tracker,
        download_limit: dl_lim,
        upload_limit: up_lim,
        queue_position: t.get("queuePosition").and_then(Value::as_i64).unwrap_or(0) as i32,
        force_start: false,
        sequential_download: t
            .get("sequentialDownload")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        first_last_piece_prio: false,
        super_seeding: false,
        auto_tmm: false,
        ratio_limit,
        seeding_time_limit_min: seed_idle_limit,
        added_at: t.get("addedDate").and_then(Value::as_i64).unwrap_or(0),
        completed_at: t.get("doneDate").and_then(Value::as_i64).unwrap_or(0),
        error_message: err_str,
        files,
        trackers,
        peers,
    }
}

#[async_trait]
impl DownloaderClient for TransmissionClient {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "transmission"
    }

    async fn list_tasks(&self) -> Result<Vec<DownloaderTask>> {
        self.fetch_torrents(None, false, false, false).await
    }

    async fn add_url(
        &self,
        url: &str,
        save_path: Option<&str>,
        _category: Option<&str>,
    ) -> Result<()> {
        let opts = AddTorrentOptions {
            save_path: save_path.map(str::to_owned),
            ..Default::default()
        };
        self.submit_tr(None, Some(url), &opts).await?;
        Ok(())
    }

    async fn add_torrent_bytes(
        &self,
        torrent_bytes: &[u8],
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        self.submit_tr(Some(torrent_bytes), None, opts).await
    }

    async fn add_url_with_options(
        &self,
        url: &str,
        opts: &AddTorrentOptions,
    ) -> Result<SubmitTorrentResult> {
        self.submit_tr(None, Some(url), opts).await
    }

    async fn pause(&self, hashes: &[String]) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        self.rpc("torrent-stop", json!({ "ids": ids })).await?;
        Ok(())
    }

    async fn resume(&self, hashes: &[String]) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        self.rpc("torrent-start", json!({ "ids": ids })).await?;
        Ok(())
    }

    async fn delete(&self, hashes: &[String], delete_files: bool) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Ok(());
        }
        self.rpc(
            "torrent-remove",
            json!({ "ids": ids, "delete-local-data": delete_files }),
        )
        .await?;
        Ok(())
    }

    async fn get_limits(&self) -> Result<DownloaderLimits> {
        let val = self.rpc("session-get", json!({})).await?;
        let args = val.get("arguments").unwrap_or(&Value::Null);
        let dl_on = args
            .get("speed-limit-down-enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let up_on = args
            .get("speed-limit-up-enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dl_bps = if dl_on {
            args.get("speed-limit-down")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                * 1000
        } else {
            0
        };
        let up_bps = if up_on {
            args.get("speed-limit-up")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                * 1000
        } else {
            0
        };
        let max_active_downloads = match args.get("download-queue-enabled").and_then(Value::as_bool)
        {
            Some(false) => Some(0),
            _ => args
                .get("download-queue-size")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
        };
        let max_active_uploads = match args.get("seed-queue-enabled").and_then(Value::as_bool) {
            Some(false) => Some(0),
            _ => args
                .get("seed-queue-size")
                .and_then(Value::as_i64)
                .map(|v| v as i32),
        };
        Ok(DownloaderLimits {
            download_bps: Some(dl_bps),
            upload_bps: Some(up_bps),
            alt_speed: args.get("alt-speed-enabled").and_then(Value::as_bool),
            max_active_downloads,
            max_active_uploads,
            max_active_torrents: None,
        })
    }

    async fn set_limits(&self, limits: &DownloaderLimits) -> Result<DownloaderLimits> {
        let mut args = serde_json::Map::new();
        if let Some(dl) = limits.download_bps {
            if dl > 0 {
                args.insert("speed-limit-down-enabled".into(), json!(true));
                args.insert("speed-limit-down".into(), json!((dl / 1000).max(1)));
            } else {
                args.insert("speed-limit-down-enabled".into(), json!(false));
            }
        }
        if let Some(up) = limits.upload_bps {
            if up > 0 {
                args.insert("speed-limit-up-enabled".into(), json!(true));
                args.insert("speed-limit-up".into(), json!((up / 1000).max(1)));
            } else {
                args.insert("speed-limit-up-enabled".into(), json!(false));
            }
        }
        if let Some(alt) = limits.alt_speed {
            args.insert("alt-speed-enabled".into(), json!(alt));
        }
        if let Some(max_dl) = limits.max_active_downloads {
            args.insert("download-queue-enabled".into(), json!(max_dl > 0));
            if max_dl > 0 {
                args.insert("download-queue-size".into(), json!(max_dl));
            }
        }
        if let Some(max_up) = limits.max_active_uploads {
            args.insert("seed-queue-enabled".into(), json!(max_up > 0));
            if max_up > 0 {
                args.insert("seed-queue-size".into(), json!(max_up));
            }
        }
        if !args.is_empty() {
            self.rpc("session-set", Value::Object(args)).await?;
        }
        self.get_limits().await
    }

    async fn get_version_and_free_space(&self) -> Result<DownloaderStatus> {
        let val = self.rpc("session-get", json!({})).await?;
        let args = val.get("arguments").unwrap_or(&Value::Null);
        let version = args
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let save_path = if !self.default_save_path.is_empty() {
            self.default_save_path.clone()
        } else {
            args.get("download-dir")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let mut free_space_bytes = 0i64;
        if !save_path.is_empty()
            && let Ok(fs) = self.rpc("free-space", json!({ "path": save_path })).await
        {
            free_space_bytes = fs
                .pointer("/arguments/size-bytes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
        }
        Ok(DownloaderStatus {
            ok: true,
            message: format!("Transmission {version} 连接正常"),
            version,
            free_space_bytes,
            default_save_path: save_path,
        })
    }

    async fn get_task_detail(
        &self,
        hash: &str,
        include_files: bool,
        include_trackers: bool,
        include_peers: bool,
    ) -> Result<Option<DownloaderTask>> {
        let h = hash.trim().to_ascii_lowercase();
        if h.is_empty() {
            return Ok(None);
        }
        let list = self
            .fetch_torrents(
                Some(std::slice::from_ref(&h)),
                include_files,
                include_trackers,
                include_peers,
            )
            .await?;
        Ok(list.into_iter().next())
    }

    async fn recheck(&self, hashes: &[String]) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        self.rpc("torrent-verify", json!({ "ids": ids })).await?;
        Ok(())
    }

    async fn reannounce(&self, hashes: &[String]) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        self.rpc("torrent-reannounce", json!({ "ids": ids }))
            .await?;
        Ok(())
    }

    async fn move_location(&self, hashes: &[String], save_path: &str) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        self.rpc(
            "torrent-set-location",
            json!({ "ids": ids, "location": save_path.trim(), "move": true }),
        )
        .await?;
        Ok(())
    }

    async fn set_file_selection(&self, hash: &str, selected_indices: &[usize]) -> Result<bool> {
        let Some(task) = self.get_task_detail(hash, true, false, false).await? else {
            return Ok(false);
        };
        if task.files.is_empty() {
            return Ok(false);
        }
        let want: HashSet<usize> = selected_indices.iter().copied().collect();
        let mut wanted = Vec::new();
        let mut unwanted = Vec::new();
        for f in &task.files {
            let should = want.contains(&f.index);
            if should && !f.selected {
                wanted.push(f.index);
            } else if !should && f.selected {
                unwanted.push(f.index);
            }
        }
        if wanted.is_empty() && unwanted.is_empty() {
            return Ok(false);
        }
        let mut args = json!({ "ids": [hash.trim().to_ascii_lowercase()] });
        if !wanted.is_empty() {
            args["files-wanted"] = json!(wanted);
        }
        if !unwanted.is_empty() {
            args["files-unwanted"] = json!(unwanted);
        }
        self.rpc("torrent-set", args).await?;
        Ok(true)
    }

    async fn set_category(&self, _hashes: &[String], _category: &str) -> Result<()> {
        Err(HexError::Unsupported(
            "Transmission 不支持分类，请改用标签管理".into(),
        ))
    }

    async fn update_tags(
        &self,
        hashes: &[String],
        tags: &[String],
        mode: TagUpdateMode,
    ) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("hashes 不能为空".into()));
        }
        let clean: Vec<String> = tags
            .iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        if mode == TagUpdateMode::Set {
            self.rpc("torrent-set", json!({ "ids": ids, "labels": clean }))
                .await?;
            return Ok(());
        }
        let tasks = self.fetch_torrents(Some(&ids), false, false, false).await?;
        let target_set: HashSet<&str> = clean.iter().map(String::as_str).collect();
        for task in tasks {
            let mut next: Vec<String> = task
                .tags
                .into_iter()
                .filter(|tg| !(mode == TagUpdateMode::Remove && target_set.contains(tg.as_str())))
                .collect();
            if mode == TagUpdateMode::Add {
                for tg in &clean {
                    if !next.contains(tg) {
                        next.push(tg.clone());
                    }
                }
            }
            self.rpc(
                "torrent-set",
                json!({ "ids": [task.info_hash], "labels": next }),
            )
            .await?;
        }
        Ok(())
    }

    async fn set_task_limits(
        &self,
        hashes: &[String],
        limits: &DownloaderTaskLimits,
    ) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        let mut args = serde_json::Map::new();
        args.insert("ids".into(), json!(ids));
        if let Some(dl) = limits.download_bps {
            if dl > 0 {
                args.insert("downloadLimited".into(), json!(true));
                args.insert("downloadLimit".into(), json!((dl / 1000).max(1)));
            } else {
                args.insert("downloadLimited".into(), json!(false));
            }
        }
        if let Some(up) = limits.upload_bps {
            if up > 0 {
                args.insert("uploadLimited".into(), json!(true));
                args.insert("uploadLimit".into(), json!((up / 1000).max(1)));
            } else {
                args.insert("uploadLimited".into(), json!(false));
            }
        }
        if args.len() > 1 {
            self.rpc("torrent-set", Value::Object(args)).await?;
        }
        Ok(())
    }

    async fn set_task_options(
        &self,
        hashes: &[String],
        opts: &DownloaderTaskOptions,
    ) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        let mut applied = false;
        if let Some(fs) = opts.force_start {
            let method = if fs {
                "torrent-start-now"
            } else {
                "torrent-start"
            };
            self.rpc(method, json!({ "ids": ids })).await?;
            applied = true;
        }
        if let Some(seq) = opts.sequential_download {
            self.rpc(
                "torrent-set",
                json!({ "ids": ids, "sequentialDownload": seq }),
            )
            .await?;
            applied = true;
        }
        if !applied {
            return Err(HexError::Unsupported(
                "Transmission 仅支持强制开始与顺序下载".into(),
            ));
        }
        Ok(())
    }

    async fn queue_action(&self, hashes: &[String], action: DownloaderQueueAction) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        let method = match action {
            DownloaderQueueAction::Top => "queue-move-top",
            DownloaderQueueAction::Up => "queue-move-up",
            DownloaderQueueAction::Down => "queue-move-down",
            DownloaderQueueAction::Bottom => "queue-move-bottom",
        };
        self.rpc(method, json!({ "ids": ids })).await?;
        Ok(())
    }

    async fn set_share_limits(
        &self,
        hashes: &[String],
        limits: &DownloaderShareLimits,
    ) -> Result<()> {
        let ids = normalize_hashes(hashes);
        if ids.is_empty() {
            return Err(HexError::InvalidInput("torrent hash(es) required".into()));
        }
        let mut args = serde_json::Map::new();
        args.insert("ids".into(), json!(ids));
        if let Some(r) = limits.ratio_limit {
            if r <= -1.5 {
                args.insert("seedRatioMode".into(), json!(0));
            } else if r < 0.0 {
                args.insert("seedRatioMode".into(), json!(2));
            } else {
                args.insert("seedRatioMode".into(), json!(1));
                args.insert("seedRatioLimit".into(), json!(r));
            }
        }
        if let Some(s) = limits.seeding_time_limit_min {
            if s <= -2 {
                args.insert("seedIdleMode".into(), json!(0));
            } else if s < 0 {
                args.insert("seedIdleMode".into(), json!(2));
            } else {
                args.insert("seedIdleMode".into(), json!(1));
                args.insert("seedIdleLimit".into(), json!(s));
            }
        }
        if args.len() > 1 {
            self.rpc("torrent-set", Value::Object(args)).await?;
        }
        Ok(())
    }

    async fn manage_trackers(&self, hash: &str, action: &TrackerAction) -> Result<()> {
        let h = hash.trim().to_ascii_lowercase();
        if h.is_empty() {
            return Err(HexError::InvalidInput("info_hash 不能为空".into()));
        }
        match action {
            TrackerAction::Add { urls } => {
                let clean: Vec<&str> = urls
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                if clean.is_empty() {
                    return Err(HexError::InvalidInput("tracker URL 列表不能为空".into()));
                }
                self.rpc("torrent-set", json!({ "ids": [h], "trackerAdd": clean }))
                    .await?;
                Ok(())
            }
            TrackerAction::Remove { urls } => {
                let want: HashSet<&str> = urls
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                if want.is_empty() {
                    return Err(HexError::InvalidInput("tracker URL 列表不能为空".into()));
                }
                let val = self
                    .rpc("torrent-get", json!({ "ids": [h], "fields": ["trackers"] }))
                    .await?;
                let mut remove_ids = Vec::new();
                if let Some(trs) = val
                    .pointer("/arguments/torrents/0/trackers")
                    .and_then(Value::as_array)
                {
                    for tr in trs {
                        let ann = tr
                            .get("announce")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if want.contains(ann)
                            && let Some(id) = tr.get("id").and_then(Value::as_i64)
                        {
                            remove_ids.push(id);
                        }
                    }
                }
                if remove_ids.is_empty() {
                    return Err(HexError::NotFound("未找到匹配的 Tracker".into()));
                }
                self.rpc(
                    "torrent-set",
                    json!({ "ids": [h], "trackerRemove": remove_ids }),
                )
                .await?;
                Ok(())
            }
            TrackerAction::Edit { old_url, new_url } => {
                let old_u = old_url.trim();
                let new_u = new_url.trim();
                if old_u.is_empty() || new_u.is_empty() {
                    return Err(HexError::InvalidInput(
                        "原 Tracker URL 和新 URL 均不能为空".into(),
                    ));
                }
                let val = self
                    .rpc("torrent-get", json!({ "ids": [h], "fields": ["trackers"] }))
                    .await?;
                let mut pairs: Vec<Value> = Vec::new();
                if let Some(trs) = val
                    .pointer("/arguments/torrents/0/trackers")
                    .and_then(Value::as_array)
                {
                    for tr in trs {
                        let ann = tr
                            .get("announce")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if ann == old_u
                            && let Some(id) = tr.get("id").and_then(Value::as_i64)
                        {
                            pairs.push(json!(id));
                            pairs.push(json!(new_u));
                        }
                    }
                }
                if pairs.is_empty() {
                    return Err(HexError::NotFound("未找到待修改的 Tracker".into()));
                }
                self.rpc(
                    "torrent-set",
                    json!({ "ids": [h], "trackerReplace": pairs }),
                )
                .await?;
                Ok(())
            }
        }
    }

    async fn replace_trackers(
        &self,
        hashes: &[String],
        find: &str,
        replace: &str,
    ) -> Result<DownloaderReplaceTrackerResult> {
        let find = find.trim();
        if find.is_empty() {
            return Err(HexError::InvalidInput("匹配关键字不能为空".into()));
        }
        if find == replace {
            return Ok(DownloaderReplaceTrackerResult::default());
        }
        let mut args = json!({ "fields": ["hashString", "trackers"] });
        let norm = normalize_hashes(hashes);
        if !norm.is_empty() {
            args["ids"] = json!(norm);
        }
        let val = self.rpc("torrent-get", args).await?;
        let mut out = DownloaderReplaceTrackerResult::default();
        if let Some(torrents) = val.pointer("/arguments/torrents").and_then(Value::as_array) {
            for rt in torrents {
                let hash = rt
                    .get("hashString")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let mut pairs: Vec<Value> = Vec::new();
                let mut count = 0usize;
                if let Some(trs) = rt.get("trackers").and_then(Value::as_array) {
                    for tr in trs {
                        let ann = tr
                            .get("announce")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !ann.is_empty()
                            && ann.contains(find)
                            && let Some(id) = tr.get("id").and_then(Value::as_i64)
                        {
                            let next = ann.replace(find, replace);
                            if next != ann {
                                pairs.push(json!(id));
                                pairs.push(json!(next));
                                count += 1;
                            }
                        }
                    }
                }
                if count == 0 {
                    continue;
                }
                if self
                    .rpc(
                        "torrent-set",
                        json!({ "ids": [hash], "trackerReplace": pairs }),
                    )
                    .await
                    .is_ok()
                {
                    out.matched_tasks += 1;
                    out.updated_trackers += count;
                } else {
                    out.skipped_tasks += 1;
                }
            }
        }
        Ok(out)
    }
}

// ============================================================================
// 3-Layer Docker/Host Path Mapping Auto-Detection Engine
// (aligned with Go `internal/subscription/pt_path_detect.go`)
// ============================================================================

const PROBE_PIECE_LENGTH: usize = 16_384;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderPathCandidate {
    pub local_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderPathDetectResult {
    pub detected: bool,
    /// `"fingerprint"` | `"hash_probe"` | `"candidates"` | `"unmapped"`
    pub method: String,
    pub same_path: bool,
    pub remote_save_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_save_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub suggested_local_field: String,
    pub writable: bool,
    #[serde(default)]
    pub matched_samples: usize,
    #[serde(default)]
    pub checked_dirs: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<DownloaderPathCandidate>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PathDetectOptions {
    pub remote_save_path: String,
    pub hint_local_dirs: Vec<String>,
    pub mount_roots: Vec<String>,
    pub exclude_paths: Vec<String>,
    pub max_depth: usize,
    pub max_probe_dirs: usize,
    pub disable_active_probe: bool,
    pub probe_timeout: Duration,
    pub probe_poll_interval: Duration,
}

impl Default for PathDetectOptions {
    fn default() -> Self {
        Self {
            remote_save_path: String::new(),
            hint_local_dirs: Vec::new(),
            mount_roots: Vec::new(),
            exclude_paths: Vec::new(),
            max_depth: 4,
            max_probe_dirs: 32,
            disable_active_probe: false,
            probe_timeout: Duration::from_secs(8),
            probe_poll_interval: Duration::from_millis(180),
        }
    }
}

/// Three-layer Docker/host downloader path mapping auto-detection:
/// 1. Completed torrent file fingerprint matching (relative path + exact byte size; zero disk writes)
/// 2. Reverse active hash probe (16 KiB hidden probe files + paused private trackerless `.torrent` recheck)
/// 3. Mount-root candidate suggestions + actionable diagnostics
pub async fn detect_path_mapping(
    dl: &dyn DownloaderClient,
    opts: &PathDetectOptions,
) -> Result<DownloaderPathDetectResult> {
    let max_depth = if opts.max_depth == 0 {
        4
    } else {
        opts.max_depth
    };
    let max_probe_dirs = if opts.max_probe_dirs == 0 {
        32
    } else {
        opts.max_probe_dirs
    };

    let mut remote_save_path = clean_posix_dir(&opts.remote_save_path);
    if remote_save_path.is_empty() {
        let st = dl.get_version_and_free_space().await?;
        remote_save_path = clean_posix_dir(&st.default_save_path);
    }
    if remote_save_path.is_empty() {
        return Ok(DownloaderPathDetectResult {
            detected: false,
            method: "unmapped".into(),
            message: "未能从下载器获取到默认下载目录，请先填写「默认下载目录」后重试".into(),
            ..Default::default()
        });
    }

    let mount_roots = if opts.mount_roots.is_empty() {
        discover_external_mount_roots(&opts.exclude_paths)
    } else {
        dedupe_clean_dirs(&opts.mount_roots)
    };

    // Layer 1: Completed torrent file fingerprint matching
    if let Some(mut res) = detect_by_fingerprints(
        dl,
        &remote_save_path,
        &mount_roots,
        &opts.hint_local_dirs,
        max_depth + 1,
    )
    .await
    {
        res.mount_roots = mount_roots;
        return Ok(res);
    }

    // Layer 2: Reverse active hash probe
    let mut checked_dirs = 0usize;
    let mut ro_skipped = 0usize;
    let mut probe_err: Option<String> = None;
    if !opts.disable_active_probe {
        let (probe_dirs, ro_cnt) = collect_probe_candidate_dirs(
            &remote_save_path,
            &mount_roots,
            &opts.hint_local_dirs,
            max_depth,
            max_probe_dirs,
        );
        ro_skipped = ro_cnt;
        checked_dirs = probe_dirs.len();
        if !probe_dirs.is_empty() {
            match run_single_reverse_hash_probe(
                dl,
                &remote_save_path,
                &probe_dirs,
                opts.probe_timeout,
                opts.probe_poll_interval,
            )
            .await
            {
                Ok(Some(matched)) => {
                    let mut res =
                        build_probe_hit_result(&remote_save_path, &matched, checked_dirs, false);
                    res.mount_roots = mount_roots;
                    return Ok(res);
                }
                Ok(None) => {
                    // Retry one level up if remote_save_path doesn't exist yet on disk
                    if let Some(parent_remote) = posix_parent(&remote_save_path) {
                        let (parent_dirs, _) = collect_probe_candidate_dirs(
                            &parent_remote,
                            &mount_roots,
                            &opts.hint_local_dirs,
                            max_depth,
                            max_probe_dirs,
                        );
                        if !parent_dirs.is_empty()
                            && let Ok(Some(matched_parent)) = run_single_reverse_hash_probe(
                                dl,
                                &parent_remote,
                                &parent_dirs,
                                opts.probe_timeout,
                                opts.probe_poll_interval,
                            )
                            .await
                            && let Some(base_seg) = remote_save_path.rsplit('/').next()
                        {
                            let derived = PathBuf::from(&matched_parent)
                                .join(base_seg)
                                .to_string_lossy()
                                .into_owned();
                            let mut res = build_probe_hit_result(
                                &remote_save_path,
                                &derived,
                                checked_dirs,
                                true,
                            );
                            res.mount_roots = mount_roots;
                            return Ok(res);
                        }
                    }
                }
                Err(e) => probe_err = Some(e.to_string()),
            }
        }
    }

    // Layer 3: Candidate suggestions + diagnostics
    let candidates = build_fallback_candidates(
        &remote_save_path,
        &mount_roots,
        &opts.hint_local_dirs,
        max_depth,
    );
    let method = if candidates.is_empty() {
        "unmapped"
    } else {
        "candidates"
    };
    let message = if checked_dirs > 0 && probe_err.is_none() {
        format!(
            "已对 {checked_dirs} 个可写挂载目录执行反向哈希探针，均未命中下载器目录 {remote_save_path}"
        )
    } else if checked_dirs == 0 && ro_skipped > 0 {
        format!("检测到 {ro_skipped} 个外部挂载目录但均为只读权限（:ro）")
    } else if let Some(err) = probe_err {
        format!("自动探针未能完成（{err}），可从候选目录中选择")
    } else {
        format!("暂未自动定位到 {remote_save_path} 对应的本地目录")
    };

    Ok(DownloaderPathDetectResult {
        detected: false,
        method: method.into(),
        same_path: false,
        remote_save_path,
        local_save_path: String::new(),
        suggested_local_field: String::new(),
        writable: false,
        matched_samples: 0,
        checked_dirs,
        mount_roots,
        candidates,
        message,
    })
}

async fn detect_by_fingerprints(
    dl: &dyn DownloaderClient,
    remote_save_path: &str,
    mount_roots: &[String],
    hint_dirs: &[String],
    max_depth: usize,
) -> Option<DownloaderPathDetectResult> {
    let tasks = dl.list_tasks().await.ok()?;
    let mut completed: Vec<DownloaderTask> = tasks
        .into_iter()
        .filter(|t| {
            !t.hash.is_empty()
                && !t.save_path.is_empty()
                && (t.progress >= 0.99 || t.state == "seeding" || t.state == "completed")
        })
        .collect();
    if completed.is_empty() {
        return None;
    }
    completed.sort_by_key(|a| {
        std::cmp::Reverse((
            save_path_affinity(remote_save_path, &a.save_path),
            a.completed_at,
        ))
    });

    let mut search_roots = Vec::new();
    if dir_exists(remote_save_path) {
        search_roots.push(remote_save_path.to_owned());
    }
    search_roots.extend(hint_dirs.iter().cloned());
    search_roots.extend(mount_roots.iter().cloned());
    let search_roots = dedupe_clean_dirs(&search_roots);

    let mut votes: HashMap<String, usize> = HashMap::new();
    let mut inspected = 0usize;
    for t in completed {
        if inspected >= 5 {
            break;
        }
        let full = if !t.files.is_empty() {
            t
        } else {
            let Ok(Some(det)) = dl.get_task_detail(&t.hash, true, false, false).await else {
                continue;
            };
            det
        };
        if full.files.is_empty() {
            continue;
        }
        inspected += 1;
        if let Some((sample_local, hits)) =
            find_local_save_dir_for_task(&full, &search_roots, max_depth)
            && hits > 0
            && let Some(derived) = map_target_remote_using_sample(
                remote_save_path,
                &clean_posix_dir(&full.save_path),
                &sample_local,
            )
        {
            let cnt = votes.entry(derived).or_insert(0);
            *cnt += 1;
            if *cnt >= 2 {
                break;
            }
        }
    }

    let (best_path, best_count) = votes.into_iter().max_by_key(|(_, c)| *c)?;
    let same_path = clean_posix_dir(&best_path) == remote_save_path;
    let writable = is_dir_writable(&best_path);
    let suggested = if same_path {
        String::new()
    } else {
        best_path.clone()
    };
    let msg = if same_path {
        format!("已通过 {best_count} 个已完成任务验证同路径直通（{remote_save_path}）")
    } else {
        format!(
            "已通过 {best_count} 个已完成任务的文件指纹匹配到路径（{remote_save_path} → {best_path}）"
        )
    };
    Some(DownloaderPathDetectResult {
        detected: true,
        method: "fingerprint".into(),
        same_path,
        remote_save_path: remote_save_path.to_owned(),
        local_save_path: best_path,
        suggested_local_field: suggested,
        writable,
        matched_samples: best_count,
        checked_dirs: 0,
        mount_roots: Vec::new(),
        candidates: Vec::new(),
        message: msg,
    })
}

fn find_local_save_dir_for_task(
    task: &DownloaderTask,
    search_roots: &[String],
    max_depth: usize,
) -> Option<(String, usize)> {
    let mut targets: Vec<(String, String, i64)> = task
        .files
        .iter()
        .filter(|f| f.size > 0 && f.progress >= 0.99)
        .filter_map(|f| {
            let rel = f
                .name
                .trim()
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_owned();
            if rel.is_empty() || rel.starts_with("..") {
                return None;
            }
            let base = rel.rsplit('/').next()?.to_owned();
            Some((rel, base, f.size))
        })
        .collect();
    if targets.is_empty() {
        return None;
    }
    targets.sort_by_key(|a| std::cmp::Reverse(a.2));
    targets.truncate(4);

    let verify = |cand: &str| -> usize {
        targets
            .iter()
            .filter(|(rel, _, sz)| {
                let full = Path::new(cand).join(rel);
                std::fs::metadata(&full).is_ok_and(|m| m.is_file() && m.len() as i64 == *sz)
            })
            .count()
    };

    let sp = clean_posix_dir(&task.save_path);
    if !sp.is_empty() && dir_exists(&sp) {
        let hits = verify(&sp);
        if hits > 0 {
            return Some((sp, hits));
        }
    }

    let mut by_base: HashMap<&str, Vec<(&str, i64)>> = HashMap::new();
    for (rel, base, sz) in &targets {
        by_base
            .entry(base.as_str())
            .or_default()
            .push((rel.as_str(), *sz));
    }

    let mut best_dir = String::new();
    let mut best_hits = 0usize;
    let mut visited = 0usize;

    for root in search_roots {
        if !dir_exists(root) {
            continue;
        }
        let mut stack = vec![(PathBuf::from(root), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            visited += 1;
            if visited > 5000 {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for ent in entries.flatten() {
                let p = ent.path();
                let name = ent.file_name().to_string_lossy().into_owned();
                if ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                    if !should_skip_scan_dir(&name) && depth < max_depth {
                        stack.push((p, depth + 1));
                    }
                    continue;
                }
                let Some(cands) = by_base.get(name.as_str()) else {
                    continue;
                };
                let Ok(meta) = ent.metadata() else {
                    continue;
                };
                let fsize = meta.len() as i64;
                let p_slash = p.to_string_lossy().replace('\\', "/");
                for (rel, sz) in cands {
                    if fsize != *sz {
                        continue;
                    }
                    let suffix = format!("/{rel}");
                    if let Some(prefix) = p_slash.strip_suffix(&suffix) {
                        let derived = if prefix.is_empty() { "/" } else { prefix };
                        let hits = verify(derived);
                        if hits > best_hits {
                            best_hits = hits;
                            best_dir = derived.to_owned();
                        }
                    }
                }
            }
        }
        if best_hits == targets.len() {
            break;
        }
    }
    (!best_dir.is_empty()).then_some((best_dir, best_hits))
}

struct ProbeDirsCleanupGuard(Vec<PathBuf>);

impl Drop for ProbeDirsCleanupGuard {
    fn drop(&mut self) {
        for pdir in &self.0 {
            let _ = std::fs::remove_dir_all(pdir);
        }
    }
}

async fn run_single_reverse_hash_probe(
    dl: &dyn DownloaderClient,
    remote_save_path: &str,
    candidate_dirs: &[String],
    timeout: Duration,
    poll_interval: Duration,
) -> Result<Option<String>> {
    let mut token_bytes = [0u8; 8];
    OsRng.fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    let probe_root = format!(".hexgate-probe-{token}");

    let mut cleanup_guard = ProbeDirsCleanupGuard(Vec::new());
    let mut written: Vec<(String, PathBuf, String, Vec<u8>)> = Vec::new();
    for (i, dir) in candidate_dirs.iter().enumerate() {
        let pdir = Path::new(dir).join(&probe_root);
        if std::fs::create_dir_all(&pdir).is_err() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&pdir, std::fs::Permissions::from_mode(0o755));
        }
        let fname = format!("p{i}.bin");
        let payload = build_probe_file_payload(&token, i, PROBE_PIECE_LENGTH);
        let fpath = pdir.join(&fname);
        if std::fs::write(&fpath, &payload).is_err() {
            let _ = std::fs::remove_dir_all(&pdir);
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fpath, std::fs::Permissions::from_mode(0o644));
        }
        cleanup_guard.0.push(pdir.clone());
        written.push((dir.clone(), pdir, fname, payload));
    }

    if written.is_empty() {
        return Ok(None);
    }

    let probe_files: Vec<ProbeTorrentFile> = written
        .iter()
        .map(|(_, _, fname, payload)| ProbeTorrentFile {
            name: fname.clone(),
            payload: payload.clone(),
        })
        .collect();
    let file_to_dir: HashMap<String, String> = written
        .iter()
        .map(|(dir, _, fname, _)| (fname.clone(), dir.clone()))
        .collect();

    let (torrent_bytes, mut info_hash) =
        build_probe_torrent(&probe_root, PROBE_PIECE_LENGTH, &probe_files);

    let sub = dl
        .add_torrent_bytes(
            &torrent_bytes,
            &AddTorrentOptions {
                save_path: Some(remote_save_path.to_owned()),
                category: Some(String::new()),
                tags: vec!["hexgate-probe".into()],
                paused: true,
                content_layout: Some("original".into()),
                auto_tmm: Some(false),
                upload_limit: None,
                download_limit: None,
            },
        )
        .await?;
    if !sub.info_hash.trim().is_empty() {
        info_hash = sub.info_hash.trim().to_ascii_lowercase();
    }

    let mut matched_dir = None;
    let recheck_res = dl.recheck(std::slice::from_ref(&info_hash)).await;
    if recheck_res.is_ok() {
        let deadline = Instant::now() + timeout;
        let mut saw_checking = false;
        let mut settled_polls = 0usize;
        while Instant::now() < deadline {
            tokio::time::sleep(poll_interval).await;
            if let Ok(Some(task)) = dl.get_task_detail(&info_hash, true, false, false).await {
                for f in &task.files {
                    if f.progress < 0.99 {
                        continue;
                    }
                    let base = f.name.trim().replace('\\', "/");
                    let base_name = base.rsplit('/').next().unwrap_or("");
                    if let Some(dir) = file_to_dir.get(base_name) {
                        matched_dir = Some(dir.clone());
                        break;
                    }
                }
                if matched_dir.is_some() {
                    break;
                }
                if task.state == "checking" {
                    saw_checking = true;
                    settled_polls = 0;
                } else if saw_checking {
                    break;
                } else {
                    settled_polls += 1;
                    if settled_polls >= 3 {
                        break;
                    }
                }
            }
        }
    }

    let _ = dl.delete(std::slice::from_ref(&info_hash), false).await;
    drop(cleanup_guard);
    recheck_res?;
    Ok(matched_dir)
}

fn build_probe_hit_result(
    remote_save_path: &str,
    local_dir: &str,
    checked_dirs: usize,
    via_parent: bool,
) -> DownloaderPathDetectResult {
    let local_clean = clean_posix_dir(local_dir);
    let same_path = local_clean == remote_save_path;
    let suggested = if same_path {
        String::new()
    } else {
        local_clean.clone()
    };
    let message = match (same_path, via_parent) {
        (true, false) => format!("反向哈希探针验证通过：同路径直通（{remote_save_path}）"),
        (true, true) => {
            format!("反向哈希探针通过上级目录验证同路径直通（{remote_save_path}）")
        }
        (false, true) => {
            format!("反向哈希探针通过上级目录精确推导映射（{remote_save_path} → {local_clean}）")
        }
        (false, false) => {
            format!("反向哈希探针精确命中容器目录（{remote_save_path} → {local_clean}）")
        }
    };
    DownloaderPathDetectResult {
        detected: true,
        method: "hash_probe".into(),
        same_path,
        remote_save_path: remote_save_path.to_owned(),
        local_save_path: local_clean,
        suggested_local_field: suggested,
        writable: true,
        matched_samples: 1,
        checked_dirs,
        mount_roots: Vec::new(),
        candidates: Vec::new(),
        message,
    }
}

/// Parse Linux `/proc/self/mountinfo` to discover external user-mounted storage volumes.
pub fn parse_mount_info(content: &str, extra_exclude: &[String]) -> Vec<String> {
    const IGNORED_FS: &[&str] = &[
        "proc",
        "sysfs",
        "tmpfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "cgroup2",
        "mqueue",
        "hugetlbfs",
        "debugfs",
        "tracefs",
        "securityfs",
        "pstore",
        "bpf",
        "overlay",
        "squashfs",
        "autofs",
        "rpc_pipefs",
        "fusectl",
        "configfs",
        "efivarfs",
        "nsfs",
        "ramfs",
        "binfmt_misc",
        "devfs",
    ];
    const IGNORED_PREFIX: &[&str] = &[
        "/proc", "/sys", "/dev", "/run", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/var",
        "/tmp", "/root", "/boot", "/app", "/data", "/strm", "/config",
    ];

    let mut excludes: Vec<String> = IGNORED_PREFIX.iter().map(|s| (*s).to_owned()).collect();
    for ex in extra_exclude {
        let c = clean_posix_dir(ex);
        if !c.is_empty() && c != "/" {
            excludes.push(c);
        }
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        let Some((left_str, right_str)) = line.split_once(" - ") else {
            continue;
        };
        let left: Vec<&str> = left_str.split_whitespace().collect();
        let right: Vec<&str> = right_str.split_whitespace().collect();
        if left.len() < 5 || right.is_empty() {
            continue;
        }
        let fs = right[0].to_ascii_lowercase();
        if IGNORED_FS.contains(&fs.as_str()) {
            continue;
        }
        let mp = clean_posix_dir(
            &left[4]
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\"),
        );
        if mp.is_empty() || mp == "/" {
            continue;
        }
        if excludes
            .iter()
            .any(|p| mp == *p || mp.starts_with(&format!("{p}/")))
        {
            continue;
        }
        if seen.insert(mp.clone()) {
            out.push(mp);
        }
    }
    out.sort();
    out
}

pub fn discover_external_mount_roots(extra_exclude: &[String]) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    parse_mount_info(&raw, extra_exclude)
        .into_iter()
        .filter(|p| dir_exists(p))
        .collect()
}

/// Fold a concrete `(task_remote, task_local)` pair into a clean reusable `(remote_prefix, local_prefix)`.
pub fn derive_prefix_pair(
    task_remote: &str,
    task_local: &str,
    default_remote: &str,
) -> (String, String) {
    let tr = clean_posix_dir(task_remote);
    let tl = clean_posix_dir(task_local);
    if tr.is_empty() || tl.is_empty() {
        return (tr, tl);
    }
    let dr = clean_posix_dir(default_remote);
    if !dr.is_empty() && dr != "/" {
        if tr == dr {
            return (dr, tl);
        }
        if let Some(rel) = tr.strip_prefix(&format!("{dr}/"))
            && let Some(stripped) = tl.strip_suffix(&format!("/{rel}"))
            && !stripped.is_empty()
        {
            return (dr, stripped.to_owned());
        }
    }
    let mut r_segs: Vec<&str> = tr
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut l_segs: Vec<&str> = tl
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    while r_segs.len() > 1 && l_segs.len() > 1 && r_segs.last() == l_segs.last() {
        r_segs.pop();
        l_segs.pop();
    }
    (
        format!("/{}", r_segs.join("/")),
        format!("/{}", l_segs.join("/")),
    )
}

fn save_path_affinity(target_remote: &str, task_save: &str) -> u8 {
    let tr = clean_posix_dir(target_remote);
    let sr = clean_posix_dir(task_save);
    if tr.is_empty() || sr.is_empty() {
        return 0;
    }
    if tr == sr {
        return 3;
    }
    if sr.starts_with(&format!("{tr}/")) || tr.starts_with(&format!("{sr}/")) {
        return 2;
    }
    let tr_first = tr.trim_matches('/').split('/').next().unwrap_or("");
    let sr_first = sr.trim_matches('/').split('/').next().unwrap_or("");
    if !tr_first.is_empty() && tr_first == sr_first {
        return 1;
    }
    0
}

fn map_target_remote_using_sample(
    target_remote: &str,
    sample_remote: &str,
    sample_local: &str,
) -> Option<String> {
    let tr = clean_posix_dir(target_remote);
    let sr = clean_posix_dir(sample_remote);
    let sl = clean_posix_dir(sample_local);
    if tr.is_empty() || sr.is_empty() || sl.is_empty() {
        return None;
    }
    if tr == sr {
        return Some(sl);
    }
    if let Some(rel) = sr.strip_prefix(&format!("{tr}/"))
        && let Some(stripped) = sl.strip_suffix(&format!("/{rel}"))
        && !stripped.is_empty()
    {
        return Some(stripped.to_owned());
    }
    if let Some(rel) = tr.strip_prefix(&format!("{sr}/")) {
        return Some(format!("{sl}/{rel}"));
    }
    // Sibling subdirectories sharing a non-root remote ancestor, e.g.
    // target="/downloads/hexgate", sample_remote="/downloads/movies",
    // sample_local="/mnt/nas/downloads/movies" => "/mnt/nas/downloads/hexgate".
    let tr_segs: Vec<&str> = tr
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let sr_segs: Vec<&str> = sr
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let common_len = tr_segs
        .iter()
        .zip(sr_segs.iter())
        .take_while(|(a, b)| a == b)
        .count();
    if common_len > 0 && common_len < sr_segs.len() && common_len < tr_segs.len() {
        let sr_tail = sr_segs[common_len..].join("/");
        if let Some(local_ancestor) = sl.strip_suffix(&format!("/{sr_tail}"))
            && !local_ancestor.is_empty()
        {
            let tr_tail = tr_segs[common_len..].join("/");
            return Some(clean_posix_dir(&format!("{local_ancestor}/{tr_tail}")));
        }
    }
    None
}

fn collect_probe_candidate_dirs(
    remote_save_path: &str,
    mount_roots: &[String],
    hint_dirs: &[String],
    max_depth: usize,
    max_dirs: usize,
) -> (Vec<String>, usize) {
    let mut scores: HashMap<String, i32> = HashMap::new();
    let mut add = |p: &str, sc: i32| {
        let c = clean_posix_dir(p);
        if c.is_empty() || c == "/" {
            return;
        }
        let e = scores.entry(c).or_insert(i32::MIN);
        if sc > *e {
            *e = sc;
        }
    };
    if dir_exists(remote_save_path) {
        add(remote_save_path, 1000);
    }
    for h in hint_dirs {
        if dir_exists(h) {
            add(h, 900);
        }
    }
    let last_seg = remote_save_path
        .trim_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    for root in dedupe_clean_dirs(mount_roots) {
        if !dir_exists(&root) {
            continue;
        }
        add(&root, 400);
        let mut stack = vec![(PathBuf::from(&root), 0usize)];
        let mut visited = 0usize;
        while let Some((dir, depth)) = stack.pop() {
            visited += 1;
            if visited > 1500 {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for ent in entries.flatten() {
                if !ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let p = ent.path();
                let name = ent.file_name().to_string_lossy().into_owned();
                if should_skip_scan_dir(&name) {
                    continue;
                }
                let next_depth = depth + 1;
                if next_depth > max_depth {
                    continue;
                }
                let ps = p.to_string_lossy().into_owned();
                if !last_seg.is_empty() && name.eq_ignore_ascii_case(&last_seg) {
                    add(&ps, 680 - (next_depth as i32) * 10);
                } else if next_depth <= 2 {
                    add(&ps, 250 - (next_depth as i32) * 40);
                }
                stack.push((p, next_depth));
            }
        }
    }

    let mut list: Vec<(String, i32)> = scores.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.len().cmp(&b.0.len())));
    let mut writable = Vec::new();
    let mut ro_count = 0usize;
    for (p, _) in list {
        if writable.len() >= max_dirs {
            break;
        }
        if is_dir_writable(&p) {
            writable.push(p);
        } else {
            ro_count += 1;
        }
    }
    (writable, ro_count)
}

fn build_fallback_candidates(
    remote_save_path: &str,
    mount_roots: &[String],
    hint_dirs: &[String],
    max_depth: usize,
) -> Vec<DownloaderPathCandidate> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |p: &str, reason: &str| {
        let c = clean_posix_dir(p);
        if !c.is_empty() && c != "/" && dir_exists(&c) && seen.insert(c.clone()) {
            out.push(DownloaderPathCandidate {
                local_path: c,
                reason: reason.into(),
            });
        }
    };
    push(remote_save_path, "与下载器路径同名目录");
    for h in hint_dirs {
        push(h, "当前配置路径");
    }
    for r in mount_roots {
        push(r, "外部挂载卷根目录");
    }
    let last_seg = remote_save_path
        .trim_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let depth_limit = max_depth.clamp(1, 2);
    let mut visited = 0usize;
    let mut same_name_hits = Vec::new();
    let mut subdir_hits = Vec::new();
    for root in dedupe_clean_dirs(mount_roots) {
        if !dir_exists(&root) {
            continue;
        }
        let mut stack = vec![(PathBuf::from(&root), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            visited += 1;
            if visited > 500 {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for ent in entries.flatten() {
                if !ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().into_owned();
                if should_skip_scan_dir(&name) {
                    continue;
                }
                let next_depth = depth + 1;
                if next_depth > depth_limit {
                    continue;
                }
                let p = ent.path();
                let ps = p.to_string_lossy().into_owned();
                if !last_seg.is_empty() && name.eq_ignore_ascii_case(&last_seg) {
                    same_name_hits.push(ps);
                } else if next_depth == 1 {
                    subdir_hits.push(ps);
                }
                stack.push((p, next_depth));
            }
        }
    }
    for p in same_name_hits {
        push(&p, "挂载卷同名子目录");
    }
    for p in subdir_hits.into_iter().take(10) {
        push(&p, "挂载卷一级子目录");
    }
    out.truncate(10);
    out
}

fn clean_posix_dir(p: &str) -> String {
    let s = p.trim().replace('\\', "/");
    if s.is_empty() {
        return String::new();
    }
    let is_abs = s.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if !parts.is_empty() && parts.last().copied() != Some("..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else {
        parts.join("/")
    }
}

fn posix_parent(p: &str) -> Option<String> {
    let c = clean_posix_dir(p);
    let idx = c.rfind('/')?;
    if idx == 0 {
        None
    } else {
        Some(c[..idx].to_owned())
    }
}

fn dir_exists(p: &str) -> bool {
    !p.trim().is_empty() && Path::new(p).is_dir()
}

fn is_dir_writable(dir: &str) -> bool {
    if !dir_exists(dir) {
        return false;
    }
    let mut rnd = [0u8; 6];
    OsRng.fill_bytes(&mut rnd);
    let probe = Path::new(dir).join(format!(".hexgate-rw-{}", hex::encode(rnd)));
    if std::fs::write(&probe, b"").is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn should_skip_scan_dir(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "@eadir" | "#recycle" | "lost+found" | "$recycle.bin" | "system volume information"
    )
}

fn dedupe_clean_dirs(dirs: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in dirs {
        let c = clean_posix_dir(d);
        if !c.is_empty() && seen.insert(c.clone()) {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_full_http_request(sock: &mut TcpStream) -> String {
        let mut data = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len: Option<usize> = None;
        let mut is_chunked = false;
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let hdr_str = String::from_utf8_lossy(&data[..pos]);
                for line in hdr_str.lines() {
                    let low = line.to_ascii_lowercase();
                    if let Some(v) = low.strip_prefix("content-length:") {
                        content_len = v.trim().parse::<usize>().ok();
                    }
                    if low.starts_with("transfer-encoding:") && low.contains("chunked") {
                        is_chunked = true;
                    }
                }
            }
            if let Some(hend) = header_end {
                if let Some(cl) = content_len {
                    if data.len() >= hend + cl {
                        break;
                    }
                } else if is_chunked {
                    if data[hend..].windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).to_string()
    }

    #[test]
    fn normalizes_transmission_rpc_url_and_maps_status_codes() {
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091"),
            "http://127.0.0.1:9091/transmission/rpc"
        );
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091/transmission/"),
            "http://127.0.0.1:9091/transmission/rpc"
        );
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091/transmission/rpc"),
            "http://127.0.0.1:9091/transmission/rpc"
        );

        assert_eq!(normalize_tr_state(0, 0.5, ""), "paused");
        assert_eq!(normalize_tr_state(0, 1.0, ""), "completed");
        assert_eq!(normalize_tr_state(1, 0.5, ""), "checking");
        assert_eq!(normalize_tr_state(2, 0.5, ""), "checking");
        assert_eq!(normalize_tr_state(3, 0.5, ""), "queued");
        assert_eq!(normalize_tr_state(4, 0.5, ""), "downloading");
        assert_eq!(normalize_tr_state(5, 1.0, ""), "seeding");
        assert_eq!(normalize_tr_state(6, 1.0, ""), "seeding");
        assert_eq!(normalize_tr_state(4, 0.5, "disk full"), "error");
    }

    #[tokio::test]
    async fn qbittorrent_caches_login_sends_referer_uploads_torrent_multipart_and_sets_limits() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let login_calls = Arc::new(AtomicUsize::new(0));
        let referer_missing = Arc::new(AtomicUsize::new(0));
        let multipart_seen = Arc::new(AtomicBool::new(false));
        let limits_updated = Arc::new(AtomicBool::new(false));

        let login_c = login_calls.clone();
        let ref_c = referer_missing.clone();
        let mp_c = multipart_seen.clone();
        let lim_c = limits_updated.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let raw = read_full_http_request(&mut sock).await;
                if raw.is_empty() {
                    continue;
                }
                let first_line = raw.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                if !raw.to_ascii_lowercase().contains("referer:") {
                    ref_c.fetch_add(1, Ordering::SeqCst);
                }

                let (status, ct, body, extra_hdr) = if path == "/api/v2/auth/login" {
                    login_c.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        "text/plain",
                        "Ok.".to_owned(),
                        "Set-Cookie: SID=test123; Path=/\r\n",
                    )
                } else if path.starts_with("/api/v2/torrents/info") {
                    ("200 OK", "application/json", "[]".to_owned(), "")
                } else if path == "/api/v2/torrents/add" {
                    if raw.contains("name=\"torrents\"")
                        && raw.contains("filename=\"hexgate.torrent\"")
                    {
                        mp_c.store(true, Ordering::SeqCst);
                    }
                    ("200 OK", "text/plain", "Ok.".to_owned(), "")
                } else if path == "/api/v2/app/setPreferences" {
                    if raw.contains("dl_limit") {
                        lim_c.store(true, Ordering::SeqCst);
                    }
                    ("200 OK", "text/plain", "Ok.".to_owned(), "")
                } else if path == "/api/v2/app/preferences" {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"dl_limit":1048576,"up_limit":524288,"max_active_downloads":5}"#
                            .to_owned(),
                        "",
                    )
                } else if path == "/api/v2/transfer/speedLimitsMode" {
                    ("200 OK", "text/plain", "0".to_owned(), "")
                } else {
                    ("200 OK", "text/plain", "Ok.".to_owned(), "")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let qb = QBittorrentClient::new("qb1", format!("http://{addr}"), "admin", "pass");
        let (torrent_bytes, expected_hash) = build_probe_torrent(
            "demo",
            16384,
            &[ProbeTorrentFile {
                name: "a.bin".into(),
                payload: vec![7u8; 16384],
            }],
        );
        let sub = qb
            .add_torrent_bytes(
                &torrent_bytes,
                &AddTorrentOptions {
                    save_path: Some("/downloads".into()),
                    category: Some("hexgate".into()),
                    paused: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(sub.info_hash, expected_hash);
        assert!(multipart_seen.load(Ordering::SeqCst));

        let lim = qb
            .set_limits(&DownloaderLimits {
                download_bps: Some(1_048_576),
                upload_bps: Some(524_288),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(lim.download_bps, Some(1_048_576));
        assert!(limits_updated.load(Ordering::SeqCst));

        // Multiple API calls must have triggered login ONLY ONCE!
        assert_eq!(login_calls.load(Ordering::SeqCst), 1);
        assert_eq!(referer_missing.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn transmission_rpc_409_handshake_metainfo_upload_and_limits() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rpc_path_ok = Arc::new(AtomicBool::new(true));
        let metainfo_seen = Arc::new(AtomicBool::new(false));
        let limits_set = Arc::new(AtomicBool::new(false));

        let path_ok_c = rpc_path_ok.clone();
        let meta_c = metainfo_seen.clone();
        let lim_c = limits_set.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let raw = read_full_http_request(&mut sock).await;
                if raw.is_empty() {
                    continue;
                }
                let first_line = raw.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                if path != "/transmission/rpc" {
                    path_ok_c.store(false, Ordering::SeqCst);
                }
                let low = raw.to_ascii_lowercase();
                if !low.contains("x-transmission-session-id: tr-sid-xyz") {
                    let resp = "HTTP/1.1 409 Conflict\r\nX-Transmission-Session-Id: tr-sid-xyz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    continue;
                }
                let body_part = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let req_json: Value = serde_json::from_str(body_part).unwrap_or(Value::Null);
                let method = req_json.get("method").and_then(Value::as_str).unwrap_or("");
                let reply = match method {
                    "torrent-add" => {
                        if req_json
                            .pointer("/arguments/metainfo")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            meta_c.store(true, Ordering::SeqCst);
                        }
                        json!({
                            "result": "success",
                            "arguments": {
                                "torrent-added": {
                                    "hashString": "ABCDEF0123456789ABCDEF0123456789ABCDEF01",
                                    "name": "probe-tr"
                                }
                            }
                        })
                    }
                    "session-set" => {
                        if req_json
                            .pointer("/arguments/speed-limit-down-enabled")
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            lim_c.store(true, Ordering::SeqCst);
                        }
                        json!({"result": "success", "arguments": {}})
                    }
                    "session-get" => json!({
                        "result": "success",
                        "arguments": {
                            "version": "4.0.5",
                            "speed-limit-down-enabled": true,
                            "speed-limit-down": 2048,
                            "speed-limit-up-enabled": true,
                            "speed-limit-up": 1024,
                            "alt-speed-enabled": false,
                            "download-queue-enabled": true,
                            "download-queue-size": 4
                        }
                    }),
                    "torrent-get" => json!({
                        "result": "success",
                        "arguments": {
                            "torrents": [{
                                "id": 7,
                                "hashString": "abcdef0123456789abcdef0123456789abcdef01",
                                "name": "Demo Movie",
                                "status": 6,
                                "percentDone": 1.0,
                                "totalSize": 4096,
                                "downloadedEver": 4096,
                                "rateDownload": 0,
                                "rateUpload": 51200,
                                "uploadRatio": 1.5,
                                "secondsSeeding": 3600,
                                "eta": -1,
                                "downloadDir": "/downloads/movies",
                                "labels": ["pt", "4k"],
                                "trackers": [{"announce": "https://tracker.example.org/announce"}]
                            }]
                        }
                    }),
                    _ => json!({"result": "success", "arguments": {}}),
                };
                let body = reply.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // Deliberately omit `/transmission/rpc` to verify auto-completion!
        let tr = TransmissionClient::new("tr1", format!("http://{addr}"), "admin", "secret");
        let (torrent_bytes, _) = build_probe_torrent(
            "probe-tr",
            16384,
            &[ProbeTorrentFile {
                name: "x.bin".into(),
                payload: vec![3u8; 16384],
            }],
        );
        let sub = tr
            .add_torrent_bytes(&torrent_bytes, &AddTorrentOptions::default())
            .await
            .unwrap();
        assert_eq!(sub.info_hash, "abcdef0123456789abcdef0123456789abcdef01");
        assert!(metainfo_seen.load(Ordering::SeqCst));

        let lim = tr
            .set_limits(&DownloaderLimits {
                download_bps: Some(2_048_000),
                upload_bps: Some(1_024_000),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(lim.download_bps, Some(2_048_000));
        assert_eq!(lim.upload_bps, Some(1_024_000));
        assert!(limits_set.load(Ordering::SeqCst));

        let tasks = tr.list_tasks().await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].state, "seeding");
        assert_eq!(tasks[0].upspeed, 51200);
        assert_eq!(tasks[0].upload_speed, 51200);
        assert_eq!(tasks[0].tracker, "https://tracker.example.org/announce");
        assert!(rpc_path_ok.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn detect_path_mapping_matches_layer1_fingerprint() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("hexgate-path-detect-{nanos}"));
        let local_sub = base.join("movies/Dune2");
        std::fs::create_dir_all(&local_sub).unwrap();
        let payload = vec![42u8; 4096];
        std::fs::write(local_sub.join("dune2.mkv"), &payload).unwrap();

        struct FakeDl;
        #[async_trait]
        impl DownloaderClient for FakeDl {
            fn id(&self) -> &str {
                "fake"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn add_url(
                &self,
                _url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> Result<()> {
                Ok(())
            }
            async fn list_tasks(&self) -> Result<Vec<DownloaderTask>> {
                Ok(vec![DownloaderTask {
                    hash: "a".repeat(40),
                    info_hash: "a".repeat(40),
                    name: "Dune2".into(),
                    state: "seeding".into(),
                    progress: 1.0,
                    total_size: 4096,
                    save_path: "/downloads/movies".into(),
                    completed_at: 1_740_000_000,
                    ..Default::default()
                }])
            }
            async fn get_task_detail(
                &self,
                _hash: &str,
                _include_files: bool,
                _include_trackers: bool,
                _include_peers: bool,
            ) -> Result<Option<DownloaderTask>> {
                Ok(Some(DownloaderTask {
                    hash: "a".repeat(40),
                    info_hash: "a".repeat(40),
                    name: "Dune2".into(),
                    state: "seeding".into(),
                    progress: 1.0,
                    total_size: 4096,
                    save_path: "/downloads/movies".into(),
                    files: vec![DownloaderFile {
                        index: 0,
                        name: "Dune2/dune2.mkv".into(),
                        size: 4096,
                        progress: 1.0,
                        priority: 1,
                        selected: true,
                    }],
                    ..Default::default()
                }))
            }
            async fn pause(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> Result<()> {
                Ok(())
            }
            async fn delete(&self, _hashes: &[String], _delete_files: bool) -> Result<()> {
                Ok(())
            }
        }

        let res = detect_path_mapping(
            &FakeDl,
            &PathDetectOptions {
                remote_save_path: "/downloads".into(),
                hint_local_dirs: vec![base.to_string_lossy().into_owned()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert!(res.detected, "expected layer1 match, got: {:?}", res);
        assert_eq!(res.method, "fingerprint");
        assert_eq!(res.remote_save_path, "/downloads");
        assert_eq!(res.local_save_path, base.to_string_lossy());
    }

    #[test]
    fn parses_mountinfo_and_derives_prefix_pairs() {
        let mountinfo = "\
22 1 0:21 / /proc rw,nosuid - proc proc rw
35 1 8:1 / /media/nas rw,relatime - ext4 /dev/sdb1 rw
36 1 0:30 / /data rw - ext4 /dev/sda1 rw
37 1 8:2 / /downloads\\040pt rw - xfs /dev/sdc1 rw
";
        let roots = parse_mount_info(mountinfo, &[]);
        assert_eq!(roots, vec!["/downloads pt", "/media/nas"]);

        let (rp, lp) = derive_prefix_pair(
            "/downloads/movies/2025",
            "/mnt/nas/movies/2025",
            "/downloads",
        );
        assert_eq!(rp, "/downloads");
        assert_eq!(lp, "/mnt/nas");
    }

    #[tokio::test]
    async fn transmission_rejects_empty_hashes_before_rpc() {
        // Point at an unreachable port so any unintended RPC call would fail with Network instead of InvalidInput/Ok(None).
        let tr = TransmissionClient::new("tr-empty-guard", "http://127.0.0.1:1", "", "");
        let empty: Vec<String> = vec!["   ".into(), "".into()];

        assert!(
            tr.get_task_detail("   ", false, false, false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            tr.recheck(&empty).await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.reannounce(&empty).await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.move_location(&empty, "/downloads").await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.set_task_limits(&empty, &DownloaderTaskLimits::default())
                .await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.set_task_options(
                &empty,
                &DownloaderTaskOptions {
                    force_start: Some(true),
                    ..Default::default()
                }
            )
            .await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.queue_action(&empty, DownloaderQueueAction::Top).await,
            Err(HexError::InvalidInput(_))
        ));
        assert!(matches!(
            tr.set_share_limits(&empty, &DownloaderShareLimits::default())
                .await,
            Err(HexError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn transmission_propagates_torrent_set_error_and_qb_polls_magnet_canonical_name() {
        // 1. Transmission: torrent-add succeeds, torrent-set fails -> must propagate error!
        let tr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tr_addr = tr_listener.local_addr().unwrap();
        let tr_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = tr_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let body = if req.contains("\"torrent-set\"") {
                        r#"{"result":"permission denied on labels","arguments":{}}"#
                    } else {
                        r#"{"result":"success","arguments":{"torrent-added":{"id":42,"hashString":"0123456789abcdef0123456789abcdef01234567","name":"Dune"}}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tr = TransmissionClient::new("tr-err", format!("http://{tr_addr}"), "", "");
        let err = tr
            .add_url_with_options(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                &AddTorrentOptions {
                    tags: vec!["hexgate".into()],
                    download_limit: Some(500_000),
                    ..Default::default()
                },
            )
            .await
            .expect_err("torrent-set failure must be propagated");
        assert!(
            err.to_string().contains("应用标签/限速失败"),
            "unexpected error: {err}"
        );
        tr_srv.abort();

        // 2. qBittorrent: magnet submission polls /api/v2/torrents/info and returns canonical name
        let qb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qb_addr = qb_listener.local_addr().unwrap();
        let info_calls = Arc::new(AtomicUsize::new(0));
        let info_calls_srv = Arc::clone(&info_calls);
        let qb_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = qb_listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&info_calls_srv);
                tokio::spawn(async move {
                    let req = read_full_http_request(&mut sock).await;
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (body, extra) = if path.starts_with("/api/v2/auth/login") {
                        ("Ok.".to_owned(), "Set-Cookie: SID=test-sid; Path=/\r\n")
                    } else if path.starts_with("/api/v2/torrents/add") {
                        ("Ok.".to_owned(), "")
                    } else if path.starts_with("/api/v2/torrents/info") {
                        let c = calls.fetch_add(1, Ordering::SeqCst);
                        // Call 0 = idempotent pre-check ([]), call 1 = first poll ([]), call 2 = canonical name!
                        if c >= 2 {
                            (
                                json!([{
                                    "hash": "0123456789abcdef0123456789abcdef01234567",
                                    "name": "Dune.Part.Two.2024.2160p.REMUX",
                                    "state": "downloading",
                                    "progress": 0.01,
                                    "total_size": 1000
                                }])
                                .to_string(),
                                "",
                            )
                        } else {
                            ("[]".to_owned(), "")
                        }
                    } else {
                        ("Ok.".to_owned(), "")
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let qb = QbittorrentClient::new("qb-mag", format!("http://{qb_addr}"), "admin", "pass");
        let sub = qb
            .add_url_with_options(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                &AddTorrentOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(sub.info_hash, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(sub.name, "Dune.Part.Two.2024.2160p.REMUX");
        assert!(!sub.already_exists);
        qb_srv.abort();
    }

    #[test]
    fn downloader_wave_audit_regression_helpers() {
        // 1. qBittorrent state normalization includes forcedMetaDL
        assert_eq!(normalize_qb_state("forcedMetaDL", 0.0), "downloading");
        assert_eq!(normalize_qb_state("checkingUP", 1.0), "checking");

        // 2. Transmission RPC URL strips /transmission/web suffix
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091/transmission/web/"),
            "http://127.0.0.1:9091/transmission/rpc"
        );
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091/transmission/web"),
            "http://127.0.0.1:9091/transmission/rpc"
        );
        assert_eq!(
            normalize_transmission_rpc_url("http://127.0.0.1:9091/tr/rpc"),
            "http://127.0.0.1:9091/tr/rpc"
        );

        // 3. Transmission error code 1/2 (tracker warning/error) must NOT mark task as error state,
        //    whereas code 3 (local error) MUST mark state as "error".
        let tr_tracker_warn = parse_tr_task(
            &json!({
                "hashString": "aaaa",
                "name": "Movie.mkv",
                "status": 6,
                "percentDone": 1.0,
                "error": 2,
                "errorString": "Tracker gave HTTP response code 502"
            }),
            false,
            false,
            false,
        );
        assert_eq!(tr_tracker_warn.state, "seeding");
        assert_eq!(
            tr_tracker_warn.error_message,
            "Tracker gave HTTP response code 502"
        );

        let tr_local_err = parse_tr_task(
            &json!({
                "hashString": "bbbb",
                "name": "Movie.mkv",
                "status": 4,
                "percentDone": 0.5,
                "error": 3,
                "errorString": "No space left on device"
            }),
            false,
            false,
            false,
        );
        assert_eq!(tr_local_err.state, "error");

        // 4. Lexical clean_posix_dir normalizes //, ., .. and preserves root "/"
        assert_eq!(clean_posix_dir("/"), "/");
        assert_eq!(clean_posix_dir("///"), "/");
        assert_eq!(
            clean_posix_dir("/data/./media/../downloads//"),
            "/data/downloads"
        );

        // 5. Sibling directory mapping via longest common non-root ancestor
        assert_eq!(
            map_target_remote_using_sample(
                "/downloads/tv",
                "/downloads/movies",
                "/mnt/disk/downloads/movies",
            ),
            Some("/mnt/disk/downloads/tv".to_owned())
        );
        assert_eq!(
            map_target_remote_using_sample(
                "/other/tv",
                "/downloads/movies",
                "/mnt/disk/downloads/movies"
            ),
            None
        );
    }

    #[tokio::test]
    async fn transmission_get_limits_honors_queue_enabled_flags() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = read_full_http_request(&mut sock).await;
                    let body = json!({
                        "result": "success",
                        "arguments": {
                            "speed-limit-down": 200,
                            "speed-limit-down-enabled": true,
                            "speed-limit-up": 100,
                            "speed-limit-up-enabled": false,
                            "alt-speed-enabled": false,
                            "download-queue-size": 5,
                            "download-queue-enabled": false,
                            "seed-queue-size": 8,
                            "seed-queue-enabled": true
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tr =
            TransmissionClient::new("tr-lim", format!("http://{addr}/transmission/rpc"), "", "");
        let lim = tr.get_limits().await.unwrap();
        assert_eq!(lim.download_bps, Some(200 * 1000));
        assert_eq!(lim.upload_bps, Some(0));
        assert_eq!(lim.max_active_downloads, Some(0));
        assert_eq!(lim.max_active_uploads, Some(8));
        srv.abort();
    }
}
