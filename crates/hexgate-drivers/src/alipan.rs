use std::collections::{HashMap, HashSet, VecDeque};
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
use md5::{Digest as _, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::util::{
    TtlMap, build_http_client_with_proxy, extra_map_json, hash_file_sha1_hex, json_param_bool,
    json_param_str, load_json_state_migrating, parse_flexible_datetime, resolve_driver_state_paths,
    resolve_plugin_access_token, resolve_plugin_proxy_url, resolve_plugin_root_path,
    save_json_state, stream_file_range_body, unwrap_auth_params, validate_entry_name,
};

pub const DEFAULT_ALIPAN_BASE_URL: &str = "https://openapi.alipan.com";
pub const DEFAULT_ALIPAN_ONLINE_API: &str = "https://api.oplist.org/alicloud/renewapi";
pub const ALIPAN_AUTH_FLOW_ID: &str = "qrcode";
pub const ALIPAN_AUTH_FLOW_KIND: &str = "qrcode";
const ALIPAN_ENTRY_CACHE_TTL: Duration = Duration::from_secs(120);

pub type AlipanTokenCallback = Arc<dyn Fn(&AlipanTokenState) + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlipanTokenState {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Clone)]
pub struct AlipanConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub drive_id: String,
    pub drive_type: String,
    pub root_path: String,
    pub root_folder_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub use_online_api: bool,
    pub api_url_address: String,
    pub alipan_type: String,
    pub client_id: String,
    pub client_secret: String,
    pub remove_way: String,
    pub rapid_upload: bool,
    pub stream_mode: String,
    pub insecure_tls: bool,
    pub proxy_url: String,
    pub state_dir: Option<PathBuf>,
    pub state_path: Option<PathBuf>,
    pub on_token_refresh: Option<AlipanTokenCallback>,
    /// Optional custom OAuth token URL (legacy `AlipanDriver::new` compatibility).
    pub legacy_oauth_token_url: String,
    /// Optional override for upload part size (defaults to dynamic 20 MiB - 5 GiB).
    pub part_size_override: Option<u64>,
}

impl Default for AlipanConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_url: DEFAULT_ALIPAN_BASE_URL.to_owned(),
            drive_id: String::new(),
            drive_type: "resource".to_owned(),
            root_path: "/".to_owned(),
            root_folder_id: String::new(),
            access_token: String::new(),
            refresh_token: String::new(),
            use_online_api: true,
            api_url_address: DEFAULT_ALIPAN_ONLINE_API.to_owned(),
            alipan_type: "default".to_owned(),
            client_id: String::new(),
            client_secret: String::new(),
            remove_way: "trash".to_owned(),
            rapid_upload: true,
            stream_mode: "redirect".to_owned(),
            insecure_tls: false,
            proxy_url: String::new(),
            state_dir: None,
            state_path: None,
            on_token_refresh: None,
            legacy_oauth_token_url: String::new(),
            part_size_override: None,
        }
    }
}

impl AlipanConfig {
    /// Build an `AlipanConfig` from a `PluginInstanceConfig` with full Go parity:
    /// reads `extra.access_token` (falling back to `inst.token` / `extra.token`),
    /// `extra.refresh_token`, `extra.use_online_api`, and self-hosted OAuth credentials.
    pub fn from_plugin_instance(inst: &PluginInstanceConfig, state_dir: Option<PathBuf>) -> Self {
        let extra = extra_map_json(inst);
        let name = if inst.name.trim().is_empty() {
            inst.id.trim().to_owned()
        } else {
            inst.name.trim().to_owned()
        };
        let drive_type = {
            let dt = json_param_str(&extra, "drive_type");
            if dt.is_empty() {
                "resource".to_owned()
            } else {
                dt
            }
        };
        let alipan_type = {
            let at = json_param_str(&extra, "alipan_type");
            if at.is_empty() {
                "default".to_owned()
            } else {
                at
            }
        };
        let remove_way = {
            let rw = json_param_str(&extra, "remove_way");
            if rw.is_empty() {
                "trash".to_owned()
            } else {
                rw
            }
        };
        let api_url_address = {
            let addr = json_param_str(&extra, "api_url_address");
            if addr.is_empty() {
                DEFAULT_ALIPAN_ONLINE_API.to_owned()
            } else {
                addr
            }
        };
        let base_url = if !inst.base_url.trim().is_empty() {
            inst.base_url.trim().to_owned()
        } else {
            let from_extra = json_param_str(&extra, "base_url");
            if from_extra.is_empty() {
                DEFAULT_ALIPAN_BASE_URL.to_owned()
            } else {
                from_extra
            }
        };
        Self {
            id: inst.id.trim().to_owned(),
            name,
            base_url,
            drive_id: json_param_str(&extra, "drive_id"),
            drive_type,
            root_path: resolve_plugin_root_path(inst, &extra),
            root_folder_id: json_param_str(&extra, "root_folder_id"),
            access_token: resolve_plugin_access_token(inst, &extra),
            refresh_token: json_param_str(&extra, "refresh_token"),
            use_online_api: json_param_bool(&extra, "use_online_api", true),
            api_url_address,
            alipan_type,
            client_id: json_param_str(&extra, "client_id"),
            client_secret: json_param_str(&extra, "client_secret"),
            remove_way,
            rapid_upload: json_param_bool(&extra, "rapid_upload", true),
            stream_mode: inst.stream_mode.clone(),
            insecure_tls: inst.insecure_tls || json_param_bool(&extra, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(&extra),
            state_dir,
            legacy_oauth_token_url: json_param_str(&extra, "oauth_token_url"),
            ..Default::default()
        }
    }

    /// Build an `AlipanConfig` for starting QR login, unwrapping `{ "params": { ... } }`
    /// (matching Go `vfsplugin.AuthStartRequest`) as well as flat parameter payloads.
    pub fn from_auth_start_params(raw: &Value, state_dir: Option<PathBuf>) -> Self {
        let p = unwrap_auth_params(raw);
        let client_id = json_param_str(p, "client_id");
        let client_secret = json_param_str(p, "client_secret");
        let base_url = {
            let u = json_param_str(p, "base_url");
            if u.is_empty() {
                DEFAULT_ALIPAN_BASE_URL.to_owned()
            } else {
                u
            }
        };
        let default_online = client_id.is_empty() || client_secret.is_empty();
        Self {
            base_url,
            client_id,
            client_secret,
            use_online_api: json_param_bool(p, "use_online_api", default_online),
            insecure_tls: json_param_bool(p, "insecure_tls", false),
            proxy_url: resolve_plugin_proxy_url(p),
            state_dir,
            ..Default::default()
        }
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
pub struct AlipanQrSession {
    pub sid: String,
    pub qr_code_url: String,
    pub base_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub expires_at: DateTime<Utc>,
}

impl AlipanQrSession {
    pub fn auth_url(&self) -> &str {
        &self.qr_code_url
    }

    /// Serialize to Go `vfsplugin.AuthStartResponse`-compatible JSON payload.
    pub fn to_auth_start_json(&self, session_id: &str) -> Value {
        json!({
            "session_id": session_id,
            "status": "pending",
            "sid": self.sid,
            "qrcode_url": self.qr_code_url,
            "auth_url": self.qr_code_url,
            "message": "请使用阿里云盘 App 扫描二维码并点击确认授权",
            "expires_at": self.expires_at.to_rfc3339(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AlipanQrPoll {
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
        message: String,
    },
}

impl AlipanQrPoll {
    /// Serialize to Go `drivers/alipan/main.go:PollAuthFlow`-compatible JSON payload
    /// (including `token`, `access_token`, `refresh_token`, `use_online_api: false`, `account_name`).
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
            Self::Failed { message } => json!({
                "session_id": session_id,
                "status": "failed",
                "message": message,
            }),
            Self::Completed {
                access_token,
                refresh_token,
                account_name,
            } => {
                let res = json!({
                    "token": access_token,
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "use_online_api": false,
                    "account_name": account_name,
                });
                json!({
                    "session_id": session_id,
                    "status": "completed",
                    "message": "阿里云盘扫码授权成功",
                    "result": res,
                    "data": res,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlipanAccountInfo {
    pub user_id: String,
    pub nick_name: String,
    pub drive_id: String,
    pub drive_type: String,
    pub total_size: u64,
    pub used_size: u64,
}

#[derive(Debug, Clone, Default)]
struct AlipanApiError {
    code: String,
    message: String,
}

/// 阿里云盘 OpenAPI driver (OpenList online renewapi + self-hosted OAuth + streaming rapid/multipart upload).
pub struct AlipanDriver {
    name: String,
    base_url: String,
    drive_type: String,
    root_path: String,
    root_folder_id: String,
    use_online_api: bool,
    api_url_address: String,
    alipan_type: String,
    client_id: String,
    client_secret: String,
    legacy_oauth_token_url: String,
    remove_way: String,
    rapid_upload: bool,
    stream_mode: String,
    insecure_tls: bool,
    state_path: Option<PathBuf>,
    on_token_refresh: Option<AlipanTokenCallback>,
    part_size_override: Option<u64>,

    http: reqwest::Client,
    upload_http: reqwest::Client,

    tokens: RwLock<AlipanTokenState>,
    refresh_lock: tokio::sync::Mutex<()>,
    drive_id: RwLock<String>,
    user_id: RwLock<String>,
    nick_name: RwLock<String>,
    effective_root: RwLock<Option<String>>,
    path_cache: TtlMap<String, VfsFile>,
    id_cache: TtlMap<String, VfsFile>,
}

impl AlipanDriver {
    /// Backward-compatible constructor matching existing `hexgate-server` call sites.
    pub fn new(
        name: impl Into<String>,
        drive_id: impl Into<String>,
        access_token: impl Into<String>,
        refresh_token: impl Into<String>,
        oauth_token_url: impl Into<String>,
    ) -> Self {
        let name_str = name.into();
        let oauth_url = oauth_token_url.into();
        let trimmed_oauth = oauth_url.trim().to_owned();
        let is_renewapi = trimmed_oauth.contains("renewapi");
        let mut cfg = AlipanConfig {
            id: name_str.clone(),
            name: name_str,
            drive_id: drive_id.into(),
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            ..Default::default()
        };
        if !trimmed_oauth.is_empty() {
            if is_renewapi {
                cfg.use_online_api = true;
                cfg.api_url_address = trimmed_oauth;
            } else {
                cfg.use_online_api = false;
                cfg.legacy_oauth_token_url = trimmed_oauth;
            }
        }
        Self::new_with_config(cfg)
    }

    pub fn new_with_config(cfg: AlipanConfig) -> Self {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_ALIPAN_BASE_URL.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let api_url_address = if cfg.api_url_address.trim().is_empty() {
            DEFAULT_ALIPAN_ONLINE_API.to_owned()
        } else {
            cfg.api_url_address.trim().to_owned()
        };
        let drive_type = match cfg.drive_type.trim().to_ascii_lowercase().as_str() {
            "backup" => "backup".to_owned(),
            "default" => "default".to_owned(),
            _ => "resource".to_owned(),
        };
        let remove_way = if cfg.remove_way.trim().eq_ignore_ascii_case("delete") {
            "delete".to_owned()
        } else {
            "trash".to_owned()
        };
        let stream_mode = if cfg.stream_mode.trim().eq_ignore_ascii_case("proxy") {
            "proxy".to_owned()
        } else {
            "redirect".to_owned()
        };

        let mut tokens = AlipanTokenState {
            access_token: cfg.access_token.trim().to_owned(),
            refresh_token: cfg.refresh_token.trim().to_owned(),
        };

        let state_paths = if cfg.state_path.is_none() && tokens.refresh_token.is_empty() {
            None
        } else {
            let key = if !cfg.id.trim().is_empty() {
                cfg.id.trim()
            } else if !cfg.name.trim().is_empty() {
                cfg.name.trim()
            } else {
                tokens.refresh_token.as_str()
            };
            resolve_driver_state_paths(cfg.state_path, cfg.state_dir, "alipan", key)
        };
        let state_path = state_paths.as_ref().map(|p| p.primary.clone());

        if let Some(ref sp) = state_paths
            && let Some(saved) = load_json_state_migrating::<AlipanTokenState>(sp)
        {
            let cur_sub = extract_jwt_sub(&tokens.refresh_token);
            let saved_sub = extract_jwt_sub(&saved.refresh_token);
            let sub_mismatch =
                matches!((cur_sub, saved_sub), (Some(a), Some(b)) if !a.is_empty() && a != b);
            if !sub_mismatch {
                if !saved.refresh_token.is_empty() {
                    tokens.refresh_token = saved.refresh_token;
                }
                if tokens.access_token.is_empty() && !saved.access_token.is_empty() {
                    tokens.access_token = saved.access_token;
                }
            }
        }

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
            drive_type,
            root_path: normalize_cloud_path(&cfg.root_path),
            root_folder_id: cfg.root_folder_id.trim().to_owned(),
            use_online_api: cfg.use_online_api,
            api_url_address,
            alipan_type: cfg.alipan_type.trim().to_owned(),
            client_id: cfg.client_id.trim().to_owned(),
            client_secret: cfg.client_secret.trim().to_owned(),
            legacy_oauth_token_url: cfg.legacy_oauth_token_url.trim().to_owned(),
            remove_way,
            rapid_upload: cfg.rapid_upload,
            stream_mode,
            insecure_tls: cfg.insecure_tls,
            state_path,
            on_token_refresh: cfg.on_token_refresh,
            part_size_override: cfg.part_size_override,
            http,
            upload_http,
            tokens: RwLock::new(tokens),
            refresh_lock: tokio::sync::Mutex::new(()),
            drive_id: RwLock::new(cfg.drive_id.trim().to_owned()),
            user_id: RwLock::new(String::new()),
            nick_name: RwLock::new(String::new()),
            effective_root: RwLock::new(None),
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

    pub fn with_client_credentials(
        mut self,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        self.client_id = client_id.into().trim().to_owned();
        self.client_secret = client_secret.into().trim().to_owned();
        if !self.client_id.is_empty() && !self.client_secret.is_empty() {
            self.use_online_api = false;
        }
        self
    }

    pub fn with_online_api(mut self, enabled: bool, api_url_address: impl Into<String>) -> Self {
        self.use_online_api = enabled;
        let url = api_url_address.into();
        if !url.trim().is_empty() {
            self.api_url_address = url.trim().to_owned();
        }
        self
    }

    pub fn with_drive_type(mut self, drive_type: impl Into<String>) -> Self {
        self.drive_type = match drive_type.into().trim().to_ascii_lowercase().as_str() {
            "backup" => "backup".to_owned(),
            "default" => "default".to_owned(),
            _ => "resource".to_owned(),
        };
        self
    }

    pub fn with_remove_way(mut self, remove_way: impl Into<String>) -> Self {
        self.remove_way = if remove_way.into().trim().eq_ignore_ascii_case("delete") {
            "delete".to_owned()
        } else {
            "trash".to_owned()
        };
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

    pub fn with_rapid_upload(mut self, enabled: bool) -> Self {
        self.rapid_upload = enabled;
        self
    }

    pub fn with_state_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_path = Some(path.into());
        self
    }

    pub fn with_token_callback(mut self, cb: AlipanTokenCallback) -> Self {
        self.on_token_refresh = Some(cb);
        self
    }

    pub fn stream_mode(&self) -> &str {
        &self.stream_mode
    }

    pub fn insecure_tls(&self) -> bool {
        self.insecure_tls
    }

    pub fn token_state(&self) -> AlipanTokenState {
        self.tokens.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn persist_tokens(&self, st: &AlipanTokenState) {
        if let Some(ref sp) = self.state_path {
            save_json_state(sp, st);
        }
        if let Some(ref cb) = self.on_token_refresh {
            cb(st);
        }
    }

    fn can_refresh(&self) -> bool {
        let cur = self.token_state();
        if cur.refresh_token.trim().is_empty() {
            return false;
        }
        (!self.client_id.is_empty() && !self.client_secret.is_empty())
            || (self.use_online_api && !self.api_url_address.is_empty())
            || !self.legacy_oauth_token_url.is_empty()
    }

    async fn refresh_token_now(&self, failed_access_token: &str) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        let cur = self.token_state();
        if !cur.access_token.is_empty() && cur.access_token != failed_access_token {
            return Ok(cur.access_token);
        }
        if cur.refresh_token.trim().is_empty() {
            return Err(HexError::Auth(
                "alipan missing refresh_token; cannot refresh access token".into(),
            ));
        }

        let mut last_err = None;
        for _attempt in 0..3 {
            match self.do_refresh_token(&cur.refresh_token).await {
                Ok((new_rt, new_at)) => {
                    let updated = {
                        let mut w = self
                            .tokens
                            .write()
                            .map_err(|_| HexError::Other("alipan token lock poisoned".into()))?;
                        if !new_rt.is_empty() {
                            w.refresh_token = new_rt;
                        }
                        w.access_token = new_at.clone();
                        w.clone()
                    };
                    self.persist_tokens(&updated);
                    return Ok(new_at);
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| HexError::Auth("alipan token refresh failed".into())))
    }

    async fn do_refresh_token(&self, cur_refresh: &str) -> Result<(String, String)> {
        // 1. OpenList online renewapi (when enabled and no self-hosted client_id/secret)
        if self.use_online_api
            && !self.api_url_address.is_empty()
            && (self.client_id.is_empty() || self.client_secret.is_empty())
        {
            let mut u = reqwest::Url::parse(&self.api_url_address).map_err(|e| {
                HexError::InvalidInput(format!("invalid alipan api_url_address: {e}"))
            })?;
            let driver_txt = if self.alipan_type.eq_ignore_ascii_case("alipanTV") {
                "alicloud_tv"
            } else {
                "alicloud_qr"
            };
            u.query_pairs_mut()
                .append_pair("refresh_ui", cur_refresh)
                .append_pair("server_use", "true")
                .append_pair("driver_txt", driver_txt);
            let resp = self
                .http
                .get(u)
                .send()
                .await
                .map_err(|e| HexError::Auth(format!("alipan online refresh failed: {e}")))?;
            let val: Value = resp
                .json()
                .await
                .map_err(|e| HexError::Auth(format!("alipan online refresh parse: {e}")))?;
            let at = json_str(val.get("access_token"));
            let rt = json_str(val.get("refresh_token"));
            if at.is_empty() {
                let msg = json_str(val.get("text"));
                return Err(HexError::Auth(if msg.is_empty() {
                    "alipan online refresh returned empty access_token".into()
                } else {
                    msg
                }));
            }
            return Ok((rt, at));
        }

        // 2. Self-hosted OAuth2 refresh (`POST {base_url}/oauth/access_token`)
        if !self.client_id.is_empty() && !self.client_secret.is_empty() {
            let resp = self
                .http
                .post(format!("{}/oauth/access_token", self.base_url))
                .json(&json!({
                    "client_id": self.client_id,
                    "client_secret": self.client_secret,
                    "grant_type": "refresh_token",
                    "refresh_token": cur_refresh,
                }))
                .send()
                .await
                .map_err(|e| HexError::Auth(format!("alipan oauth refresh failed: {e}")))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            let val: Value = serde_json::from_str(&raw)
                .map_err(|e| HexError::Auth(format!("alipan oauth refresh parse: {e}")))?;
            let err_code = json_str(val.get("code"));
            if !status.is_success() || !err_code.is_empty() {
                let msg = json_str(val.get("message"));
                return Err(HexError::Auth(format!(
                    "alipan oauth refresh failed ({err_code}): {msg}"
                )));
            }
            let at = json_str(val.get("access_token"));
            let rt = json_str(val.get("refresh_token"));
            if at.is_empty() {
                return Err(HexError::Auth(
                    "alipan oauth refresh returned empty access_token".into(),
                ));
            }
            if let (Some(old_sub), Some(new_sub)) =
                (extract_jwt_sub(cur_refresh), extract_jwt_sub(&rt))
                && !old_sub.is_empty()
                && !new_sub.is_empty()
                && old_sub != new_sub
            {
                return Err(HexError::Auth(
                    "alipan refresh_token JWT subject mismatch".into(),
                ));
            }
            return Ok((rt, at));
        }

        // 3. Legacy custom oauth_token_url POST fallback
        if !self.legacy_oauth_token_url.is_empty() {
            let resp = self
                .http
                .post(&self.legacy_oauth_token_url)
                .json(&json!({
                    "grant_type": "refresh_token",
                    "refresh_token": cur_refresh,
                }))
                .send()
                .await
                .map_err(|e| HexError::Auth(format!("alipan legacy refresh failed: {e}")))?;
            if !resp.status().is_success() {
                let st = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                return Err(HexError::Auth(format!("alipan refresh HTTP {st}: {txt}")));
            }
            let val: Value = resp
                .json()
                .await
                .map_err(|e| HexError::Parse(e.to_string()))?;
            let at = json_str(val.get("access_token"));
            let rt = json_str(val.get("refresh_token"));
            if at.is_empty() {
                return Err(HexError::Auth("alipan refresh returned empty token".into()));
            }
            return Ok((rt, at));
        }

        Err(HexError::InvalidInput(
            "alipan requires client_id/client_secret or online refresh api".into(),
        ))
    }

    async fn ensure_token(&self) -> Result<String> {
        let cur = self.token_state();
        if !cur.access_token.is_empty() {
            return Ok(cur.access_token);
        }
        self.refresh_token_now("").await
    }

    /// Start self-hosted Alipan App QR authorization (`POST /oauth/authorize/qrcode`).
    pub async fn start_qr_login(&self) -> Result<AlipanQrSession> {
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err(HexError::InvalidInput(
                "alipan QR login requires client_id and client_secret".into(),
            ));
        }
        let resp = self
            .http
            .post(format!("{}/oauth/authorize/qrcode", self.base_url))
            .json(&json!({
                "client_id": self.client_id,
                "client_secret": self.client_secret,
                "scopes": ["user:base", "file:all:read", "file:all:write"],
                "width": 280,
                "height": 280,
            }))
            .send()
            .await
            .map_err(|e| HexError::Network(format!("alipan qrcode start: {e}")))?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| HexError::Parse(format!("alipan qrcode parse: {e}")))?;
        if !status.is_success() {
            return Err(HexError::Auth(format!(
                "alipan qrcode HTTP {status}: {}",
                json_str(val.get("message"))
            )));
        }
        let sid = json_str(val.get("sid"));
        let qr_code_url = json_str(val.get("qrCodeUrl"));
        if sid.is_empty() || qr_code_url.is_empty() {
            return Err(HexError::upstream("alipan qrcode missing sid or qrCodeUrl"));
        }
        Ok(AlipanQrSession {
            sid,
            qr_code_url,
            base_url: self.base_url.clone(),
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
            expires_at: Utc::now() + chrono::Duration::minutes(5),
        })
    }

    /// Poll Alipan App QR authorization (`GET /oauth/qrcode/{sid}/status` -> `/oauth/access_token`).
    pub async fn poll_qr_login(&self, session: &AlipanQrSession) -> Result<AlipanQrPoll> {
        if Utc::now() > session.expires_at {
            return Ok(AlipanQrPoll::Expired {
                message: "二维码已过期，请点击重试重新生成".into(),
            });
        }
        let status_url = format!(
            "{}/oauth/qrcode/{}/status",
            session.base_url,
            urlencoding::encode(&session.sid)
        );
        let resp = self
            .http
            .get(&status_url)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("alipan qrcode status: {e}")))?;
        if !resp.status().is_success() {
            return Ok(AlipanQrPoll::Failed {
                message: format!("查询扫码状态失败: HTTP {}", resp.status()),
            });
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("alipan qrcode status parse: {e}")))?;
        let st = json_str(val.get("status"));
        let auth_code = json_str(val.get("authCode"));
        match st.as_str() {
            "" | "WaitLogin" => Ok(AlipanQrPoll::Pending {
                message: "等待阿里云盘 App 扫码...".into(),
            }),
            "ScanSuccess" => Ok(AlipanQrPoll::Scanned {
                message: "已扫码，请在阿里云盘 App 中点击确认授权".into(),
            }),
            "QRCodeExpired" => Ok(AlipanQrPoll::Expired {
                message: "二维码已过期，请点击重试重新生成".into(),
            }),
            "LoginSuccess" => {
                if auth_code.is_empty() {
                    return Ok(AlipanQrPoll::Failed {
                        message: "授权成功但未返回 authCode".into(),
                    });
                }
                let tok_resp = self
                    .http
                    .post(format!("{}/oauth/access_token", session.base_url))
                    .json(&json!({
                        "client_id": session.client_id,
                        "client_secret": session.client_secret,
                        "grant_type": "authorization_code",
                        "code": auth_code,
                    }))
                    .send()
                    .await
                    .map_err(|e| HexError::Network(format!("alipan exchange token: {e}")))?;
                let tok_status = tok_resp.status();
                let tok_val: Value = tok_resp
                    .json()
                    .await
                    .map_err(|e| HexError::Parse(format!("alipan exchange token parse: {e}")))?;
                if !tok_status.is_success() {
                    return Ok(AlipanQrPoll::Failed {
                        message: format!("换取令牌失败: {}", json_str(tok_val.get("message"))),
                    });
                }
                let access_token = json_str(tok_val.get("access_token"));
                let refresh_token = json_str(tok_val.get("refresh_token"));
                if refresh_token.is_empty() {
                    return Ok(AlipanQrPoll::Failed {
                        message: "阿里云盘未返回有效 refresh_token".into(),
                    });
                }
                let mut account_name = String::new();
                if !access_token.is_empty()
                    && let Ok(u_resp) = self
                        .http
                        .get(format!("{}/oauth/users/info", session.base_url))
                        .bearer_auth(&access_token)
                        .send()
                        .await
                    && let Ok(u_val) = u_resp.json::<Value>().await
                {
                    account_name = {
                        let n = json_str(u_val.get("name"));
                        if !n.is_empty() {
                            n
                        } else {
                            json_str(u_val.get("id"))
                        }
                    };
                }
                let updated = AlipanTokenState {
                    access_token: access_token.clone(),
                    refresh_token: refresh_token.clone(),
                };
                if let Ok(mut w) = self.tokens.write() {
                    *w = updated.clone();
                }
                self.persist_tokens(&updated);
                Ok(AlipanQrPoll::Completed {
                    access_token,
                    refresh_token,
                    account_name,
                })
            }
            other => Ok(AlipanQrPoll::Pending {
                message: format!("当前状态: {other}"),
            }),
        }
    }

    async fn api_post_raw(
        &self,
        endpoint: &str,
        body: &Value,
    ) -> std::result::Result<Value, (Option<AlipanApiError>, HexError)> {
        let url = format!("{}{endpoint}", self.base_url);
        for attempt in 0..2 {
            let tok = self.ensure_token().await.map_err(|e| (None, e))?;
            let resp = self
                .http
                .post(&url)
                .bearer_auth(&tok)
                .json(body)
                .send()
                .await
                .map_err(|e| (None, HexError::Network(format!("alipan {endpoint}: {e}"))))?;
            let status = resp.status();
            let raw = resp
                .text()
                .await
                .map_err(|e| (None, HexError::Network(e.to_string())))?;

            let parsed: Option<Value> = serde_json::from_str(&raw).ok();
            let api_err = parsed.as_ref().and_then(|v| {
                let code = json_str(v.get("code"));
                if !code.is_empty() {
                    Some(AlipanApiError {
                        code,
                        message: json_str(v.get("message")),
                    })
                } else {
                    None
                }
            });

            if !status.is_success() || api_err.is_some() {
                let code_str = api_err.as_ref().map(|e| e.code.as_str()).unwrap_or("");
                let is_token_err = status.as_u16() == 401
                    || code_str == "AccessTokenInvalid"
                    || code_str == "AccessTokenExpired"
                    || code_str == "I400JD";
                if attempt == 0 && is_token_err && self.can_refresh() {
                    self.refresh_token_now(&tok)
                        .await
                        .map_err(|e| (api_err.clone(), e))?;
                    continue;
                }
                let mapped = map_alipan_error(status.as_u16(), api_err.as_ref(), &raw);
                return Err((api_err, mapped));
            }

            if raw.trim().is_empty() {
                return Ok(Value::Null);
            }
            return parsed.ok_or_else(|| {
                (
                    None,
                    HexError::Parse(format!("alipan {endpoint} invalid json: {raw}")),
                )
            });
        }
        Err((
            None,
            HexError::Auth("alipan token refresh retry exhausted".into()),
        ))
    }

    async fn api_post(&self, endpoint: &str, body: Value) -> Result<Value> {
        self.api_post_raw(endpoint, &body).await.map_err(|(_, e)| e)
    }

    async fn ensure_drive_id(&self) -> Result<String> {
        if let Ok(d) = self.drive_id.read()
            && !d.is_empty()
        {
            return Ok(d.clone());
        }
        let val = self
            .api_post("/adrive/v1.0/user/getDriveInfo", json!({}))
            .await?;
        let default_id = json_str(val.get("default_drive_id"));
        let resource_id = json_str(val.get("resource_drive_id"));
        let backup_id = json_str(val.get("backup_drive_id"));
        let picked = match self.drive_type.as_str() {
            "resource" => first_non_empty(&[&resource_id, &default_id, &backup_id]),
            "backup" => first_non_empty(&[&backup_id, &default_id, &resource_id]),
            _ => first_non_empty(&[&default_id, &resource_id, &backup_id]),
        };
        if picked.is_empty() {
            return Err(HexError::upstream(
                "alipan getDriveInfo returned empty drive_id",
            ));
        }
        if let Ok(mut w) = self.drive_id.write() {
            *w = picked.clone();
        }
        if let Ok(mut w) = self.user_id.write() {
            *w = json_str(val.get("user_id"));
        }
        if let Ok(mut w) = self.nick_name.write() {
            let nick = json_str(val.get("nick_name"));
            *w = if !nick.is_empty() {
                nick
            } else {
                json_str(val.get("name"))
            };
        }
        Ok(picked)
    }

    pub async fn account_info(&self) -> Result<AlipanAccountInfo> {
        let drive_id = self.ensure_drive_id().await?;
        let space = self.space_info().await.unwrap_or_default();
        Ok(AlipanAccountInfo {
            user_id: self.user_id.read().map(|g| g.clone()).unwrap_or_default(),
            nick_name: self.nick_name.read().map(|g| g.clone()).unwrap_or_default(),
            drive_id,
            drive_type: self.drive_type.clone(),
            total_size: space.total_bytes,
            used_size: space.used_bytes,
        })
    }

    async fn resolve_effective_root(&self) -> Result<String> {
        if let Ok(g) = self.effective_root.read()
            && let Some(ref id) = *g
        {
            return Ok(id.clone());
        }
        self.ensure_drive_id().await?;
        let id = if !self.root_folder_id.is_empty() {
            self.root_folder_id.clone()
        } else if self.root_path == "/" || self.root_path.is_empty() {
            "root".to_owned()
        } else {
            let entry = self
                .walk_path_from("root", "/", &self.root_path, false)
                .await?;
            if !entry.is_dir {
                return Err(HexError::InvalidInput(format!(
                    "alipan root_path is not a directory: {}",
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

    async fn normalize_ref_to_id(&self, raw: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "/" || trimmed == "0" {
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

    async fn list_by_parent_raw(&self, parent_id: &str, parent_path: &str) -> Result<Vec<VfsFile>> {
        const MAX_PAGES: usize = 10_000;
        let drive_id = self.ensure_drive_id().await?;
        let mut out = Vec::new();
        let mut marker = String::new();
        let mut seen_markers: HashSet<String> = HashSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(HexError::Upstream {
                    code: 0,
                    message: format!(
                        "alipan openFile/list pagination exceeded max pages ({MAX_PAGES})"
                    ),
                });
            }
            let val = self
                .api_post(
                    "/adrive/v1.0/openFile/list",
                    json!({
                        "drive_id": drive_id,
                        "parent_file_id": parent_id,
                        "limit": 200,
                        "marker": marker,
                        "order_by": "name",
                        "order_direction": "ASC",
                    }),
                )
                .await?;
            if let Some(arr) = val.get("items").and_then(Value::as_array) {
                for item in arr {
                    let e = parse_alipan_file(item, parent_id, parent_path);
                    self.cache_entry(&e);
                    out.push(e);
                }
            }
            marker = json_str(val.get("next_marker"));
            if marker.is_empty() {
                break;
            }
            if !seen_markers.insert(marker.clone()) {
                return Err(HexError::Upstream {
                    code: 0,
                    message: format!(
                        "alipan openFile/list pagination repeated next_marker at page {pages}"
                    ),
                });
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
                        "alipan intermediate path is not dir: {next_path}"
                    )));
                }
                cur_id = cached.id.clone();
                cur_path = next_path;
                current = Some(cached);
                continue;
            }
            let items = self.list_by_parent_raw(&cur_id, &cur_path).await?;
            let matched = items.into_iter().find(|e| e.name == *seg).ok_or_else(|| {
                HexError::NotFound(format!("alipan path not found: {norm_target}"))
            })?;
            if idx < parts.len() - 1 && !matched.is_dir {
                return Err(HexError::NotFound(format!(
                    "alipan intermediate path is not dir: {next_path}"
                )));
            }
            cur_id = matched.id.clone();
            cur_path = next_path;
            current = Some(matched);
        }

        current.ok_or_else(|| HexError::NotFound(format!("alipan path not found: {norm_target}")))
    }

    /// Search files via `POST /adrive/v1.0/openFile/search`.
    pub async fn search_files(&self, keyword: &str) -> Result<Vec<VfsFile>> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let drive_id = self.ensure_drive_id().await?;
        let escaped = kw.replace('\'', r"\'");
        let val = self
            .api_post(
                "/adrive/v1.0/openFile/search",
                json!({
                    "drive_id": drive_id,
                    "limit": 100,
                    "query": format!("name match '{escaped}'"),
                }),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("items").and_then(Value::as_array) {
            for item in arr {
                out.push(parse_alipan_file(item, "", ""));
            }
        }
        Ok(out)
    }

    fn cache_entry(&self, entry: &VfsFile) {
        if !entry.id.is_empty() {
            self.id_cache
                .insert(entry.id.clone(), entry.clone(), ALIPAN_ENTRY_CACHE_TTL);
        }
        if !entry.path.is_empty() && entry.path != "/" {
            self.path_cache
                .insert(entry.path.clone(), entry.clone(), ALIPAN_ENTRY_CACHE_TTL);
        }
    }

    fn clear_caches(&self) {
        self.path_cache.clear();
        self.id_cache.clear();
    }
}

#[async_trait]
impl StorageDriver for AlipanDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::Alipan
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
        // When no custom root_folder_id/root_path is set, try openFile/get_by_path first,
        // falling back to directory walking if needed.
        if self.root_folder_id.is_empty() && self.root_path == "/" {
            let drive_id = self.ensure_drive_id().await?;
            if let Ok(val) = self
                .api_post(
                    "/adrive/v1.0/openFile/get_by_path",
                    json!({ "drive_id": drive_id, "file_path": norm }),
                )
                .await
            {
                let mut e = parse_alipan_file(&val, "", "");
                if !e.id.is_empty() {
                    e.path = norm;
                    self.cache_entry(&e);
                    return Ok(e);
                }
            }
        }
        self.walk_path_from(&root_id, "/", &norm, true).await
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let parent_path = if dir_id.trim().starts_with('/') {
            normalize_cloud_path(dir_id)
        } else {
            String::new()
        };
        let pid = self.normalize_ref_to_id(dir_id).await?;
        self.list_by_parent_raw(&pid, &parent_path).await
    }

    async fn search_file_in_dir(&self, parent_dir_id: &str, name: &str) -> Result<Option<VfsFile>> {
        let pid = self.normalize_ref_to_id(parent_dir_id).await?;
        let items = self.search_files(name).await?;
        Ok(items.into_iter().find(|e| {
            !e.is_dir && e.name.eq_ignore_ascii_case(name) && (pid.is_empty() || e.parent_id == pid)
        }))
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        let start_id = self.normalize_ref_to_id(dir_id).await?;
        let start_path = normalize_cloud_path(root_path);
        let mut queue = VecDeque::from([(start_id, start_path)]);
        let mut out = Vec::new();
        while let Some((cid, cpath)) = queue.pop_front() {
            for mut entry in self.list_by_parent_raw(&cid, &cpath).await? {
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
        let drive_id = self.ensure_drive_id().await?;
        let file_id = self.normalize_ref_to_id(pick_code).await?;
        let val = self
            .api_post(
                "/adrive/v1.0/openFile/getDownloadUrl",
                json!({
                    "drive_id": drive_id,
                    "file_id": file_id,
                    "expire_sec": 14400,
                }),
            )
            .await?;
        let mut url = json_str(val.get("url")).trim().to_owned();
        if url.is_empty() {
            url = first_non_empty(&[
                &json_str(val.pointer("/streamsUrl/mov")),
                &json_str(val.pointer("/streamsUrl/jpeg")),
            ]);
        }
        if url.is_empty() {
            return Err(HexError::NotFound("alipan download url empty".into()));
        }
        let cached = self.id_cache.get(&file_id);
        let file_size = val
            .get("size")
            .and_then(Value::as_i64)
            .filter(|&s| s > 0)
            .or_else(|| cached.as_ref().map(|e| e.size))
            .unwrap_or(0);
        let file_name = cached.map(|e| e.name).unwrap_or_default();
        Ok(DownloadInfo {
            url,
            file_name,
            file_size,
            pick_code: file_id,
            headers: HashMap::new(),
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let clean = validate_entry_name(name)?;
        let drive_id = self.ensure_drive_id().await?;
        let pid = self.normalize_ref_to_id(parent_id).await?;
        let val = self
            .api_post(
                "/adrive/v1.0/openFile/create",
                json!({
                    "drive_id": drive_id,
                    "parent_file_id": pid,
                    "name": clean,
                    "type": "folder",
                    "check_name_mode": "refuse",
                }),
            )
            .await?;
        self.clear_caches();
        Ok(json_str(val.get("file_id")))
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let drive_id = self.ensure_drive_id().await?;
        let dst = self.normalize_ref_to_id(dst_dir_id).await?;
        for raw_id in file_ids {
            let fid = self.normalize_ref_to_id(raw_id).await?;
            self.api_post(
                "/adrive/v1.0/openFile/move",
                json!({
                    "drive_id": drive_id,
                    "file_id": fid,
                    "to_parent_file_id": dst,
                    "check_name_mode": "ignore",
                }),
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
        let drive_id = self.ensure_drive_id().await?;
        let dst = self.normalize_ref_to_id(dst_dir_id).await?;
        for raw_id in file_ids {
            let fid = self.normalize_ref_to_id(raw_id).await?;
            self.api_post(
                "/adrive/v1.0/openFile/copy",
                json!({
                    "drive_id": drive_id,
                    "file_id": fid,
                    "to_parent_file_id": dst,
                    "auto_rename": false,
                }),
            )
            .await?;
        }
        self.clear_caches();
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        let drive_id = self.ensure_drive_id().await?;
        for (raw_id, new_name) in crate::dual115::sort_rename_keys_deepest_first(renames) {
            let clean = validate_entry_name(&new_name)?;
            let fid = self.normalize_ref_to_id(&raw_id).await?;
            self.api_post(
                "/adrive/v1.0/openFile/update",
                json!({
                    "drive_id": drive_id,
                    "file_id": fid,
                    "name": clean,
                }),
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
        let drive_id = self.ensure_drive_id().await?;
        let uri = if self.remove_way == "delete" {
            "/adrive/v1.0/openFile/delete"
        } else {
            "/adrive/v1.0/openFile/recyclebin/trash"
        };
        for raw_id in file_ids {
            let fid = self.normalize_ref_to_id(raw_id).await?;
            self.api_post(
                uri,
                json!({
                    "drive_id": drive_id,
                    "file_id": fid,
                }),
            )
            .await?;
        }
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
        let drive_id = self.ensure_drive_id().await?;
        let parent_id = self.normalize_ref_to_id(remote_dir_id).await?;
        let file_size = tokio::fs::metadata(local_path).await?.len();

        let part_size = self
            .part_size_override
            .filter(|&p| p > 0)
            .unwrap_or_else(|| cal_alipan_part_size(file_size));
        let count = file_size.div_ceil(part_size).max(1) as usize;
        let part_info_list: Vec<Value> = (1..=count).map(|n| json!({ "part_number": n })).collect();

        let mut create_body = json!({
            "drive_id": drive_id,
            "parent_file_id": parent_id,
            "name": clean_name,
            "type": "file",
            "check_name_mode": "ignore",
            "part_info_list": part_info_list,
        });

        // Pre-hash rapid upload probe (first 1 KiB SHA1) for files > 100 KiB.
        let try_rapid = self.rapid_upload && file_size > 100 * 1024;
        if try_rapid {
            let head_len = 1024usize.min(file_size as usize);
            let mut file = tokio::fs::File::open(local_path).await?;
            let mut head = vec![0u8; head_len];
            file.read_exact(&mut head).await?;
            let pre_hash = hex::encode_upper(Sha1::digest(&head));
            create_body["size"] = json!(file_size as i64);
            create_body["pre_hash"] = json!(pre_hash);
        }

        let mut full_sha1 = String::new();
        let create_resp = match self
            .api_post_raw("/adrive/v1.0/openFile/create", &create_body)
            .await
        {
            Ok(v) => v,
            Err((Some(api_err), _)) if try_rapid && api_err.code == "PreHashMatched" => {
                if let Some(obj) = create_body.as_object_mut() {
                    obj.remove("pre_hash");
                }
                let (sha1_hex, _) = hash_file_sha1_hex(local_path, true).await?;
                let tok = self.ensure_token().await?;
                let proof = cal_alipan_proof_code(&tok, local_path, file_size).await?;
                full_sha1 = sha1_hex.clone();
                create_body["proof_version"] = json!("v1");
                create_body["content_hash_name"] = json!("sha1");
                create_body["content_hash"] = json!(sha1_hex);
                create_body["proof_code"] = json!(proof);
                self.api_post("/adrive/v1.0/openFile/create", create_body)
                    .await?
            }
            Err((_, e)) => return Err(e),
        };

        let rapid = create_resp
            .get("rapid_upload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let file_id = json_str(create_resp.get("file_id"));
        let upload_id = json_str(create_resp.get("upload_id"));

        if !rapid {
            let parts = create_resp
                .get("part_info_list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if parts.is_empty() || file_id.is_empty() || upload_id.is_empty() {
                return Err(HexError::upstream(
                    "alipan non-rapid upload missing part_info_list, file_id, or upload_id",
                ));
            }
            let mut offset = 0u64;
            for (idx, part) in parts.iter().enumerate() {
                let upload_url = json_str(part.get("upload_url"));
                if upload_url.is_empty() {
                    return Err(HexError::upstream(format!(
                        "alipan missing upload_url for part {}",
                        idx + 1
                    )));
                }
                let length = part_size.min(file_size.saturating_sub(offset));
                let body = stream_file_range_body(local_path, offset, length).await?;
                let resp = self
                    .upload_http
                    .put(&upload_url)
                    .header("Content-Length", length.to_string())
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| {
                        HexError::Network(format!("alipan part {} PUT failed: {e}", idx + 1))
                    })?;
                let st = resp.status().as_u16();
                // Accept 200 OK or 409 Conflict (already uploaded part), matching Go driver.
                if st != 200 && st != 409 {
                    let txt = resp.text().await.unwrap_or_default();
                    return Err(HexError::upstream(format!(
                        "alipan part {} PUT HTTP {st}: {}",
                        idx + 1,
                        txt.trim()
                    )));
                }
                offset += length;
            }
            self.api_post(
                "/adrive/v1.0/openFile/complete",
                json!({
                    "drive_id": drive_id,
                    "file_id": file_id,
                    "upload_id": upload_id,
                }),
            )
            .await?;
        }

        self.clear_caches();
        Ok(UploadOutcome {
            rapid,
            file_name: clean_name,
            file_size: file_size as i64,
            sha1: full_sha1,
            remote_dir_id: parent_id,
            pick_code: (!file_id.is_empty()).then_some(file_id),
        })
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        let val = self
            .api_post("/adrive/v1.0/user/getSpaceInfo", json!({}))
            .await?;
        let total = val
            .pointer("/personal_space_info/total_size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = val
            .pointer("/personal_space_info/used_size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(SpaceInfo {
            total_bytes: total,
            used_bytes: used,
            free_bytes: total.saturating_sub(used),
        })
    }
}

/// Dynamic Alipan part size matching Go `calAlipanPartSize` (20 MiB to 5 GiB).
pub fn cal_alipan_part_size(file_size: u64) -> u64 {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;
    const TB: u64 = 1024 * GB;
    if file_size > TB {
        5 * GB
    } else if file_size > 768 * GB {
        109_951_163
    } else if file_size > 512 * GB {
        82_463_373
    } else if file_size > 384 * GB {
        54_975_582
    } else if file_size > 256 * GB {
        41_231_687
    } else if file_size > 128 * GB {
        27_487_791
    } else {
        20 * MB
    }
}

/// Pure proof_code calculation matching Go `calAlipanProofCode`:
/// `offset = u64::from_hex(md5(access_token)[0..16]) % file_size`,
/// `proof_code = base64_std(file[offset .. min(offset + 8, file_size)])`.
pub fn cal_alipan_proof_offset(access_token: &str, file_size: u64) -> Option<(u64, usize)> {
    if file_size == 0 {
        return None;
    }
    let md5_hex = hex::encode(Md5::digest(access_token.as_bytes()));
    let v = u64::from_str_radix(&md5_hex[..16], 16).ok()?;
    let start = v % file_size;
    let end = (start + 8).min(file_size);
    Some((start, (end - start) as usize))
}

pub async fn cal_alipan_proof_code(
    access_token: &str,
    path: &Path,
    file_size: u64,
) -> Result<String> {
    let Some((start, len)) = cal_alipan_proof_offset(access_token, file_size) else {
        return Ok(String::new());
    };
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(SeekFrom::Start(start)).await?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).await?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&buf))
}

pub fn extract_jwt_sub(token: &str) -> Option<String> {
    let segs: Vec<&str> = token.trim().split('.').collect();
    if segs.len() != 3 {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(segs[1])
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(segs[1]))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(segs[1]))
        .ok()?;
    let val: Value = serde_json::from_slice(&decoded).ok()?;
    let sub = json_str(val.get("sub"));
    (!sub.is_empty()).then_some(sub)
}

fn parse_alipan_file(item: &Value, fallback_parent: &str, parent_path: &str) -> VfsFile {
    let id = json_str(item.get("file_id"));
    let parent_id = {
        let p = json_str(item.get("parent_file_id"));
        if p.is_empty() {
            fallback_parent.to_owned()
        } else {
            p
        }
    };
    let name = {
        let n = json_str(item.get("name"));
        if !n.is_empty() {
            n
        } else {
            json_str(item.get("file_name"))
        }
    };
    let is_dir = json_str(item.get("type")).eq_ignore_ascii_case("folder");
    let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
    let path = if !parent_path.is_empty() && !name.is_empty() {
        normalize_cloud_path(&format!("{parent_path}/{name}"))
    } else {
        String::new()
    };
    let updated = json_str(item.get("updated_at"));
    let created = json_str(item.get("created_at"));
    VfsFile {
        id: id.clone(),
        parent_id,
        name,
        path,
        size: if is_dir { 0 } else { size },
        is_dir,
        pick_code: id,
        sha1: json_str(item.get("content_hash")),
        thumb_url: json_str(item.get("thumbnail")),
        modified_at: parse_flexible_datetime(&updated)
            .or_else(|| parse_flexible_datetime(&created)),
    }
}

fn map_alipan_error(status: u16, api_err: Option<&AlipanApiError>, raw: &str) -> HexError {
    let code = api_err.map(|e| e.code.as_str()).unwrap_or("");
    let msg = api_err
        .map(|e| {
            if !e.message.is_empty() {
                e.message.as_str()
            } else {
                e.code.as_str()
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(raw.trim());
    if status == 401
        || matches!(
            code,
            "AccessTokenInvalid" | "AccessTokenExpired" | "RefreshTokenInvalid" | "I400JD"
        )
    {
        return HexError::Auth(format!("alipan auth error ({code}): {msg}"));
    }
    if status == 429 || code == "TooManyRequests" {
        return HexError::RateLimited(format!("alipan rate limited: {msg}"));
    }
    if status == 404 || matches!(code, "NotFound.File" | "NotFound.FileId") {
        return HexError::NotFound(format!("alipan not found: {msg}"));
    }
    if status == 403 {
        return HexError::RiskBlocked(format!("alipan forbidden: {msg}"));
    }
    HexError::Upstream {
        code: status as i64,
        message: format!("alipan error ({code}): {msg}"),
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

    #[test]
    fn part_size_and_proof_code_match_go_spec() {
        const MB: u64 = 1024 * 1024;
        const GB: u64 = 1024 * MB;
        const TB: u64 = 1024 * GB;
        assert_eq!(cal_alipan_part_size(50 * MB), 20 * MB);
        assert_eq!(cal_alipan_part_size(150 * GB), 27_487_791);
        assert_eq!(cal_alipan_part_size(300 * GB), 41_231_687);
        assert_eq!(cal_alipan_part_size(400 * GB), 54_975_582);
        assert_eq!(cal_alipan_part_size(600 * GB), 82_463_373);
        assert_eq!(cal_alipan_part_size(800 * GB), 109_951_163);
        assert_eq!(cal_alipan_part_size(2 * TB), 5 * GB);

        // Verify proof_offset formula
        let token = "test_access_token";
        let md5_hex = hex::encode(Md5::digest(token.as_bytes()));
        let expected_start = u64::from_str_radix(&md5_hex[..16], 16).unwrap() % 1000;
        let (start, len) = cal_alipan_proof_offset(token, 1000).unwrap();
        assert_eq!(start, expected_start);
        assert_eq!(len, (1000 - start).min(8) as usize);
    }

    #[tokio::test]
    async fn proof_code_pre_hash_matched_rapid_and_full_multipart_upload_and_i400jd_refresh() {
        let create_calls = Arc::new(AtomicUsize::new(0));
        let uploaded_parts = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let cc = create_calls.clone();
        let up = uploaded_parts.clone();

        let base_slot: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
        let base_for_h = base_slot.clone();

        let server = MockServer::start(move |req| {
            let path_only = req.path.split('?').next().unwrap_or(&req.path);
            let base = base_for_h.read().unwrap().clone();
            match path_only {
                "/renewapi" => {
                    assert!(req.path.contains("refresh_ui=rt-1"));
                    assert!(req.path.contains("server_use=true"));
                    MockResponse::json(
                        200,
                        json!({
                            "access_token": "at-fresh",
                            "refresh_token": "rt-2"
                        }),
                    )
                }
                "/adrive/v1.0/user/getDriveInfo" => {
                    if req.headers.get("authorization").map(String::as_str)
                        != Some("Bearer at-fresh")
                    {
                        return MockResponse::json(
                            401,
                            json!({ "code": "I400JD", "message": "token invalid" }),
                        );
                    }
                    MockResponse::json(
                        200,
                        json!({
                            "user_id": "u1",
                            "nick_name": "tester",
                            "default_drive_id": "drv-def",
                            "resource_drive_id": "drv-res",
                            "backup_drive_id": "drv-bak"
                        }),
                    )
                }
                "/adrive/v1.0/openFile/create" => {
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                    let n = cc.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First upload: trigger PreHashMatched
                        assert!(body.get("pre_hash").is_some());
                        MockResponse::json(
                            409,
                            json!({ "code": "PreHashMatched", "message": "pre hash matched" }),
                        )
                    } else if n == 1 {
                        // Retry with proof_code + proof_version=v1 -> rapid_upload = true
                        assert_eq!(
                            body.get("proof_version").and_then(Value::as_str),
                            Some("v1")
                        );
                        assert!(body.get("proof_code").and_then(Value::as_str).is_some());
                        assert!(body.get("content_hash").and_then(Value::as_str).is_some());
                        MockResponse::json(
                            200,
                            json!({
                                "file_id": "fid-rapid",
                                "rapid_upload": true
                            }),
                        )
                    } else {
                        // Second upload: non-rapid 3-part streaming upload
                        let parts = body
                            .get("part_info_list")
                            .and_then(Value::as_array)
                            .unwrap();
                        assert_eq!(parts.len(), 3);
                        MockResponse::json(
                            200,
                            json!({
                                "file_id": "fid-multi",
                                "upload_id": "up-multi",
                                "rapid_upload": false,
                                "part_info_list": [
                                    { "part_number": 1, "upload_url": format!("{base}/put-part/1") },
                                    { "part_number": 2, "upload_url": format!("{base}/put-part/2") },
                                    { "part_number": 3, "upload_url": format!("{base}/put-part/3") }
                                ]
                            }),
                        )
                    }
                }
                p if p.starts_with("/put-part/") => {
                    up.lock().unwrap().push(req.body);
                    MockResponse::text(200, "text/plain", "")
                }
                "/adrive/v1.0/openFile/complete" => {
                    MockResponse::json(200, json!({ "file_id": "fid-multi" }))
                }
                "/adrive/v1.0/openFile/copy" => MockResponse::json(200, json!({ "file_id": "cp1" })),
                "/adrive/v1.0/openFile/search" => MockResponse::json(
                    200,
                    json!({
                        "items": [{
                            "file_id": "s1",
                            "parent_file_id": "root",
                            "name": "Target.mkv",
                            "type": "file",
                            "size": 123
                        }]
                    }),
                ),
                _ => MockResponse::json(404, json!({ "code": "NotFound.File", "message": "404" })),
            }
        })
        .await;
        *base_slot.write().unwrap() = server.base_url.clone();

        let tmp = tempfile::tempdir().unwrap();
        let state_path = tmp.path().join("alipan.json");
        let rotated_rt = Arc::new(RwLock::new(String::new()));
        let rcb = rotated_rt.clone();

        let drv = AlipanDriver::new_with_config(AlipanConfig {
            id: "ali1".into(),
            name: "ali1".into(),
            base_url: server.base_url.clone(),
            access_token: "at-expired".into(),
            refresh_token: "rt-1".into(),
            use_online_api: true,
            api_url_address: format!("{}/renewapi", server.base_url),
            drive_type: "backup".into(),
            state_path: Some(state_path.clone()),
            on_token_refresh: Some(Arc::new(move |st| {
                *rcb.write().unwrap() = st.refresh_token.clone();
            })),
            part_size_override: Some(40 * 1024),
            ..Default::default()
        });

        // 1. I400JD triggers online refresh + persists rotated refresh_token + picks backup drive
        let acct = drv.account_info().await.unwrap();
        assert_eq!(acct.drive_id, "drv-bak");
        assert_eq!(*rotated_rt.read().unwrap(), "rt-2");
        assert!(state_path.exists());

        // 2. Upload > 100 KiB triggers pre_hash -> PreHashMatched -> proof_code rapid hit
        let rapid_file = tmp.path().join("rapid.bin");
        let rapid_data = vec![0x5Au8; 110 * 1024];
        tokio::fs::write(&rapid_file, &rapid_data).await.unwrap();
        let r_out = drv
            .upload_file(&rapid_file, "root", "rapid.bin")
            .await
            .unwrap();
        assert!(r_out.rapid);
        assert_eq!(r_out.pick_code.as_deref(), Some("fid-rapid"));

        // 3. Upload 100 KiB with 40 KiB part_size uploads ALL 3 parts (40K + 40K + 20K)!
        let multi_file = tmp.path().join("multi.bin");
        let multi_data: Vec<u8> = (0..(100 * 1024)).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&multi_file, &multi_data).await.unwrap();
        let m_out = drv
            .upload_file(&multi_file, "root", "multi.bin")
            .await
            .unwrap();
        assert!(!m_out.rapid);
        assert_eq!(m_out.pick_code.as_deref(), Some("fid-multi"));
        {
            let parts = uploaded_parts.lock().unwrap();
            assert_eq!(parts.len(), 3);
            let reassembled: Vec<u8> = parts.iter().flatten().copied().collect();
            assert_eq!(reassembled, multi_data);
        }

        // 4. Copy & Search
        drv.copy_files("root", &["fid-multi".into()]).await.unwrap();
        let found = drv.search_file_in_dir("root", "Target.mkv").await.unwrap();
        assert_eq!(found.unwrap().id, "s1");
    }

    #[tokio::test]
    async fn self_hosted_oauth_qr_login_and_permanent_delete_way() {
        let deleted_endpoint = Arc::new(std::sync::Mutex::new(String::new()));
        let de = deleted_endpoint.clone();
        let qr_polls = Arc::new(AtomicUsize::new(0));
        let qp = qr_polls.clone();

        let server = MockServer::start(move |req| match req.path.as_str() {
            "/oauth/authorize/qrcode" => MockResponse::json(
                200,
                json!({ "sid": "sid-1", "qrCodeUrl": "https://openapi.alipan.com/qr/sid-1" }),
            ),
            "/oauth/qrcode/sid-1/status" => {
                let n = qp.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    MockResponse::json(200, json!({ "status": "ScanSuccess" }))
                } else {
                    MockResponse::json(
                        200,
                        json!({ "status": "LoginSuccess", "authCode": "code-xyz" }),
                    )
                }
            }
            "/oauth/access_token" => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                assert_eq!(body.get("client_id").and_then(Value::as_str), Some("cid-1"));
                assert_eq!(
                    body.get("client_secret").and_then(Value::as_str),
                    Some("csec-1")
                );
                MockResponse::json(
                    200,
                    json!({ "access_token": "oauth-at", "refresh_token": "oauth-rt" }),
                )
            }
            "/oauth/users/info" => {
                MockResponse::json(200, json!({ "id": "u1", "name": "AliUser" }))
            }
            "/adrive/v1.0/openFile/delete" => {
                *de.lock().unwrap() = req.path.clone();
                MockResponse::json(200, json!({}))
            }
            _ => MockResponse::json(404, json!({ "code": "NotFound.File" })),
        })
        .await;

        let drv = AlipanDriver::new_with_config(AlipanConfig {
            id: "ali-qr".into(),
            name: "ali-qr".into(),
            base_url: server.base_url.clone(),
            drive_id: "drv-1".into(),
            use_online_api: false,
            client_id: "cid-1".into(),
            client_secret: "csec-1".into(),
            remove_way: "delete".into(),
            ..Default::default()
        });

        let sess = drv.start_qr_login().await.unwrap();
        assert_eq!(sess.sid, "sid-1");
        assert!(matches!(
            drv.poll_qr_login(&sess).await.unwrap(),
            AlipanQrPoll::Scanned { .. }
        ));
        match drv.poll_qr_login(&sess).await.unwrap() {
            AlipanQrPoll::Completed {
                access_token,
                refresh_token,
                account_name,
            } => {
                assert_eq!(access_token, "oauth-at");
                assert_eq!(refresh_token, "oauth-rt");
                assert_eq!(account_name, "AliUser");
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        drv.delete_files(&["fid-9".into()]).await.unwrap();
        assert_eq!(
            *deleted_endpoint.lock().unwrap(),
            "/adrive/v1.0/openFile/delete"
        );

        // Verify Go-parity auth start & completed JSON payloads (auth_url + token + use_online_api: false)
        let start_json = sess.to_auth_start_json("ali_s1");
        assert_eq!(
            start_json["qrcode_url"],
            "https://openapi.alipan.com/qr/sid-1"
        );
        assert_eq!(
            start_json["auth_url"],
            "https://openapi.alipan.com/qr/sid-1"
        );
        let completed_json = AlipanQrPoll::Completed {
            access_token: "oauth-at".into(),
            refresh_token: "oauth-rt".into(),
            account_name: "AliUser".into(),
        }
        .to_auth_status_json("ali_s1");
        assert_eq!(completed_json["result"]["token"], "oauth-at");
        assert_eq!(completed_json["result"]["access_token"], "oauth-at");
        assert_eq!(completed_json["result"]["refresh_token"], "oauth-rt");
        assert_eq!(completed_json["result"]["use_online_api"], false);
    }

    #[test]
    fn alipan_config_reads_extra_access_token_and_unwraps_wrapped_auth_params() {
        let mut inst: PluginInstanceConfig = serde_json::from_value(json!({
            "id": "ali-1",
            "type": "alipan",
            "name": "MyAlipan",
            "extra": {
                "access_token": "extra-at-123",
                "refresh_token": "extra-rt-456",
                "use_online_api": false,
                "client_id": "cid-extra",
                "client_secret": "csec-extra"
            }
        }))
        .unwrap();
        let cfg = AlipanConfig::from_plugin_instance(&inst, None);
        assert_eq!(cfg.access_token, "extra-at-123");
        assert_eq!(cfg.refresh_token, "extra-rt-456");
        assert!(!cfg.use_online_api);
        assert_eq!(cfg.client_id, "cid-extra");

        // Falls back to top-level `token` when `extra.access_token` is absent
        inst.extra.remove("access_token");
        inst.token = "top-level-at".into();
        let cfg2 = AlipanConfig::from_plugin_instance(&inst, None);
        assert_eq!(cfg2.access_token, "top-level-at");

        // Unwraps Go AuthStartRequest `{ "params": { ... } }`
        let wrapped = json!({
            "params": {
                "client_id": "wrapped-cid",
                "client_secret": "wrapped-csec",
                "insecure_tls": true
            }
        });
        let qr_cfg = AlipanConfig::from_auth_start_params(&wrapped, None);
        assert_eq!(qr_cfg.client_id, "wrapped-cid");
        assert_eq!(qr_cfg.client_secret, "wrapped-csec");
        assert!(!qr_cfg.use_online_api);
        assert!(qr_cfg.insecure_tls);
    }

    #[tokio::test]
    async fn m22_list_by_parent_raw_aborts_on_repeated_next_marker() {
        let list_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = list_hits.clone();
        let server = MockServer::start(move |req| match req.path.as_str() {
            "/adrive/v1.0/user/getDriveInfo" => MockResponse::json(
                200,
                json!({ "default_drive_id": "drv-1", "user_id": "u-1" }),
            ),
            "/adrive/v1.0/openFile/list" => {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    200,
                    json!({
                        "items": [{
                            "file_id": "f1",
                            "name": "Movie.mkv",
                            "type": "file",
                            "size": 1024
                        }],
                        "next_marker": "stuck-marker"
                    }),
                )
            }
            _ => MockResponse::json(404, json!({ "code": "NotFound" })),
        })
        .await;

        let drv = AlipanDriver::new_with_config(AlipanConfig {
            id: "ali-loop".into(),
            name: "ali-loop".into(),
            base_url: server.base_url.clone(),
            access_token: "at-ok".into(),
            ..Default::default()
        });

        let err = drv.list_by_parent_raw("root", "/").await.unwrap_err();
        assert!(matches!(err, HexError::Upstream { .. }), "got: {err:?}");
        assert_eq!(
            list_hits.load(Ordering::SeqCst),
            2,
            "should abort on second page when next_marker repeats"
        );
    }
}
