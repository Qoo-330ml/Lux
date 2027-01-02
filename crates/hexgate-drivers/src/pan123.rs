use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, PluginInstanceConfig, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::util::{
    TtlMap, build_http_client_with_proxy, extra_map_json, hash_file_md5_hex, hash_file_range_md5,
    json_param_bool, json_param_str, legacy_state_key_hash, load_json_state_with_legacy,
    parse_flexible_datetime, resolve_driver_state_paths, resolve_plugin_access_token,
    resolve_plugin_proxy_url, resolve_plugin_root_path, save_json_state, state_key_hash,
    stream_file_range_body, validate_entry_name,
};

pub const DEFAULT_PAN123_API: &str = "https://open-api.123pan.com";
const PAN123_TOKEN_REFRESH_MARGIN_SECS: i64 = 15 * 60;
const PAN123_DIRECT_NEG_TTL: Duration = Duration::from_secs(5 * 60);
const PAN123_DIRECT_NEG_MAX: usize = 4096;
const PAN123_ENTRY_CACHE_TTL: Duration = Duration::from_secs(120);

pub type Pan123TokenCallback = Arc<dyn Fn(&Pan123TokenState) + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pan123TokenState {
    pub client_id_hash: String,
    pub access_token: String,
    #[serde(default)]
    pub expired_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct Pan123Config {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub root_path: String,
    pub root_folder_id: String,
    pub use_direct_link: bool,
    pub stream_mode: String,
    pub insecure_tls: bool,
    pub proxy_url: String,
    pub state_dir: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub on_token_refresh: Option<Pan123TokenCallback>,
    pub upload_poll_interval: Duration,
}

impl Default for Pan123Config {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_url: DEFAULT_PAN123_API.to_owned(),
            client_id: String::new(),
            client_secret: String::new(),
            access_token: String::new(),
            root_path: "/".to_owned(),
            root_folder_id: String::new(),
            use_direct_link: false,
            stream_mode: "redirect".to_owned(),
            insecure_tls: false,
            proxy_url: String::new(),
            state_dir: None,
            state_path: None,
            on_token_refresh: None,
            upload_poll_interval: Duration::from_secs(1),
        }
    }
}

impl Pan123Config {
    /// Build a `Pan123Config` from a `PluginInstanceConfig` (reading `extra.access_token`
    /// fallback, `extra.client_id`, `extra.client_secret`, and `extra.use_direct_link`).
    pub fn from_plugin_instance(inst: &PluginInstanceConfig, state_dir: Option<PathBuf>) -> Self {
        let extra = extra_map_json(inst);
        let name = if inst.name.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            inst.name.trim().to_owned()
        };
        let mut cfg = Self {
            id: inst.id.trim().to_owned(),
            name,
            client_id: json_param_str(&extra, "client_id"),
            client_secret: json_param_str(&extra, "client_secret"),
            access_token: resolve_plugin_access_token(inst, &extra),
            root_path: resolve_plugin_root_path(inst, &extra),
            root_folder_id: json_param_str(&extra, "root_folder_id"),
            use_direct_link: json_param_bool(&extra, "use_direct_link", false),
            stream_mode: inst.stream_mode.clone(),
            insecure_tls: inst.insecure_tls || json_param_bool(&extra, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(&extra),
            state_dir,
            ..Default::default()
        };
        if !inst.base_url.trim().is_empty() {
            cfg.base_url = inst.base_url.trim().to_owned();
        }
        cfg
    }

    pub fn with_proxy(mut self, proxy_url: Option<String>) -> Self {
        self.proxy_url = proxy_url.unwrap_or_default().trim().to_owned();
        self
    }

    pub fn with_proxy_fallback(mut self, proxy_url: Option<&str>) -> Self {
        if self.proxy_url.trim().is_empty()
            && let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty())
        {
            self.proxy_url = p.to_owned();
        }
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pan123AccountInfo {
    pub uid: i64,
    pub nickname: String,
    pub head_image: String,
    pub vip: bool,
    pub space_used: u64,
    pub space_permanent: u64,
    pub space_temp: u64,
    pub space_total: u64,
    pub direct_traffic: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pan123OfflineStatus {
    pub task_id: i64,
    pub status: i64,
    pub process: f64,
}

/// 123云盘 Open API v1/v2 driver with singleflight token refresh, `download_info` default +
/// direct-link negative cache fallback, 100-item batching, and streaming chunked upload.
pub struct Pan123Driver {
    name: String,
    base_url: String,
    client_id: String,
    client_secret: String,
    static_token: bool,
    root_path: String,
    root_folder_id: Option<i64>,
    use_direct_link: bool,
    stream_mode: String,
    insecure_tls: bool,
    state_path: Option<PathBuf>,
    on_token_refresh: Option<Pan123TokenCallback>,
    upload_poll_interval: Duration,

    http: reqwest::Client,
    upload_http: reqwest::Client,

    token_state: RwLock<Pan123TokenState>,
    refresh_lock: tokio::sync::Mutex<()>,
    effective_root: RwLock<Option<i64>>,
    direct_neg_cache: TtlMap<i64, ()>,
    path_cache: TtlMap<String, VfsFile>,
    id_cache: TtlMap<String, VfsFile>,
}

impl Pan123Driver {
    /// Backward-compatible constructor matching existing `hexgate-server` call sites.
    pub fn new(
        name: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Self {
        let name_str = name.into();
        Self::new_with_config(Pan123Config {
            id: name_str.clone(),
            name: name_str,
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            access_token: access_token.into(),
            ..Default::default()
        })
    }

    pub fn new_with_config(cfg: Pan123Config) -> Self {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_PAN123_API.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let client_id = cfg.client_id.trim().to_owned();
        let client_secret = cfg.client_secret.trim().to_owned();
        let access_token = cfg.access_token.trim().to_owned();
        let static_token =
            !access_token.is_empty() && (client_id.is_empty() || client_secret.is_empty());
        let client_id_hash = if client_id.is_empty() {
            String::new()
        } else {
            state_key_hash(&client_id)
        };
        let legacy_client_id_hash = if client_id.is_empty() {
            String::new()
        } else {
            legacy_state_key_hash(&client_id)
        };

        let root_folder_id = cfg
            .root_folder_id
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&id| id >= 0);

        let state_paths = if static_token {
            None
        } else {
            let key = if !cfg.id.trim().is_empty() {
                cfg.id.trim()
            } else if !cfg.name.trim().is_empty() {
                cfg.name.trim()
            } else {
                client_id.as_str()
            };
            resolve_driver_state_paths(cfg.state_path, cfg.state_dir, "123pan", key)
        };
        let state_path = state_paths.as_ref().map(|p| p.primary.clone());

        let mut token_state = Pan123TokenState {
            client_id_hash: client_id_hash.clone(),
            access_token,
            expired_at: None,
        };

        if !static_token
            && let Some(ref sp) = state_paths
            && let Some((mut saved, from_legacy)) =
                load_json_state_with_legacy::<Pan123TokenState>(sp)
            && (saved.client_id_hash == client_id_hash
                || (!legacy_client_id_hash.is_empty()
                    && saved.client_id_hash == legacy_client_id_hash))
            && !saved.access_token.trim().is_empty()
        {
            let valid = saved.expired_at.is_none_or(|exp| {
                (exp - Utc::now()).num_seconds() > PAN123_TOKEN_REFRESH_MARGIN_SECS
            });
            if valid && token_state.access_token.is_empty() {
                saved.client_id_hash = client_id_hash.clone();
                if from_legacy {
                    save_json_state(&sp.primary, &saved);
                }
                token_state = saved;
            }
        }

        let stream_mode = if cfg.stream_mode.trim().eq_ignore_ascii_case("proxy") {
            "proxy".to_owned()
        } else {
            "redirect".to_owned()
        };

        let http = build_http_client_with_proxy(
            Some(Duration::from_secs(60)),
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(cfg.proxy_url.as_str()),
        );
        let upload_http = build_http_client_with_proxy(
            None,
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(cfg.proxy_url.as_str()),
        );

        Self {
            name: cfg.name,
            base_url,
            client_id,
            client_secret,
            static_token,
            root_path: normalize_cloud_path(&cfg.root_path),
            root_folder_id,
            use_direct_link: cfg.use_direct_link,
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            state_path,
            on_token_refresh: cfg.on_token_refresh,
            upload_poll_interval: cfg.upload_poll_interval,
            http,
            upload_http,
            token_state: RwLock::new(token_state),
            refresh_lock: tokio::sync::Mutex::new(()),
            effective_root: RwLock::new(None),
            direct_neg_cache: TtlMap::new(PAN123_DIRECT_NEG_MAX),
            path_cache: TtlMap::new(4096),
            id_cache: TtlMap::new(4096),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let s = base_url.into();
        if !s.trim().is_empty() {
            self.base_url = s.trim().trim_end_matches('/').to_owned();
        }
        self
    }

    pub fn with_root_path(mut self, root_path: impl Into<String>) -> Self {
        self.root_path = normalize_cloud_path(&root_path.into());
        self
    }

    pub fn with_root_folder_id(mut self, root_folder_id: i64) -> Self {
        if root_folder_id >= 0 {
            self.root_folder_id = Some(root_folder_id);
        }
        self
    }

    pub fn with_use_direct_link(mut self, enabled: bool) -> Self {
        self.use_direct_link = enabled;
        self
    }

    pub fn with_state_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_path = Some(path.into());
        self
    }

    pub fn with_token_callback(mut self, cb: Pan123TokenCallback) -> Self {
        self.on_token_refresh = Some(cb);
        self
    }

    pub fn stream_mode(&self) -> &str {
        &self.stream_mode
    }

    pub fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    pub fn token_state(&self) -> Pan123TokenState {
        self.token_state
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn can_refresh(&self) -> bool {
        !self.static_token && !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    fn is_token_fresh(st: &Pan123TokenState) -> bool {
        if st.access_token.trim().is_empty() {
            return false;
        }
        st.expired_at
            .is_none_or(|exp| (exp - Utc::now()).num_seconds() > PAN123_TOKEN_REFRESH_MARGIN_SECS)
    }

    fn persist_token(&self, st: &Pan123TokenState) {
        if self.static_token || st.access_token.is_empty() {
            return;
        }
        if let Some(ref sp) = self.state_path {
            save_json_state(sp, st);
        }
        if let Some(ref cb) = self.on_token_refresh {
            cb(st);
        }
    }

    async fn ensure_token(&self) -> Result<String> {
        let cur = self.token_state();
        if self.static_token {
            if cur.access_token.is_empty() {
                return Err(HexError::Auth("123pan static access_token is empty".into()));
            }
            return Ok(cur.access_token);
        }
        if Self::is_token_fresh(&cur) {
            return Ok(cur.access_token);
        }
        self.refresh_token_singleflight(None).await
    }

    /// Singleflight / mutex-coalesced token refresh to prevent concurrent refreshes from
    /// triggering 123pan's 3-active-token kick-off limit!
    async fn refresh_token_singleflight(&self, failed_token: Option<&str>) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        let cur = self.token_state();
        if let Some(ft) = failed_token {
            if !cur.access_token.is_empty() && cur.access_token != ft && Self::is_token_fresh(&cur)
            {
                return Ok(cur.access_token);
            }
        } else if Self::is_token_fresh(&cur) {
            return Ok(cur.access_token);
        }
        if !self.can_refresh() {
            return Err(HexError::Auth(
                "123pan missing client_id/client_secret for token refresh".into(),
            ));
        }

        let resp = self
            .http
            .post(format!("{}/api/v1/access_token", self.base_url))
            .header("Platform", "open_platform")
            .header("User-Agent", "Hexgate-123pan/0.1")
            .json(&json!({
                "clientID": self.client_id,
                "clientSecret": self.client_secret,
            }))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("123pan access_token: {e}")))?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("123pan access_token parse: {e}")))?;
        let code = val.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if !status.is_success() || code != 0 {
            let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
            return Err(HexError::Auth(format!(
                "123pan access_token failed (code={code}): {msg}"
            )));
        }
        let tok = val
            .pointer("/data/accessToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if tok.is_empty() {
            return Err(HexError::Auth(
                "123pan access_token returned empty token".into(),
            ));
        }
        let expired_at = val
            .pointer("/data/expiredAt")
            .and_then(Value::as_str)
            .and_then(parse_flexible_datetime);

        let updated = Pan123TokenState {
            client_id_hash: state_key_hash(&self.client_id),
            access_token: tok.clone(),
            expired_at,
        };
        if let Ok(mut w) = self.token_state.write() {
            *w = updated.clone();
        }
        self.persist_token(&updated);
        Ok(tok)
    }

    async fn api_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}{path}", self.base_url);
        for attempt in 0..2 {
            let tok = self.ensure_token().await?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Platform", "open_platform")
                .header("User-Agent", "Hexgate-123pan/0.1")
                .bearer_auth(&tok);
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("123pan {path}: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("123pan {path} HTTP {status} json: {e}")))?;
            let code = val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if (status.as_u16() == 401 || code == 401) && attempt == 0 && self.can_refresh() {
                self.refresh_token_singleflight(Some(&tok)).await?;
                continue;
            }
            if !status.is_success() || code != 0 {
                let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(map_123_error(code, msg, status.as_u16()));
            }
            return Ok(val);
        }
        Err(HexError::Auth(
            "123pan token refresh retry exhausted".into(),
        ))
    }

    async fn api_get(&self, path: &str) -> Result<Value> {
        self.api_request(reqwest::Method::GET, path, None).await
    }

    async fn api_post(&self, path: &str, body: Value) -> Result<Value> {
        self.api_request(reqwest::Method::POST, path, Some(body))
            .await
    }

    async fn api_put(&self, path: &str, body: Value) -> Result<Value> {
        self.api_request(reqwest::Method::PUT, path, Some(body))
            .await
    }

    async fn resolve_effective_root(&self) -> Result<i64> {
        if let Ok(g) = self.effective_root.read()
            && let Some(id) = *g
        {
            return Ok(id);
        }
        let id = if let Some(rid) = self.root_folder_id {
            rid
        } else if self.root_path == "/" || self.root_path.is_empty() {
            0
        } else {
            let entry = self.walk_path_from(0, "/", &self.root_path, false).await?;
            if !entry.is_dir {
                return Err(HexError::InvalidInput(format!(
                    "123pan root_path is not a directory: {}",
                    self.root_path
                )));
            }
            parse_file_id(&entry.id)?
        };
        if let Ok(mut w) = self.effective_root.write() {
            *w = Some(id);
        }
        Ok(id)
    }

    async fn resolve_ref_to_id(&self, ref_str: &str) -> Result<i64> {
        let trimmed = ref_str.trim();
        if trimmed.is_empty() || trimmed == "/" {
            return self.resolve_effective_root().await;
        }
        if let Some(stripped) = trimmed.strip_prefix("id:") {
            return parse_file_id(stripped);
        }
        if !trimmed.starts_with('/')
            && let Ok(id) = trimmed.parse::<i64>()
            && id >= 0
        {
            if id == 0 && (self.root_folder_id.is_some() || self.root_path != "/") {
                return self.resolve_effective_root().await;
            }
            return Ok(id);
        }
        let norm = normalize_cloud_path(trimmed);
        if let Some(cached) = self.path_cache.get(&norm) {
            return parse_file_id(&cached.id);
        }
        let entry = self.get_dir_by_path(&norm).await?;
        parse_file_id(&entry.id)
    }

    async fn list_all_raw(&self, parent_id: i64, parent_path: &str) -> Result<Vec<VfsFile>> {
        let mut out = Vec::new();
        let mut last_file_id: i64 = 0;
        loop {
            let mut q = format!("/api/v2/file/list?parentFileId={parent_id}&limit=100");
            if last_file_id > 0 {
                q.push_str(&format!("&lastFileId={last_file_id}"));
            }
            let val = self.api_get(&q).await?;
            let arr = val
                .pointer("/data/fileList")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let got = arr.len();
            for item in arr {
                if item.get("trashed").and_then(Value::as_i64).unwrap_or(0) != 0 {
                    continue;
                }
                let e = parse_123_file(&item, &parent_id.to_string(), parent_path);
                self.cache_entry(&e);
                out.push(e);
            }
            let next_id = val
                .pointer("/data/lastFileId")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if next_id <= 0 || next_id == last_file_id || got == 0 {
                break;
            }
            last_file_id = next_id;
        }
        out.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(out)
    }

    async fn walk_path_from(
        &self,
        start_id: i64,
        start_path: &str,
        target_clean: &str,
        use_cache: bool,
    ) -> Result<VfsFile> {
        let norm_target = normalize_cloud_path(target_clean);
        let parts: Vec<&str> = norm_target
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let mut cur_id = start_id;
        let mut cur_path = normalize_cloud_path(start_path);
        let mut current: Option<VfsFile> = None;

        for (idx, seg) in parts.iter().enumerate() {
            let next_path = normalize_cloud_path(&format!("{cur_path}/{seg}"));
            if use_cache && let Some(cached) = self.path_cache.get(&next_path) {
                if idx < parts.len() - 1 && !cached.is_dir {
                    return Err(HexError::NotFound(format!(
                        "123pan intermediate path is not dir: {next_path}"
                    )));
                }
                cur_id = parse_file_id(&cached.id)?;
                cur_path = next_path;
                current = Some(cached);
                continue;
            }
            let items = self.list_all_raw(cur_id, &cur_path).await?;
            let matched = items.into_iter().find(|e| e.name == *seg).ok_or_else(|| {
                HexError::NotFound(format!("123pan path not found: {norm_target}"))
            })?;
            if idx < parts.len() - 1 && !matched.is_dir {
                return Err(HexError::NotFound(format!(
                    "123pan intermediate path is not dir: {next_path}"
                )));
            }
            cur_id = parse_file_id(&matched.id)?;
            cur_path = next_path;
            current = Some(matched);
        }

        current.ok_or_else(|| HexError::NotFound(format!("123pan path not found: {norm_target}")))
    }

    /// Fetch detailed 123pan account & space info (`GET /api/v1/user/info`).
    pub async fn account_info(&self) -> Result<Pan123AccountInfo> {
        let val = self.api_get("/api/v1/user/info").await?;
        let data = val.get("data").unwrap_or(&Value::Null);
        let perm = data
            .get("spacePermanent")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let temp = data.get("spaceTemp").and_then(Value::as_u64).unwrap_or(0);
        let used = data.get("spaceUsed").and_then(Value::as_u64).unwrap_or(0);
        Ok(Pan123AccountInfo {
            uid: data.get("uid").and_then(Value::as_i64).unwrap_or(0),
            nickname: data
                .get("nickname")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            head_image: data
                .get("headImage")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            vip: data.get("vip").and_then(Value::as_bool).unwrap_or(false),
            space_used: used,
            space_permanent: perm,
            space_temp: temp,
            space_total: perm.saturating_add(temp),
            direct_traffic: data
                .get("directTraffic")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        })
    }

    /// Search files via `GET /api/v2/file/list?searchData=...&searchMode=0`.
    pub async fn search_files(&self, keyword: &str, dir_id: &str) -> Result<Vec<VfsFile>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let pid = if dir_id.trim().is_empty() {
            0
        } else {
            self.resolve_ref_to_id(dir_id).await.unwrap_or(0)
        };
        let mut out = Vec::new();
        let mut last_file_id: i64 = 0;
        for _ in 0..10 {
            let mut q = format!(
                "/api/v2/file/list?parentFileId={pid}&limit=100&searchData={}&searchMode=0",
                urlencoding::encode(kw)
            );
            if last_file_id > 0 {
                q.push_str(&format!("&lastFileId={last_file_id}"));
            }
            let val = self.api_get(&q).await?;
            let arr = val
                .pointer("/data/fileList")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let got = arr.len();
            for item in arr {
                if item.get("trashed").and_then(Value::as_i64).unwrap_or(0) != 0 {
                    continue;
                }
                out.push(parse_123_file(&item, &pid.to_string(), ""));
            }
            let next_id = val
                .pointer("/data/lastFileId")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            if next_id <= 0 || next_id == last_file_id || got == 0 {
                break;
            }
            last_file_id = next_id;
        }
        Ok(out)
    }

    /// Submit an HTTP/HTTPS offline download task (`POST /api/v1/offline/download`),
    /// returning the numeric 123pan `taskID` (matches Go `drivers/123pan/driver.go`).
    pub async fn offline_download(
        &self,
        url: &str,
        dir_id: Option<&str>,
        file_name: Option<&str>,
    ) -> Result<i64> {
        let raw_url = url.trim();
        if raw_url.is_empty() {
            return Err(HexError::InvalidInput("123pan offline url is empty".into()));
        }
        let mut body = json!({ "url": raw_url });
        if let Some(fname) = file_name.map(str::trim).filter(|s| !s.is_empty()) {
            body["fileName"] = json!(fname);
        }
        if let Some(raw_dir) = dir_id.map(str::trim).filter(|s| !s.is_empty()) {
            let resolved = self.resolve_ref_to_id(raw_dir).await?;
            if resolved > 0 {
                body["dirID"] = json!(resolved);
            }
        }
        let val = self.api_post("/api/v1/offline/download", body).await?;
        let task_id = val
            .pointer("/data/taskID")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        Ok(task_id)
    }

    /// Query 123pan offline download task progress (`GET /api/v1/offline/download/process`).
    pub async fn offline_status(&self, task_id: i64) -> Result<Pan123OfflineStatus> {
        self.offline_download_status(task_id).await
    }

    /// Query 123pan offline download task progress (`GET /api/v1/offline/download/process`).
    pub async fn offline_download_status(&self, task_id: i64) -> Result<Pan123OfflineStatus> {
        let val = self
            .api_get(&format!(
                "/api/v1/offline/download/process?taskID={task_id}"
            ))
            .await?;
        Ok(Pan123OfflineStatus {
            task_id,
            status: val
                .pointer("/data/status")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            process: val
                .pointer("/data/process")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        })
    }

    fn cache_entry(&self, entry: &VfsFile) {
        if !entry.id.is_empty() {
            self.id_cache
                .insert(entry.id.clone(), entry.clone(), PAN123_ENTRY_CACHE_TTL);
        }
        if !entry.path.is_empty() && entry.path != "/" {
            self.path_cache
                .insert(entry.path.clone(), entry.clone(), PAN123_ENTRY_CACHE_TTL);
        }
    }

    fn clear_caches(&self) {
        self.path_cache.clear();
        self.id_cache.clear();
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_slice_v2(
        &self,
        server: &str,
        preupload_id: &str,
        slice_no: u64,
        slice_md5: &str,
        local_path: &Path,
        offset: u64,
        len: u64,
    ) -> Result<()> {
        let url = format!("{}/upload/v2/file/slice", server.trim_end_matches('/'));
        for attempt in 0..2 {
            let tok = self.ensure_token().await?;
            let body = stream_file_range_body(local_path, offset, len).await?;
            let part = reqwest::multipart::Part::stream_with_length(body, len).file_name("slice");
            let form = reqwest::multipart::Form::new()
                .text("preuploadID", preupload_id.to_owned())
                .text("sliceNo", slice_no.to_string())
                .text("sliceMD5", slice_md5.to_owned())
                .part("slice", part);
            let resp = self
                .upload_http
                .post(&url)
                .header("Platform", "open_platform")
                .header("User-Agent", "Hexgate-123pan/0.1")
                .bearer_auth(&tok)
                .multipart(form)
                .send()
                .await
                .map_err(|e| {
                    HexError::Network(format!("123pan v2 slice {slice_no} upload: {e}"))
                })?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("123pan v2 slice {slice_no} json: {e}")))?;
            let code = val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if (status.as_u16() == 401 || code == 401) && attempt == 0 && self.can_refresh() {
                self.refresh_token_singleflight(Some(&tok)).await?;
                continue;
            }
            if !status.is_success() || code != 0 {
                let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
                return Err(map_123_error(code, msg, status.as_u16()));
            }
            return Ok(());
        }
        Err(HexError::Auth(
            "123pan v2 slice auth retry exhausted".into(),
        ))
    }
}

#[async_trait]
impl StorageDriver for Pan123Driver {
    fn kind(&self) -> VfsKind {
        VfsKind::Pan123
    }

    fn account_name(&self) -> &str {
        &self.name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        let root_id = self.resolve_effective_root().await?;
        if norm == "/" {
            let root_s = root_id.to_string();
            return Ok(VfsFile {
                id: root_s.clone(),
                name: "/".into(),
                path: "/".into(),
                is_dir: true,
                pick_code: root_s,
                ..Default::default()
            });
        }
        if let Some(cached) = self.path_cache.get(&norm) {
            return Ok(cached);
        }
        self.walk_path_from(root_id, "/", &norm, true).await
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let parent_path = if dir_id.trim().starts_with('/') {
            normalize_cloud_path(dir_id)
        } else {
            String::new()
        };
        let pid = self.resolve_ref_to_id(dir_id).await?;
        self.list_all_raw(pid, &parent_path).await
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let pid = self.resolve_ref_to_id(parent_dir_id).await?;
        let items = self.search_files(name, &pid.to_string()).await?;
        let pid_str = pid.to_string();
        Ok(items.into_iter().find(|e| {
            !e.is_dir && e.name.eq_ignore_ascii_case(name) && (pid == 0 || e.parent_id == pid_str)
        }))
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let start_id = self.resolve_ref_to_id(dir_id).await?;
        let start_path = normalize_cloud_path(root_path);
        let mut queue = VecDeque::from([(start_id, start_path)]);
        let mut out = Vec::new();
        while let Some((cid, cpath)) = queue.pop_front() {
            for mut entry in self.list_all_raw(cid, &cpath).await? {
                if entry.path.is_empty() {
                    entry.path = normalize_cloud_path(&format!("{cpath}/{}", entry.name));
                }
                if entry.is_dir {
                    if let Ok(next_id) = parse_file_id(&entry.id) {
                        queue.push_back((next_id, entry.path));
                    }
                } else {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    async fn resolve_download(&self, pick_code: &str, _user_agent: &str) -> Result<DownloadInfo> {
        let file_id = self.resolve_ref_to_id(pick_code).await?;
        let id_str = file_id.to_string();
        let mut download_url = String::new();

        // Only try paid developer direct-link endpoint if explicitly enabled & not negatively cached.
        if self.use_direct_link && self.direct_neg_cache.get(&file_id).is_none() {
            match self
                .api_get(&format!("/api/v1/direct-link/url?fileID={file_id}"))
                .await
            {
                Ok(val) => {
                    let u = val
                        .pointer("/data/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if !u.is_empty() {
                        download_url = u.to_owned();
                    }
                }
                Err(ref e) if is_deterministic_123_direct_link_disabled_err(e) => {
                    self.direct_neg_cache
                        .insert(file_id, (), PAN123_DIRECT_NEG_TTL);
                }
                Err(_) => {}
            }
        }

        // Default (and automatic fallback): `/api/v1/file/download_info`
        if download_url.is_empty() {
            let val = self
                .api_get(&format!("/api/v1/file/download_info?fileId={file_id}"))
                .await?;
            download_url = val
                .pointer("/data/downloadUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
        }

        if download_url.is_empty() {
            return Err(HexError::NotFound("123pan download url empty".into()));
        }
        let cached = self.id_cache.get(&id_str);
        Ok(DownloadInfo {
            url: download_url,
            file_name: cached.as_ref().map(|e| e.name.clone()).unwrap_or_default(),
            file_size: cached.map(|e| e.size).unwrap_or(0),
            pick_code: id_str,
            headers: HashMap::new(),
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean = validate_entry_name(name)?;
        let pid = self.resolve_ref_to_id(parent_id).await?;
        let val = self
            .api_post(
                "/upload/v1/file/mkdir",
                json!({ "name": clean, "parentID": pid }),
            )
            .await?;
        self.clear_caches();
        Ok(val
            .pointer("/data/dirID")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .to_string())
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let dst = self.resolve_ref_to_id(dst_dir_id).await?;
        let mut ids = Vec::with_capacity(file_ids.len());
        for raw in file_ids {
            ids.push(self.resolve_ref_to_id(raw).await?);
        }
        for chunk in ids.chunks(100) {
            self.api_post(
                "/api/v1/file/move",
                json!({ "fileIDs": chunk, "toParentFileID": dst }),
            )
            .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let dst = self.resolve_ref_to_id(dst_dir_id).await?;
        for raw in file_ids {
            let fid = self.resolve_ref_to_id(raw).await?;
            self.api_post(
                "/api/v1/file/copy",
                json!({
                    "fileId": fid,
                    "targetDirId": dst,
                    "targetDirID": dst,
                }),
            )
            .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        if renames.is_empty() {
            return Ok(());
        }
        if renames.len() == 1
            && let Some((raw_id, new_name)) = renames.iter().next()
        {
            let clean = validate_entry_name(new_name)?;
            let fid = self.resolve_ref_to_id(raw_id).await?;
            self.api_put(
                "/api/v1/file/name",
                json!({ "fileId": fid, "fileName": clean }),
            )
            .await?;
            self.clear_caches();
            return Ok(());
        }
        let mut pairs = Vec::with_capacity(renames.len());
        for (raw_id, new_name) in renames {
            let clean = validate_entry_name(new_name)?;
            let fid = self.resolve_ref_to_id(raw_id).await?;
            pairs.push(format!("{fid}|{clean}"));
        }
        for chunk in pairs.chunks(30) {
            self.api_post("/api/v1/file/rename", json!({ "renameList": chunk }))
                .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut ids = Vec::with_capacity(file_ids.len());
        for raw in file_ids {
            ids.push(self.resolve_ref_to_id(raw).await?);
        }
        for chunk in ids.chunks(100) {
            self.api_post("/api/v1/file/trash", json!({ "fileIDs": chunk }))
                .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn add_offline_download(&self, url: &str, target_dir_id: &str) -> Result<String> {
        let dir = (!target_dir_id.trim().is_empty()).then_some(target_dir_id);
        let task_id = self.offline_download(url, dir, None).await?;
        Ok(task_id.to_string())
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        let clean_name = validate_entry_name(remote_name)?;
        let pid = self.resolve_ref_to_id(remote_dir_id).await?;
        // Streaming MD5 hash (256 KiB buffer, O(1) RAM)
        let (etag, file_size) = hash_file_md5_hex(local_path, false).await?;

        let create_val = self
            .api_post(
                "/upload/v2/file/create",
                json!({
                    "parentFileID": pid,
                    "filename": clean_name,
                    "etag": etag,
                    "size": file_size as i64,
                }),
            )
            .await?;

        let reuse = create_val
            .pointer("/data/reuse")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut file_id = create_val
            .pointer("/data/fileID")
            .and_then(Value::as_i64)
            .filter(|&i| i > 0)
            .map(|i| i.to_string());

        if !reuse {
            let preupload_id = create_val
                .pointer("/data/preuploadID")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let slice_size = create_val
                .pointer("/data/sliceSize")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let server = create_val
                .pointer("/data/servers")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            if preupload_id.is_empty() || slice_size == 0 || server.is_empty() {
                return Err(HexError::upstream(
                    "123pan v2 create missing preuploadID, sliceSize, or servers",
                ));
            }

            let num_slices = file_size.div_ceil(slice_size).max(1);
            for slice_no in 1..=num_slices {
                let offset = (slice_no - 1) * slice_size;
                let len = slice_size.min(file_size.saturating_sub(offset));
                let slice_md5 = hex::encode(hash_file_range_md5(local_path, offset, len).await?);
                self.upload_slice_v2(
                    &server,
                    &preupload_id,
                    slice_no,
                    &slice_md5,
                    local_path,
                    offset,
                    len,
                )
                .await?;
            }

            // Poll /upload/v2/file/upload_complete until completed == true
            for attempt in 0..60 {
                if attempt > 0 && !self.upload_poll_interval.is_zero() {
                    tokio::time::sleep(self.upload_poll_interval).await;
                }
                let done_val = self
                    .api_post(
                        "/upload/v2/file/upload_complete",
                        json!({ "preuploadID": preupload_id }),
                    )
                    .await?;
                let completed = done_val
                    .pointer("/data/completed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let fid = done_val
                    .pointer("/data/fileID")
                    .and_then(Value::as_i64)
                    .filter(|&i| i > 0)
                    .map(|i| i.to_string());
                if completed {
                    file_id = fid.or(file_id);
                    break;
                }
                if attempt == 59 {
                    return Err(HexError::upstream(
                        "123pan upload_complete polling timed out",
                    ));
                }
            }
        }

        self.clear_caches();
        Ok(UploadOutcome {
            rapid: reuse,
            file_name: clean_name,
            file_size: file_size as i64,
            sha1: String::new(),
            remote_dir_id: pid.to_string(),
            pick_code: file_id,
        })
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        let acct = self.account_info().await?;
        Ok(SpaceInfo {
            total_bytes: acct.space_total,
            used_bytes: acct.space_used,
            free_bytes: acct.space_total.saturating_sub(acct.space_used),
        })
    }
}

pub fn is_deterministic_123_direct_link_disabled_err(err: &HexError) -> bool {
    match err {
        HexError::Upstream { code, .. } => {
            *code != 401 && *code != 429 && *code != 5113 && !(500..600).contains(code)
        }
        _ => false,
    }
}

fn map_123_error(code: i64, msg: &str, http_status: u16) -> HexError {
    if code == 401 || http_status == 401 {
        return HexError::Auth(format!("123pan auth error ({code}): {msg}"));
    }
    if code == 429 || http_status == 429 {
        return HexError::RateLimited(format!("123pan rate limited ({code}): {msg}"));
    }
    if code == 5066 || code == 404 || http_status == 404 {
        return HexError::NotFound(format!("123pan not found ({code}): {msg}"));
    }
    if code == 5113 {
        return HexError::RiskBlocked(format!("123pan traffic/risk limit ({code}): {msg}"));
    }
    HexError::Upstream {
        code,
        message: format!("123pan error ({code}): {msg}"),
    }
}

fn parse_file_id(raw: &str) -> Result<i64> {
    let trimmed = raw.trim().trim_start_matches("id:").trim();
    let id = trimmed
        .parse::<i64>()
        .map_err(|_| HexError::InvalidInput(format!("invalid 123pan file id: {raw}")))?;
    if id < 0 {
        return Err(HexError::InvalidInput(format!(
            "negative 123pan file id: {raw}"
        )));
    }
    Ok(id)
}

fn parse_123_file(item: &Value, fallback_parent: &str, parent_path: &str) -> VfsFile {
    let id = item
        .get("fileId")
        .or_else(|| item.get("fileID"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .to_string();
    let parent_id = item
        .get("parentFileId")
        .or_else(|| item.get("parentFileID"))
        .and_then(Value::as_i64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| fallback_parent.to_owned());
    let name = item
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_dir = item.get("type").and_then(Value::as_i64).unwrap_or(0) == 1;
    let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
    let etag = item
        .get("etag")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let update_at = item.get("updateAt").and_then(Value::as_str).unwrap_or("");
    let create_at = item.get("createAt").and_then(Value::as_str).unwrap_or("");
    let path = if !parent_path.is_empty() && !name.is_empty() {
        normalize_cloud_path(&format!("{parent_path}/{name}"))
    } else {
        String::new()
    };
    VfsFile {
        id: id.clone(),
        parent_id,
        name,
        path,
        size: if is_dir { 0 } else { size },
        is_dir,
        pick_code: id,
        sha1: etag,
        thumb_url: String::new(),
        modified_at: parse_flexible_datetime(update_at)
            .or_else(|| parse_flexible_datetime(create_at)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[tokio::test]
    async fn singleflight_token_refresh_download_info_fallback_batching_and_streaming_upload() {
        let token_calls = Arc::new(AtomicUsize::new(0));
        let direct_link_calls = Arc::new(AtomicUsize::new(0));
        let download_info_calls = Arc::new(AtomicUsize::new(0));
        let move_batches = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let slice_uploads = Arc::new(AtomicUsize::new(0));

        let tc = token_calls.clone();
        let dlc = direct_link_calls.clone();
        let dic = download_info_calls.clone();
        let mb = move_batches.clone();
        let su = slice_uploads.clone();

        let base_slot: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
        let base_for_h = base_slot.clone();

        let server = MockServer::start(move |req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            let base = base_for_h.read().unwrap().clone();
            match path_only {
                "/api/v1/access_token" => {
                    tc.fetch_add(1, Ordering::SeqCst);
                    let exp = (Utc::now() + chrono::Duration::hours(24)).to_rfc3339();
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": { "accessToken": "tok-123", "expiredAt": exp }
                        }),
                    )
                }
                "/api/v1/user/info" => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "uid": 42,
                            "nickname": "alice",
                            "vip": true,
                            "spacePermanent": 1000,
                            "spaceTemp": 500,
                            "spaceUsed": 300,
                            "directTraffic": 9999
                        }
                    }),
                ),
                "/api/v1/direct-link/url" => {
                    dlc.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(
                        200,
                        json!({ "code": 40301, "message": "direct link not enabled for folder" }),
                    )
                }
                "/api/v1/file/download_info" => {
                    dic.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": { "downloadUrl": "https://cdn.123pan.com/dl/888" }
                        }),
                    )
                }
                "/api/v1/file/move" => {
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                    let n = body
                        .get("fileIDs")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    mb.lock().unwrap().push(n);
                    MockResponse::json(200, json!({ "code": 0, "data": null }))
                }
                "/upload/v2/file/create" => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "reuse": false,
                            "preuploadID": "pre-1",
                            "sliceSize": 32,
                            "servers": [base]
                        }
                    }),
                ),
                "/upload/v2/file/slice" => {
                    su.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(200, json!({ "code": 0, "data": null }))
                }
                "/upload/v2/file/upload_complete" => MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": { "completed": true, "fileID": 777 }
                    }),
                ),
                _ => MockResponse::json(200, json!({ "code": 0, "data": {} })),
            }
        })
        .await;
        *base_slot.write().unwrap() = server.base_url.clone();

        let tmp = tempfile::tempdir().unwrap();
        let state_path = tmp.path().join("123pan-tok.json");

        let drv = Arc::new(Pan123Driver::new_with_config(Pan123Config {
            id: "p123".into(),
            name: "p123".into(),
            base_url: server.base_url.clone(),
            client_id: "cid".into(),
            client_secret: "csec".into(),
            use_direct_link: true,
            state_path: Some(state_path.clone()),
            upload_poll_interval: Duration::from_millis(1),
            ..Default::default()
        }));

        // 1. Concurrent calls coalesce into a SINGLE /api/v1/access_token refresh!
        let mut handles = Vec::new();
        for _ in 0..8 {
            let d = drv.clone();
            handles.push(tokio::spawn(async move { d.space_info().await.unwrap() }));
        }
        for h in handles {
            let sp = h.await.unwrap();
            assert_eq!(sp.total_bytes, 1500); // spacePermanent (1000) + spaceTemp (500)
            assert_eq!(sp.used_bytes, 300);
            assert_eq!(sp.free_bytes, 1200);
        }
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert!(state_path.exists());

        // 2. Direct link fails deterministically -> falls back to download_info & negative-caches for 5m
        let dl1 = drv.resolve_download("888", "").await.unwrap();
        let dl2 = drv.resolve_download("888", "").await.unwrap();
        assert_eq!(dl1.url, "https://cdn.123pan.com/dl/888");
        assert_eq!(dl2.url, "https://cdn.123pan.com/dl/888");
        assert_eq!(direct_link_calls.load(Ordering::SeqCst), 1);
        assert_eq!(download_info_calls.load(Ordering::SeqCst), 2);

        // 3. Default driver (use_direct_link=false) never calls direct-link/url
        let drv_default = Pan123Driver::new_with_config(Pan123Config {
            id: "p123-def".into(),
            name: "p123-def".into(),
            base_url: server.base_url.clone(),
            access_token: "static-tok".into(),
            ..Default::default()
        });
        let dl3 = drv_default.resolve_download("888", "").await.unwrap();
        assert_eq!(dl3.url, "https://cdn.123pan.com/dl/888");
        assert_eq!(direct_link_calls.load(Ordering::SeqCst), 1);

        // 4. move_files chunks 205 IDs into 100 + 100 + 5
        let ids: Vec<String> = (1..=205).map(|i| i.to_string()).collect();
        drv.move_files("0", &ids).await.unwrap();
        assert_eq!(*move_batches.lock().unwrap(), vec![100, 100, 5]);

        // 5. Streaming V2 multipart upload splits 80 bytes into 3 slices (32 + 32 + 16)
        let fpath = tmp.path().join("chunked.bin");
        tokio::fs::write(&fpath, vec![b'x'; 80]).await.unwrap();
        let out = drv.upload_file(&fpath, "0", "chunked.bin").await.unwrap();
        assert!(!out.rapid);
        assert_eq!(out.pick_code.as_deref(), Some("777"));
        assert_eq!(slice_uploads.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn pan123_offline_download_and_status_public_methods_work() {
        let seen_body = Arc::new(std::sync::Mutex::new(Value::Null));
        let sb = seen_body.clone();
        let server = MockServer::start(move |req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            match path_only {
                "/api/v1/offline/download" => {
                    *sb.lock().unwrap() = serde_json::from_slice(&req.body).unwrap_or_default();
                    MockResponse::json(200, json!({ "code": 0, "data": { "taskID": 4242 } }))
                }
                "/api/v1/offline/download/process" => MockResponse::json(
                    200,
                    json!({ "code": 0, "data": { "status": 2, "process": 100.0 } }),
                ),
                _ => MockResponse::json(404, json!({ "code": 404 })),
            }
        })
        .await;

        let inst: PluginInstanceConfig = serde_json::from_value(json!({
            "id": "p123-1",
            "type": "123pan",
            "name": "My123",
            "base_url": server.base_url,
            "extra": {
                "access_token": "static-123-at"
            }
        }))
        .unwrap();
        let cfg = Pan123Config::from_plugin_instance(&inst, None);
        assert_eq!(cfg.access_token, "static-123-at");
        let drv = Pan123Driver::new_with_config(cfg);

        let tid = drv
            .offline_download(
                "https://example.com/file.mkv",
                Some("55"),
                Some("Renamed.mkv"),
            )
            .await
            .unwrap();
        assert_eq!(tid, 4242);
        let body = seen_body.lock().unwrap().clone();
        assert_eq!(body["url"], "https://example.com/file.mkv");
        assert_eq!(body["dirID"], 55);
        assert_eq!(body["fileName"], "Renamed.mkv");

        let st = drv.offline_status(4242).await.unwrap();
        assert_eq!(st.task_id, 4242);
        assert_eq!(st.status, 2);
        assert_eq!(st.process, 100.0);
    }

    #[test]
    fn pan123_loads_go_sha256_state_and_migrates_legacy_sha1_state() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let subdir = state_dir.join("123pan");
        let future_exp = Utc::now() + chrono::Duration::hours(24);

        // 1. Legacy Rust SHA-1 filename + SHA-1 client_id_hash migrates cleanly to Go SHA-256!
        let legacy_file = subdir.join(format!("{}.json", legacy_state_key_hash("p123-mig")));
        let sha256_file = subdir.join(format!("{}.json", state_key_hash("p123-mig")));
        save_json_state(
            &legacy_file,
            &Pan123TokenState {
                client_id_hash: legacy_state_key_hash("cid-1"),
                access_token: "tok-from-sha1".into(),
                expired_at: Some(future_exp),
            },
        );
        assert!(!sha256_file.exists());

        let drv = Pan123Driver::new_with_config(Pan123Config {
            id: "p123-mig".into(),
            name: "Mig123".into(),
            client_id: "cid-1".into(),
            client_secret: "sec-1".into(),
            state_dir: Some(state_dir.clone()),
            ..Default::default()
        });
        assert_eq!(
            drv.token_state.read().unwrap().access_token,
            "tok-from-sha1"
        );
        assert!(sha256_file.exists());
        let migrated: Pan123TokenState = crate::util::load_json_state(&sha256_file).unwrap();
        assert_eq!(migrated.client_id_hash, state_key_hash("cid-1"));
        assert_eq!(migrated.access_token, "tok-from-sha1");

        // 2. When Go SHA-256 state exists alongside legacy SHA-1, SHA-256 wins!
        save_json_state(
            &sha256_file,
            &Pan123TokenState {
                client_id_hash: state_key_hash("cid-1"),
                access_token: "tok-from-go-sha256".into(),
                expired_at: Some(future_exp),
            },
        );
        let drv2 = Pan123Driver::new_with_config(Pan123Config {
            id: "p123-mig".into(),
            name: "Mig123".into(),
            client_id: "cid-1".into(),
            client_secret: "sec-1".into(),
            state_dir: Some(state_dir),
            ..Default::default()
        });
        assert_eq!(
            drv2.token_state.read().unwrap().access_token,
            "tok-from-go-sha256"
        );
    }
}
