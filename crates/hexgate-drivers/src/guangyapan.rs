use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, PluginInstanceConfig, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use hmac::{Hmac, Mac};
use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::util::{
    TtlMap, build_http_client_with_proxy, extra_map_json, format_http_date, guess_mime_type,
    hash_file_md5_hex, hash_file_range_md5, json_param_bool, json_param_str,
    load_json_state_migrating, random_hex_8, random_hex_16, resolve_driver_state_paths,
    resolve_plugin_access_token, resolve_plugin_proxy_url, resolve_plugin_root_path,
    save_json_state, stream_file_range_body, unix_to_datetime, unwrap_auth_params,
    validate_entry_name,
};

pub const DEFAULT_GUANGYA_API_BASE: &str = "https://api.guangyapan.com";
pub const DEFAULT_GUANGYA_ACCOUNT_BASE: &str = "https://account.guangyapan.com";
pub const GUANGYA_CLIENT_ID: &str = "aMe-8VSlkrbQXpUR";
pub const GUANGYA_AUTH_FLOW_ID: &str = "device_oauth";
pub const GUANGYA_AUTH_FLOW_KIND: &str = "qrcode";
const GUANGYA_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";
const GUANGYA_REFRESH_MARGIN_SECS: i64 = 300;
const GUANGYA_OSS_CHUNK_SIZE: u64 = 5 * 1024 * 1024;
const GUANGYA_ENTRY_CACHE_TTL: Duration = Duration::from_secs(120);

type HmacSha1 = Hmac<Sha1>;

pub type GuangyaTokenCallback = Arc<dyn Fn(&GuangyaTokenState) + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuangyaTokenState {
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
    #[serde(default)]
    pub token_expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct GuangyaConfig {
    pub id: String,
    pub name: String,
    pub api_base: String,
    pub account_base: String,
    pub access_token: String,
    pub refresh_token: String,
    pub device_id: String,
    pub root_path: String,
    pub root_folder_id: String,
    pub stream_mode: String,
    pub insecure_tls: bool,
    pub proxy_url: String,
    pub state_dir: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub on_token_refresh: Option<GuangyaTokenCallback>,
    /// Override upload status poll interval (defaults to 2s; tests may lower it).
    pub upload_poll_interval: Duration,
}

impl Default for GuangyaConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            api_base: DEFAULT_GUANGYA_API_BASE.to_owned(),
            account_base: DEFAULT_GUANGYA_ACCOUNT_BASE.to_owned(),
            access_token: String::new(),
            refresh_token: String::new(),
            device_id: String::new(),
            root_path: "/".to_owned(),
            root_folder_id: String::new(),
            stream_mode: "redirect".to_owned(),
            insecure_tls: false,
            proxy_url: String::new(),
            state_dir: None,
            state_path: None,
            on_token_refresh: None,
            upload_poll_interval: Duration::from_secs(2),
        }
    }
}

impl GuangyaConfig {
    /// Build a `GuangyaConfig` from a `PluginInstanceConfig` with full Go parity:
    /// reads `extra.access_token` first (falling back to `inst.token` / `extra.token`),
    /// `extra.refresh_token`, and `extra.device_id`.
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
            access_token: resolve_plugin_access_token(inst, &extra),
            refresh_token: json_param_str(&extra, "refresh_token"),
            device_id: json_param_str(&extra, "device_id"),
            root_path: resolve_plugin_root_path(inst, &extra),
            root_folder_id: json_param_str(&extra, "root_folder_id"),
            stream_mode: inst.stream_mode.clone(),
            insecure_tls: inst.insecure_tls || json_param_bool(&extra, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(&extra),
            state_dir,
            ..Default::default()
        };
        if !inst.base_url.trim().is_empty() {
            cfg.api_base = inst.base_url.trim().to_owned();
        }
        let acct = json_param_str(&extra, "account_base");
        if !acct.is_empty() {
            cfg.account_base = acct;
        }
        cfg
    }

    /// Build a `GuangyaConfig` for starting `device_oauth` QR login, unwrapping `{ "params": { ... } }`.
    pub fn from_auth_start_params(raw: &Value, state_dir: Option<PathBuf>) -> Self {
        let p = unwrap_auth_params(raw);
        let mut cfg = Self {
            device_id: json_param_str(p, "device_id"),
            insecure_tls: json_param_bool(p, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(p),
            state_dir,
            ..Default::default()
        };
        let api = {
            let a = json_param_str(p, "api_base");
            if a.is_empty() {
                json_param_str(p, "base_url")
            } else {
                a
            }
        };
        if !api.is_empty() {
            cfg.api_base = api;
        }
        let acct = json_param_str(p, "account_base");
        if !acct.is_empty() {
            cfg.account_base = acct;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuangyaDeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: i64,
    pub verification_url: String,
    pub verification_uri_complete: String,
    pub device_id: String,
}

impl GuangyaDeviceCode {
    /// Effective verification/authorization URL (`verification_uri_complete` preferred over `verification_url`).
    pub fn auth_url(&self) -> &str {
        if !self.verification_uri_complete.trim().is_empty() {
            self.verification_uri_complete.trim()
        } else {
            self.verification_url.trim()
        }
    }

    /// QR payload URL (same as `auth_url()`, matching Go `drivers/guangyapan/main.go`).
    pub fn qr_code_url(&self) -> &str {
        self.auth_url()
    }

    /// Serialize to Go `vfsplugin.AuthStartResponse`-compatible JSON payload including BOTH
    /// `qrcode_url` and `auth_url` plus the Go auth flow metadata (`device_oauth` / `qrcode`).
    pub fn to_auth_start_json(&self, session_id: &str) -> Value {
        let verify_url = self.auth_url();
        let message = if !self.user_code.trim().is_empty() {
            format!(
                "请扫码或打开链接确认登录（授权码: {}）",
                self.user_code.trim()
            )
        } else {
            "请使用光鸭云盘 App 扫码或在浏览器打开授权链接确认登录".to_owned()
        };
        json!({
            "session_id": session_id,
            "status": "pending",
            "flow_id": GUANGYA_AUTH_FLOW_ID,
            "flow_kind": GUANGYA_AUTH_FLOW_KIND,
            "device_code": self.device_code,
            "user_code": self.user_code,
            "verification_url": self.verification_url,
            "verification_uri_complete": self.verification_uri_complete,
            "qrcode_url": verify_url,
            "auth_url": verify_url,
            "message": message,
            "expires_in": self.expires_in,
            "interval": self.interval,
            "device_id": self.device_id,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GuangyaDeviceAuthPoll {
    Pending {
        message: String,
    },
    Expired {
        message: String,
    },
    Completed {
        tokens: GuangyaTokenState,
        account_name: String,
    },
}

impl GuangyaDeviceAuthPoll {
    /// Serialize to Go `drivers/guangyapan/main.go:PollAuthFlow`-compatible JSON payload.
    pub fn to_auth_status_json(&self, session_id: &str) -> Value {
        match self {
            Self::Pending { message } => json!({
                "session_id": session_id,
                "status": "pending",
                "message": message,
            }),
            Self::Expired { message } => json!({
                "session_id": session_id,
                "status": "expired",
                "message": message,
            }),
            Self::Completed {
                tokens,
                account_name,
            } => {
                let res = json!({
                    "access_token": tokens.access_token,
                    "refresh_token": tokens.refresh_token,
                    "device_id": tokens.device_id,
                    "account_name": account_name,
                });
                json!({
                    "session_id": session_id,
                    "status": "completed",
                    "message": "光鸭云盘授权成功",
                    "result": res,
                    "data": res,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuangyaAccountInfo {
    pub sub: String,
    pub name: String,
    pub phone_number: String,
    pub total_space: u64,
    pub used_space: u64,
    pub vip_status: i64,
    pub svip_status: i64,
    pub free_direct_traffic: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuangyaOfflineTask {
    pub task_id: String,
    pub file_name: String,
    pub status: i64,
    pub total_size: i64,
    pub err_msg: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TokenApiResp {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct UploadTokenCreds {
    #[serde(rename = "accessKeyID", default)]
    access_key_id: String,
    #[serde(rename = "secretAccessKey", default)]
    secret_access_key: String,
    #[serde(rename = "sessionToken", default)]
    session_token: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UploadTokenData {
    #[serde(rename = "taskId", default)]
    task_id: String,
    creds: UploadTokenCreds,
    #[serde(rename = "fullEndPoint", default)]
    full_endpoint: String,
    #[serde(rename = "bucketName", default)]
    bucket_name: String,
    #[serde(rename = "objectPath", default)]
    object_path: String,
}

/// 光鸭云盘 (迅雷云盘协议) driver matching Go `drivers/guangyapan` + `guangyaclient-go`.
pub struct GuangyaDriver {
    name: String,
    api_base: String,
    account_base: String,
    root_path: String,
    root_folder_id: String,
    stream_mode: String,
    insecure_tls: bool,
    state_path: Option<PathBuf>,
    on_token_refresh: Option<GuangyaTokenCallback>,
    upload_poll_interval: Duration,
    http: reqwest::Client,
    upload_http: reqwest::Client,

    auth_state: RwLock<GuangyaTokenState>,
    refresh_lock: tokio::sync::Mutex<()>,
    effective_root: RwLock<Option<String>>,
    path_cache: TtlMap<String, VfsFile>,
    id_cache: TtlMap<String, VfsFile>,
    link_cache: TtlMap<String, DownloadInfo>,
}

impl GuangyaDriver {
    /// Backward-compatible constructor. `api_base` may be empty (defaults to `https://api.guangyapan.com`).
    pub fn new(
        name: impl Into<String>,
        api_base: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        let name_str = name.into();
        let base_str = api_base.into();
        let cfg = GuangyaConfig {
            id: name_str.clone(),
            name: name_str,
            api_base: if base_str.trim().is_empty() {
                DEFAULT_GUANGYA_API_BASE.to_owned()
            } else {
                base_str
            },
            access_token: token.into(),
            ..Default::default()
        };
        Self::new_with_config(cfg)
    }

    pub fn new_with_config(cfg: GuangyaConfig) -> Self {
        let api_base = if cfg.api_base.trim().is_empty() {
            DEFAULT_GUANGYA_API_BASE.to_owned()
        } else {
            cfg.api_base.trim().trim_end_matches('/').to_owned()
        };
        let account_base = if cfg.account_base.trim().is_empty() {
            DEFAULT_GUANGYA_ACCOUNT_BASE.to_owned()
        } else {
            cfg.account_base.trim().trim_end_matches('/').to_owned()
        };

        let mut device_id = cfg.device_id.trim().to_owned();
        if device_id.is_empty() {
            device_id = generate_did();
        }

        let state_key = if !cfg.id.trim().is_empty() {
            cfg.id.trim()
        } else if !cfg.name.trim().is_empty() {
            cfg.name.trim()
        } else {
            device_id.as_str()
        };
        let state_paths =
            resolve_driver_state_paths(cfg.state_path, cfg.state_dir, "guangyapan", state_key);
        let state_path = state_paths.as_ref().map(|p| p.primary.clone());

        let mut initial_state = GuangyaTokenState {
            access_token: cfg.access_token.trim().to_owned(),
            refresh_token: cfg.refresh_token.trim().to_owned(),
            device_id,
            token_expires_at: None,
        };

        if let Some(ref sp) = state_paths
            && let Some(saved) = load_json_state_migrating::<GuangyaTokenState>(sp)
        {
            if initial_state.access_token.is_empty() && !saved.access_token.is_empty() {
                initial_state.access_token = saved.access_token.clone();
            }
            if initial_state.refresh_token.is_empty() && !saved.refresh_token.is_empty() {
                initial_state.refresh_token = saved.refresh_token.clone();
            }
            if !saved.access_token.is_empty()
                && saved.token_expires_at.is_some_and(|exp| Utc::now() < exp)
            {
                initial_state.access_token = saved.access_token;
                initial_state.token_expires_at = saved.token_expires_at;
                if !saved.refresh_token.is_empty() {
                    initial_state.refresh_token = saved.refresh_token;
                }
            }
            if !saved.device_id.is_empty() && cfg.device_id.trim().is_empty() {
                initial_state.device_id = saved.device_id;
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
            api_base,
            account_base,
            root_path: normalize_cloud_path(&cfg.root_path),
            root_folder_id: cfg.root_folder_id.trim().to_owned(),
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            state_path,
            on_token_refresh: cfg.on_token_refresh,
            upload_poll_interval: cfg.upload_poll_interval,
            http,
            upload_http,
            auth_state: RwLock::new(initial_state),
            refresh_lock: tokio::sync::Mutex::new(()),
            effective_root: RwLock::new(None),
            path_cache: TtlMap::new(4096),
            id_cache: TtlMap::new(4096),
            link_cache: TtlMap::new(1024),
        }
    }

    pub fn with_refresh_token(self, refresh_token: impl Into<String>) -> Self {
        if let Ok(mut st) = self.auth_state.write() {
            st.refresh_token = refresh_token.into().trim().to_owned();
        }
        self
    }

    pub fn with_account_base(mut self, account_base: impl Into<String>) -> Self {
        let s = account_base.into();
        if !s.trim().is_empty() {
            self.account_base = s.trim().trim_end_matches('/').to_owned();
        }
        self
    }

    pub fn with_device_id(self, device_id: impl Into<String>) -> Self {
        let id = device_id.into();
        if !id.trim().is_empty()
            && let Ok(mut st) = self.auth_state.write()
        {
            st.device_id = id.trim().to_owned();
        }
        self
    }

    pub fn with_root_path(mut self, root_path: impl Into<String>) -> Self {
        self.root_path = normalize_cloud_path(&root_path.into());
        self
    }

    pub fn with_root_folder_id(mut self, root_folder_id: impl Into<String>) -> Self {
        self.root_folder_id = root_folder_id.into().trim().to_owned();
        self
    }

    pub fn with_state_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_path = Some(path.into());
        self
    }

    pub fn with_token_callback(mut self, cb: GuangyaTokenCallback) -> Self {
        self.on_token_refresh = Some(cb);
        self
    }

    pub fn stream_mode(&self) -> &str {
        &self.stream_mode
    }

    pub fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    pub fn token_state(&self) -> GuangyaTokenState {
        self.auth_state
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn persist_state(&self, st: &GuangyaTokenState) {
        if st.access_token.is_empty() && st.refresh_token.is_empty() {
            return;
        }
        if let Some(ref sp) = self.state_path {
            save_json_state(sp, st);
        }
        if let Some(ref cb) = self.on_token_refresh {
            cb(st);
        }
    }

    fn apply_account_headers(
        req: reqwest::RequestBuilder,
        device_id: &str,
        extra_action: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut r = req
            .header("Accept", "*/*")
            .header("Content-Type", "application/json")
            .header("Origin", "https://www.guangyapan.com")
            .header("Referer", "https://www.guangyapan.com/")
            .header("User-Agent", GUANGYA_USER_AGENT)
            .header("X-Client-Id", GUANGYA_CLIENT_ID)
            .header("X-Client-Version", "0.0.1")
            .header("X-Device-Id", device_id)
            .header("X-Device-Model", "chrome%2F147.0.0.0")
            .header("X-Device-Name", "PC-Chrome")
            .header(
                "X-Device-Sign",
                format!("wdi10.{device_id}{}", random_hex_8()),
            )
            .header("X-Net-Work-Type", "NONE")
            .header("X-Os-Version", "MacIntel")
            .header("X-Platform-Version", "1")
            .header("X-Protocol-Version", "301")
            .header("X-Provider-Name", "NONE")
            .header("X-Sdk-Version", "9.0.2")
            .header("Traceparent", generate_traceparent());
        if let Some(act) = extra_action {
            r = r.header("X-Action", act);
        }
        r
    }

    fn token_needs_refresh(st: &GuangyaTokenState) -> bool {
        if st.access_token.trim().is_empty() {
            return true;
        }
        if !st.refresh_token.trim().is_empty()
            && let Some(exp) = st.token_expires_at
        {
            return (exp - Utc::now()).num_seconds() <= GUANGYA_REFRESH_MARGIN_SECS;
        }
        false
    }

    async fn ensure_token(&self) -> Result<(String, String)> {
        let cur = self.token_state();
        if !Self::token_needs_refresh(&cur) {
            return Ok((cur.access_token, cur.device_id));
        }
        self.refresh_access_token(None).await?;
        let next = self.token_state();
        Ok((next.access_token, next.device_id))
    }

    async fn refresh_access_token(&self, failed_token: Option<&str>) -> Result<bool> {
        let _guard = self.refresh_lock.lock().await;
        let cur = self.token_state();
        if let Some(ft) = failed_token {
            if !cur.access_token.is_empty() && cur.access_token != ft {
                return Ok(true);
            }
        } else if !Self::token_needs_refresh(&cur) {
            return Ok(true);
        }
        if cur.refresh_token.trim().is_empty() {
            return Err(HexError::Auth(
                "guangyapan missing refresh_token / access_token".into(),
            ));
        }

        let req = Self::apply_account_headers(
            self.http
                .post(format!("{}/v1/auth/token", self.account_base)),
            &cur.device_id,
            Some("401"),
        )
        .json(&json!({
            "client_id": GUANGYA_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": cur.refresh_token,
        }));

        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("guangya token refresh failed: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if !status.is_success() {
            return Err(HexError::Auth(format!(
                "guangya token refresh HTTP {status}: {}",
                body.trim()
            )));
        }
        let parsed: TokenApiResp = serde_json::from_str(&body)
            .map_err(|e| HexError::Parse(format!("guangya token refresh parse: {e}")))?;
        if parsed.access_token.trim().is_empty() {
            return Err(HexError::Auth(
                "guangya token refresh returned empty access_token".into(),
            ));
        }

        let updated = {
            let mut st = self
                .auth_state
                .write()
                .map_err(|_| HexError::Other("guangya auth lock poisoned".into()))?;
            st.access_token = parsed.access_token;
            if !parsed.refresh_token.trim().is_empty() {
                st.refresh_token = parsed.refresh_token;
            }
            if parsed.expires_in > 0 {
                st.token_expires_at =
                    Some(Utc::now() + chrono::Duration::seconds(parsed.expires_in));
            }
            st.clone()
        };
        self.persist_state(&updated);
        Ok(true)
    }

    async fn api_post(&self, endpoint: &str, payload: Value) -> Result<Value> {
        let url = format!("{}{endpoint}", self.api_base);
        for attempt in 0..2 {
            let (tok, did) = self.ensure_token().await?;
            let has_refresh = !self.token_state().refresh_token.trim().is_empty();
            let resp = self
                .http
                .post(&url)
                .header("Accept", "application/json, text/plain, */*")
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {tok}"))
                .header("DID", &did)
                .header("DT", "4")
                .header("Origin", "https://www.guangyapan.com")
                .header("Referer", "https://www.guangyapan.com/")
                .header("User-Agent", GUANGYA_USER_AGENT)
                .header("Traceparent", generate_traceparent())
                .json(&payload)
                .send()
                .await
                .map_err(|e| HexError::Network(format!("guangya {endpoint}: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;

            if status.as_u16() == 401 && attempt == 0 && has_refresh {
                self.refresh_access_token(Some(&tok)).await?;
                continue;
            }
            if !status.is_success() {
                return Err(map_guangya_http_error(status.as_u16(), &raw));
            }
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("guangya {endpoint} json: {e}")))?;
            let code = val.get("code").and_then(Value::as_i64).unwrap_or(0);
            if code == 401 && attempt == 0 && has_refresh {
                self.refresh_access_token(Some(&tok)).await?;
                continue;
            }
            check_guangya_code(&val, endpoint)?;
            return Ok(val);
        }
        Err(HexError::Auth("guangya auth retry exhausted".into()))
    }

    /// Start Device OAuth2 QR login flow (`POST /v1/auth/device/code`).
    pub async fn start_device_auth(&self, scope: Option<&str>) -> Result<GuangyaDeviceCode> {
        let did = self.token_state().device_id;
        let scope = scope.filter(|s| !s.trim().is_empty()).unwrap_or("user");
        let resp = Self::apply_account_headers(
            self.http
                .post(format!("{}/v1/auth/device/code", self.account_base)),
            &did,
            None,
        )
        .json(&json!({
            "scope": scope,
            "client_id": GUANGYA_CLIENT_ID,
        }))
        .send()
        .await
        .map_err(|e| HexError::Network(format!("guangya device code: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if !status.is_success() {
            return Err(map_guangya_http_error(status.as_u16(), &body));
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| HexError::Parse(format!("guangya device code parse: {e}")))?;
        let device_code = json_str(val.get("device_code"));
        if device_code.is_empty() {
            return Err(HexError::upstream(
                "guangya device auth missing device_code",
            ));
        }
        Ok(GuangyaDeviceCode {
            device_code,
            user_code: json_str(val.get("user_code")),
            expires_in: val.get("expires_in").and_then(Value::as_i64).unwrap_or(300),
            interval: val.get("interval").and_then(Value::as_i64).unwrap_or(5),
            verification_url: json_str(val.get("verification_url")),
            verification_uri_complete: json_str(val.get("verification_uri_complete")),
            device_id: did,
        })
    }

    /// Poll Device OAuth2 QR login status (`POST /v1/auth/token`).
    pub async fn poll_device_auth(&self, device_code: &str) -> Result<GuangyaDeviceAuthPoll> {
        let did = self.token_state().device_id;
        let resp = Self::apply_account_headers(
            self.http
                .post(format!("{}/v1/auth/token", self.account_base)),
            &did,
            None,
        )
        .json(&json!({
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            "device_code": device_code,
            "client_id": GUANGYA_CLIENT_ID,
        }))
        .send()
        .await
        .map_err(|e| HexError::Network(format!("guangya device token poll: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if !status.is_success() {
            let lower = body.to_ascii_lowercase();
            if lower.contains("authorization_pending")
                || lower.contains("slow_down")
                || lower.contains("pending")
            {
                return Ok(GuangyaDeviceAuthPoll::Pending {
                    message: "等待用户扫码确认授权...".into(),
                });
            }
            if lower.contains("expired") {
                return Ok(GuangyaDeviceAuthPoll::Expired {
                    message: "授权码已过期，请刷新重试".into(),
                });
            }
            return Err(map_guangya_http_error(status.as_u16(), &body));
        }

        let tok: TokenApiResp = serde_json::from_str(&body)
            .map_err(|e| HexError::Parse(format!("guangya device token parse: {e}")))?;
        let updated = {
            let mut st = self
                .auth_state
                .write()
                .map_err(|_| HexError::Other("guangya auth lock poisoned".into()))?;
            if !tok.access_token.is_empty() {
                st.access_token = tok.access_token;
            }
            if !tok.refresh_token.is_empty() {
                st.refresh_token = tok.refresh_token;
            }
            if tok.expires_in > 0 {
                st.token_expires_at = Some(Utc::now() + chrono::Duration::seconds(tok.expires_in));
            }
            st.clone()
        };
        self.persist_state(&updated);

        let account_name = self
            .fetch_user_me()
            .await
            .ok()
            .map(|(name, phone, sub)| first_non_empty(&[&name, &phone, &sub]))
            .unwrap_or_default();

        Ok(GuangyaDeviceAuthPoll::Completed {
            tokens: updated,
            account_name,
        })
    }

    async fn fetch_user_me(&self) -> Result<(String, String, String)> {
        for attempt in 0..2 {
            let (tok, did) = self.ensure_token().await?;
            let has_refresh = !self.token_state().refresh_token.trim().is_empty();
            let resp = Self::apply_account_headers(
                self.http.get(format!("{}/v1/user/me", self.account_base)),
                &did,
                None,
            )
            .header("Authorization", format!("Bearer {tok}"))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("guangya user/me: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            if status.as_u16() == 401 && attempt == 0 && has_refresh {
                self.refresh_access_token(Some(&tok)).await?;
                continue;
            }
            if !status.is_success() {
                return Err(map_guangya_http_error(status.as_u16(), &raw));
            }
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("guangya user/me json: {e}")))?;
            return Ok((
                json_str(val.get("name")),
                json_str(val.get("phone_number")),
                json_str(val.get("sub")),
            ));
        }
        Err(HexError::Auth("guangya user/me retry exhausted".into()))
    }

    pub async fn account_info(&self) -> Result<GuangyaAccountInfo> {
        let (name, phone_number, sub) = self.fetch_user_me().await?;
        let mut info = GuangyaAccountInfo {
            sub,
            name,
            phone_number,
            ..Default::default()
        };
        if let Ok(assets) = self.api_post("/assets/v1/get_assets", json!({})).await
            && let Some(data) = assets.get("data")
        {
            info.total_space = data
                .get("totalSpaceSize")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            info.used_space = data
                .get("usedSpaceSize")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            info.vip_status = data.get("vipStatus").and_then(Value::as_i64).unwrap_or(0);
            info.svip_status = data.get("svipStatus").and_then(Value::as_i64).unwrap_or(0);
            info.free_direct_traffic = data
                .get("freeDirectLinkTraffic")
                .and_then(Value::as_i64)
                .unwrap_or(0);
        }
        Ok(info)
    }

    /// Submit a cloud collection offline download task (`POST /cloudcollection/v1/create_task`),
    /// supporting magnet/ed2k/thunder/HTTP URLs with optional `parent_id` and custom `new_name`
    /// (matching Go `drivers/guangyapan/driver.go` `offline_download` action).
    pub async fn offline_download(
        &self,
        url: &str,
        parent_id: &str,
        new_name: &str,
    ) -> Result<String> {
        let raw_url = url.trim();
        if raw_url.is_empty() {
            return Err(HexError::InvalidInput("offline url is empty".into()));
        }
        let pid = self.normalize_dir_id(parent_id).await?;
        let val = self
            .api_post(
                "/cloudcollection/v1/create_task",
                json!({
                    "fileIndexes": Value::Null,
                    "url": raw_url,
                    "parentId": pid,
                    "newName": new_name.trim(),
                }),
            )
            .await?;
        Ok(val
            .pointer("/data/taskId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    /// List cloud collection offline download tasks (`POST /cloudcollection/v1/list_task`).
    pub async fn list_offline_tasks(
        &self,
        task_ids: Option<&[String]>,
        limit: usize,
    ) -> Result<(usize, Vec<GuangyaOfflineTask>)> {
        let mut body = json!({
            "page": 1,
            "pageSize": limit.clamp(1, 100),
            "status": [0, 1, 3, 4],
        });
        if let Some(ids) = task_ids
            && !ids.is_empty()
        {
            body["taskIds"] = json!(ids);
        }
        let val = self.api_post("/cloudcollection/v1/list_task", body).await?;
        let total = val
            .pointer("/data/total")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let mut tasks = Vec::new();
        if let Some(arr) = val.pointer("/data/list").and_then(Value::as_array) {
            for item in arr {
                tasks.push(GuangyaOfflineTask {
                    task_id: json_str(item.get("taskId")),
                    file_name: json_str(item.get("fileName")),
                    status: item.get("status").and_then(Value::as_i64).unwrap_or(0),
                    total_size: item.get("totalSize").and_then(Value::as_i64).unwrap_or(0),
                    err_msg: json_str(item.get("errMsg")),
                });
            }
        }
        Ok((total, tasks))
    }

    /// Search files via `POST /userres/v1/file/search_files`.
    pub async fn search_files(&self, keyword: &str, parent_id: &str) -> Result<Vec<VfsFile>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let pid = self.normalize_dir_id(parent_id).await?;
        let val = self
            .api_post(
                "/userres/v1/file/search_files",
                json!({
                    "name": kw,
                    "page": 0,
                    "pageSize": 100,
                    "parentId": pid,
                }),
            )
            .await?;
        Ok(parse_file_list(&val, ""))
    }

    /// Permanently delete files (bypass recycle bin) via `POST /userres/v1/file/delete_file`.
    pub async fn delete_files_permanent(&self, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        self.api_post(
            "/userres/v1/file/delete_file",
            json!({ "fileIds": file_ids }),
        )
        .await?;
        self.clear_caches();
        Ok(())
    }

    pub async fn stat_by_id(&self, file_id: &str) -> Result<VfsFile> {
        let clean = file_id.trim().trim_start_matches("id:").trim();
        if clean.is_empty() || clean == "0" {
            return self.get_dir_by_path("/").await;
        }
        if let Some(cached) = self.id_cache.get(&clean.to_owned()) {
            return Ok(cached);
        }
        let val = self
            .api_post(
                "/userres/v1/file/get_file_detail",
                json!({ "fileId": clean }),
            )
            .await?;
        let fi = val
            .pointer("/data/fileInfo")
            .ok_or_else(|| HexError::NotFound(format!("guangya file not found: {clean}")))?;
        let entry = parse_file_item(fi, "");
        self.cache_entry(&entry);
        Ok(entry)
    }

    async fn resolve_effective_root(&self) -> Result<String> {
        if let Ok(g) = self.effective_root.read()
            && let Some(ref id) = *g
        {
            return Ok(id.clone());
        }
        let id = if !self.root_folder_id.is_empty() {
            self.root_folder_id.clone()
        } else if self.root_path == "/" || self.root_path.is_empty() {
            String::new()
        } else {
            let entry = self.walk_path_from("", "/", &self.root_path, false).await?;
            if !entry.is_dir {
                return Err(HexError::InvalidInput(format!(
                    "guangya root_path is not a directory: {}",
                    self.root_path
                )));
            }
            entry.id
        };
        if let Ok(mut w) = self.effective_root.write() {
            *w = Some(id.clone());
        }
        Ok(id)
    }

    async fn normalize_dir_id(&self, dir_id: &str) -> Result<String> {
        let trimmed = dir_id.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed == "/" {
            return self.resolve_effective_root().await;
        }
        if let Some(stripped) = trimmed.strip_prefix("id:") {
            return Ok(stripped.trim().to_owned());
        }
        if trimmed.starts_with('/') {
            return Ok(self.get_dir_by_path(trimmed).await?.id);
        }
        Ok(trimmed.to_owned())
    }

    async fn list_all_raw(&self, parent_id: &str, parent_path: &str) -> Result<Vec<VfsFile>> {
        const PAGE_SIZE: usize = 100;
        let mut all = Vec::new();
        for page in 0..500usize {
            let val = self
                .api_post(
                    "/userres/v1/file/get_file_list",
                    json!({
                        "parentId": parent_id,
                        "page": page,
                        "pageSize": PAGE_SIZE,
                        "orderBy": 3,
                        "sortType": 1,
                        "needPlayRecord": false,
                    }),
                )
                .await?;
            let batch = parse_file_list(&val, parent_path);
            let total = val
                .pointer("/data/total")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let got = batch.len();
            all.extend(batch);
            if got < PAGE_SIZE || (total > 0 && all.len() >= total) {
                break;
            }
        }
        for e in &all {
            self.cache_entry(e);
        }
        Ok(all)
    }

    async fn walk_path_from(
        &self,
        start_id: &str,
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
        let mut cur_id = start_id.to_owned();
        let mut cur_path = normalize_cloud_path(start_path);
        let mut current: Option<VfsFile> = None;

        for (idx, seg) in parts.iter().enumerate() {
            let next_path = normalize_cloud_path(&format!("{cur_path}/{seg}"));
            if use_cache && let Some(cached) = self.path_cache.get(&next_path) {
                if idx < parts.len() - 1 && !cached.is_dir {
                    return Err(HexError::NotFound(format!(
                        "guangya intermediate path is not dir: {next_path}"
                    )));
                }
                cur_id = cached.id.clone();
                cur_path = next_path;
                current = Some(cached);
                continue;
            }

            let items = self.list_all_raw(&cur_id, &cur_path).await?;
            let matched = items.into_iter().find(|e| e.name == *seg).ok_or_else(|| {
                HexError::NotFound(format!("guangya path not found: {norm_target}"))
            })?;
            if idx < parts.len() - 1 && !matched.is_dir {
                return Err(HexError::NotFound(format!(
                    "guangya intermediate path is not dir: {next_path}"
                )));
            }
            cur_id = matched.id.clone();
            cur_path = next_path;
            current = Some(matched);
        }

        current.ok_or_else(|| HexError::NotFound(format!("guangya path not found: {norm_target}")))
    }

    fn cache_entry(&self, entry: &VfsFile) {
        if !entry.id.is_empty() {
            self.id_cache
                .insert(entry.id.clone(), entry.clone(), GUANGYA_ENTRY_CACHE_TTL);
        }
        if !entry.path.is_empty() && entry.path != "/" {
            self.path_cache
                .insert(entry.path.clone(), entry.clone(), GUANGYA_ENTRY_CACHE_TTL);
        }
    }

    fn clear_caches(&self) {
        self.path_cache.clear();
        self.id_cache.clear();
        self.link_cache.clear();
    }

    async fn oss_multipart_upload(
        &self,
        local_path: &Path,
        file_size: u64,
        tok: &UploadTokenData,
        content_type: &str,
    ) -> Result<()> {
        if tok.creds.access_key_id.is_empty()
            || tok.creds.secret_access_key.is_empty()
            || tok.creds.session_token.is_empty()
        {
            return Err(HexError::upstream("guangya upload token missing OSS creds"));
        }
        if tok.full_endpoint.is_empty() || tok.bucket_name.is_empty() || tok.object_path.is_empty()
        {
            return Err(HexError::upstream(
                "guangya upload token missing OSS endpoint/bucket/objectPath",
            ));
        }

        let base_url = format!(
            "{}/{}",
            tok.full_endpoint.trim_end_matches('/'),
            tok.object_path.trim_start_matches('/')
        );

        // 1. Initiate multipart upload
        let init_sub = BTreeMap::from([("uploads".to_owned(), String::new())]);
        let init_headers = oss_sign_headers(
            "POST",
            &tok.bucket_name,
            &tok.object_path,
            &tok.creds.access_key_id,
            &tok.creds.secret_access_key,
            &tok.creds.session_token,
            content_type,
            "",
            &init_sub,
            None,
        );
        let init_url = format!("{base_url}?uploads=");
        let mut init_req = self.upload_http.post(&init_url);
        for (k, v) in &init_headers {
            init_req = init_req.header(k.as_str(), v.as_str());
        }
        let init_resp = init_req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("guangya OSS init: {e}")))?;
        if !init_resp.status().is_success() {
            let st = init_resp.status();
            let txt = init_resp.text().await.unwrap_or_default();
            return Err(HexError::upstream(format!(
                "guangya OSS init HTTP {st}: {}",
                txt.trim()
            )));
        }
        let init_xml = init_resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let upload_id = extract_xml_tag_text(&init_xml, "UploadId")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HexError::upstream("guangya OSS init response missing UploadId"))?;

        // 2. Upload 5 MiB parts streaming from disk (zero full-file buffering!)
        let part_count = file_size.div_ceil(GUANGYA_OSS_CHUNK_SIZE).max(1);
        let mut parts: Vec<(u64, String)> = Vec::with_capacity(part_count as usize);
        for idx in 0..part_count {
            let part_number = idx + 1;
            let offset = idx * GUANGYA_OSS_CHUNK_SIZE;
            let len = GUANGYA_OSS_CHUNK_SIZE.min(file_size.saturating_sub(offset));

            let md5_raw = hash_file_range_md5(local_path, offset, len).await?;
            let content_md5 = base64::engine::general_purpose::STANDARD.encode(md5_raw);
            let sub = BTreeMap::from([
                ("partNumber".to_owned(), part_number.to_string()),
                ("uploadId".to_owned(), upload_id.clone()),
            ]);
            let headers = oss_sign_headers(
                "PUT",
                &tok.bucket_name,
                &tok.object_path,
                &tok.creds.access_key_id,
                &tok.creds.secret_access_key,
                &tok.creds.session_token,
                content_type,
                &content_md5,
                &sub,
                None,
            );

            let part_url = format!(
                "{base_url}?partNumber={part_number}&uploadId={}",
                urlencoding::encode(&upload_id)
            );
            let body = stream_file_range_body(local_path, offset, len).await?;
            let mut req = self
                .upload_http
                .put(&part_url)
                .header("Content-Length", len.to_string())
                .body(body);
            for (k, v) in &headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("guangya OSS part {part_number}: {e}")))?;
            if !resp.status().is_success() {
                let st = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return Err(HexError::upstream(format!(
                    "guangya OSS part {part_number} HTTP {st}: {}",
                    txt.trim()
                )));
            }
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim_matches('"')
                .to_owned();
            if etag.is_empty() {
                return Err(HexError::upstream(format!(
                    "guangya OSS part {part_number} response missing ETag"
                )));
            }
            parts.push((part_number, etag));
        }

        // 3. Complete multipart upload
        let mut complete_xml =
            String::from(r#"<?xml version="1.0" encoding="UTF-8"?><CompleteMultipartUpload>"#);
        for (num, etag) in &parts {
            complete_xml.push_str(&format!(
                r#"<Part><PartNumber>{num}</PartNumber><ETag>"{etag}"</ETag></Part>"#
            ));
        }
        complete_xml.push_str("</CompleteMultipartUpload>");
        let xml_bytes = complete_xml.into_bytes();
        let complete_md5 =
            base64::engine::general_purpose::STANDARD.encode(Md5::digest(&xml_bytes));
        let complete_sub = BTreeMap::from([("uploadId".to_owned(), upload_id.clone())]);
        let complete_headers = oss_sign_headers(
            "POST",
            &tok.bucket_name,
            &tok.object_path,
            &tok.creds.access_key_id,
            &tok.creds.secret_access_key,
            &tok.creds.session_token,
            "application/xml",
            &complete_md5,
            &complete_sub,
            None,
        );
        let complete_url = format!("{base_url}?uploadId={}", urlencoding::encode(&upload_id));
        let mut comp_req = self.upload_http.post(&complete_url).body(xml_bytes);
        for (k, v) in &complete_headers {
            comp_req = comp_req.header(k.as_str(), v.as_str());
        }
        let comp_resp = comp_req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("guangya OSS complete: {e}")))?;
        if !comp_resp.status().is_success() {
            let st = comp_resp.status();
            let txt = comp_resp.text().await.unwrap_or_default();
            return Err(HexError::upstream(format!(
                "guangya OSS complete HTTP {st}: {}",
                txt.trim()
            )));
        }
        let comp_xml = comp_resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if extract_xml_tag_text(&comp_xml, "ETag")
            .unwrap_or_default()
            .is_empty()
        {
            return Err(HexError::upstream(
                "guangya OSS complete response missing ETag",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl StorageDriver for GuangyaDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::Guangya
    }

    fn account_name(&self) -> &str {
        &self.name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        let root_id = self.resolve_effective_root().await?;
        if norm == "/" {
            return Ok(VfsFile {
                id: root_id.clone(),
                name: "/".into(),
                path: "/".into(),
                is_dir: true,
                pick_code: root_id,
                ..Default::default()
            });
        }
        if let Some(cached) = self.path_cache.get(&norm) {
            return Ok(cached);
        }
        self.walk_path_from(&root_id, "/", &norm, true).await
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let parent_path = if dir_id.trim().starts_with('/') {
            normalize_cloud_path(dir_id)
        } else {
            String::new()
        };
        let pid = self.normalize_dir_id(dir_id).await?;
        let mut entries = self.list_all_raw(&pid, &parent_path).await?;
        entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(entries)
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let pid = self.normalize_dir_id(parent_dir_id).await?;
        let items = self.search_files(name, &pid).await?;
        Ok(items
            .into_iter()
            .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let start_id = self.normalize_dir_id(dir_id).await?;
        let start_path = normalize_cloud_path(root_path);
        let mut queue = VecDeque::from([(start_id, start_path)]);
        let mut out = Vec::new();
        while let Some((cid, cpath)) = queue.pop_front() {
            for mut entry in self.list_all_raw(&cid, &cpath).await? {
                if entry.path.is_empty() {
                    entry.path = normalize_cloud_path(&format!("{cpath}/{}", entry.name));
                }
                if entry.is_dir {
                    queue.push_back((entry.id, entry.path));
                } else {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    async fn resolve_download(&self, pick_code: &str, _user_agent: &str) -> Result<DownloadInfo> {
        let file_id = if pick_code.trim().starts_with('/') {
            self.get_dir_by_path(pick_code).await?.id
        } else {
            pick_code.trim().trim_start_matches("id:").trim().to_owned()
        };
        if file_id.is_empty() {
            return Err(HexError::InvalidInput("guangya file_id is empty".into()));
        }
        if let Some(cached) = self.link_cache.get(&file_id) {
            return Ok(cached);
        }

        let val = self
            .api_post(
                "/userres/v1/get_res_download_url",
                json!({ "fileId": file_id }),
            )
            .await?;
        let url = val
            .pointer("/data/signedURL")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if url.is_empty() {
            return Err(HexError::NotFound("guangya signedURL empty".into()));
        }
        let duration_sec = val
            .pointer("/data/urlDuration")
            .and_then(Value::as_i64)
            .filter(|&d| d > 0)
            .unwrap_or(600);
        let (file_name, file_size) = self
            .id_cache
            .get(&file_id)
            .map(|e| (e.name, e.size))
            .unwrap_or_default();

        let info = DownloadInfo {
            url,
            file_name,
            file_size,
            pick_code: file_id.clone(),
            headers: HashMap::new(),
        };
        let cache_ttl = Duration::from_secs(duration_sec.saturating_sub(30).max(30) as u64);
        self.link_cache.insert(file_id, info.clone(), cache_ttl);
        Ok(info)
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean_name = validate_entry_name(name)?;
        let pid = self.normalize_dir_id(parent_id).await?;
        let val = self
            .api_post(
                "/userres/v1/file/create_dir",
                json!({
                    "dirName": clean_name,
                    "parentId": pid,
                    "failIfNameExist": false,
                }),
            )
            .await?;
        let id = val
            .pointer("/data/fileId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        self.clear_caches();
        Ok(id)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let dst = self.normalize_dir_id(dst_dir_id).await?;
        let mut ids = Vec::with_capacity(file_ids.len());
        for fid in file_ids {
            ids.push(self.normalize_dir_id(fid).await?);
        }
        self.api_post(
            "/userres/v1/file/move_file",
            json!({ "fileIds": ids, "parentId": dst }),
        )
        .await?;
        self.clear_caches();
        Ok(())
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let dst = self.normalize_dir_id(dst_dir_id).await?;
        let mut ids = Vec::with_capacity(file_ids.len());
        for fid in file_ids {
            ids.push(self.normalize_dir_id(fid).await?);
        }
        self.api_post(
            "/userres/v1/file/copy_file",
            json!({ "fileIds": ids, "parentId": dst }),
        )
        .await?;
        self.clear_caches();
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        for (fid, new_name) in crate::dual115::sort_rename_keys_deepest_first(renames) {
            let clean = validate_entry_name(&new_name)?;
            let resolved_id = self.normalize_dir_id(&fid).await?;
            self.api_post(
                "/userres/v1/file/rename",
                json!({ "fileId": resolved_id, "newName": clean }),
            )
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
        for fid in file_ids {
            ids.push(self.normalize_dir_id(fid).await?);
        }
        self.api_post("/userres/v1/file/recycle_file", json!({ "fileIds": ids }))
            .await?;
        self.clear_caches();
        Ok(())
    }

    async fn add_offline_download(&self, url: &str, target_dir_id: &str) -> Result<String> {
        self.offline_download(url, target_dir_id, "").await
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        let clean_name = validate_entry_name(remote_name)?;
        let pid = self.normalize_dir_id(remote_dir_id).await?;
        let file_size = tokio::fs::metadata(local_path).await?.len();

        let md5_hex = if file_size < 1024 * 1024 {
            hash_file_md5_hex(local_path, false).await?.0
        } else {
            String::new()
        };

        let mut res_obj = json!({ "fileSize": file_size as i64 });
        if !md5_hex.is_empty() {
            res_obj["md5"] = json!(md5_hex);
        }
        let tok_val = self
            .api_post(
                "/userres/v2/get_res_center_token",
                json!({
                    "capacity": 30,
                    "name": clean_name,
                    "res": res_obj,
                    "parentId": pid,
                }),
            )
            .await?;
        let tok_data: UploadTokenData =
            serde_json::from_value(tok_val.get("data").cloned().unwrap_or(Value::Null))
                .map_err(|e| HexError::Parse(format!("guangya upload token data: {e}")))?;
        if tok_data.task_id.trim().is_empty() {
            return Err(HexError::upstream("guangya upload token missing taskId"));
        }

        let gcid = calculate_gcid(local_path).await?;
        let cid = calculate_cid(local_path).await?;
        let flash_val = self
            .api_post(
                "/userres/v1/check_can_flash_upload",
                json!({
                    "taskId": tok_data.task_id,
                    "gcid": gcid,
                    "cid": cid,
                }),
            )
            .await?;
        let rapid = flash_val
            .pointer("/data/canFlashUpload")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !rapid {
            let ct = guess_mime_type(&clean_name);
            self.oss_multipart_upload(local_path, file_size, &tok_data, ct)
                .await?;
        }

        // Poll UploadInfo until merge finishes (code 147 / "文件上传中" means pending)
        for attempt in 0..8 {
            if attempt > 0 && !self.upload_poll_interval.is_zero() {
                tokio::time::sleep(self.upload_poll_interval).await;
            }
            let info_raw = self
                .post_allow_pending_upload_info(&tok_data.task_id)
                .await?;
            let code = info_raw.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = info_raw.get("msg").and_then(Value::as_str).unwrap_or("");
            if code == 147 || msg == "文件上传中" {
                continue;
            }
            check_guangya_code(&info_raw, "/userres/v1/file/get_info_by_task_id")?;
            let uploaded_file_id = info_raw
                .pointer("/data/fileId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            self.clear_caches();
            return Ok(UploadOutcome {
                rapid,
                file_name: clean_name,
                file_size: file_size as i64,
                sha1: gcid,
                remote_dir_id: pid,
                pick_code: uploaded_file_id,
            });
        }

        Err(HexError::upstream(format!(
            "guangya upload merge timed out (taskId={})",
            tok_data.task_id
        )))
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        let val = self.api_post("/assets/v1/get_assets", json!({})).await?;
        let total = val
            .pointer("/data/totalSpaceSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = val
            .pointer("/data/usedSpaceSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(SpaceInfo {
            total_bytes: total,
            used_bytes: used,
            free_bytes: total.saturating_sub(used),
        })
    }
}

impl GuangyaDriver {
    async fn post_allow_pending_upload_info(&self, task_id: &str) -> Result<Value> {
        let endpoint = "/userres/v1/file/get_info_by_task_id";
        let url = format!("{}{endpoint}", self.api_base);
        for attempt in 0..2 {
            let (tok, did) = self.ensure_token().await?;
            let has_refresh = !self.token_state().refresh_token.trim().is_empty();
            let resp = self
                .http
                .post(&url)
                .header("Accept", "application/json, text/plain, */*")
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {tok}"))
                .header("DID", &did)
                .header("DT", "4")
                .header("Origin", "https://www.guangyapan.com")
                .header("Referer", "https://www.guangyapan.com/")
                .header("User-Agent", GUANGYA_USER_AGENT)
                .header("Traceparent", generate_traceparent())
                .json(&json!({ "taskId": task_id }))
                .send()
                .await
                .map_err(|e| HexError::Network(format!("guangya upload_info: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            if status.as_u16() == 401 && attempt == 0 && has_refresh {
                self.refresh_access_token(Some(&tok)).await?;
                continue;
            }
            if !status.is_success() {
                return Err(map_guangya_http_error(status.as_u16(), &raw));
            }
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("guangya upload_info json: {e}")))?;
            let code = val.get("code").and_then(Value::as_i64).unwrap_or(0);
            if code == 401 && attempt == 0 && has_refresh {
                self.refresh_access_token(Some(&tok)).await?;
                continue;
            }
            return Ok(val);
        }
        Err(HexError::Auth(
            "guangya upload_info auth retry exhausted".into(),
        ))
    }
}

/// Generate a 32-hex device ID matching `guangyaclient.GenerateDID()`.
pub fn generate_did() -> String {
    let seed = crate::util::random_bytes::<16>();
    hex::encode(Md5::digest(seed))
}

/// Generate a W3C traceparent header matching `guangyaclient.GenerateTraceparent()`.
pub fn generate_traceparent() -> String {
    format!("00-{}-{}-01", random_hex_16(), random_hex_8())
}

/// Streaming Xunlei/Guangya CID calculation matching `guangyaclient.CalculateCID`.
/// Files `<= 60 KiB` are hashed whole; larger files sample three 20 KiB blocks at
/// `0`, `size / 3`, and `size - 0x5000`.
pub async fn calculate_cid(path: &Path) -> Result<String> {
    const SAMPLE_SIZE: u64 = 0x5000;
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; SAMPLE_SIZE as usize];

    if size <= 3 * SAMPLE_SIZE {
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        for offset in [0u64, size / 3, size - SAMPLE_SIZE] {
            file.seek(SeekFrom::Start(offset)).await?;
            file.read_exact(&mut buf).await?;
            hasher.update(&buf);
        }
    }
    Ok(hex::encode_upper(hasher.finalize()))
}

/// Streaming Xunlei/Guangya GCID calculation matching `guangyaclient.CalculateGCID`.
/// Uses O(chunk_size <= 2 MiB) bounded memory regardless of file size.
pub async fn calculate_gcid(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await?.len();
    let chunk_size: usize = if size <= 0x800_0000 {
        262_144
    } else if size <= 0x1000_0000 {
        524_288
    } else if size <= 0x2000_0000 {
        1_048_576
    } else {
        2_097_152
    };

    let mut outer = Sha1::new();
    let mut buf = vec![0u8; chunk_size];
    loop {
        let mut filled = 0usize;
        while filled < chunk_size {
            let n = file.read(&mut buf[filled..]).await?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        let chunk_digest = Sha1::digest(&buf[..filled]);
        outer.update(chunk_digest);
        if filled < chunk_size {
            break;
        }
    }
    Ok(hex::encode_upper(outer.finalize()))
}

/// Build Aliyun OSS HMAC-SHA1 signed headers matching `guangyaclient.OSSSignHeaders`.
#[allow(clippy::too_many_arguments)]
pub fn oss_sign_headers(
    method: &str,
    bucket: &str,
    key: &str,
    access_key: &str,
    secret: &str,
    security_token: &str,
    content_type: &str,
    content_md5: &str,
    sub_resources: &BTreeMap<String, String>,
    fixed_date: Option<&str>,
) -> Vec<(String, String)> {
    let date = fixed_date
        .map(str::to_owned)
        .unwrap_or_else(|| format_http_date(Utc::now()));
    let mut resource = format!("/{bucket}/{key}");
    if !sub_resources.is_empty() {
        let parts: Vec<String> = sub_resources
            .iter()
            .map(|(k, v)| {
                if v.is_empty() {
                    k.clone()
                } else {
                    format!("{k}={v}")
                }
            })
            .collect();
        resource.push('?');
        resource.push_str(&parts.join("&"));
    }
    let canonical = [
        method.to_ascii_uppercase(),
        content_md5.to_owned(),
        content_type.to_owned(),
        date.clone(),
        format!("x-oss-date:{date}"),
        format!("x-oss-security-token:{}", security_token.trim()),
        resource,
    ]
    .join("\n");

    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(canonical.as_bytes());
    let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());

    let mut headers = vec![
        (
            "Authorization".to_owned(),
            format!("OSS {access_key}:{sig}"),
        ),
        ("X-Oss-Date".to_owned(), date),
        ("X-Oss-Security-Token".to_owned(), security_token.to_owned()),
    ];
    if !content_type.is_empty() {
        headers.push(("Content-Type".to_owned(), content_type.to_owned()));
    }
    if !content_md5.is_empty() {
        headers.push(("Content-MD5".to_owned(), content_md5.to_owned()));
    }
    headers
}

fn extract_xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_tag = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let local = name.rsplit(':').next().unwrap_or(&name);
                if local == tag {
                    in_tag = true;
                }
            }
            Ok(quick_xml::events::Event::Text(e)) if in_tag => {
                let text = e.decode().unwrap_or_default().trim().to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                in_tag = false;
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

fn parse_file_list(val: &Value, parent_path: &str) -> Vec<VfsFile> {
    let mut out = Vec::new();
    if let Some(arr) = val.pointer("/data/list").and_then(Value::as_array) {
        for item in arr {
            out.push(parse_file_item(item, parent_path));
        }
    }
    out
}

fn parse_file_item(item: &Value, parent_path: &str) -> VfsFile {
    let id = json_str(item.get("fileId"));
    let parent_id = json_str(item.get("parentId"));
    let name = json_str(item.get("fileName"));
    let size = item.get("fileSize").and_then(Value::as_i64).unwrap_or(0);
    let is_dir = item.get("resType").and_then(Value::as_i64).unwrap_or(0) == 2;
    let utime = item.get("utime").and_then(Value::as_i64).unwrap_or(0);
    let ctime = item.get("ctime").and_then(Value::as_i64).unwrap_or(0);
    let md5_s = json_str(item.get("md5"));
    let gcid = json_str(item.get("gcid"));
    let thumb_url = json_str(item.get("thumbnail"));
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
        sha1: if !md5_s.is_empty() { md5_s } else { gcid },
        thumb_url,
        modified_at: unix_to_datetime(if utime > 0 { utime } else { ctime }),
    }
}

fn check_guangya_code(val: &Value, endpoint: &str) -> Result<()> {
    let code = val.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == 0 {
        return Ok(());
    }
    let msg = val.get("msg").and_then(Value::as_str).unwrap_or("");
    let lower = msg.to_ascii_lowercase();
    if code == 401 || lower.contains("token") || lower.contains("unauthorized") {
        return Err(HexError::Auth(format!(
            "guangya {endpoint}: {msg} (code={code})"
        )));
    }
    if code == 404 || lower.contains("not found") || msg.contains("不存在") {
        return Err(HexError::NotFound(format!(
            "guangya {endpoint}: {msg} (code={code})"
        )));
    }
    if code == 429 || msg.contains("频繁") {
        return Err(HexError::RateLimited(format!(
            "guangya {endpoint}: {msg} (code={code})"
        )));
    }
    Err(HexError::Upstream {
        code,
        message: format!("guangya {endpoint}: {msg}"),
    })
}

fn map_guangya_http_error(status: u16, body: &str) -> HexError {
    let trimmed = body.trim();
    match status {
        401 | 403 => HexError::Auth(format!("guangya HTTP {status}: {trimmed}")),
        404 => HexError::NotFound(format!("guangya HTTP 404: {trimmed}")),
        429 => HexError::RateLimited(format!("guangya HTTP 429: {trimmed}")),
        _ => HexError::Upstream {
            code: status as i64,
            message: format!("guangya HTTP {status}: {trimmed}"),
        },
    }
}

fn json_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn first_non_empty(vals: &[&str]) -> String {
    vals.iter()
        .find_map(|v| {
            let t = v.trim();
            (!t.is_empty()).then(|| t.to_owned())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[tokio::test]
    async fn cid_and_gcid_match_xunlei_spec_for_small_and_large_files() {
        let dir = tempfile::tempdir().unwrap();

        // Small file <= 60 KiB: CID = SHA1(whole file), GCID = SHA1(SHA1(whole file))
        let small_path = dir.path().join("small.bin");
        let small_data = b"hello guangyapan world!";
        tokio::fs::write(&small_path, small_data).await.unwrap();
        let cid = calculate_cid(&small_path).await.unwrap();
        let expected_cid = hex::encode_upper(Sha1::digest(small_data));
        assert_eq!(cid, expected_cid);
        let gcid = calculate_gcid(&small_path).await.unwrap();
        let expected_gcid = hex::encode_upper(Sha1::digest(Sha1::digest(small_data)));
        assert_eq!(gcid, expected_gcid);

        // Larger file > 60 KiB (100 KiB): CID samples 0, size/3, size-0x5000 (each 0x5000 bytes)
        let big_path = dir.path().join("big.bin");
        let big_size = 100 * 1024usize;
        let big_data: Vec<u8> = (0..big_size).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&big_path, &big_data).await.unwrap();
        let cid_big = calculate_cid(&big_path).await.unwrap();
        let mut h = Sha1::new();
        h.update(&big_data[0..0x5000]);
        let mid = big_size / 3;
        h.update(&big_data[mid..mid + 0x5000]);
        h.update(&big_data[big_size - 0x5000..big_size]);
        assert_eq!(cid_big, hex::encode_upper(h.finalize()));
    }

    #[test]
    fn oss_signature_is_deterministic_and_sorted() {
        let sub = BTreeMap::from([
            ("uploadId".to_owned(), "UP123".to_owned()),
            ("partNumber".to_owned(), "1".to_owned()),
        ]);
        let headers = oss_sign_headers(
            "PUT",
            "my-bucket",
            "dir/file.mkv",
            "AKID",
            "SECRETKEY",
            "STSTOKEN",
            "video/x-matroska",
            "1B2M2Y8AsgTpgAmY7PhCfg==",
            &sub,
            Some("Sat, 26 Dec 2026 00:00:00 GMT"),
        );
        let auth = headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.as_str())
            .unwrap();
        let expected_canonical = concat!(
            "PUT\n",
            "1B2M2Y8AsgTpgAmY7PhCfg==\n",
            "video/x-matroska\n",
            "Sat, 26 Dec 2026 00:00:00 GMT\n",
            "x-oss-date:Sat, 26 Dec 2026 00:00:00 GMT\n",
            "x-oss-security-token:STSTOKEN\n",
            "/my-bucket/dir/file.mkv?partNumber=1&uploadId=UP123"
        );
        let mut mac = HmacSha1::new_from_slice(b"SECRETKEY").unwrap();
        mac.update(expected_canonical.as_bytes());
        let expected_sig =
            base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        assert_eq!(auth, format!("OSS AKID:{expected_sig}"));
    }

    #[tokio::test]
    async fn handles_401_refresh_pagination_link_cache_and_streaming_oss_upload() {
        let list_calls = Arc::new(AtomicUsize::new(0));
        let dl_calls = Arc::new(AtomicUsize::new(0));
        let upload_info_calls = Arc::new(AtomicUsize::new(0));
        let oss_part_bytes = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let lc = list_calls.clone();
        let dc = dl_calls.clone();
        let uic = upload_info_calls.clone();
        let opb = oss_part_bytes.clone();

        // Bind a mock server whose own URL is used as api_base, account_base, and OSS endpoint
        let server_url_slot: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
        let url_for_handler = server_url_slot.clone();

        let server = MockServer::start(move |req| match req.path.as_str() {
            "/v1/auth/token" => MockResponse::json(
                200,
                json!({
                    "access_token": "fresh_token",
                    "refresh_token": "rotated_rt",
                    "expires_in": 7200
                }),
            ),
            "/assets/v1/get_assets" => {
                if req.headers.get("authorization").map(String::as_str) != Some("Bearer fresh_token")
                {
                    return MockResponse::json(401, json!({ "error": "unauthorized" }));
                }
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": { "totalSpaceSize": 1000000, "usedSpaceSize": 250000 }
                    }),
                )
            }
            "/userres/v1/file/get_file_list" => {
                lc.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let page = body.get("page").and_then(Value::as_u64).unwrap_or(0);
                if page == 0 {
                    MockResponse::json(
                        200,
                        json!({
                            "code": 0,
                            "data": {
                                "total": 1,
                                "list": [{
                                    "fileId": "f1",
                                    "parentId": "",
                                    "fileName": "movie.mkv",
                                    "fileSize": 4096,
                                    "resType": 1,
                                    "md5": "abc",
                                    "utime": 1700000000
                                }]
                            }
                        }),
                    )
                } else {
                    MockResponse::json(200, json!({ "code": 0, "data": { "total": 1, "list": [] } }))
                }
            }
            "/userres/v1/get_res_download_url" => {
                dc.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "signedURL": "https://cdn.guangyapan.com/file/f1?sig=1",
                            "urlDuration": 600
                        }
                    }),
                )
            }
            "/userres/v2/get_res_center_token" => {
                let ep = url_for_handler.read().unwrap().clone();
                MockResponse::json(
                    200,
                    json!({
                        "code": 0,
                        "data": {
                            "taskId": "task-99",
                            "creds": {
                                "accessKeyID": "AK",
                                "secretAccessKey": "SK",
                                "sessionToken": "STS"
                            },
                            "fullEndPoint": ep,
                            "bucketName": "bkt",
                            "objectPath": "obj/demo.bin"
                        }
                    }),
                )
            }
            "/userres/v1/check_can_flash_upload" => {
                MockResponse::json(200, json!({ "code": 0, "data": { "canFlashUpload": false } }))
            }
            p if p.starts_with("/obj/demo.bin?uploads") => MockResponse::text(
                200,
                "application/xml",
                "<InitiateMultipartUploadResult><UploadId>UID-1</UploadId></InitiateMultipartUploadResult>",
            ),
            p if p.starts_with("/obj/demo.bin?partNumber=1") => {
                opb.lock().unwrap().extend_from_slice(&req.body);
                MockResponse::text(200, "text/plain", "").with_header("ETag", "\"etag-part-1\"")
            }
            p if p.starts_with("/obj/demo.bin?uploadId=UID-1") => MockResponse::text(
                200,
                "application/xml",
                "<CompleteMultipartUploadResult><ETag>\"etag-final\"</ETag></CompleteMultipartUploadResult>",
            ),
            "/userres/v1/file/get_info_by_task_id" => {
                let n = uic.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    MockResponse::json(200, json!({ "code": 147, "msg": "文件上传中" }))
                } else {
                    MockResponse::json(
                        200,
                        json!({ "code": 0, "data": { "fileId": "uploaded-f99", "fileName": "demo.bin" } }),
                    )
                }
            }
            _ => MockResponse::json(404, json!({ "code": 404, "msg": "not found" })),
        })
        .await;
        *server_url_slot.write().unwrap() = server.base_url.clone();

        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("guangya-state.json");
        let saved_rt = Arc::new(RwLock::new(String::new()));
        let saved_rt_cb = saved_rt.clone();

        let drv = GuangyaDriver::new_with_config(GuangyaConfig {
            id: "gy1".into(),
            name: "gy1".into(),
            api_base: server.base_url.clone(),
            account_base: server.base_url.clone(),
            access_token: "expired_token".into(),
            refresh_token: "initial_rt".into(),
            state_path: Some(state_file.clone()),
            on_token_refresh: Some(Arc::new(move |st| {
                *saved_rt_cb.write().unwrap() = st.refresh_token.clone();
            })),
            upload_poll_interval: Duration::from_millis(1),
            ..Default::default()
        });

        // 1. 401 triggers refresh + callback + disk persistence + space_info
        let sp = drv.space_info().await.unwrap();
        assert_eq!(sp.total_bytes, 1_000_000);
        assert_eq!(sp.used_bytes, 250_000);
        assert_eq!(sp.free_bytes, 750_000);
        assert_eq!(*saved_rt.read().unwrap(), "rotated_rt");
        assert!(state_file.exists());

        // 2. List & direct link cache
        let files = drv.list_dir("").await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "movie.mkv");
        let d1 = drv.resolve_download("f1", "").await.unwrap();
        let d2 = drv.resolve_download("f1", "").await.unwrap();
        assert_eq!(d1.url, d2.url);
        assert_eq!(dl_calls.load(Ordering::SeqCst), 1);

        // 3. Streaming OSS multipart upload + UploadInfo retry on code 147
        let local_file = tmp.path().join("demo.bin");
        let payload = b"streaming-guangya-oss-payload-0123456789";
        tokio::fs::write(&local_file, payload).await.unwrap();
        let out = drv.upload_file(&local_file, "", "demo.bin").await.unwrap();
        assert!(!out.rapid);
        assert_eq!(out.pick_code.as_deref(), Some("uploaded-f99"));
        assert_eq!(oss_part_bytes.lock().unwrap().as_slice(), payload);
        assert_eq!(upload_info_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn device_oauth_qr_flow_and_offline_tasks() {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let pc = poll_count.clone();

        let server = MockServer::start(move |req| match req.path.as_str() {
            "/v1/auth/device/code" => MockResponse::json(
                200,
                json!({
                    "device_code": "dev-code-1",
                    "user_code": "ABCD-1234",
                    "expires_in": 300,
                    "interval": 5,
                    "verification_uri_complete": "https://www.guangyapan.com/verify?code=ABCD-1234"
                }),
            ),
            "/v1/auth/token" => {
                let n = pc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    MockResponse::json(400, json!({ "error": "authorization_pending" }))
                } else {
                    MockResponse::json(
                        200,
                        json!({
                            "access_token": "qr-at",
                            "refresh_token": "qr-rt",
                            "expires_in": 3600
                        }),
                    )
                }
            }
            "/v1/user/me" => MockResponse::json(200, json!({ "sub": "u1", "name": "GuangyaUser" })),
            "/cloudcollection/v1/create_task" => {
                MockResponse::json(200, json!({ "code": 0, "data": { "taskId": "off-1" } }))
            }
            "/cloudcollection/v1/list_task" => MockResponse::json(
                200,
                json!({
                    "code": 0,
                    "data": {
                        "total": 1,
                        "list": [{
                            "taskId": "off-1",
                            "fileName": "linux.iso",
                            "status": 4,
                            "totalSize": 1024
                        }]
                    }
                }),
            ),
            _ => MockResponse::json(404, json!({ "code": 404 })),
        })
        .await;

        let drv = GuangyaDriver::new_with_config(GuangyaConfig {
            id: "gy-qr".into(),
            name: "gy-qr".into(),
            api_base: server.base_url.clone(),
            account_base: server.base_url.clone(),
            ..Default::default()
        });

        let dc = drv.start_device_auth(None).await.unwrap();
        assert_eq!(dc.device_code, "dev-code-1");
        assert!(matches!(
            drv.poll_device_auth(&dc.device_code).await.unwrap(),
            GuangyaDeviceAuthPoll::Pending { .. }
        ));
        match drv.poll_device_auth(&dc.device_code).await.unwrap() {
            GuangyaDeviceAuthPoll::Completed {
                tokens,
                account_name,
            } => {
                assert_eq!(tokens.access_token, "qr-at");
                assert_eq!(tokens.refresh_token, "qr-rt");
                assert_eq!(account_name, "GuangyaUser");
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        let tid = drv
            .add_offline_download("magnet:?xt=urn:btih:abc", "")
            .await
            .unwrap();
        assert_eq!(tid, "off-1");
        let tid2 = drv
            .offline_download("magnet:?xt=urn:btih:abc", "", "CustomName.mkv")
            .await
            .unwrap();
        assert_eq!(tid2, "off-1");
        let (total, tasks) = drv.list_offline_tasks(None, 20).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(tasks[0].file_name, "linux.iso");

        // Auth flow constants + auth_url parity
        assert_eq!(GUANGYA_AUTH_FLOW_ID, "device_oauth");
        assert_eq!(GUANGYA_AUTH_FLOW_KIND, "qrcode");
        let start_json = dc.to_auth_start_json("gy_s1");
        assert_eq!(start_json["flow_id"], "device_oauth");
        assert_eq!(start_json["flow_kind"], "qrcode");
        assert_eq!(start_json["qrcode_url"], dc.auth_url());
        assert_eq!(start_json["auth_url"], dc.auth_url());
        assert!(!start_json["auth_url"].as_str().unwrap().is_empty());
    }

    #[test]
    fn guangya_config_reads_extra_access_token_and_unwraps_params() {
        let inst: PluginInstanceConfig = serde_json::from_value(json!({
            "id": "gy-1",
            "type": "guangyapan",
            "name": "MyGY",
            "extra": {
                "access_token": "gy-extra-at",
                "refresh_token": "gy-extra-rt",
                "device_id": "did-123456"
            }
        }))
        .unwrap();
        let cfg = GuangyaConfig::from_plugin_instance(&inst, None);
        assert_eq!(cfg.access_token, "gy-extra-at");
        assert_eq!(cfg.refresh_token, "gy-extra-rt");
        assert_eq!(cfg.device_id, "did-123456");

        let wrapped = json!({
            "params": {
                "device_id": "did-wrapped",
                "account_base": "https://acct.example.com"
            }
        });
        let auth_cfg = GuangyaConfig::from_auth_start_params(&wrapped, None);
        assert_eq!(auth_cfg.device_id, "did-wrapped");
        assert_eq!(auth_cfg.account_base, "https://acct.example.com");
    }
}
