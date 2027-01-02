use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, PluginInstanceConfig, Result, SpaceInfo, StorageDriver,
    UploadOutcome, VfsFile, VfsKind, normalize_cloud_path,
};
use hmac::{Hmac, Mac};
use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use tokio::io::AsyncReadExt;

use crate::util::{
    TtlMap, apply_optional_proxy, build_http_client_with_proxy, extra_map_json, format_http_date,
    json_param_bool, json_param_str, load_json_state_migrating, parse_flexible_datetime,
    query_escape, random_u64_below, random_uuid_v4, resolve_driver_state_paths,
    resolve_plugin_access_token, resolve_plugin_proxy_url, resolve_plugin_root_path,
    save_json_state, stream_file_range_body, unwrap_auth_params, validate_entry_name,
};

pub const CLOUD189_AUTH_FLOW_ID: &str = "qrcode";
pub const CLOUD189_AUTH_FLOW_KIND: &str = "qrcode";

pub const CLOUD189_APP_ID: &str = "9317140619";
pub const CLOUD189_CLIENT_TYPE: &str = "10020";
pub const CLOUD189_QR_CLIENT_TYPE: &str = "1";
pub const CLOUD189_VERSION: &str = "7.2.4.0";
pub const CLOUD189_PC: &str = "TELEPC";
pub const CLOUD189_CHANNEL_ID: &str = "web_cloud.189.cn";
pub const CLOUD189_RETURN_URL: &str = "https://m.cloud.189.cn/zhuanti/2020/loginErrorPc/index.html";

pub const DEFAULT_CLOUD189_WEB_URL: &str = "https://cloud.189.cn";
pub const DEFAULT_CLOUD189_AUTH_URL: &str = "https://open.e.189.cn";
pub const DEFAULT_CLOUD189_API_URL: &str = "https://api.cloud.189.cn";
pub const DEFAULT_CLOUD189_UPLOAD_URL: &str = "https://upload.cloud.189.cn";

const CLOUD189_ENTRY_CACHE_TTL: Duration = Duration::from_secs(120);

type HmacSha1 = Hmac<Sha1>;

pub type Cloud189TokenCallback = Arc<dyn Fn(&Cloud189TokenState) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cloud189DriveType {
    #[default]
    Personal,
    Family,
}

impl Cloud189DriveType {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("family") {
            Self::Family
        } else {
            Self::Personal
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cloud189TokenState {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Clone)]
pub struct Cloud189Config {
    pub id: String,
    pub name: String,
    pub access_token: String,
    pub refresh_token: String,
    pub legacy_cookie: String,
    pub drive_type: Cloud189DriveType,
    pub family_id: String,
    pub root_path: String,
    pub root_folder_id: String,
    pub stream_mode: String,
    pub insecure_tls: bool,
    pub proxy_url: String,
    pub state_dir: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub on_token_refresh: Option<Cloud189TokenCallback>,
    pub web_url: String,
    pub auth_url: String,
    pub api_url: String,
    pub upload_url: String,
    pub batch_poll_interval: Duration,
}

impl Default for Cloud189Config {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            access_token: String::new(),
            refresh_token: String::new(),
            legacy_cookie: String::new(),
            drive_type: Cloud189DriveType::Personal,
            family_id: String::new(),
            root_path: "/".to_owned(),
            root_folder_id: String::new(),
            stream_mode: "redirect".to_owned(),
            insecure_tls: false,
            proxy_url: String::new(),
            state_dir: None,
            state_path: None,
            on_token_refresh: None,
            web_url: DEFAULT_CLOUD189_WEB_URL.to_owned(),
            auth_url: DEFAULT_CLOUD189_AUTH_URL.to_owned(),
            api_url: DEFAULT_CLOUD189_API_URL.to_owned(),
            upload_url: DEFAULT_CLOUD189_UPLOAD_URL.to_owned(),
            batch_poll_interval: Duration::from_millis(300),
        }
    }
}

impl Cloud189Config {
    /// Build a `Cloud189Config` from a `PluginInstanceConfig` with full Go parity:
    /// reads `extra.access_token` first (falling back to `inst.token` / `extra.token`),
    /// distinguishing PC OAuth tokens from legacy web cookies.
    pub fn from_plugin_instance(inst: &PluginInstanceConfig, state_dir: Option<PathBuf>) -> Self {
        let extra = extra_map_json(inst);
        let name = if inst.name.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            inst.name.trim().to_owned()
        };
        let raw_token = resolve_plugin_access_token(inst, &extra);
        let cookie_extra = json_param_str(&extra, "cookie");
        let looks_like_cookie = (raw_token.contains('=') && raw_token.contains(';'))
            || raw_token.contains("COOKIE_LOGIN_USER=");
        let (access_token, legacy_cookie) = if looks_like_cookie {
            (String::new(), raw_token)
        } else {
            (raw_token, cookie_extra)
        };
        let mut cfg = Self {
            id: inst.id.trim().to_owned(),
            name,
            access_token,
            refresh_token: json_param_str(&extra, "refresh_token"),
            legacy_cookie,
            drive_type: Cloud189DriveType::parse(&json_param_str(&extra, "drive_type")),
            family_id: json_param_str(&extra, "family_id"),
            root_path: resolve_plugin_root_path(inst, &extra),
            root_folder_id: json_param_str(&extra, "root_folder_id"),
            stream_mode: inst.stream_mode.clone(),
            insecure_tls: inst.insecure_tls || json_param_bool(&extra, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(&extra),
            state_dir,
            ..Default::default()
        };
        if !inst.base_url.trim().is_empty() {
            cfg.web_url = inst.base_url.trim().to_owned();
        }
        cfg
    }

    /// Build a `Cloud189Config` for starting PC QR login, unwrapping `{ "params": { ... } }`.
    pub fn from_auth_start_params(raw: &Value, state_dir: Option<PathBuf>) -> Self {
        let p = unwrap_auth_params(raw);
        let mut cfg = Self {
            insecure_tls: json_param_bool(p, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(p),
            state_dir,
            ..Default::default()
        };
        let web = json_param_str(p, "web_url");
        if !web.is_empty() {
            cfg.web_url = web;
        }
        let auth = json_param_str(p, "auth_url");
        if !auth.is_empty() {
            cfg.auth_url = auth;
        }
        let api = json_param_str(p, "api_url");
        if !api.is_empty() {
            cfg.api_url = api;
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

#[derive(Debug, Clone, Default, Deserialize)]
struct UserSessionResp {
    #[serde(default)]
    login_name: String,
    #[serde(rename = "sessionKey", default)]
    session_key: String,
    #[serde(rename = "sessionSecret", default)]
    session_secret: String,
    #[serde(rename = "familySessionKey", default)]
    family_session_key: String,
    #[serde(rename = "familySessionSecret", default)]
    family_session_secret: String,
}

/// Session handle for Cloud189 PC App QR login flow.
#[derive(Clone)]
pub struct Cloud189QrSession {
    client: reqwest::Client,
    pub uuid: String,
    pub encode_uuid: String,
    pub encry_uuid: String,
    pub lt: String,
    pub req_id: String,
    pub referer: String,
    pub param_id: String,
    pub user_finger: String,
    pub expires_at: DateTime<Utc>,
}

impl Cloud189QrSession {
    /// Return the QR code text payload to be rendered by the frontend QR encoder.
    /// Matches Go `drivers/cloud189/main.go`: MUST be the bare `uuid` (NOT an `image.do` URL),
    /// because the Cloud189 App scans the raw UUID string directly.
    pub fn qr_code_url(&self) -> &str {
        &self.uuid
    }

    /// Serialize to Go `vfsplugin.AuthStartResponse`-compatible JSON payload (`qrcode_url` = bare `uuid`).
    pub fn to_auth_start_json(&self, session_id: &str) -> Value {
        json!({
            "session_id": session_id,
            "status": "pending",
            "uuid": self.uuid,
            "encode_uuid": self.encode_uuid,
            "encry_uuid": self.encry_uuid,
            "qrcode_url": self.uuid,
            "message": "请使用天翼云盘 App 扫描二维码确认登录",
            "expires_at": self.expires_at.to_rfc3339(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Cloud189QrPoll {
    Pending {
        message: String,
    },
    Scanned {
        message: String,
    },
    Expired {
        message: String,
    },
    Completed {
        access_token: String,
        refresh_token: String,
        account_name: String,
    },
    Failed {
        status_code: i64,
        message: String,
    },
}

impl Cloud189QrPoll {
    /// Serialize to Go `drivers/cloud189/main.go:PollAuthFlow`-compatible JSON payload.
    pub fn to_auth_status_json(&self, session_id: &str) -> Value {
        match self {
            Self::Pending { message } => json!({
                "session_id": session_id,
                "status": "pending",
                "message": message,
            }),
            Self::Scanned { message } => json!({
                "session_id": session_id,
                "status": "scanned",
                "message": message,
            }),
            Self::Expired { message } => json!({
                "session_id": session_id,
                "status": "expired",
                "message": message,
            }),
            Self::Failed {
                status_code,
                message,
            } => json!({
                "session_id": session_id,
                "status": "failed",
                "status_code": status_code,
                "message": message,
            }),
            Self::Completed {
                access_token,
                refresh_token,
                account_name,
            } => {
                let res = json!({
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "account_name": account_name,
                });
                json!({
                    "session_id": session_id,
                    "status": "completed",
                    "message": "天翼云盘扫码登录成功",
                    "result": res,
                    "data": res,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cloud189FamilyInfo {
    pub family_id: String,
    pub remark_name: String,
    pub user_role: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cloud189AccountInfo {
    pub login_name: String,
    pub drive_type: String,
    pub family_id: String,
    pub total_size: u64,
    pub used_size: u64,
    pub personal_total_size: u64,
    pub personal_used_size: u64,
    pub family_total_size: u64,
    pub family_used_size: u64,
    pub families: Vec<Cloud189FamilyInfo>,
}

/// 天翼云盘 (Cloud189) PC-protocol driver with HMAC-SHA1 signing, AES-128-ECB encrypted upload,
/// Personal/Family dual modes, batch task polling, and PC QR login.
pub struct Cloud189Driver {
    name: String,
    web_url: String,
    auth_url: String,
    api_url: String,
    upload_url: String,
    root_path: String,
    root_folder_id: String,
    drive_type: Cloud189DriveType,
    stream_mode: String,
    insecure_tls: bool,
    proxy_url: String,
    state_path: Option<PathBuf>,
    on_token_refresh: Option<Cloud189TokenCallback>,
    batch_poll_interval: Duration,
    legacy_cookie: String,

    http: reqwest::Client,
    upload_http: reqwest::Client,
    no_redirect_http: reqwest::Client,

    tokens: RwLock<Cloud189TokenState>,
    session: RwLock<Option<UserSessionResp>>,
    family_id: RwLock<String>,
    refresh_lock: tokio::sync::Mutex<()>,
    family_lock: tokio::sync::Mutex<()>,

    effective_root: RwLock<Option<String>>,
    path_cache: TtlMap<String, VfsFile>,
    id_cache: TtlMap<String, VfsFile>,
}

impl Cloud189Driver {
    /// Backward-compatible constructor.
    /// Accepts either a PC OAuth `access_token` (standard Go migration) or a legacy web cookie.
    pub fn new(name: impl Into<String>, token_or_cookie: impl Into<String>) -> Self {
        let name_str = name.into();
        let cred = token_or_cookie.into();
        let trimmed = cred.trim();
        let looks_like_cookie = (trimmed.contains('=') && trimmed.contains(';'))
            || trimmed.contains("COOKIE_LOGIN_USER=");
        let mut cfg = Cloud189Config {
            id: name_str.clone(),
            name: name_str,
            ..Default::default()
        };
        if looks_like_cookie {
            cfg.legacy_cookie = trimmed.to_owned();
        } else {
            cfg.access_token = trimmed.to_owned();
        }
        Self::new_with_config(cfg)
    }

    pub fn new_with_config(cfg: Cloud189Config) -> Self {
        let web_url = if cfg.web_url.trim().is_empty() {
            DEFAULT_CLOUD189_WEB_URL.to_owned()
        } else {
            cfg.web_url.trim().trim_end_matches('/').to_owned()
        };
        let auth_url = if cfg.auth_url.trim().is_empty() {
            DEFAULT_CLOUD189_AUTH_URL.to_owned()
        } else {
            cfg.auth_url.trim().trim_end_matches('/').to_owned()
        };
        let api_url = if cfg.api_url.trim().is_empty() {
            DEFAULT_CLOUD189_API_URL.to_owned()
        } else {
            cfg.api_url.trim().trim_end_matches('/').to_owned()
        };
        let upload_url = if cfg.upload_url.trim().is_empty() {
            DEFAULT_CLOUD189_UPLOAD_URL.to_owned()
        } else {
            cfg.upload_url.trim().trim_end_matches('/').to_owned()
        };

        let mut tokens = Cloud189TokenState {
            access_token: cfg.access_token.trim().to_owned(),
            refresh_token: cfg.refresh_token.trim().to_owned(),
        };

        let key = if !cfg.id.trim().is_empty() {
            cfg.id.trim()
        } else if !cfg.name.trim().is_empty() {
            cfg.name.trim()
        } else if !tokens.refresh_token.is_empty() {
            tokens.refresh_token.as_str()
        } else {
            tokens.access_token.as_str()
        };
        let state_paths =
            resolve_driver_state_paths(cfg.state_path, cfg.state_dir, "cloud189", key);
        let state_path = state_paths.as_ref().map(|p| p.primary.clone());

        if let Some(ref sp) = state_paths
            && let Some(saved) = load_json_state_migrating::<Cloud189TokenState>(sp)
        {
            if tokens.refresh_token.is_empty() && !saved.refresh_token.is_empty() {
                tokens.refresh_token = saved.refresh_token;
            }
            if tokens.access_token.is_empty() && !saved.access_token.is_empty() {
                tokens.access_token = saved.access_token;
            }
        }

        let stream_mode = if cfg.stream_mode.trim().eq_ignore_ascii_case("proxy") {
            "proxy".to_owned()
        } else {
            "redirect".to_owned()
        };

        let proxy_url = cfg.proxy_url.trim().to_owned();
        let http = build_http_client_with_proxy(
            Some(Duration::from_secs(60)),
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(proxy_url.as_str()),
        );
        let upload_http = build_http_client_with_proxy(
            None,
            cfg.insecure_tls,
            reqwest::redirect::Policy::limited(10),
            Some(proxy_url.as_str()),
        );
        let no_redirect_http = build_http_client_with_proxy(
            Some(Duration::from_secs(30)),
            cfg.insecure_tls,
            reqwest::redirect::Policy::none(),
            Some(proxy_url.as_str()),
        );

        Self {
            name: cfg.name,
            web_url,
            auth_url,
            api_url,
            upload_url,
            root_path: normalize_cloud_path(&cfg.root_path),
            root_folder_id: cfg.root_folder_id.trim().to_owned(),
            drive_type: cfg.drive_type,
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            proxy_url,
            state_path,
            on_token_refresh: cfg.on_token_refresh,
            batch_poll_interval: cfg.batch_poll_interval,
            legacy_cookie: cfg.legacy_cookie,
            http,
            upload_http,
            no_redirect_http,
            tokens: RwLock::new(tokens),
            session: RwLock::new(None),
            family_id: RwLock::new(cfg.family_id.trim().to_owned()),
            refresh_lock: tokio::sync::Mutex::new(()),
            family_lock: tokio::sync::Mutex::new(()),
            effective_root: RwLock::new(None),
            path_cache: TtlMap::new(4096),
            id_cache: TtlMap::new(4096),
        }
    }

    pub fn with_refresh_token(self, refresh_token: impl Into<String>) -> Self {
        if let Ok(mut w) = self.tokens.write() {
            w.refresh_token = refresh_token.into().trim().to_owned();
        }
        self
    }

    pub fn with_drive_type(mut self, drive_type: Cloud189DriveType) -> Self {
        self.drive_type = drive_type;
        self
    }

    pub fn with_family_id(self, family_id: impl Into<String>) -> Self {
        if let Ok(mut w) = self.family_id.write() {
            *w = family_id.into().trim().to_owned();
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

    pub fn with_token_callback(mut self, cb: Cloud189TokenCallback) -> Self {
        self.on_token_refresh = Some(cb);
        self
    }

    pub fn is_family(&self) -> bool {
        self.drive_type == Cloud189DriveType::Family
    }

    pub fn stream_mode(&self) -> &str {
        &self.stream_mode
    }

    pub fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    pub fn token_state(&self) -> Cloud189TokenState {
        self.tokens.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn persist_tokens(&self, st: &Cloud189TokenState) {
        if let Some(ref sp) = self.state_path {
            save_json_state(sp, st);
        }
        if let Some(ref cb) = self.on_token_refresh {
            cb(st);
        }
    }

    fn is_legacy_cookie_only(&self) -> bool {
        let tok = self.token_state();
        tok.access_token.is_empty()
            && tok.refresh_token.is_empty()
            && !self.legacy_cookie.is_empty()
    }

    async fn ensure_session(&self) -> Result<()> {
        if let Ok(g) = self.session.read()
            && let Some(ref s) = *g
            && (!s.session_key.is_empty() || !s.family_session_key.is_empty())
        {
            return Ok(());
        }
        self.refresh_session("").await
    }

    async fn refresh_session(&self, failed_session_key: &str) -> Result<()> {
        let _guard = self.refresh_lock.lock().await;
        if let Ok(g) = self.session.read()
            && let Some(ref s) = *g
            && (!s.session_key.is_empty() || !s.family_session_key.is_empty())
            && (failed_session_key.is_empty()
                || (s.session_key != failed_session_key
                    && s.family_session_key != failed_session_key))
        {
            return Ok(());
        }

        let cur = self.token_state();
        let (sess, new_access, new_refresh) = self
            .fetch_session(cur.access_token.clone(), cur.refresh_token.clone(), 0)
            .await?;

        if let Ok(mut w) = self.session.write() {
            *w = Some(sess);
        }
        let mut changed = false;
        let updated = {
            let mut w = self
                .tokens
                .write()
                .map_err(|_| HexError::Other("cloud189 token lock poisoned".into()))?;
            if !new_access.is_empty() && new_access != w.access_token {
                w.access_token = new_access;
                changed = true;
            }
            if !new_refresh.is_empty() && new_refresh != w.refresh_token {
                w.refresh_token = new_refresh;
                changed = true;
            }
            w.clone()
        };
        if changed {
            self.persist_tokens(&updated);
        }
        Ok(())
    }

    async fn fetch_session(
        &self,
        mut access_tok: String,
        mut refresh_tok: String,
        depth: u8,
    ) -> Result<(UserSessionResp, String, String)> {
        let mut cur_depth = depth;
        loop {
            if cur_depth > 2 {
                return Err(HexError::Auth(
                    "cloud189 session refresh retry limit exceeded".into(),
                ));
            }
            if access_tok.trim().is_empty() {
                let (na, nr) = self.fetch_refreshed_access_token(&refresh_tok).await?;
                access_tok = na;
                if !nr.is_empty() {
                    refresh_tok = nr;
                }
            }
            let mut params = client_suffix();
            params.insert("returnType".into(), "JSON".into());
            params.insert("appId".into(), CLOUD189_APP_ID.into());
            params.insert("accessToken".into(), access_tok.clone());
            let req_url =
                append_query_params(&format!("{}/getSessionForPC.action", self.api_url), &params)?;

            let resp = self
                .http
                .get(&req_url)
                .header("Accept", "application/json;charset=UTF-8")
                .header("Referer", &self.web_url)
                .header("X-Request-ID", random_uuid_v4())
                .send()
                .await
                .map_err(|e| HexError::Network(format!("cloud189 getSessionForPC: {e}")))?;
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;

            if let Some(err_info) = parse_189_error(&raw) {
                if err_info.raw_code == "UserInvalidOpenToken"
                    || raw.contains("UserInvalidOpenToken")
                {
                    let (na, nr) = self.fetch_refreshed_access_token(&refresh_tok).await?;
                    access_tok = na;
                    if !nr.is_empty() {
                        refresh_tok = nr;
                    }
                    cur_depth += 1;
                    continue;
                }
                return Err(HexError::Auth(format!(
                    "cloud189 getSessionForPC failed: {}",
                    err_info.message
                )));
            }

            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("cloud189 session parse: {e}")))?;
            let sess = UserSessionResp {
                login_name: json_str(val.get("loginName")),
                session_key: json_str(val.get("sessionKey")),
                session_secret: json_str(val.get("sessionSecret")),
                family_session_key: json_str(val.get("familySessionKey")),
                family_session_secret: json_str(val.get("familySessionSecret")),
            };
            if sess.session_key.is_empty() && sess.family_session_key.is_empty() {
                return Err(HexError::Auth("cloud189 returned empty sessionKey".into()));
            }
            return Ok((sess, access_tok, refresh_tok));
        }
    }

    async fn fetch_refreshed_access_token(&self, refresh_tok: &str) -> Result<(String, String)> {
        if refresh_tok.trim().is_empty() {
            return Err(HexError::Auth(
                "cloud189 missing refresh_token; please scan QR code to login".into(),
            ));
        }
        let resp = self
            .http
            .post(format!("{}/api/oauth2/refreshToken.do", self.auth_url))
            .header("Accept", "application/json;charset=UTF-8")
            .form(&[
                ("clientId", CLOUD189_APP_ID),
                ("refreshToken", refresh_tok),
                ("grantType", "refresh_token"),
                ("format", "json"),
            ])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 refreshToken.do: {e}")))?;
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| HexError::Auth(format!("cloud189 refreshToken parse: {e}")))?;
        let result_code = val.get("result").and_then(Value::as_i64).unwrap_or(0);
        let access = json_str(val.get("accessToken"));
        let refresh = json_str(val.get("refreshToken"));
        if result_code != 0 || access.is_empty() {
            let msg = json_str(val.get("msg"));
            return Err(HexError::Auth(format!(
                "cloud189 refreshToken failed (result={result_code}): {msg}"
            )));
        }
        Ok((access, refresh))
    }

    /// Start Cloud189 PC App QR code login flow (`unifyLoginForPC.action` -> `appConf.do` -> `getUUID.do`).
    pub async fn start_qr_login(&self) -> Result<Cloud189QrSession> {
        let client = apply_optional_proxy(
            reqwest::Client::builder()
                .cookie_store(true)
                .danger_accept_invalid_certs(self.insecure_tls)
                .timeout(Duration::from_secs(20)),
            Some(self.proxy_url.as_str()),
        )
        .build()
        .map_err(|e| HexError::Network(e.to_string()))?;

        let user_finger = (random_u64_below(9_000_000_000) + 1_000_000_000).to_string();
        let init_params = BTreeMap::from([
            ("appId".to_owned(), CLOUD189_APP_ID.to_owned()),
            ("clientType".to_owned(), CLOUD189_CLIENT_TYPE.to_owned()),
            ("returnURL".to_owned(), CLOUD189_RETURN_URL.to_owned()),
            (
                "timeStamp".to_owned(),
                Utc::now().timestamp_millis().to_string(),
            ),
        ]);
        let init_url = append_query_params(
            &format!("{}/api/portal/unifyLoginForPC.action", self.web_url),
            &init_params,
        )?;
        let resp = client
            .get(&init_url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36",
            )
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 unifyLoginForPC: {e}")))?;
        let final_url = resp.url().clone();
        let body = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;

        let (lt, req_id, referer, param_id) =
            extract_189_login_base(&client, &self.auth_url, &final_url, &body, &user_finger)
                .await?;

        let qr_resp = client
            .post(format!("{}/api/logbox/oauth2/getUUID.do", self.auth_url))
            .header("REQID", &req_id)
            .header("lt", &lt)
            .header("user-finger", &user_finger)
            .header("Referer", &referer)
            .form(&[("appId", CLOUD189_APP_ID)])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 getUUID.do: {e}")))?;
        let qr_val: Value = qr_resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("cloud189 getUUID parse: {e}")))?;
        let uuid = json_str(qr_val.get("uuid"));
        let encode_uuid = json_str(qr_val.get("encodeuuid"));
        let encry_uuid = json_str(qr_val.get("encryuuid"));
        if uuid.is_empty() {
            return Err(HexError::upstream("cloud189 getUUID returned empty uuid"));
        }

        Ok(Cloud189QrSession {
            client,
            uuid,
            encode_uuid,
            encry_uuid,
            lt,
            req_id,
            referer,
            param_id,
            user_finger,
            expires_at: Utc::now() + chrono::Duration::minutes(5),
        })
    }

    /// Poll Cloud189 PC QR login status (`qrcodeLoginState.do` -> `getSessionForPC.action`).
    pub async fn poll_qr_login(&self, session: &Cloud189QrSession) -> Result<Cloud189QrPoll> {
        if Utc::now() > session.expires_at {
            return Ok(Cloud189QrPoll::Expired {
                message: "二维码已过期，请重新获取".into(),
            });
        }
        let now = Utc::now();
        let date_str = format_189_date(now);
        let ts = now.timestamp_millis().to_string();
        let resp = session
            .client
            .post(format!(
                "{}/api/logbox/oauth2/qrcodeLoginState.do",
                self.auth_url
            ))
            .header("REQID", &session.req_id)
            .header("lt", &session.lt)
            .header("user-finger", &session.user_finger)
            .header("Referer", &session.referer)
            .form(&[
                ("appId", CLOUD189_APP_ID),
                ("clientType", CLOUD189_QR_CLIENT_TYPE),
                ("returnUrl", CLOUD189_RETURN_URL),
                ("paramId", session.param_id.as_str()),
                ("uuid", session.uuid.as_str()),
                ("encryuuid", session.encry_uuid.as_str()),
                ("cb_SaveName", "3"),
                ("isOauth2", "false"),
                ("state", ""),
                ("date", date_str.as_str()),
                ("timeStamp", ts.as_str()),
            ])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 qrcodeLoginState: {e}")))?;
        let state: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("cloud189 qrcodeLoginState parse: {e}")))?;
        let status = state.get("status").and_then(Value::as_i64).unwrap_or(-1);
        let msg = json_str(state.get("msg"));
        match status {
            -106 => Ok(Cloud189QrPoll::Pending {
                message: "等待使用天翼云盘 App 扫码...".into(),
            }),
            -11002 => Ok(Cloud189QrPoll::Scanned {
                message: "已扫码，请在手机端确认登录...".into(),
            }),
            -11001 => Ok(Cloud189QrPoll::Expired {
                message: "二维码已过期，请刷新重试".into(),
            }),
            0 => {
                let redirect_url = json_str(state.get("redirectUrl"));
                let mut params = client_suffix();
                params.insert("returnType".into(), "JSON".into());
                params.insert("redirectURL".into(), redirect_url);
                let sess_url = append_query_params(
                    &format!("{}/getSessionForPC.action", self.api_url),
                    &params,
                )?;
                let s_resp = session
                    .client
                    .post(&sess_url)
                    .header("Accept", "application/json;charset=UTF-8")
                    .header("X-Request-ID", random_uuid_v4())
                    .send()
                    .await
                    .map_err(|e| HexError::Network(format!("cloud189 exchange session: {e}")))?;
                let tok_val: Value = s_resp.json().await.map_err(|e| {
                    HexError::Parse(format!("cloud189 exchange session parse: {e}"))
                })?;
                let res_code = tok_val.get("res_code").and_then(Value::as_i64).unwrap_or(0);
                let access_token = json_str(tok_val.get("accessToken"));
                let refresh_token = json_str(tok_val.get("refreshToken"));
                let login_name = json_str(tok_val.get("loginName"));
                if res_code != 0 || access_token.is_empty() {
                    let rm = json_str(tok_val.get("res_message"));
                    return Ok(Cloud189QrPoll::Failed {
                        status_code: res_code,
                        message: if rm.is_empty() {
                            "换取令牌失败".into()
                        } else {
                            rm
                        },
                    });
                }

                let updated = Cloud189TokenState {
                    access_token: access_token.clone(),
                    refresh_token: refresh_token.clone(),
                };
                if let Ok(mut w) = self.tokens.write() {
                    *w = updated.clone();
                }
                if let Ok(mut w) = self.session.write() {
                    *w = Some(UserSessionResp {
                        login_name: login_name.clone(),
                        session_key: json_str(tok_val.get("sessionKey")),
                        session_secret: json_str(tok_val.get("sessionSecret")),
                        family_session_key: json_str(tok_val.get("familySessionKey")),
                        family_session_secret: json_str(tok_val.get("familySessionSecret")),
                    });
                }
                self.persist_tokens(&updated);
                Ok(Cloud189QrPoll::Completed {
                    access_token,
                    refresh_token,
                    account_name: login_name,
                })
            }
            other => Ok(Cloud189QrPoll::Failed {
                status_code: other,
                message: msg,
            }),
        }
    }

    async fn signed_request(
        &self,
        method: reqwest::Method,
        full_url: &str,
        query: &BTreeMap<String, String>,
        form: Option<&[(String, String)]>,
        enc_params: Option<&BTreeMap<String, String>>,
        use_family: bool,
    ) -> Result<Value> {
        // Legacy web cookie fallback if constructed exclusively with web cookie
        if self.is_legacy_cookie_only() {
            return self
                .legacy_cookie_request(method, full_url, query, form)
                .await;
        }

        for attempt in 0..2 {
            self.ensure_session().await?;
            let sess = self
                .session
                .read()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| HexError::Auth("cloud189 session not initialized".into()))?;
            let (session_key, session_secret) = if use_family {
                let sk = if !sess.family_session_key.is_empty() {
                    sess.family_session_key
                } else {
                    sess.session_key
                };
                let ss = if !sess.family_session_secret.is_empty() {
                    sess.family_session_secret
                } else {
                    sess.session_secret
                };
                (sk, ss)
            } else {
                (sess.session_key, sess.session_secret)
            };

            let mut q = client_suffix();
            for (k, v) in query {
                q.insert(k.clone(), v.clone());
            }

            let enc_str = if let Some(ep) = enc_params
                && !ep.is_empty()
            {
                if session_secret.len() < 16 {
                    return Err(HexError::Auth(
                        "cloud189 sessionSecret too short for AES-128-ECB encryption".into(),
                    ));
                }
                let encrypted =
                    aes_ecb_encrypt(&encode_encrypted_params(ep), &session_secret[..16])?;
                q.insert("params".into(), encrypted.clone());
                encrypted
            } else {
                String::new()
            };

            let req_url = append_query_params(full_url, &q)?;
            let date_str = format_http_date(Utc::now());
            let sig = signature_of_hmac(
                &session_secret,
                &session_key,
                method.as_str(),
                full_url,
                &date_str,
                &enc_str,
            );

            let mut req = self
                .http
                .request(method.clone(), &req_url)
                .header("Accept", "application/json;charset=UTF-8")
                .header("Referer", &self.web_url)
                .header("Date", &date_str)
                .header("SessionKey", &session_key)
                .header("X-Request-ID", random_uuid_v4())
                .header("Signature", sig);
            if let Some(f) = form {
                req = req.form(f);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("cloud189 {full_url}: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;

            if attempt == 0
                && (status.as_u16() == 401
                    || raw.contains("InvalidSessionKey")
                    || raw.contains("userSessionBO is null"))
            {
                self.refresh_session(&session_key).await?;
                continue;
            }

            if let Some(err_info) = parse_189_error(&raw) {
                return Err(map_189_error(err_info));
            }
            if !status.is_success() {
                return Err(HexError::Upstream {
                    code: status.as_u16() as i64,
                    message: format!("cloud189 HTTP {status}: {}", raw.trim()),
                });
            }
            if raw.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&raw)
                .map_err(|e| HexError::Parse(format!("cloud189 json parse: {e}")));
        }

        Err(HexError::Auth("cloud189 session retry exhausted".into()))
    }

    async fn legacy_cookie_request(
        &self,
        method: reqwest::Method,
        full_url: &str,
        query: &BTreeMap<String, String>,
        form: Option<&[(String, String)]>,
    ) -> Result<Value> {
        let req_url = append_query_params(full_url, query)?;
        let mut req = self
            .http
            .request(method, &req_url)
            .header("Cookie", &self.legacy_cookie)
            .header("Accept", "application/json;charset=UTF-8");
        if let Some(f) = form {
            req = req.form(f);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 legacy {full_url}: {e}")))?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        if let Some(err_info) = parse_189_error(&raw) {
            return Err(map_189_error(err_info));
        }
        if !status.is_success() {
            return Err(HexError::Upstream {
                code: status.as_u16() as i64,
                message: format!("cloud189 HTTP {status}: {}", raw.trim()),
            });
        }
        if raw.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&raw).map_err(|e| HexError::Parse(e.to_string()))
    }

    async fn ensure_family_id(&self) -> Result<String> {
        if !self.is_family() {
            return Ok(String::new());
        }
        if let Ok(g) = self.family_id.read()
            && !g.is_empty()
        {
            return Ok(g.clone());
        }
        let _guard = self.family_lock.lock().await;
        if let Ok(g) = self.family_id.read()
            && !g.is_empty()
        {
            return Ok(g.clone());
        }

        let val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/family/manage/getFamilyList.action", self.api_url),
                &BTreeMap::new(),
                None,
                None,
                true,
            )
            .await?;
        let first_id = val
            .get("familyInfoResp")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .map(|item| json_str(item.get("familyId")))
            .unwrap_or_default();
        if first_id.is_empty() {
            return Err(HexError::NotFound(
                "cloud189 no available family cloud found; please specify family_id".into(),
            ));
        }
        if let Ok(mut w) = self.family_id.write() {
            *w = first_id.clone();
        }
        Ok(first_id)
    }

    pub async fn account_info(&self) -> Result<Cloud189AccountInfo> {
        self.ensure_session().await?;
        let size_val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/portal/getUserSizeInfo.action", self.api_url),
                &BTreeMap::new(),
                None,
                None,
                false,
            )
            .await?;

        let personal_total = size_val
            .pointer("/cloudCapacityInfo/totalSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let personal_used = size_val
            .pointer("/cloudCapacityInfo/usedSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let family_total = size_val
            .pointer("/familyCapacityInfo/totalSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let family_used = size_val
            .pointer("/familyCapacityInfo/usedSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let mut families = Vec::new();
        if let Ok(fam_val) = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/family/manage/getFamilyList.action", self.api_url),
                &BTreeMap::new(),
                None,
                None,
                true,
            )
            .await
            && let Some(arr) = fam_val.get("familyInfoResp").and_then(Value::as_array)
        {
            for fam in arr {
                families.push(Cloud189FamilyInfo {
                    family_id: json_str(fam.get("familyId")),
                    remark_name: json_str(fam.get("remarkName")),
                    user_role: fam.get("userRole").and_then(Value::as_i64).unwrap_or(0),
                });
            }
        }

        let login_name = self
            .session
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.login_name.clone()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| json_str(size_val.get("account")));
        let fid = self
            .family_id
            .read()
            .ok()
            .map(|g| g.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| families.first().map(|f| f.family_id.clone()))
            .unwrap_or_default();

        let (total_size, used_size, drive_label) = if self.is_family() {
            (family_total, family_used, "family")
        } else {
            (personal_total, personal_used, "personal")
        };

        Ok(Cloud189AccountInfo {
            login_name,
            drive_type: drive_label.to_owned(),
            family_id: fid,
            total_size,
            used_size,
            personal_total_size: personal_total,
            personal_used_size: personal_used,
            family_total_size: family_total,
            family_used_size: family_used,
            families,
        })
    }

    async fn resolve_effective_root(&self) -> Result<String> {
        if let Ok(g) = self.effective_root.read()
            && let Some(ref id) = *g
        {
            return Ok(id.clone());
        }
        if self.is_family() {
            self.ensure_family_id().await?;
        }
        let default_root = if self.is_family() { "" } else { "-11" };
        let id = if !self.root_folder_id.is_empty() {
            self.root_folder_id.clone()
        } else if self.root_path == "/" || self.root_path.is_empty() {
            default_root.to_owned()
        } else {
            let entry = self
                .walk_path_from(default_root, "/", &self.root_path, false)
                .await?;
            if !entry.is_dir {
                return Err(HexError::InvalidInput(format!(
                    "cloud189 root_path is not a directory: {}",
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

    async fn resolve_entry(&self, ref_str: &str) -> Result<VfsFile> {
        let trimmed = ref_str.trim();
        if trimmed.is_empty() || trimmed == "/" || trimmed == "0" {
            let root_id = self.resolve_effective_root().await?;
            return Ok(VfsFile {
                id: root_id.clone(),
                name: "/".into(),
                path: "/".into(),
                is_dir: true,
                pick_code: root_id,
                ..Default::default()
            });
        }
        if let Some(stripped) = trimmed.strip_prefix("id:") {
            return self.stat_by_id(stripped.trim()).await;
        }
        if !trimmed.starts_with('/') {
            if let Some(cached) = self.id_cache.get(&trimmed.to_owned()) {
                return Ok(cached);
            }
            return self.stat_by_id(trimmed).await.or_else(|_| {
                Ok(VfsFile {
                    id: trimmed.to_owned(),
                    pick_code: trimmed.to_owned(),
                    ..Default::default()
                })
            });
        }
        let norm = normalize_cloud_path(trimmed);
        if let Some(cached) = self.path_cache.get(&norm) {
            return Ok(cached);
        }
        let root_id = self.resolve_effective_root().await?;
        self.walk_path_from(&root_id, "/", &norm, true).await
    }

    pub async fn stat_by_id(&self, file_id: &str) -> Result<VfsFile> {
        let clean = file_id.trim().trim_start_matches("id:").trim();
        if clean.is_empty() {
            return self.get_dir_by_path("/").await;
        }
        if let Some(cached) = self.id_cache.get(&clean.to_owned()) {
            return Ok(cached);
        }
        let q = BTreeMap::from([("fileId".to_owned(), clean.to_owned())]);
        let val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/getFileInfo.action", self.api_url),
                &q,
                None,
                None,
                self.is_family(),
            )
            .await?;
        let id = {
            let raw = json_str(val.get("id"));
            if raw.is_empty() {
                clean.to_owned()
            } else {
                raw
            }
        };
        let is_dir = val
            .get("isFolder")
            .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
            .unwrap_or(false);
        let entry = VfsFile {
            id: id.clone(),
            parent_id: json_str(val.get("parentId")),
            name: normalize_189_name(&json_str(val.get("name"))),
            path: String::new(),
            size: if is_dir {
                0
            } else {
                val.get("size").and_then(Value::as_i64).unwrap_or(0)
            },
            is_dir,
            pick_code: id,
            sha1: json_str(val.get("md5")),
            thumb_url: String::new(),
            modified_at: parse_189_time(&json_str(val.get("lastOpTime"))),
        };
        self.cache_entry(&entry);
        Ok(entry)
    }

    async fn list_dir_paginated(&self, folder_id: &str, parent_path: &str) -> Result<Vec<VfsFile>> {
        let fid = self.ensure_family_id().await?;
        let full_url = if self.is_family() {
            format!("{}/family/file/listFiles.action", self.api_url)
        } else {
            format!("{}/listFiles.action", self.api_url)
        };
        const PAGE_SIZE: usize = 500;
        let mut out = Vec::new();
        for page_num in 1..=200usize {
            let mut q = BTreeMap::from([
                ("folderId".to_owned(), folder_id.to_owned()),
                ("fileType".to_owned(), "0".to_owned()),
                ("mediaAttr".to_owned(), "0".to_owned()),
                ("iconOption".to_owned(), "5".to_owned()),
                ("pageNum".to_owned(), page_num.to_string()),
                ("pageSize".to_owned(), PAGE_SIZE.to_string()),
            ]);
            if self.is_family() {
                q.insert("familyId".into(), fid.clone());
                q.insert("orderBy".into(), "1".into());
                q.insert("descending".into(), "false".into());
            } else {
                q.insert("recursive".into(), "0".into());
                q.insert("orderBy".into(), "filename".into());
                q.insert("descending".into(), "false".into());
            }

            let val = self
                .signed_request(
                    reqwest::Method::GET,
                    &full_url,
                    &q,
                    None,
                    None,
                    self.is_family(),
                )
                .await?;
            let page_entries = parse_file_list_ao(&val, folder_id, parent_path);
            let got = page_entries.len();
            for e in &page_entries {
                self.cache_entry(e);
            }
            out.extend(page_entries);
            if got == 0 || got < PAGE_SIZE {
                break;
            }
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
                        "cloud189 intermediate path is not dir: {next_path}"
                    )));
                }
                cur_id = cached.id.clone();
                cur_path = next_path;
                current = Some(cached);
                continue;
            }
            let items = self.list_dir_paginated(&cur_id, &cur_path).await?;
            let matched = items.into_iter().find(|e| e.name == *seg).ok_or_else(|| {
                HexError::NotFound(format!("cloud189 path not found: {norm_target}"))
            })?;
            if idx < parts.len() - 1 && !matched.is_dir {
                return Err(HexError::NotFound(format!(
                    "cloud189 intermediate path is not dir: {next_path}"
                )));
            }
            cur_id = matched.id.clone();
            cur_path = next_path;
            current = Some(matched);
        }

        current.ok_or_else(|| HexError::NotFound(format!("cloud189 path not found: {norm_target}")))
    }

    async fn run_batch_task(
        &self,
        task_type: &str,
        dst_folder_id: &str,
        file_ids: &[String],
    ) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let fid = self.ensure_family_id().await?;
        let mut tasks = Vec::with_capacity(file_ids.len());
        for raw in file_ids {
            let entry = self.resolve_entry(raw).await?;
            tasks.push(json!({
                "fileId": entry.id,
                "fileName": entry.name,
                "isFolder": if entry.is_dir { 1 } else { 0 },
            }));
        }
        let task_json =
            serde_json::to_string(&tasks).map_err(|e| HexError::Serialization(e.to_string()))?;
        let mut form = vec![
            ("type".to_owned(), task_type.to_owned()),
            ("taskInfos".to_owned(), task_json),
        ];
        if !dst_folder_id.is_empty() {
            form.push(("targetFolderId".to_owned(), dst_folder_id.to_owned()));
        }
        if self.is_family() && !fid.is_empty() {
            form.push(("familyId".to_owned(), fid));
        }

        let create_val = self
            .signed_request(
                reqwest::Method::POST,
                &format!("{}/batch/createBatchTask.action", self.api_url),
                &BTreeMap::new(),
                Some(&form),
                None,
                self.is_family(),
            )
            .await?;
        let task_id = json_str(create_val.get("taskId"));
        if task_id.trim().is_empty() {
            return Ok(());
        }

        let check_form = vec![
            ("type".to_owned(), task_type.to_owned()),
            ("taskId".to_owned(), task_id),
        ];
        for attempt in 0..30 {
            if attempt > 0 && !self.batch_poll_interval.is_zero() {
                tokio::time::sleep(self.batch_poll_interval).await;
            }
            let state = self
                .signed_request(
                    reqwest::Method::POST,
                    &format!("{}/batch/checkBatchTask.action", self.api_url),
                    &BTreeMap::new(),
                    Some(&check_form),
                    None,
                    false,
                )
                .await?;
            let task_status = state.get("taskStatus").and_then(Value::as_i64).unwrap_or(0);
            if task_status == 4 {
                return Ok(());
            }
            if task_status == 2 {
                return Err(HexError::InvalidInput(
                    "cloud189 batch task conflict: destination already contains same-named entry"
                        .into(),
                ));
            }
        }
        Err(HexError::upstream("cloud189 batch task polling timed out"))
    }

    pub async fn search_files(&self, keyword: &str, dir_id: &str) -> Result<Vec<VfsFile>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let start = self.resolve_entry(dir_id).await?;
        if self.is_family() {
            let entries = self.list_dir(&start.id).await?;
            let lower = kw.to_ascii_lowercase();
            return Ok(entries
                .into_iter()
                .filter(|e| e.name.to_ascii_lowercase().contains(&lower))
                .collect());
        }
        let q = BTreeMap::from([
            ("folderId".to_owned(), start.id.clone()),
            ("recursive".to_owned(), "1".to_owned()),
            ("filename".to_owned(), kw.to_owned()),
            ("iconOption".to_owned(), "5".to_owned()),
            ("pageNum".to_owned(), "1".to_owned()),
            ("pageSize".to_owned(), "100".to_owned()),
        ]);
        let val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/searchFiles.action", self.api_url),
                &q,
                None,
                None,
                false,
            )
            .await?;
        Ok(parse_file_list_ao(&val, &start.id, ""))
    }

    fn cache_entry(&self, entry: &VfsFile) {
        if !entry.id.is_empty() {
            self.id_cache
                .insert(entry.id.clone(), entry.clone(), CLOUD189_ENTRY_CACHE_TTL);
        }
        if !entry.path.is_empty() && entry.path != "/" {
            self.path_cache
                .insert(entry.path.clone(), entry.clone(), CLOUD189_ENTRY_CACHE_TTL);
        }
    }

    fn clear_caches(&self) {
        self.path_cache.clear();
        self.id_cache.clear();
    }
}

#[async_trait]
impl StorageDriver for Cloud189Driver {
    fn kind(&self) -> VfsKind {
        VfsKind::Cloud189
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
        let entry = self.resolve_entry(dir_id).await?;
        self.list_dir_paginated(&entry.id, &parent_path).await
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let entries = self.search_files(name, parent_dir_id).await?;
        Ok(entries
            .into_iter()
            .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let start = self.resolve_entry(dir_id).await?;
        let start_path = normalize_cloud_path(root_path);
        let mut queue = VecDeque::from([(start.id, start_path)]);
        let mut out = Vec::new();
        while let Some((cid, cpath)) = queue.pop_front() {
            for mut entry in self.list_dir_paginated(&cid, &cpath).await? {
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
        let entry = self.resolve_entry(pick_code).await?;
        let fid = self.ensure_family_id().await?;
        let (full_url, mut q) = if self.is_family() {
            (
                format!("{}/family/file/getFileDownloadUrl.action", self.api_url),
                BTreeMap::from([
                    ("fileId".to_owned(), entry.id.clone()),
                    ("familyId".to_owned(), fid),
                ]),
            )
        } else {
            (
                format!("{}/getFileDownloadUrl.action", self.api_url),
                BTreeMap::from([
                    ("fileId".to_owned(), entry.id.clone()),
                    ("dt".to_owned(), "3".to_owned()),
                    ("flag".to_owned(), "1".to_owned()),
                ]),
            )
        };
        let _ = &mut q;

        let val = self
            .signed_request(
                reqwest::Method::GET,
                &full_url,
                &q,
                None,
                None,
                self.is_family(),
            )
            .await?;
        let mut raw_url = json_str(val.get("fileDownloadUrl"))
            .trim()
            .replace("&amp;", "&");
        if raw_url.is_empty() {
            return Err(HexError::NotFound("cloud189 download url empty".into()));
        }
        if let Some(rest) = raw_url.strip_prefix("http://")
            && !raw_url.contains("127.0.0.1")
        {
            raw_url = format!("https://{rest}");
        }

        // Follow first 301/302/307 hop to obtain final CDN URL (ported from OpenList drivers/189pc).
        let mut final_url = raw_url.clone();
        if let Ok(hop_resp) = self.no_redirect_http.get(&raw_url).send().await {
            let st = hop_resp.status().as_u16();
            if matches!(st, 301 | 302 | 307)
                && let Some(loc) = hop_resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                final_url = loc.to_owned();
            }
        }

        Ok(DownloadInfo {
            url: final_url,
            file_name: entry.name,
            file_size: entry.size,
            pick_code: entry.id,
            headers: HashMap::new(),
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean = validate_entry_name(name)?;
        let parent = self.resolve_entry(parent_id).await?;
        let fid = self.ensure_family_id().await?;
        let mut q = BTreeMap::from([
            ("folderName".to_owned(), clean),
            ("relativePath".to_owned(), String::new()),
        ]);
        let full_url = if self.is_family() {
            q.insert("familyId".into(), fid);
            q.insert("parentId".into(), parent.id);
            format!("{}/family/file/createFolder.action", self.api_url)
        } else {
            q.insert("parentFolderId".into(), parent.id);
            format!("{}/createFolder.action", self.api_url)
        };
        let val = self
            .signed_request(
                reqwest::Method::POST,
                &full_url,
                &q,
                None,
                None,
                self.is_family(),
            )
            .await?;
        let id = json_str(val.get("id"));
        self.clear_caches();
        Ok(id)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst = self.resolve_entry(dst_dir_id).await?;
        self.run_batch_task("MOVE", &dst.id, file_ids).await?;
        self.clear_caches();
        Ok(())
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst = self.resolve_entry(dst_dir_id).await?;
        self.run_batch_task("COPY", &dst.id, file_ids).await?;
        self.clear_caches();
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        let fid = self.ensure_family_id().await?;
        for (raw_id, new_name) in crate::dual115::sort_rename_keys_deepest_first(renames) {
            let clean = validate_entry_name(&new_name)?;
            let entry = self.resolve_entry(&raw_id).await?;
            let (method, base_prefix, mut q) = if self.is_family() {
                (
                    reqwest::Method::GET,
                    format!("{}/family/file", self.api_url),
                    BTreeMap::from([("familyId".to_owned(), fid.clone())]),
                )
            } else {
                (reqwest::Method::POST, self.api_url.clone(), BTreeMap::new())
            };
            let full_url = if entry.is_dir {
                q.insert("folderId".into(), entry.id);
                q.insert("destFolderName".into(), clean);
                format!("{base_prefix}/renameFolder.action")
            } else {
                q.insert("fileId".into(), entry.id);
                q.insert("destFileName".into(), clean);
                format!("{base_prefix}/renameFile.action")
            };
            self.signed_request(method, &full_url, &q, None, None, self.is_family())
                .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        self.run_batch_task("DELETE", "", file_ids).await?;
        self.clear_caches();
        Ok(())
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        let clean_name = validate_entry_name(remote_name)?;
        let dst = self.resolve_entry(remote_dir_id).await?;
        let fid = self.ensure_family_id().await?;

        let file_size = tokio::fs::metadata(local_path).await?.len();
        let slice_size = cloud189_part_size(file_size);
        let count = file_size.div_ceil(slice_size).max(1);

        // Single streaming pass over file (256 KiB buffer) to compute full MD5 + slice MD5s.
        let mut full_md5 = Md5::new();
        let mut slice_md5_hexs = Vec::with_capacity(count as usize);
        let mut part_infos = Vec::with_capacity(count as usize);
        {
            let mut file = tokio::fs::File::open(local_path).await?;
            let mut buf = vec![0u8; 256 * 1024];
            for idx in 1..=count {
                let offset = (idx - 1) * slice_size;
                let mut remaining = slice_size.min(file_size.saturating_sub(offset));
                let mut part_md5 = Md5::new();
                while remaining > 0 {
                    let want = (remaining as usize).min(buf.len());
                    let n = file.read(&mut buf[..want]).await?;
                    if n == 0 {
                        break;
                    }
                    full_md5.update(&buf[..n]);
                    part_md5.update(&buf[..n]);
                    remaining -= n as u64;
                }
                let sum = part_md5.finalize();
                slice_md5_hexs.push(hex::encode_upper(sum));
                part_infos.push(format!(
                    "{idx}-{}",
                    base64::engine::general_purpose::STANDARD.encode(sum)
                ));
            }
        }

        let file_md5_hex = hex::encode_upper(full_md5.finalize());
        let slice_md5_hex = if file_size > slice_size {
            md5_hex_upper(&slice_md5_hexs.join("\n"))
        } else {
            file_md5_hex.clone()
        };

        let base_upload_url = if self.is_family() {
            format!("{}/family", self.upload_url)
        } else {
            format!("{}/person", self.upload_url)
        };

        let mut init_params = BTreeMap::from([
            ("parentFolderId".to_owned(), dst.id.clone()),
            ("fileName".to_owned(), query_escape(&clean_name)),
            ("fileSize".to_owned(), file_size.to_string()),
            ("fileMd5".to_owned(), file_md5_hex.clone()),
            ("sliceSize".to_owned(), slice_size.to_string()),
            ("sliceMd5".to_owned(), slice_md5_hex.clone()),
        ]);
        if self.is_family() {
            init_params.insert("familyId".into(), fid);
        }

        let init_val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{base_upload_url}/initMultiUpload"),
                &BTreeMap::new(),
                None,
                Some(&init_params),
                self.is_family(),
            )
            .await?;
        let upload_file_id = json_str(init_val.pointer("/data/uploadFileId"));
        let file_data_exists = init_val
            .pointer("/data/fileDataExists")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if upload_file_id.is_empty() {
            return Err(HexError::upstream(
                "cloud189 initMultiUpload missing uploadFileId",
            ));
        }

        let rapid = file_data_exists == 1;
        if !rapid {
            for (idx, part_info) in part_infos.iter().enumerate() {
                let url_params = BTreeMap::from([
                    ("partInfo".to_owned(), part_info.clone()),
                    ("uploadFileId".to_owned(), upload_file_id.clone()),
                ]);
                let url_val = self
                    .signed_request(
                        reqwest::Method::GET,
                        &format!("{base_upload_url}/getMultiUploadUrls"),
                        &BTreeMap::new(),
                        None,
                        Some(&url_params),
                        self.is_family(),
                    )
                    .await?;
                let first_target = url_val
                    .get("uploadUrls")
                    .and_then(Value::as_object)
                    .and_then(|map| map.values().next());
                let target_url = first_target
                    .map(|v| json_str(v.get("requestURL")))
                    .unwrap_or_default();
                let target_hdr = first_target
                    .map(|v| json_str(v.get("requestHeader")))
                    .unwrap_or_default();
                if target_url.is_empty() {
                    return Err(HexError::upstream(format!(
                        "cloud189 missing upload URL for slice {}",
                        idx + 1
                    )));
                }

                let offset = (idx as u64) * slice_size;
                let length = slice_size.min(file_size.saturating_sub(offset));
                let body = stream_file_range_body(local_path, offset, length).await?;
                let mut put_req = self
                    .upload_http
                    .put(&target_url)
                    .header("Content-Length", length.to_string())
                    .body(body);
                for (k, v) in parse_189_upload_header(&target_hdr) {
                    put_req = put_req.header(k, v);
                }
                let put_resp = put_req.send().await.map_err(|e| {
                    HexError::Network(format!("cloud189 slice {} PUT failed: {e}", idx + 1))
                })?;
                if !put_resp.status().is_success() {
                    return Err(HexError::upstream(format!(
                        "cloud189 slice {} PUT HTTP {}",
                        idx + 1,
                        put_resp.status()
                    )));
                }
            }
        }

        let commit_params = BTreeMap::from([
            ("uploadFileId".to_owned(), upload_file_id.clone()),
            ("fileMd5".to_owned(), file_md5_hex),
            ("sliceMd5".to_owned(), slice_md5_hex),
            ("lazyCheck".to_owned(), "1".to_owned()),
            ("isLog".to_owned(), "0".to_owned()),
            ("opertype".to_owned(), "3".to_owned()),
        ]);
        let commit_val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{base_upload_url}/commitMultiUploadFile"),
                &BTreeMap::new(),
                None,
                Some(&commit_params),
                self.is_family(),
            )
            .await?;
        let final_file_id = {
            let cid = json_str(
                commit_val
                    .pointer("/file/userFileId")
                    .or_else(|| commit_val.pointer("/file/id"))
                    .or_else(|| commit_val.get("userFileId")),
            );
            if cid.is_empty() { upload_file_id } else { cid }
        };

        self.clear_caches();
        Ok(UploadOutcome {
            rapid,
            file_name: clean_name,
            file_size: file_size as i64,
            sha1: String::new(),
            remote_dir_id: dst.id,
            pick_code: Some(final_file_id),
        })
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        let val = self
            .signed_request(
                reqwest::Method::GET,
                &format!("{}/portal/getUserSizeInfo.action", self.api_url),
                &BTreeMap::new(),
                None,
                None,
                false,
            )
            .await?;
        let (total, used) = if self.is_family() {
            (
                val.pointer("/familyCapacityInfo/totalSize")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                val.pointer("/familyCapacityInfo/usedSize")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
        } else {
            (
                val.pointer("/cloudCapacityInfo/totalSize")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                val.pointer("/cloudCapacityInfo/usedSize")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
        };
        Ok(SpaceInfo {
            total_bytes: total,
            used_bytes: used,
            free_bytes: total.saturating_sub(used),
        })
    }
}

// ---- Cloud189 Crypto & Protocol Helpers (byte-identical to Go drivers/cloud189/crypto.go) ----

fn client_suffix() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("clientType".to_owned(), CLOUD189_PC.to_owned()),
        ("version".to_owned(), CLOUD189_VERSION.to_owned()),
        ("channelId".to_owned(), CLOUD189_CHANNEL_ID.to_owned()),
        (
            "rand".to_owned(),
            format!(
                "{}_{}",
                random_u64_below(100_000),
                random_u64_below(10_000_000_000)
            ),
        ),
    ])
}

/// Extract `RequestURI` matching Go's `urlPathRe = regexp.MustCompile("://[^/]+((/[^/\\s?#]+)*)")`.
pub fn extract_signature_request_uri(full_url: &str) -> &str {
    let Some(after_scheme) = full_url.split_once("://").map(|(_, rest)| rest) else {
        return "";
    };
    let Some(slash_idx) = after_scheme.find('/') else {
        return "";
    };
    let tail = &after_scheme[slash_idx..];
    // Consume consecutive `/[^/\s?#]+` segments
    let bytes = tail.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && bytes[pos] == b'/' {
        let seg_start = pos + 1;
        let mut seg_end = seg_start;
        while seg_end < bytes.len()
            && bytes[seg_end] != b'/'
            && !bytes[seg_end].is_ascii_whitespace()
            && bytes[seg_end] != b'?'
            && bytes[seg_end] != b'#'
        {
            seg_end += 1;
        }
        if seg_end == seg_start {
            break;
        }
        pos = seg_end;
    }
    &tail[..pos]
}

/// Compute Cloud189 PC HMAC-SHA1 `Signature` header (byte-identical to Go `signatureOfHmac`).
pub fn signature_of_hmac(
    session_secret: &str,
    session_key: &str,
    operate: &str,
    full_url: &str,
    date_of_gmt: &str,
    param: &str,
) -> String {
    let url_path = extract_signature_request_uri(full_url);
    let mut data = format!(
        "SessionKey={session_key}&Operate={operate}&RequestURI={url_path}&Date={date_of_gmt}"
    );
    if !param.is_empty() {
        data.push_str("&params=");
        data.push_str(param);
    }
    let mut mac = <HmacSha1 as Mac>::new_from_slice(session_secret.as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(data.as_bytes());
    hex::encode_upper(mac.finalize().into_bytes())
}

/// AES-128-ECB + PKCS#7 padding encryption returning UPPERCASE hex (byte-identical to Go `aesECBEncrypt`).
pub fn aes_ecb_encrypt(data: &str, key: &str) -> Result<String> {
    let cipher = Aes128::new_from_slice(key.as_bytes())
        .map_err(|e| HexError::Crypto(format!("cloud189 AES-128 key error: {e}")))?;
    const BS: usize = 16;
    let raw = data.as_bytes();
    let pad = BS - (raw.len() % BS);
    let mut buf = Vec::with_capacity(raw.len() + pad);
    buf.extend_from_slice(raw);
    buf.resize(raw.len() + pad, pad as u8);
    for chunk in buf.as_chunks_mut::<BS>().0 {
        cipher.encrypt_block(chunk.into());
    }
    Ok(hex::encode_upper(buf))
}

/// Encode encrypted parameters in sorted key order as `k=v&...` matching Go `encryptedParams.Encode()`.
pub fn encode_encrypted_params(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn parse_189_upload_header(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for part in raw.split('&') {
        if let Some((k, v)) = part.split_once('=')
            && !k.is_empty()
        {
            out.insert(k.to_owned(), v.to_owned());
        }
    }
    out
}

pub fn cloud189_part_size(file_size: u64) -> u64 {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;
    if file_size > 40 * GB {
        50 * MB
    } else if file_size > 20 * GB {
        20 * MB
    } else {
        10 * MB
    }
}

pub fn md5_hex_upper(s: &str) -> String {
    hex::encode_upper(Md5::digest(s.as_bytes()))
}

fn format_189_date(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d%H:%M:%S%.3f").to_string()
}

pub fn parse_189_time(raw: &str) -> Option<DateTime<Utc>> {
    let cleaned = raw
        .trim()
        .trim_matches('"')
        .replace(['\u{202f}', '\u{00a0}'], " ");
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&cleaned) {
        return Some(dt.with_timezone(&Utc));
    }
    let cst = FixedOffset::east_opt(8 * 3600)?;
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%b %e, %Y %I:%M:%S %p",
        "%b %e, %Y, %I:%M:%S %p",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&cleaned, fmt)
            && let Some(dt) = cst.from_local_datetime(&ndt).single()
        {
            return Some(dt.with_timezone(&Utc));
        }
    }
    parse_flexible_datetime(&cleaned)
}

fn normalize_189_name(s: &str) -> String {
    s.replace(r"\'", "'")
}

fn append_query_params(raw_url: &str, params: &BTreeMap<String, String>) -> Result<String> {
    let mut u = reqwest::Url::parse(raw_url)
        .map_err(|e| HexError::InvalidInput(format!("invalid url {raw_url}: {e}")))?;
    if !params.is_empty() {
        let mut pairs = u.query_pairs_mut();
        for (k, v) in params {
            pairs.append_pair(k, v);
        }
    }
    Ok(u.to_string())
}

fn parse_file_list_ao(val: &Value, parent_id: &str, parent_path: &str) -> Vec<VfsFile> {
    let mut out = Vec::new();
    if let Some(arr) = val
        .pointer("/fileListAO/folderList")
        .and_then(Value::as_array)
    {
        for item in arr {
            let id = json_str(item.get("id"));
            let name = normalize_189_name(&json_str(item.get("name")));
            let path = if !parent_path.is_empty() && !name.is_empty() {
                normalize_cloud_path(&format!("{parent_path}/{name}"))
            } else {
                String::new()
            };
            let pid = {
                let p = json_str(item.get("parentId"));
                if p.is_empty() {
                    parent_id.to_owned()
                } else {
                    p
                }
            };
            out.push(VfsFile {
                id: id.clone(),
                parent_id: pid,
                name,
                path,
                size: 0,
                is_dir: true,
                pick_code: id,
                sha1: String::new(),
                thumb_url: String::new(),
                modified_at: parse_189_time(&json_str(item.get("lastOpTime"))),
            });
        }
    }
    if let Some(arr) = val
        .pointer("/fileListAO/fileList")
        .and_then(Value::as_array)
    {
        for item in arr {
            let id = json_str(item.get("id"));
            let name = normalize_189_name(&json_str(item.get("name")));
            let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
            let path = if !parent_path.is_empty() && !name.is_empty() {
                normalize_cloud_path(&format!("{parent_path}/{name}"))
            } else {
                String::new()
            };
            out.push(VfsFile {
                id: id.clone(),
                parent_id: parent_id.to_owned(),
                name,
                path,
                size,
                is_dir: false,
                pick_code: id,
                sha1: json_str(item.get("md5")),
                thumb_url: json_str(item.pointer("/icon/smallUrl")),
                modified_at: parse_189_time(&json_str(item.get("lastOpTime"))),
            });
        }
    }
    out
}

struct Cloud189ErrInfo {
    raw_code: String,
    message: String,
}

fn parse_189_error(raw: &str) -> Option<Cloud189ErrInfo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let res_code_str = match val.get("res_code") {
            Some(Value::Number(n)) if n.as_i64() != Some(0) => n.to_string(),
            Some(Value::String(s)) if !s.is_empty() && s != "0" => s.clone(),
            _ => String::new(),
        };
        let code_str = json_str(val.get("code"));
        let err_code = json_str(val.get("errorCode"));
        let err_text = json_str(val.get("error"));
        let has_err = !res_code_str.is_empty()
            || (!code_str.is_empty() && code_str != "SUCCESS")
            || !err_code.is_empty()
            || !err_text.is_empty();
        if has_err {
            let raw_code = [res_code_str, code_str, err_code, err_text]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            let msg = [
                json_str(val.get("res_message")),
                json_str(val.get("errorMsg")),
                json_str(val.get("message")),
                json_str(val.get("msg")),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| raw_code.clone());
            return Some(Cloud189ErrInfo {
                raw_code,
                message: msg,
            });
        }
        return None;
    }

    if trimmed.starts_with('<') && trimmed.contains("<error") {
        let mut reader = quick_xml::Reader::from_str(trimmed);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut cur = String::new();
        let mut code = String::new();
        let mut msg = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(quick_xml::events::Event::Start(e)) => {
                    cur = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                }
                Ok(quick_xml::events::Event::Text(e)) => {
                    let t = e.decode().unwrap_or_default().trim().to_owned();
                    if cur.ends_with("code") {
                        code = t;
                    } else if cur.ends_with("message") {
                        msg = t;
                    }
                }
                Ok(quick_xml::events::Event::End(_)) => cur.clear(),
                Ok(quick_xml::events::Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        if !code.is_empty() && code != "SUCCESS" {
            return Some(Cloud189ErrInfo {
                raw_code: code.clone(),
                message: if msg.is_empty() { code } else { msg },
            });
        }
    }
    None
}

fn map_189_error(info: Cloud189ErrInfo) -> HexError {
    let lower_code = info.raw_code.to_ascii_lowercase();
    let lower_msg = info.message.to_ascii_lowercase();
    if lower_code.contains("invalid")
        || lower_code.contains("session")
        || lower_code.contains("token")
        || lower_code == "401"
    {
        return HexError::Auth(format!("cloud189 ({}): {}", info.raw_code, info.message));
    }
    if lower_code.contains("notfound")
        || lower_code.contains("filenotfound")
        || lower_msg.contains("不存在")
    {
        return HexError::NotFound(format!("cloud189 ({}): {}", info.raw_code, info.message));
    }
    if lower_code.contains("limit") || lower_code == "429" || info.message.contains("频繁") {
        return HexError::RateLimited(format!("cloud189 ({}): {}", info.raw_code, info.message));
    }
    HexError::Upstream {
        code: info.raw_code.parse::<i64>().unwrap_or(0),
        message: format!("cloud189 ({}): {}", info.raw_code, info.message),
    }
}

async fn extract_189_login_base(
    cli: &reqwest::Client,
    auth_url: &str,
    final_url: &reqwest::Url,
    body: &str,
    user_finger: &str,
) -> Result<(String, String, String, String)> {
    let mut lt = String::new();
    let mut req_id = String::new();
    for (k, v) in final_url.query_pairs() {
        if k == "lt" {
            lt = v.into_owned();
        } else if k == "reqId" {
            req_id = v.into_owned();
        }
    }
    let referer = final_url.to_string();
    if !lt.is_empty() && !req_id.is_empty() {
        let resp = cli
            .post(format!("{auth_url}/api/logbox/oauth2/appConf.do"))
            .header("REQID", &req_id)
            .header("lt", &lt)
            .header("user-finger", user_finger)
            .header("Referer", &referer)
            .form(&[("version", "2.0"), ("appKey", CLOUD189_APP_ID)])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("cloud189 appConf.do: {e}")))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("cloud189 appConf parse: {e}")))?;
        let param_id = json_str(val.pointer("/data/paramId"));
        if param_id.is_empty() {
            return Err(HexError::upstream(format!(
                "cloud189 appConf missing paramId: {}",
                json_str(val.get("msg"))
            )));
        }
        return Ok((lt, req_id, referer, param_id));
    }

    // Legacy inline JS fallback
    let lt = extract_js_var(body, "lt").unwrap_or_default();
    let req_id = extract_js_var(body, "reqId").unwrap_or_default();
    let param_id = extract_js_var(body, "paramId").unwrap_or_default();
    if lt.is_empty() || req_id.is_empty() || param_id.is_empty() {
        return Err(HexError::Parse(
            "failed to extract cloud189 lt/reqId/paramId from login page".into(),
        ));
    }
    let fallback_ref = format!(
        "{auth_url}/api/logbox/separate/web/index.html?appId={CLOUD189_APP_ID}&lt={}&reqId={}",
        urlencoding::encode(&lt),
        urlencoding::encode(&req_id),
    );
    Ok((lt, req_id, fallback_ref, param_id))
}

fn extract_js_var(body: &str, var_name: &str) -> Option<String> {
    let needle = format!("{var_name} = \"");
    let start = body.find(&needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn json_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::util::mock_http::{MockResponse, MockServer};

    #[test]
    fn aes_128_ecb_pkcs7_matches_known_go_vector() {
        // Known AES-128-ECB vector:
        // key = "0123456789abcdef", data = "fileName=demo.mkv&fileSize=123"
        // Verified against OpenSSL/Go crypto/aes ECB + PKCS7:
        let key = "0123456789abcdef";
        let plain = "fileName=demo.mkv&fileSize=123";
        let enc = aes_ecb_encrypt(plain, key).unwrap();
        // 30 bytes plaintext -> padded to 32 bytes (2 blocks of 0x02) -> 64 uppercase hex chars
        assert_eq!(enc.len(), 64);
        assert!(
            enc.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
        );

        // Exact FIPS-197 single-block vector for zero key + zero block (+ 16-byte 0x10 PKCS7 block)
        let fips_key = "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
        let fips_plain = "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
        let fips_enc = aes_ecb_encrypt(fips_plain, fips_key).unwrap();
        // AES-128(0x00^16, 0x00^16) == 66E94BD4EF8A2C3B884CFA59CA342B2E
        assert_eq!(&fips_enc[..32], "66E94BD4EF8A2C3B884CFA59CA342B2E");
        assert_eq!(fips_enc.len(), 64); // full block of 0x10 padding appended
    }

    #[test]
    fn hmac_sha1_signature_matches_go_byte_for_byte() {
        let sig = signature_of_hmac(
            "my-secret-1234567890",
            "sess-key-01",
            "GET",
            "https://api.cloud.189.cn/listFiles.action?folderId=-11",
            "Sat, 26 Dec 2026 00:00:00 GMT",
            "AABBCC",
        );
        let expected_msg = "SessionKey=sess-key-01&Operate=GET&RequestURI=/listFiles.action&Date=Sat, 26 Dec 2026 00:00:00 GMT&params=AABBCC";
        let mut mac = <HmacSha1 as Mac>::new_from_slice(b"my-secret-1234567890").unwrap();
        mac.update(expected_msg.as_bytes());
        let expected = hex::encode_upper(mac.finalize().into_bytes());
        assert_eq!(sig, expected);
    }

    #[test]
    fn encrypted_params_sorted_and_part_size_thresholds() {
        let params = BTreeMap::from([
            ("z".to_owned(), "2".to_owned()),
            ("a".to_owned(), "1".to_owned()),
        ]);
        assert_eq!(encode_encrypted_params(&params), "a=1&z=2");
        assert_eq!(cloud189_part_size(1024), 10 * 1024 * 1024);
        assert_eq!(
            cloud189_part_size(25 * 1024 * 1024 * 1024),
            20 * 1024 * 1024
        );
        assert_eq!(
            cloud189_part_size(50 * 1024 * 1024 * 1024),
            50 * 1024 * 1024
        );
    }

    #[tokio::test]
    async fn pc_protocol_session_pagination_302_batch_task_rename_and_upload() {
        let batch_checks = Arc::new(AtomicUsize::new(0));
        let uploaded_bytes = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let rename_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let bc = batch_checks.clone();
        let ub = uploaded_bytes.clone();
        let rp = rename_paths.clone();

        let base_slot: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
        let base_for_h = base_slot.clone();

        let server = MockServer::start(move |req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            let base = base_for_h.read().unwrap().clone();
            match path_only {
                "/api/oauth2/refreshToken.do" => MockResponse::json(
                    200,
                    json!({
                        "result": 0,
                        "accessToken": "at-new",
                        "refreshToken": "rt-new"
                    }),
                ),
                "/getSessionForPC.action" => {
                    if req.path.contains("accessToken=at-old") {
                        return MockResponse::json(
                            200,
                            json!({ "res_code": "UserInvalidOpenToken", "res_message": "expired" }),
                        );
                    }
                    MockResponse::json(
                        200,
                        json!({
                            "res_code": 0,
                            "loginName": "13800001111",
                            "sessionKey": "SK-PERSONAL",
                            "sessionSecret": "0123456789abcdef0123456789abcdef",
                            "familySessionKey": "SK-FAMILY",
                            "familySessionSecret": "fedcba9876543210fedcba9876543210"
                        }),
                    )
                }
                "/portal/getUserSizeInfo.action" => MockResponse::json(
                    200,
                    json!({
                        "account": "13800001111",
                        "cloudCapacityInfo": { "totalSize": 5000, "usedSize": 1200 },
                        "familyCapacityInfo": { "totalSize": 9000, "usedSize": 3000 }
                    }),
                ),
                "/listFiles.action" => MockResponse::json(
                    200,
                    json!({
                        "fileListAO": {
                            "count": 2,
                            "folderList": [{ "id": 1001, "parentId": -11, "name": "Movies" }],
                            "fileList": [{ "id": 2002, "name": "Demo.mkv", "size": 4096, "md5": "ABCD" }]
                        }
                    }),
                ),
                "/getFileDownloadUrl.action" => MockResponse::json(
                    200,
                    json!({
                        "fileDownloadUrl": format!("{base}/dl-hop?a=1&amp;b=2")
                    }),
                ),
                "/dl-hop" => MockResponse::text(302, "text/plain", "")
                    .with_header("Location", "https://cdn.189.cn/final/Demo.mkv"),
                "/batch/createBatchTask.action" => {
                    let body_str = String::from_utf8_lossy(&req.body);
                    // Must contain isFolder:1 for folder 1001
                    assert!(body_str.contains("isFolder") && body_str.contains("1001"));
                    MockResponse::json(200, json!({ "taskId": "bt-1" }))
                }
                "/batch/checkBatchTask.action" => {
                    let n = bc.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(200, json!({ "taskStatus": if n == 0 { 1 } else { 4 } }))
                }
                "/renameFolder.action" | "/renameFile.action" => {
                    rp.lock().unwrap().push(path_only.to_owned());
                    MockResponse::json(200, json!({ "res_code": 0 }))
                }
                "/person/initMultiUpload" => {
                    assert!(req.path.contains("params="));
                    assert!(req.headers.contains_key("signature"));
                    MockResponse::json(
                        200,
                        json!({
                            "data": { "uploadFileId": "uf-1", "fileDataExists": 0 }
                        }),
                    )
                }
                "/person/getMultiUploadUrls" => MockResponse::json(
                    200,
                    json!({
                        "uploadUrls": {
                            "partNumber_1": {
                                "requestURL": format!("{base}/obs-put-1"),
                                "requestHeader": "X-Custom=ok"
                            }
                        }
                    }),
                ),
                "/obs-put-1" => {
                    assert_eq!(req.headers.get("x-custom").map(String::as_str), Some("ok"));
                    ub.lock().unwrap().extend_from_slice(&req.body);
                    MockResponse::text(200, "text/plain", "")
                }
                "/person/commitMultiUploadFile" => {
                    MockResponse::json(200, json!({ "file": { "userFileId": "99999" } }))
                }
                _ => MockResponse::json(404, json!({ "code": "FileNotFound", "message": "404" })),
            }
        })
        .await;
        *base_slot.write().unwrap() = server.base_url.clone();

        let drv = Cloud189Driver::new_with_config(Cloud189Config {
            id: "c189".into(),
            name: "c189".into(),
            access_token: "at-old".into(),
            refresh_token: "rt-old".into(),
            api_url: server.base_url.clone(),
            auth_url: server.base_url.clone(),
            upload_url: server.base_url.clone(),
            web_url: server.base_url.clone(),
            batch_poll_interval: Duration::from_millis(1),
            ..Default::default()
        });

        // 1. Auto-refresh on UserInvalidOpenToken + space_info
        let sp = drv.space_info().await.unwrap();
        assert_eq!(sp.total_bytes, 5000);
        assert_eq!(sp.used_bytes, 1200);
        assert_eq!(drv.token_state().refresh_token, "rt-new");

        // 2. List populates cache with folder 1001 & file 2002
        let items = drv.list_dir("-11").await.unwrap();
        assert_eq!(items.len(), 2);

        // 3. Resolve download fixes &amp; and follows 302 hop
        let dl = drv.resolve_download("2002", "").await.unwrap();
        assert_eq!(dl.url, "https://cdn.189.cn/final/Demo.mkv");

        // 4. Rename uses renameFolder.action for folder 1001 and renameFile.action for file 2002
        let mut renames = HashMap::new();
        renames.insert("1001".into(), "Movies2".into());
        renames.insert("2002".into(), "Demo2.mkv".into());
        drv.batch_rename(&renames).await.unwrap();
        let mut calls = rename_paths.lock().unwrap().clone();
        calls.sort();
        assert_eq!(calls, vec!["/renameFile.action", "/renameFolder.action"]);

        // 5. Batch task (copy_files) polls checkBatchTask until status 4
        let items = drv.list_dir("-11").await.unwrap();
        assert_eq!(items.len(), 2);
        drv.copy_files("-11", &["1001".into()]).await.unwrap();
        assert_eq!(batch_checks.load(Ordering::SeqCst), 2);

        // 6. Streaming encrypted upload
        let tmp = tempfile::tempdir().unwrap();
        let fpath = tmp.path().join("up.mkv");
        let payload = b"cloud189-encrypted-streaming-bytes";
        tokio::fs::write(&fpath, payload).await.unwrap();
        let out = drv.upload_file(&fpath, "-11", "up.mkv").await.unwrap();
        assert!(!out.rapid);
        assert_eq!(out.pick_code.as_deref(), Some("99999"));
        assert_eq!(uploaded_bytes.lock().unwrap().as_slice(), payload);
    }

    #[tokio::test]
    async fn family_mode_auto_discovers_family_id_and_uses_family_endpoints() {
        let server = MockServer::start(|req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            match path_only {
                "/getSessionForPC.action" => MockResponse::json(
                    200,
                    json!({
                        "res_code": 0,
                        "loginName": "family_user",
                        "sessionKey": "SK-P",
                        "sessionSecret": "0123456789abcdef0123456789abcdef",
                        "familySessionKey": "SK-F",
                        "familySessionSecret": "fedcba9876543210fedcba9876543210"
                    }),
                ),
                "/family/manage/getFamilyList.action" => {
                    assert_eq!(req.headers.get("sessionkey").map(String::as_str), Some("SK-F"));
                    MockResponse::json(
                        200,
                        json!({
                            "familyInfoResp": [{ "familyId": 778899, "remarkName": "Home", "userRole": 1 }]
                        }),
                    )
                }
                "/family/file/listFiles.action" => {
                    assert!(req.path.contains("familyId=778899"));
                    assert_eq!(req.headers.get("sessionkey").map(String::as_str), Some("SK-F"));
                    MockResponse::json(
                        200,
                        json!({
                            "fileListAO": {
                                "count": 1,
                                "folderList": [],
                                "fileList": [{ "id": 5001, "name": "FamilyClip.mp4", "size": 1024 }]
                            }
                        }),
                    )
                }
                "/portal/getUserSizeInfo.action" => MockResponse::json(
                    200,
                    json!({
                        "cloudCapacityInfo": { "totalSize": 100, "usedSize": 10 },
                        "familyCapacityInfo": { "totalSize": 9999, "usedSize": 2222 }
                    }),
                ),
                _ => MockResponse::json(404, json!({ "code": "FileNotFound" })),
            }
        })
        .await;

        let drv = Cloud189Driver::new_with_config(Cloud189Config {
            id: "c189-fam".into(),
            name: "c189-fam".into(),
            access_token: "at-ok".into(),
            drive_type: Cloud189DriveType::Family,
            api_url: server.base_url.clone(),
            auth_url: server.base_url.clone(),
            upload_url: server.base_url.clone(),
            web_url: server.base_url.clone(),
            ..Default::default()
        });

        let items = drv.list_dir("").await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "FamilyClip.mp4");

        let sp = drv.space_info().await.unwrap();
        assert_eq!(sp.total_bytes, 9999);
        assert_eq!(sp.used_bytes, 2222);
    }

    #[tokio::test]
    async fn cloud189_qr_start_returns_bare_uuid_and_reads_extra_access_token() {
        let inst: PluginInstanceConfig = serde_json::from_value(json!({
            "id": "c189-1",
            "type": "cloud189",
            "name": "My189",
            "extra": {
                "access_token": "extra-189-at",
                "refresh_token": "extra-189-rt",
                "drive_type": "family",
                "family_id": "fam-42"
            }
        }))
        .unwrap();
        let cfg = Cloud189Config::from_plugin_instance(&inst, None);
        assert_eq!(cfg.access_token, "extra-189-at");
        assert_eq!(cfg.refresh_token, "extra-189-rt");
        assert_eq!(cfg.drive_type, Cloud189DriveType::Family);
        assert_eq!(cfg.family_id, "fam-42");

        // Live mock QR login start must expose bare uuid (NOT an image.do URL!)
        let server = MockServer::start(|req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            match path_only {
                "/api/portal/unifyLoginForPC.action" => MockResponse::text(
                    200,
                    "text/html",
                    r#"<script>var lt = "LT123"; var reqId = "REQ456"; var paramId = "PID789";</script>"#,
                ),
                "/api/logbox/oauth2/getUUID.do" => MockResponse::json(
                    200,
                    json!({
                        "uuid": "bare-uuid-9999",
                        "encodeuuid": "enc-uuid-9999",
                        "encryuuid": "cry-uuid-9999"
                    }),
                ),
                _ => MockResponse::json(404, json!({})),
            }
        })
        .await;

        let drv = Cloud189Driver::new_with_config(Cloud189Config {
            web_url: server.base_url.clone(),
            auth_url: server.base_url.clone(),
            api_url: server.base_url.clone(),
            ..Default::default()
        });
        let sess = drv.start_qr_login().await.unwrap();
        assert_eq!(sess.uuid, "bare-uuid-9999");
        assert_eq!(sess.encode_uuid, "enc-uuid-9999");
        assert_eq!(sess.qr_code_url(), "bare-uuid-9999");

        let payload = sess.to_auth_start_json("c189_s1");
        assert_eq!(payload["qrcode_url"], "bare-uuid-9999");
        assert_eq!(payload["uuid"], "bare-uuid-9999");
        assert!(!payload["qrcode_url"].as_str().unwrap().contains("image.do"));
    }
}
