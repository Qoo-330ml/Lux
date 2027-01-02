use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL};
use chrono::{DateTime, Utc};
use hexgate_core::budget::{
    AccountBudgetRegistry, PriorityPacer, RequestPriority, SharedPacerRegistry,
};
use hexgate_core::vfs::{DownloadInfo, SpaceInfo, VfsFile};
use hexgate_core::{HexError, Result};
use parking_lot::RwLock;
use rand::RngCore;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::debug::{Debug115Event, is_debug_115_enabled, record_debug_115_event};

pub use hexgate_core::config::DEFAULT_OPEN_CLIENT_ID;
pub const OPEN_API_BASE: &str = "https://proapi.115.com";
pub const OPEN_PASSPORT_BASE: &str = "https://passportapi.115.com";
pub const OPEN_QRCODE_BASE: &str = "https://qrcodeapi.115.com";
pub const OPEN_USER_INFO: &str = "https://proapi.115.com/open/user/info";
pub const OPEN_VIDEO_PLAY: &str = "https://proapi.115.com/open/video/play";
pub const OPEN_UFILE_DOWNURL: &str = "https://proapi.115.com/open/ufile/downurl";
pub const OPEN_TOKEN_REFRESH: &str = "https://passportapi.115.com/open/refreshToken";

const DEFAULT_OPEN_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenUserInfo {
    pub user_id: String,
    pub user_name: String,
    pub space: SpaceInfo,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenVideoStream {
    pub title: String,
    pub definition: i32,
    pub width: i32,
    pub height: i32,
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenVideoPlayInfo {
    pub file_id: String,
    pub file_name: String,
    pub duration_secs: f64,
    pub width: i32,
    pub height: i32,
    pub streams: Vec<OpenVideoStream>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenDeviceCodeSession {
    pub uid: String,
    pub time: i64,
    pub qrcode: String,
    pub sign: String,
    pub code_verifier: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenTokenBundle {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
}

/// Snapshot emitted to `Open115TokenRefreshHook` whenever OAuth2 token refresh succeeds
/// so callers (e.g. `hexgate-server`) persist rotated tokens back to `config.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open115TokenSnapshot {
    pub access_token: String,
    pub refresh_token: String,
    /// Pre-refresh `refresh_token` captured immediately before rotation so callers matching
    /// unnamed accounts by `refresh_token` can locate the previous config slot.
    #[serde(default)]
    pub previous_refresh_token: String,
    pub expires_at: i64,
}

/// Callback invoked whenever `Open115Client::refresh_access_token` rotates tokens.
pub type Open115TokenRefreshHook = Arc<dyn Fn(&Open115TokenSnapshot) + Send + Sync>;

/// Typed QR status poll response matching Go `p115open` status endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open115QrStatus {
    pub status_code: i32,
    /// `"waiting"` | `"scanned"` | `"confirmed"` | `"expired"` | `"canceled"`
    pub status: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub raw: Value,
}

/// Typed QR device-code exchange response matching Go `account115open.go` (`open115QRCodeStatus` / `open115QRCodeResult`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open115QrResult {
    /// `"success"` | `"pending"` | `"expired"` | `"canceled"`
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub access_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub open_id: String,
}

/// Full 115 Open Platform account profile matching Go `account115open.go` (`openAccountInfoData`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open115AccountInfo {
    pub user_id: String,
    pub user_name: String,
    #[serde(default)]
    pub face: String,
    #[serde(default)]
    pub level_name: String,
    #[serde(default)]
    pub expire: i64,
    pub total_size: u64,
    pub used_size: u64,
    pub free_size: u64,
    pub token_refreshed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub access_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub token_obtained_at: i64,
    #[serde(default)]
    pub expires_at: i64,
}

#[derive(Debug, Clone, Default)]
struct TokenState {
    access_token: String,
    refresh_token: String,
    previous_refresh_token: String,
    expires_in: i64,
    obtained_at: i64,
    last_refresh_at: Option<Instant>,
    token_refreshed: bool,
}

/// Generate a 64-byte URL-safe base64 PKCE `code_verifier` matching Go `p115open`.
pub fn generate_code_verifier() -> String {
    let mut buf = [0u8; 64];
    rand::thread_rng().fill_bytes(&mut buf);
    BASE64_URL.encode(buf)
}

/// Derive 115 Open Platform PKCE `code_challenge = Base64Std(SHA256(verifier))`
/// matching Go `p115open.deriveCodeChallenge`.
pub fn derive_code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    BASE64_STD.encode(digest)
}

/// Check whether a 115 Open API numeric error code indicates an expired access token.
pub fn is_open_token_expired_code(code: i64) -> bool {
    code == 401
        || code == 99
        || (40100..40200).contains(&code)
        || (40100000..40200000).contains(&code)
}

fn build_open_http_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(16);
    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(p.to_ascii_lowercase().as_str(), "direct" | "none" | "off") {
            builder = builder.no_proxy();
        } else {
            let proxy_obj = reqwest::Proxy::all(p)
                .map_err(|e| HexError::Config(format!("invalid proxy {p}: {e}")))?;
            builder = builder.proxy(proxy_obj);
        }
    }
    builder
        .build()
        .map_err(|e| HexError::Network(e.to_string()))
}

/// 115 Open Platform client supporting PKCE QR device login, automatic OAuth2 token refresh,
/// cloud M3U8 transcode streams (zero-FFmpeg Web playback!), and full OpenAPI file operations.
#[derive(Clone)]
pub struct Open115Client {
    http: reqwest::Client,
    client_id: String,
    account_name: String,
    quota_key: String,
    user_id: Arc<RwLock<String>>,
    api_base: String,
    auth_base: String,
    qrcode_base: String,
    tokens: Arc<RwLock<TokenState>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    token_refresh_hook: Arc<RwLock<Option<Open115TokenRefreshHook>>>,
    budgets: Option<AccountBudgetRegistry>,
    pacer: Option<PriorityPacer>,
}

impl Open115Client {
    pub fn new(access_token: impl Into<String>, refresh_token: impl Into<String>) -> Result<Self> {
        Self::new_with_proxy(access_token, refresh_token, None)
    }

    /// Construct an `Open115Client` with an optional HTTP/SOCKS proxy (matching `P115Client::new`).
    pub fn new_with_proxy(
        access_token: impl Into<String>,
        refresh_token: impl Into<String>,
        proxy: Option<&str>,
    ) -> Result<Self> {
        let http = build_open_http_client(proxy)?;
        Ok(Self {
            http,
            client_id: DEFAULT_OPEN_CLIENT_ID.to_owned(),
            account_name: String::new(),
            quota_key: String::new(),
            user_id: Arc::new(RwLock::new(String::new())),
            api_base: OPEN_API_BASE.to_owned(),
            auth_base: OPEN_PASSPORT_BASE.to_owned(),
            qrcode_base: OPEN_QRCODE_BASE.to_owned(),
            tokens: Arc::new(RwLock::new(TokenState {
                access_token: access_token.into(),
                refresh_token: refresh_token.into(),
                previous_refresh_token: String::new(),
                expires_in: 0,
                obtained_at: 0,
                last_refresh_at: None,
                token_refreshed: false,
            })),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            token_refresh_hook: Arc::new(RwLock::new(None)),
            budgets: None,
            pacer: None,
        })
    }

    /// Configure (or clear) the HTTP/SOCKS proxy used by this Open115 client.
    pub fn with_proxy(mut self, proxy: Option<&str>) -> Result<Self> {
        self.http = build_open_http_client(proxy)?;
        Ok(self)
    }

    /// Attach a shared priority-aware QPS rate limiter (honored on every Open115 API call).
    pub fn with_rate_limiter(mut self, pacer: PriorityPacer) -> Self {
        self.pacer = Some(pacer);
        self
    }

    /// Attach a pacer obtained from a shared `SharedPacerRegistry` for `quota_key` at `qps`.
    pub fn with_pacer_registry(
        mut self,
        registry: &SharedPacerRegistry,
        quota_key: impl Into<String>,
        qps: f64,
    ) -> Self {
        let key = quota_key.into().trim().to_owned();
        if !key.is_empty() {
            self.quota_key = key;
        }
        let eff_key = self.quota_key();
        self.pacer = Some(registry.get_or_create(&eff_key, qps));
        self
    }

    /// Attach a shared `AccountBudgetRegistry` (enforcing daily budget cutoff & 405/429 cooldowns).
    pub fn with_budget(
        mut self,
        budgets: AccountBudgetRegistry,
        quota_key: impl Into<String>,
    ) -> Self {
        let key = quota_key.into().trim().to_owned();
        if !key.is_empty() {
            self.quota_key = key;
        }
        let eff_key = self.quota_key();
        if !self.account_name.is_empty() && !self.account_name.eq_ignore_ascii_case(&eff_key) {
            budgets.register_alias(&self.account_name, &eff_key);
        }
        self.budgets = Some(budgets);
        self
    }

    /// Attach a shared `AccountBudgetRegistry` and configure `daily_budget` when `> 0`.
    pub fn with_budget_and_limit(
        self,
        budgets: AccountBudgetRegistry,
        quota_key: impl Into<String>,
        daily_budget: u64,
    ) -> Self {
        let client = self.with_budget(budgets, quota_key);
        if daily_budget > 0
            && let Some(ref reg) = client.budgets
        {
            reg.set_daily_budget(&client.quota_key(), daily_budget);
        }
        client
    }

    pub fn with_quota_key(mut self, quota_key: impl Into<String>) -> Self {
        let key = quota_key.into().trim().to_owned();
        if !key.is_empty() {
            if let Some(ref reg) = self.budgets
                && !self.account_name.is_empty()
                && !self.account_name.eq_ignore_ascii_case(&key)
            {
                reg.register_alias(&self.account_name, &key);
            }
            self.quota_key = key;
        }
        self
    }

    /// Configured human-readable account name for this Open115 client (may be empty).
    pub fn account_name(&self) -> &str {
        &self.account_name
    }

    /// Canonical quota/budget key for this Open115 client.
    pub fn quota_key(&self) -> String {
        if !self.quota_key.is_empty() {
            return self.quota_key.clone();
        }
        if !self.account_name.is_empty() {
            return self.account_name.clone();
        }
        format!("open:{}", self.client_id)
    }

    /// Pre-seed the known 115 numeric `user_id` associated with this Open115 token.
    pub fn with_user_id(self, user_id: impl Into<String>) -> Self {
        self.set_user_id(user_id);
        self
    }

    pub fn set_user_id(&self, user_id: impl Into<String>) {
        let trimmed = user_id.into().trim().to_owned();
        if !trimmed.is_empty() {
            *self.user_id.write() = trimmed;
        }
    }

    /// Return the known 115 user ID (pre-seeded or cached from `get_user_info()`), if any.
    pub fn cached_user_id(&self) -> Option<String> {
        let uid = self.user_id.read();
        (!uid.is_empty()).then(|| uid.clone())
    }

    /// Fail-closed check whether this Open115 account belongs to the same 115 UID as a Cookie
    /// account. Returns `false` when either UID is unknown or mismatched.
    pub fn matches_cookie_uid(&self, cookie_uid: i64) -> bool {
        if cookie_uid <= 0 {
            return false;
        }
        self.cached_user_id()
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|open_uid| open_uid > 0 && open_uid == cookie_uid)
    }

    /// Fail-closed check whether this Open115 client matches a Cookie `Driver115`'s numeric UID.
    pub fn matches_cookie_driver(&self, cookie: &crate::Driver115) -> bool {
        cookie
            .numeric_user_id()
            .is_some_and(|uid| self.matches_cookie_uid(uid))
    }

    async fn pace_and_charge(&self, priority: RequestPriority) -> Result<()> {
        if let Some(ref budgets) = self.budgets {
            budgets.acquire(&self.quota_key(), priority)?;
        }
        if let Some(ref pacer) = self.pacer {
            pacer.wait(priority).await;
        }
        Ok(())
    }

    fn observe_upstream_result<T>(&self, res: Result<T>) -> Result<T> {
        if let Err(ref err) = res
            && err.is_rate_limited_or_risk()
            && let Some(ref budgets) = self.budgets
        {
            budgets.record_rate_limit(&self.quota_key());
        }
        res
    }

    pub fn with_account_name(mut self, account_name: impl Into<String>) -> Self {
        self.account_name = account_name.into().trim().to_owned();
        if let Some(ref reg) = self.budgets
            && !self.account_name.is_empty()
            && !self.quota_key.is_empty()
            && !self.account_name.eq_ignore_ascii_case(&self.quota_key)
        {
            reg.register_alias(&self.account_name, &self.quota_key);
        }
        self
    }

    pub fn with_expiry(self, expires_in: i64, token_obtained_at: i64) -> Self {
        {
            let mut t = self.tokens.write();
            if expires_in > 0 {
                t.expires_in = expires_in;
            }
            if token_obtained_at > 0 {
                t.obtained_at = token_obtained_at;
            }
        }
        self
    }

    /// Register a callback invoked whenever OAuth2 token refresh succeeds (builder form).
    pub fn with_token_refresh_hook(self, hook: Open115TokenRefreshHook) -> Self {
        *self.token_refresh_hook.write() = Some(hook);
        self
    }

    /// Set or clear the callback invoked whenever OAuth2 token refresh succeeds.
    pub fn set_token_refresh_hook(&self, hook: Option<Open115TokenRefreshHook>) {
        *self.token_refresh_hook.write() = hook;
    }

    pub fn token_snapshot(&self) -> Open115TokenSnapshot {
        let t = self.tokens.read();
        let expires_at = if t.obtained_at > 0 && t.expires_in > 0 {
            t.obtained_at.saturating_add(t.expires_in)
        } else {
            0
        };
        Open115TokenSnapshot {
            access_token: t.access_token.clone(),
            refresh_token: t.refresh_token.clone(),
            previous_refresh_token: String::new(),
            expires_at,
        }
    }

    pub fn token_refreshed(&self) -> bool {
        self.tokens.read().token_refreshed
    }

    fn debug_account_label(&self) -> &str {
        if !self.account_name.is_empty() {
            &self.account_name
        } else {
            &self.client_id
        }
    }

    fn trace_open_http(
        &self,
        method: &str,
        endpoint: &str,
        status: u16,
        started: Instant,
        ok: bool,
        detail: impl Into<String>,
    ) {
        if is_debug_115_enabled() {
            record_debug_115_event(Debug115Event::new(
                "open_api",
                self.debug_account_label(),
                method,
                endpoint,
                status,
                started.elapsed().as_millis() as u64,
                ok,
                detail,
            ));
        }
    }

    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        let id = client_id.into();
        if !id.trim().is_empty() {
            self.client_id = id.trim().to_owned();
        }
        self
    }

    pub fn with_base_urls(
        mut self,
        api_base: impl Into<String>,
        auth_base: impl Into<String>,
        qrcode_base: impl Into<String>,
    ) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_owned();
        self.auth_base = auth_base.into().trim_end_matches('/').to_owned();
        self.qrcode_base = qrcode_base.into().trim_end_matches('/').to_owned();
        self
    }

    pub fn current_tokens(&self) -> OpenTokenBundle {
        let t = self.tokens.read();
        OpenTokenBundle {
            access_token: t.access_token.clone(),
            refresh_token: t.refresh_token.clone(),
            expires_in: t.expires_in,
        }
    }

    /// Build browser OAuth2 authorization URL.
    pub fn authorize_url(&self, redirect_uri: &str, state: &str) -> String {
        format!(
            "{}/open/authorize?client_id={}&redirect_uri={}&response_type=code&state={}",
            self.auth_base,
            urlencoding::encode(&self.client_id),
            urlencoding::encode(redirect_uri),
            urlencoding::encode(state),
        )
    }

    /// Start PKCE QR device code auth flow (`POST /open/authDeviceCode`).
    pub async fn auth_device_code(&self) -> Result<OpenDeviceCodeSession> {
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let verifier = generate_code_verifier();
        let challenge = derive_code_challenge(&verifier);
        let url = format!("{}/open/authDeviceCode", self.auth_base);
        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, DEFAULT_OPEN_UA)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "sha256"),
            ])
            .send()
            .await
            .map_err(|e| {
                self.trace_open_http(
                    "POST",
                    "/open/authDeviceCode",
                    0,
                    started,
                    false,
                    e.to_string(),
                );
                HexError::Network(e.to_string())
            })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let json = self.observe_upstream_result(parse_open_json(status, &body))?;
        let res = self.observe_upstream_result(check_open_ok(&json));
        self.trace_open_http(
            "POST",
            "/open/authDeviceCode",
            status,
            started,
            res.is_ok(),
            if let Err(ref e) = res {
                e.to_string()
            } else {
                "ok".into()
            },
        );
        res?;
        let data = json.get("data").unwrap_or(&json);
        Ok(OpenDeviceCodeSession {
            uid: json_str(data.get("uid")),
            time: data.get("time").and_then(Value::as_i64).unwrap_or(0),
            qrcode: json_str(data.get("qrcode")),
            sign: json_str(data.get("sign")),
            code_verifier: verifier,
        })
    }

    /// Returns `true` if this live client currently holds `(access_token, refresh_token)` or
    /// rotated directly from `refresh_token`, so callers with a slightly older config snapshot
    /// can reuse the live shared client without regressing rotated tokens.
    pub fn matches_or_rotated_from(&self, access_token: &str, refresh_token: &str) -> bool {
        let t = self.tokens.read();
        let rt = refresh_token.trim();
        if !rt.is_empty() {
            return t.refresh_token.trim() == rt
                || (!t.previous_refresh_token.trim().is_empty()
                    && t.previous_refresh_token.trim() == rt);
        }
        let at = access_token.trim();
        !at.is_empty() && t.access_token.trim() == at
    }

    /// Apply externally rotated tokens (e.g. from a one-off refresh call) into this live client
    /// if its current `refresh_token` matches the pre-rotation token or is empty.
    pub fn sync_rotated_tokens(&self, snap: &Open115TokenSnapshot) {
        let mut t = self.tokens.write();
        let prev = snap.previous_refresh_token.trim();
        let cur = t.refresh_token.trim().to_owned();
        if !prev.is_empty() && !cur.is_empty() && cur != prev && cur != snap.refresh_token.trim() {
            return;
        }
        if !snap.access_token.trim().is_empty() {
            t.access_token = snap.access_token.clone();
        }
        if !snap.refresh_token.trim().is_empty() {
            if !cur.is_empty() && cur != snap.refresh_token.trim() {
                t.previous_refresh_token = cur;
            }
            t.refresh_token = snap.refresh_token.clone();
        }
        if snap.expires_at > 0 {
            let now = chrono::Utc::now().timestamp();
            t.obtained_at = now;
            t.expires_in = (snap.expires_at - now).max(0);
        }
        t.last_refresh_at = Some(Instant::now());
        t.token_refreshed = true;
    }

    /// Poll QR scan status (`GET /get/status/?uid=...&time=...&sign=...`, matching 115 QR API).
    pub async fn qrcode_status(&self, uid: &str, time: i64, sign: &str) -> Result<Value> {
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let url = format!("{}/get/status/", self.qrcode_base.trim_end_matches('/'));
        let time_str = time.to_string();
        let started = Instant::now();
        let resp = self
            .http
            .get(&url)
            .query(&[("uid", uid), ("time", time_str.as_str()), ("sign", sign)])
            .header(USER_AGENT, DEFAULT_OPEN_UA)
            .send()
            .await
            .map_err(|e| {
                self.trace_open_http("GET", "/get/status/", 0, started, false, e.to_string());
                HexError::Network(e.to_string())
            })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let parsed = self.observe_upstream_result(parse_open_json(status, &body));
        self.trace_open_http(
            "GET",
            "/get/status/",
            status,
            started,
            parsed.is_ok(),
            match &parsed {
                Ok(_) => "ok".into(),
                Err(e) => e.to_string(),
            },
        );
        parsed
    }

    /// Typed QR scan status poll helper matching Go `p115open` status codes.
    pub async fn poll_qrcode_status(
        &self,
        uid: &str,
        time: i64,
        sign: &str,
    ) -> Result<Open115QrStatus> {
        let json = self.qrcode_status(uid, time, sign).await?;
        let data = json.get("data").unwrap_or(&json);
        let status_code = data
            .get("status")
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0) as i32;
        let status_label = match status_code {
            1 => "scanned",
            2 => "confirmed",
            -1 => "expired",
            -2 => "canceled",
            _ => "waiting",
        };
        let message = json_str(
            data.get("msg")
                .or_else(|| json.get("message"))
                .or_else(|| json.get("msg")),
        );
        Ok(Open115QrStatus {
            status_code,
            status: status_label.to_owned(),
            message,
            raw: json,
        })
    }

    /// Exchange confirmed device code + PKCE `code_verifier` for OAuth2 tokens (`POST /open/deviceCodeToToken`).
    pub async fn device_code_to_token(
        &self,
        uid: &str,
        code_verifier: &str,
    ) -> Result<OpenTokenBundle> {
        let res = self.qrcode_result(uid, code_verifier).await?;
        if res.status != "success" || res.access_token.is_empty() {
            let msg = if res.message.is_empty() {
                "115 open deviceCodeToToken returned empty access_token".to_owned()
            } else {
                res.message
            };
            return Err(HexError::Auth(msg));
        }
        Ok(OpenTokenBundle {
            access_token: res.access_token,
            refresh_token: res.refresh_token,
            expires_in: res.expires_in,
        })
    }

    /// Poll/redeem QR device-code login result (`POST /open/deviceCodeToToken`) matching Go
    /// `account115open.go` (`open115QRCodeStatus` & `open115QRCodeResult`), returning structured
    /// `status: "success" | "pending" | "expired" | "canceled"` + `access_token`/`refresh_token`/`expires_in`/`open_id`.
    pub async fn qrcode_result(&self, uid: &str, code_verifier: &str) -> Result<Open115QrResult> {
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let url = format!("{}/open/deviceCodeToToken", self.auth_base);
        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, DEFAULT_OPEN_UA)
            .form(&[("uid", uid), ("code_verifier", code_verifier)])
            .send()
            .await
            .map_err(|e| {
                self.trace_open_http(
                    "POST",
                    "/open/deviceCodeToToken",
                    0,
                    started,
                    false,
                    e.to_string(),
                );
                HexError::Network(e.to_string())
            })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let json = self.observe_upstream_result(parse_open_json(status, &body))?;
        let data = json.get("data").unwrap_or(&json);
        let access_token = json_str(data.get("access_token"));
        let refresh_token = json_str(data.get("refresh_token"));
        let expires_in = data.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
        let open_id = json_str(data.get("open_id").or_else(|| data.get("openid")));
        let msg = json_str(
            json.get("message")
                .or_else(|| json.get("error"))
                .or_else(|| json.get("msg")),
        );
        let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);

        if !access_token.is_empty() {
            let now = chrono::Utc::now().timestamp();
            let expires_at = if expires_in > 0 {
                now.saturating_add(expires_in)
            } else {
                0
            };
            {
                let mut guard = self.tokens.write();
                guard.access_token = access_token.clone();
                if !refresh_token.is_empty() {
                    guard.refresh_token = refresh_token.clone();
                }
                guard.expires_in = expires_in;
                guard.obtained_at = now;
            }
            self.trace_open_http(
                "POST",
                "/open/deviceCodeToToken",
                status,
                started,
                true,
                "status=success",
            );
            return Ok(Open115QrResult {
                status: "success".to_owned(),
                message: if msg.is_empty() {
                    "success".to_owned()
                } else {
                    msg
                },
                access_token,
                refresh_token,
                expires_in,
                expires_at,
                open_id,
            });
        }

        // Distinguish expired/canceled vs pending confirmation (Go account115open.go contract).
        let qr_status = if msg.contains("过期")
            || msg.to_ascii_lowercase().contains("expired")
            || code == 40140116
        {
            "expired"
        } else if msg.contains("取消")
            || msg.to_ascii_lowercase().contains("cancel")
            || code == 40140117
        {
            "canceled"
        } else {
            "pending"
        };
        self.trace_open_http(
            "POST",
            "/open/deviceCodeToToken",
            status,
            started,
            true,
            format!("status={qr_status} code={code}"),
        );
        Ok(Open115QrResult {
            status: qr_status.to_owned(),
            message: msg,
            ..Default::default()
        })
    }

    /// Exchange browser OAuth2 authorization `code` for tokens (`POST /open/authCodeToToken`),
    /// matching Go `account115open.go` (`open115Callback`).
    pub async fn exchange_oauth_code(
        &self,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<OpenTokenBundle> {
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let url = format!("{}/open/authCodeToToken", self.auth_base);
        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, DEFAULT_OPEN_UA)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", client_secret),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("grant_type", "authorization_code"),
            ])
            .send()
            .await
            .map_err(|e| {
                self.trace_open_http(
                    "POST",
                    "/open/authCodeToToken",
                    0,
                    started,
                    false,
                    e.to_string(),
                );
                HexError::Network(e.to_string())
            })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let json = self.observe_upstream_result(parse_open_json(status, &body))?;
        if let Err(err) = self.observe_upstream_result(check_open_ok(&json)) {
            self.trace_open_http(
                "POST",
                "/open/authCodeToToken",
                status,
                started,
                false,
                err.to_string(),
            );
            return Err(err);
        }
        let data = json.get("data").unwrap_or(&json);
        let bundle = OpenTokenBundle {
            access_token: json_str(data.get("access_token")),
            refresh_token: json_str(data.get("refresh_token")),
            expires_in: data.get("expires_in").and_then(Value::as_i64).unwrap_or(0),
        };
        if bundle.access_token.is_empty() {
            return Err(HexError::Auth(
                "115 open authCodeToToken returned empty access_token".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        {
            let mut guard = self.tokens.write();
            guard.access_token = bundle.access_token.clone();
            if !bundle.refresh_token.is_empty() {
                guard.refresh_token = bundle.refresh_token.clone();
            }
            guard.expires_in = bundle.expires_in;
            guard.obtained_at = now;
        }
        self.trace_open_http(
            "POST",
            "/open/authCodeToToken",
            status,
            started,
            true,
            "oauth_ok",
        );
        Ok(bundle)
    }

    /// Refresh OAuth2 access token (`POST /open/refreshToken`), serialized with a 30s cooldown gate.
    /// Invokes the registered `token_refresh_hook` on every successful rotation so callers can persist
    /// the new tokens to `config.yaml`.
    pub async fn refresh_access_token(&self) -> Result<(String, String)> {
        let _guard = self.refresh_lock.lock().await;
        let (rt, last_ref) = {
            let t = self.tokens.read();
            (t.refresh_token.clone(), t.last_refresh_at)
        };
        if let Some(last) = last_ref
            && last.elapsed() < Duration::from_secs(30)
        {
            let t = self.tokens.read();
            return Ok((t.access_token.clone(), t.refresh_token.clone()));
        }
        if rt.trim().is_empty() {
            return Err(HexError::Auth("115 open refresh_token is empty".into()));
        }
        let previous_refresh_token = rt.clone();
        self.pace_and_charge(RequestPriority::Foreground).await?;
        let url = format!("{}/open/refreshToken", self.auth_base);
        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, DEFAULT_OPEN_UA)
            .form(&[
                ("refresh_token", rt.as_str()),
                ("client_id", self.client_id.as_str()),
            ])
            .send()
            .await
            .map_err(|e| {
                self.trace_open_http(
                    "POST",
                    "/open/refreshToken",
                    0,
                    started,
                    false,
                    e.to_string(),
                );
                HexError::Network(e.to_string())
            })?;
        let status = resp.status().as_u16();
        let body = resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let json = self.observe_upstream_result(parse_open_json(status, &body))?;
        if let Err(err) = self.observe_upstream_result(check_open_ok(&json)) {
            self.trace_open_http(
                "POST",
                "/open/refreshToken",
                status,
                started,
                false,
                err.to_string(),
            );
            return Err(err);
        }
        let data = json.get("data").unwrap_or(&json);
        let access = json_str(data.get("access_token"));
        let refresh = {
            let next = json_str(data.get("refresh_token"));
            if next.is_empty() { rt } else { next }
        };
        let expires_in = data.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
        if access.is_empty() {
            self.trace_open_http(
                "POST",
                "/open/refreshToken",
                status,
                started,
                false,
                "empty access_token in refresh response",
            );
            return Err(HexError::Auth(format!(
                "115 open token refresh failed: {json}"
            )));
        }
        let now = chrono::Utc::now().timestamp();
        let expires_at = if expires_in > 0 {
            now.saturating_add(expires_in)
        } else {
            0
        };
        {
            let mut t = self.tokens.write();
            t.previous_refresh_token = previous_refresh_token.clone();
            t.access_token = access.clone();
            t.refresh_token = refresh.clone();
            t.expires_in = expires_in;
            t.obtained_at = now;
            t.last_refresh_at = Some(Instant::now());
            t.token_refreshed = true;
        }
        self.trace_open_http(
            "POST",
            "/open/refreshToken",
            status,
            started,
            true,
            format!("token_rotated expires_in={expires_in}"),
        );
        if let Some(hook) = self.token_refresh_hook.read().clone() {
            let snap = Open115TokenSnapshot {
                access_token: access.clone(),
                refresh_token: refresh.clone(),
                previous_refresh_token,
                expires_at,
            };
            hook(&snap);
        }
        Ok((access, refresh))
    }

    fn bearer_headers(&self, user_agent: Option<&str>) -> Result<HeaderMap> {
        let token = self.tokens.read().access_token.clone();
        let mut h = HeaderMap::new();
        let val = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| HexError::Auth(format!("invalid open access_token: {e}")))?;
        h.insert(AUTHORIZATION, val);
        let ua = user_agent
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OPEN_UA);
        if let Ok(ua_val) = HeaderValue::from_str(ua) {
            h.insert(USER_AGENT, ua_val);
        }
        Ok(h)
    }

    fn has_refresh_token(&self) -> bool {
        !self.tokens.read().refresh_token.trim().is_empty()
    }

    async fn maybe_proactive_refresh(&self) -> Result<()> {
        let (empty_token, has_refresh, expiring_soon) = {
            let t = self.tokens.read();
            let empty = t.access_token.trim().is_empty();
            let has_rt = !t.refresh_token.trim().is_empty();
            let soon = if t.obtained_at > 0 && t.expires_in > 0 {
                let elapsed = chrono::Utc::now().timestamp() - t.obtained_at;
                t.expires_in - elapsed < 300
            } else {
                false
            };
            (empty, has_rt, soon)
        };
        if empty_token {
            if !has_refresh {
                return Err(HexError::Auth(
                    "115 open access_token and refresh_token are empty".into(),
                ));
            }
            self.refresh_access_token().await?;
        } else if expiring_soon && has_refresh {
            let _ = self.refresh_access_token().await;
        }
        Ok(())
    }

    async fn authed_get_json_with_priority(
        &self,
        path: &str,
        query: &[(&str, &str)],
        priority: RequestPriority,
    ) -> Result<Value> {
        self.maybe_proactive_refresh().await?;
        let url = format!("{}{path}", self.api_base);
        for attempt in 0..2 {
            self.pace_and_charge(priority).await?;
            let started = Instant::now();
            let resp = self
                .http
                .get(&url)
                .headers(self.bearer_headers(None)?)
                .query(query)
                .send()
                .await
                .map_err(|e| {
                    self.trace_open_http("GET", path, 0, started, false, e.to_string());
                    HexError::Network(e.to_string())
                })?;
            let status = resp.status().as_u16();
            let body = resp
                .bytes()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            if attempt == 0 && self.has_refresh_token() && !is_waf_html_block(&body) {
                let parsed_code = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .map(|v| extract_open_json_code(&v))
                    .unwrap_or(0);
                let should_refresh =
                    status == 401 || (status == 403 && is_open_token_expired_code(parsed_code));
                if should_refresh {
                    self.trace_open_http(
                        "GET",
                        path,
                        status,
                        started,
                        false,
                        format!("attempt=1 status={status} code={parsed_code} refreshing"),
                    );
                    self.refresh_access_token().await?;
                    continue;
                }
            }
            let json = match self.observe_upstream_result(parse_open_json(status, &body)) {
                Ok(j) => j,
                Err(err) => {
                    self.trace_open_http("GET", path, status, started, false, err.to_string());
                    return Err(err);
                }
            };
            let code = extract_open_json_code(&json);
            self.trace_open_http(
                "GET",
                path,
                status,
                started,
                code == 0,
                format!("attempt={} code={code}", attempt + 1),
            );
            if attempt == 0 && is_open_token_expired_code(code) && self.has_refresh_token() {
                self.refresh_access_token().await?;
                continue;
            }
            return Ok(json);
        }
        Err(HexError::Auth("115 open token expired after retry".into()))
    }

    async fn authed_post_multipart_json_with_priority(
        &self,
        path: &str,
        fields: &[(&str, &str)],
        user_agent: Option<&str>,
        priority: RequestPriority,
    ) -> Result<Value> {
        self.maybe_proactive_refresh().await?;
        let url = format!("{}{path}", self.api_base);
        let (body_bytes, content_type) = build_multipart_form_bytes(fields);
        for attempt in 0..2 {
            self.pace_and_charge(priority).await?;
            let started = Instant::now();
            let mut headers = self.bearer_headers(user_agent)?;
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_str(&content_type)
                    .map_err(|e| HexError::InvalidInput(e.to_string()))?,
            );
            let resp = self
                .http
                .post(&url)
                .headers(headers)
                .body(body_bytes.clone())
                .send()
                .await
                .map_err(|e| {
                    self.trace_open_http("POST", path, 0, started, false, e.to_string());
                    HexError::Network(e.to_string())
                })?;
            let status = resp.status().as_u16();
            let resp_body = resp
                .bytes()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?;
            if attempt == 0 && self.has_refresh_token() && !is_waf_html_block(&resp_body) {
                let parsed_code = serde_json::from_slice::<Value>(&resp_body)
                    .ok()
                    .map(|v| extract_open_json_code(&v))
                    .unwrap_or(0);
                let should_refresh =
                    status == 401 || (status == 403 && is_open_token_expired_code(parsed_code));
                if should_refresh {
                    self.trace_open_http(
                        "POST",
                        path,
                        status,
                        started,
                        false,
                        format!("attempt=1 status={status} code={parsed_code} refreshing"),
                    );
                    self.refresh_access_token().await?;
                    continue;
                }
            }
            let json = match self.observe_upstream_result(parse_open_json(status, &resp_body)) {
                Ok(j) => j,
                Err(err) => {
                    self.trace_open_http("POST", path, status, started, false, err.to_string());
                    return Err(err);
                }
            };
            let code = extract_open_json_code(&json);
            self.trace_open_http(
                "POST",
                path,
                status,
                started,
                code == 0,
                format!("attempt={} code={code}", attempt + 1),
            );
            if attempt == 0 && is_open_token_expired_code(code) && self.has_refresh_token() {
                self.refresh_access_token().await?;
                continue;
            }
            return Ok(json);
        }
        Err(HexError::Auth("115 open token expired after retry".into()))
    }

    /// Fetch full 115 Open Platform account profile matching Go `account115open.go` (`open115AccountInfo`),
    /// including VIP level/expiry, face URL, storage usage, and rotated token snapshot fields.
    pub async fn get_user_info(&self) -> Result<Open115AccountInfo> {
        let json = self
            .authed_get_json_with_priority("/open/user/info", &[], RequestPriority::Foreground)
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let data = json.get("data").unwrap_or(&json);
        let total = data
            .pointer("/rt_space_info/all_total/size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = data
            .pointer("/rt_space_info/all_use/size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let free = data
            .pointer("/rt_space_info/all_remain/size")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| total.saturating_sub(used));
        let face = normalize_face_url(&json_str(
            data.get("user_face_l")
                .or_else(|| data.get("user_face_m"))
                .or_else(|| data.get("user_face_s"))
                .or_else(|| data.get("face")),
        ));
        let level_name = json_str(
            data.pointer("/vip_info/level_name")
                .or_else(|| data.get("level_name")),
        );
        let expire = data
            .pointer("/vip_info/expire")
            .or_else(|| data.get("expire"))
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0);
        let user_id = json_str(data.get("user_id"));
        if !user_id.trim().is_empty() {
            *self.user_id.write() = user_id.trim().to_owned();
        }
        let t = self.tokens.read();
        let expires_at = if t.obtained_at > 0 && t.expires_in > 0 {
            t.obtained_at.saturating_add(t.expires_in)
        } else {
            0
        };
        Ok(Open115AccountInfo {
            user_id,
            user_name: json_str(data.get("user_name")),
            face,
            level_name,
            expire,
            total_size: total,
            used_size: used,
            free_size: free,
            token_refreshed: t.token_refreshed,
            access_token: t.access_token.clone(),
            refresh_token: t.refresh_token.clone(),
            expires_in: t.expires_in,
            token_obtained_at: t.obtained_at,
            expires_at,
        })
    }

    pub async fn user_info(&self) -> Result<OpenUserInfo> {
        let full = self.get_user_info().await?;
        Ok(OpenUserInfo {
            user_id: full.user_id,
            user_name: full.user_name,
            space: SpaceInfo {
                total_bytes: full.total_size,
                used_bytes: full.used_size,
                free_bytes: full.free_size,
            },
        })
    }

    /// List directory entries via `GET /open/ufile/files`.
    pub async fn list_files(&self, cid: &str, offset: usize, limit: usize) -> Result<Vec<VfsFile>> {
        self.list_files_with_priority(cid, offset, limit, RequestPriority::Background)
            .await
    }

    /// List directory entries via `GET /open/ufile/files` with explicit budget/pacer priority.
    pub async fn list_files_with_priority(
        &self,
        cid: &str,
        offset: usize,
        limit: usize,
        priority: RequestPriority,
    ) -> Result<Vec<VfsFile>> {
        let offset_s = offset.to_string();
        let limit_s = limit.clamp(1, 1150).to_string();
        let json = self
            .authed_get_json_with_priority(
                "/open/ufile/files",
                &[
                    ("cid", cid),
                    ("offset", &offset_s),
                    ("limit", &limit_s),
                    ("show_dir", "1"),
                ],
                priority,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let arr = json
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(arr.into_iter().map(parse_open_vfs_file).collect())
    }

    /// Search files via `GET /open/ufile/search`.
    pub async fn search_files(
        &self,
        keyword: &str,
        cid: &str,
        limit: usize,
    ) -> Result<Vec<VfsFile>> {
        self.search_files_with_priority(keyword, cid, limit, RequestPriority::Background)
            .await
    }

    /// Search files via `GET /open/ufile/search` with explicit budget/pacer priority.
    pub async fn search_files_with_priority(
        &self,
        keyword: &str,
        cid: &str,
        limit: usize,
        priority: RequestPriority,
    ) -> Result<Vec<VfsFile>> {
        let limit_s = limit.clamp(1, 100).to_string();
        let json = self
            .authed_get_json_with_priority(
                "/open/ufile/search",
                &[
                    ("search_value", keyword),
                    ("cid", cid),
                    ("limit", &limit_s),
                    ("offset", "0"),
                ],
                priority,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let arr = json
            .pointer("/data/data")
            .or_else(|| json.get("data"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(arr.into_iter().map(parse_open_vfs_file).collect())
    }

    /// Resolve a UA-bound direct CDN download URL via `POST /open/ufile/downurl`.
    pub async fn download_url(&self, pick_code: &str, user_agent: &str) -> Result<DownloadInfo> {
        self.download_url_with_priority(pick_code, user_agent, RequestPriority::Foreground)
            .await
    }

    /// Resolve a UA-bound direct CDN download URL with explicit budget/pacer priority.
    pub async fn download_url_with_priority(
        &self,
        pick_code: &str,
        user_agent: &str,
        priority: RequestPriority,
    ) -> Result<DownloadInfo> {
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/ufile/downurl",
                &[("pick_code", pick_code)],
                Some(user_agent),
                priority,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let data = json.get("data").unwrap_or(&json);
        let entry = if let Some(obj) = data.as_object() {
            obj.values().next().unwrap_or(data)
        } else {
            data
        };
        let url = entry
            .pointer("/url/url")
            .or_else(|| entry.get("url"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if url.is_empty() {
            return Err(HexError::NotFound(format!(
                "115 open downurl returned empty url for {pick_code}"
            )));
        }
        let trimmed_ua = user_agent.trim();
        let mut headers = HashMap::new();
        if !trimmed_ua.is_empty() {
            headers.insert("User-Agent".into(), trimmed_ua.to_owned());
        }
        Ok(DownloadInfo {
            url,
            file_name: json_str(entry.get("file_name")),
            file_size: entry
                .get("file_size")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(0),
            pick_code: pick_code.to_owned(),
            headers,
        })
    }

    pub async fn mkdir(&self, parent_id: &str, name: &str) -> Result<VfsFile> {
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/folder/add",
                &[("pid", parent_id), ("file_name", name)],
                None,
                RequestPriority::Background,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let data = json.get("data").unwrap_or(&json);
        Ok(VfsFile {
            id: json_str(data.get("file_id").or_else(|| data.get("cid"))),
            parent_id: parent_id.to_owned(),
            name: {
                let n = json_str(data.get("file_name"));
                if n.is_empty() { name.to_owned() } else { n }
            },
            is_dir: true,
            ..Default::default()
        })
    }

    pub async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let joined = file_ids.join(",");
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/ufile/copy",
                &[("pid", dst_dir_id), ("file_id", &joined), ("nodupli", "1")],
                None,
                RequestPriority::Background,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))
    }

    pub async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let joined = file_ids.join(",");
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/ufile/move",
                &[("to_cid", dst_dir_id), ("file_ids", &joined)],
                None,
                RequestPriority::Background,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))
    }

    pub async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        let joined = file_ids.join(",");
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/ufile/delete",
                &[("file_ids", &joined)],
                None,
                RequestPriority::Background,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))
    }

    pub async fn rename_file(&self, file_id: &str, new_name: &str) -> Result<()> {
        let json = self
            .authed_post_multipart_json_with_priority(
                "/open/ufile/update",
                &[("file_id", file_id), ("file_name", new_name)],
                None,
                RequestPriority::Background,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))
    }

    /// Query 115 cloud M3U8 HLS playback streams and video metadata (duration/width/height).
    pub async fn video_play(&self, pick_code: &str) -> Result<OpenVideoPlayInfo> {
        let json = self
            .authed_get_json_with_priority(
                "/open/video/play",
                &[("pick_code", pick_code)],
                RequestPriority::Foreground,
            )
            .await?;
        self.observe_upstream_result(check_open_ok(&json))?;
        let data = json.get("data").unwrap_or(&json);
        let mut streams = Vec::new();
        if let Some(arr) = data.get("video_url").and_then(Value::as_array) {
            for item in arr {
                let url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if url.is_empty() {
                    continue;
                }
                streams.push(OpenVideoStream {
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    definition: item.get("definition").and_then(Value::as_i64).unwrap_or(0) as i32,
                    width: item.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
                    height: item.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
                    url,
                });
            }
        }
        Ok(OpenVideoPlayInfo {
            file_id: json_str(data.get("file_id")),
            file_name: json_str(data.get("file_name")),
            duration_secs: data
                .get("play_long")
                .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(0.0),
            width: data.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
            height: data.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
            streams,
        })
    }
}

fn is_waf_html_block(body: &[u8]) -> bool {
    let preview_len = body.len().min(2048);
    let preview = String::from_utf8_lossy(&body[..preview_len]);
    let lower = preview.to_ascii_lowercase();
    lower.contains("<html")
        || lower.contains("<!doctype")
        || lower.contains("errors.aliyun.com")
        || preview.contains("访问被阻断")
}

fn extract_open_json_code(json: &Value) -> i64 {
    for key in ["code", "errcode"] {
        if let Some(v) = json.get(key) {
            let parsed = v
                .as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
            if let Some(n) = parsed
                && n != 0
            {
                return n;
            }
        }
    }
    0
}

fn parse_open_json(status: u16, body: &[u8]) -> Result<Value> {
    if status == 405 || status == 429 {
        return Err(HexError::RateLimited(format!(
            "115 open api returned HTTP {status}"
        )));
    }
    if is_waf_html_block(body) {
        return Err(HexError::RiskBlocked(format!(
            "115 open api returned WAF/HTML block page (HTTP {status})"
        )));
    }
    if status == 401 || status == 403 {
        return Err(HexError::Auth(format!(
            "115 open api returned HTTP {status}"
        )));
    }
    if status >= 400 {
        return Err(HexError::Upstream {
            code: status as i64,
            message: format!("115 open api HTTP {status}"),
        });
    }
    serde_json::from_slice(body).map_err(|e| HexError::Serialization(e.to_string()))
}

fn check_open_ok(json: &Value) -> Result<()> {
    let state = json.get("state").and_then(Value::as_bool).unwrap_or(true);
    let code = extract_open_json_code(json);
    if state && code == 0 {
        return Ok(());
    }
    let msg = json
        .get("message")
        .or_else(|| json.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("115 open api error");
    if matches!(code, 405 | 429 | 911) || msg.contains("请求过于频繁") || msg.contains("频率限制")
    {
        return Err(HexError::RateLimited(format!(
            "115 open rate limited ({code}): {msg}"
        )));
    }
    if is_open_token_expired_code(code) {
        return Err(HexError::Auth(format!(
            "115 open auth error ({code}): {msg}"
        )));
    }
    Err(HexError::Upstream {
        code,
        message: msg.to_owned(),
    })
}

fn json_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn normalize_face_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

fn first_non_empty_json_str(v: &Value, keys: &[&str]) -> String {
    for &k in keys {
        let s = json_str(v.get(k));
        if !s.trim().is_empty() {
            return s.trim().to_owned();
        }
    }
    String::new()
}

fn first_positive_json_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        if let Some(n) = v.get(k).and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str()?.trim().parse::<i64>().ok())
        }) && n > 0
        {
            return Some(n);
        }
    }
    None
}

fn parse_open_vfs_file(v: Value) -> VfsFile {
    let fc = json_str(v.get("fc"));
    let is_dir = fc == "0" || v.get("fid").is_none() && v.get("cid").is_some();
    let thumb_url = first_non_empty_json_str(&v, &["thumb", "thumb_url", "u"]);
    let modified_at = first_positive_json_i64(
        &v,
        &[
            "upt",
            "uet",
            "utime",
            "user_utime",
            "te",
            "tp",
            "ctime",
            "user_ptime",
        ],
    )
    .and_then(|secs| DateTime::<Utc>::from_timestamp(secs, 0));
    VfsFile {
        id: first_non_empty_json_str(&v, &["fid", "cid", "file_id"]),
        parent_id: first_non_empty_json_str(&v, &["pid", "parent_id"]),
        name: first_non_empty_json_str(&v, &["fn", "n", "file_name"]),
        size: first_positive_json_i64(&v, &["fs", "file_size", "s"]).unwrap_or(0),
        is_dir,
        pick_code: first_non_empty_json_str(&v, &["pc", "pick_code"]),
        sha1: first_non_empty_json_str(&v, &["sha1", "sha"]),
        thumb_url,
        modified_at,
        ..Default::default()
    }
}

fn build_multipart_form_bytes(fields: &[(&str, &str)]) -> (Vec<u8>, String) {
    let boundary = "----HexgateOpen115Boundary7MA4YWxkTrZu0gW";
    let mut out = Vec::new();
    for (k, v) in fields {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (out, format!("multipart/form-data; boundary={boundary}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn pkce_challenge_matches_sha256_std_base64() {
        let verifier = "test_verifier_0123456789";
        let challenge = derive_code_challenge(verifier);
        let expected = BASE64_STD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, expected);
        assert!(generate_code_verifier().len() >= 80);
    }

    #[test]
    fn detects_all_115_open_expired_token_codes() {
        assert!(is_open_token_expired_code(401));
        assert!(is_open_token_expired_code(99));
        assert!(is_open_token_expired_code(40101));
        assert!(is_open_token_expired_code(40140125));
        assert!(!is_open_token_expired_code(0));
        assert!(!is_open_token_expired_code(500));
    }

    #[tokio::test]
    async fn auto_refreshes_expired_token_and_fetches_downurl() {
        let user_calls = Arc::new(AtomicUsize::new(0));
        let uc = user_calls.clone();

        let app = Router::new()
            .route(
                "/open/user/info",
                get(move || {
                    let uc = uc.clone();
                    async move {
                        let n = uc.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({ "state": false, "code": 40140125, "message": "token expired" }))
                        } else {
                            Json(json!({
                                "state": true,
                                "code": 0,
                                "data": {
                                    "user_id": 12345,
                                    "user_name": "HexUser",
                                    "rt_space_info": {
                                        "all_total": { "size": 1000 },
                                        "all_use": { "size": 250 },
                                        "all_remain": { "size": 750 }
                                    }
                                }
                            }))
                        }
                    }
                }),
            )
            .route(
                "/open/refreshToken",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "access_token": "fresh_at",
                            "refresh_token": "fresh_rt",
                            "expires_in": 7200
                        }
                    }))
                }),
            )
            .route(
                "/open/ufile/downurl",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "999": {
                                "file_name": "Demo.mkv",
                                "file_size": 123456,
                                "url": { "url": "https://cdn.115.com/demo.mkv?t=9999999999" }
                            }
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let client = Open115Client::new("stale_at", "old_rt")
            .unwrap()
            .with_base_urls(&base, &base, &base);

        let info = client.user_info().await.unwrap();
        assert_eq!(info.user_id, "12345");
        assert_eq!(info.user_name, "HexUser");
        assert_eq!(info.space.free_bytes, 750);
        assert_eq!(client.current_tokens().access_token, "fresh_at");
        assert_eq!(user_calls.load(Ordering::SeqCst), 2);

        let dl = client.download_url("pc123", "  Infuse  ").await.unwrap();
        assert_eq!(dl.file_name, "Demo.mkv");
        assert_eq!(dl.file_size, 123456);
        assert!(dl.url.contains("cdn.115.com"));
        assert!(!dl.requires_proxy_headers());
        assert!(!dl.requires_proxy_for_client_ua("Infuse"));
        assert!(dl.requires_proxy_for_client_ua("VLC/3.0"));
    }

    #[tokio::test]
    async fn qrcode_status_uses_query_params_and_checks_waf_and_errors() {
        use axum::extract::Query as AxumQuery;
        use axum::http::StatusCode;
        use std::collections::HashMap;

        let app = Router::new()
            .route(
                "/get/status/",
                get(
                    |AxumQuery(params): AxumQuery<HashMap<String, String>>| async move {
                        let uid = params.get("uid").cloned().unwrap_or_default();
                        let time = params
                            .get("time")
                            .and_then(|s| s.parse::<i64>().ok())
                            .unwrap_or(0);
                        let sign = params.get("sign").cloned().unwrap_or_default();
                        Json(json!({
                            "state": 1,
                            "data": { "uid": uid, "time": time, "sign": sign, "status": 2 }
                        }))
                    },
                ),
            )
            .route(
                "/open/user/info",
                get(|| async {
                    (
                        StatusCode::METHOD_NOT_ALLOWED,
                        "<html><body>errors.aliyun.com</body></html>",
                    )
                }),
            )
            .route(
                "/open/video/play",
                get(|| async {
                    Json(json!({
                        "state": false,
                        "code": 990001,
                        "message": "transcode unavailable"
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let client = Open115Client::new("tok", "ref")
            .unwrap()
            .with_base_urls(&base, &base, &base);

        let qr = client
            .qrcode_status("u_abc", 1700000123, "sig_xyz")
            .await
            .unwrap();
        assert_eq!(qr["data"]["uid"], "u_abc");
        assert_eq!(qr["data"]["time"], 1700000123);
        assert_eq!(qr["data"]["sign"], "sig_xyz");

        let err = client.user_info().await.unwrap_err();
        assert!(matches!(err, HexError::RateLimited(_)));

        let vp_err = client.video_play("pc1").await.unwrap_err();
        assert!(matches!(vp_err, HexError::Upstream { code: 990001, .. }));
    }

    #[tokio::test]
    async fn token_refresh_hook_qrcode_result_and_get_user_info_match_go_contract() {
        use axum::Form;
        use parking_lot::Mutex;

        let qr_calls = Arc::new(AtomicUsize::new(0));
        let qc = qr_calls.clone();

        let app = Router::new()
            .route(
                "/open/refreshToken",
                post(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "access_token": "rot_at_2",
                            "refresh_token": "rot_rt_2",
                            "expires_in": 7200
                        }
                    }))
                }),
            )
            .route(
                "/open/user/info",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": 888999,
                            "user_name": "OpenTester",
                            "user_face_l": "https://img.115.com/face.jpg",
                            "vip_info": { "level_name": "超级VIP", "expire": 1900000000 },
                            "rt_space_info": {
                                "all_total": { "size": 5000 },
                                "all_use": { "size": 1200 },
                                "all_remain": { "size": 3800 }
                            }
                        }
                    }))
                }),
            )
            .route(
                "/open/deviceCodeToToken",
                post(move |Form(_form): Form<HashMap<String, String>>| {
                    let qc = qc.clone();
                    async move {
                        let n = qc.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({
                                "state": false,
                                "code": 40140119,
                                "message": "waiting for scan confirmation"
                            }))
                        } else {
                            Json(json!({
                                "state": true,
                                "code": 0,
                                "data": {
                                    "access_token": "qr_at",
                                    "refresh_token": "qr_rt",
                                    "expires_in": 3600,
                                    "open_id": "oid_123"
                                }
                            }))
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let rotated: Arc<Mutex<Vec<Open115TokenSnapshot>>> = Arc::new(Mutex::new(Vec::new()));
        let rot_c = rotated.clone();
        let base = format!("http://{addr}");
        let client = Open115Client::new("old_at", "old_rt")
            .unwrap()
            .with_base_urls(&base, &base, &base)
            .with_token_refresh_hook(Arc::new(move |snap| {
                rot_c.lock().push(snap.clone());
            }));

        let (at, rt) = client.refresh_access_token().await.unwrap();
        assert_eq!(at, "rot_at_2");
        assert_eq!(rt, "rot_rt_2");
        assert!(client.token_refreshed());
        {
            let snaps = rotated.lock();
            assert_eq!(snaps.len(), 1);
            assert_eq!(snaps[0].access_token, "rot_at_2");
            assert_eq!(snaps[0].refresh_token, "rot_rt_2");
            assert_eq!(snaps[0].previous_refresh_token, "old_rt");
            assert!(snaps[0].expires_at > chrono::Utc::now().timestamp());
        }

        let acc = client.get_user_info().await.unwrap();
        assert_eq!(acc.user_id, "888999");
        assert_eq!(acc.user_name, "OpenTester");
        assert_eq!(acc.face, "https://img.115.com/face.jpg");
        assert_eq!(acc.level_name, "超级VIP");
        assert_eq!(acc.expire, 1900000000);
        assert_eq!(acc.total_size, 5000);
        assert_eq!(acc.used_size, 1200);
        assert_eq!(acc.free_size, 3800);
        assert!(acc.token_refreshed);
        assert_eq!(acc.access_token, "rot_at_2");

        // QR result polling: first pending, second success with open_id + tokens
        let pending = client.qrcode_result("uid1", "ver1").await.unwrap();
        assert_eq!(pending.status, "pending");
        assert!(pending.access_token.is_empty());

        let confirmed = client.qrcode_result("uid1", "ver1").await.unwrap();
        assert_eq!(confirmed.status, "success");
        assert_eq!(confirmed.access_token, "qr_at");
        assert_eq!(confirmed.refresh_token, "qr_rt");
        assert_eq!(confirmed.open_id, "oid_123");
    }

    #[tokio::test]
    async fn list_and_search_preserve_modified_at_and_thumb_url() {
        let app = Router::new()
            .route(
                "/open/ufile/files",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": [
                            {
                                "fid": "f1",
                                "pid": "0",
                                "fn": "Movie.mkv",
                                "fs": 2048,
                                "fc": "1",
                                "pc": "pc_movie",
                                "sha1": "AABBCC",
                                "upt": 1700001234,
                                "thumb": "https://img.115.com/thumb1.jpg"
                            },
                            {
                                "fid": "f2",
                                "pid": "0",
                                "fn": "Legacy.mkv",
                                "fs": "4096",
                                "fc": "1",
                                "pc": "pc_legacy",
                                "utime": "1700005678",
                                "u": "https://img.115.com/thumb2.jpg"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/open/ufile/search",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "data": [
                                {
                                    "file_id": "f3",
                                    "pid": "10",
                                    "file_name": "Found.mkv",
                                    "file_size": 8192,
                                    "fc": "1",
                                    "pick_code": "pc_found",
                                    "user_utime": "1700009999",
                                    "thumb_url": "https://img.115.com/thumb3.jpg"
                                }
                            ]
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");
        let client = Open115Client::new("tok", "ref")
            .unwrap()
            .with_base_urls(&base, &base, &base);

        let files = client.list_files("0", 0, 50).await.unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, "f1");
        assert_eq!(files[0].thumb_url, "https://img.115.com/thumb1.jpg");
        assert_eq!(
            files[0].modified_at.map(|dt| dt.timestamp()),
            Some(1_700_001_234)
        );
        assert_eq!(files[1].id, "f2");
        assert_eq!(files[1].size, 4096);
        assert_eq!(files[1].thumb_url, "https://img.115.com/thumb2.jpg");
        assert_eq!(
            files[1].modified_at.map(|dt| dt.timestamp()),
            Some(1_700_005_678)
        );

        let found = client.search_files("Found", "0", 10).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "f3");
        assert_eq!(found[0].thumb_url, "https://img.115.com/thumb3.jpg");
        assert_eq!(
            found[0].modified_at.map(|dt| dt.timestamp()),
            Some(1_700_009_999)
        );
    }

    #[tokio::test]
    async fn honors_proxy_builder_shared_budget_rate_limiter_and_uid_matching() {
        use axum::http::StatusCode;

        // Proxy builder validates proxy URLs cleanly
        let ok_proxied = Open115Client::new("tok", "ref")
            .unwrap()
            .with_proxy(Some("http://127.0.0.1:7890"));
        assert!(ok_proxied.is_ok());
        let bad_proxied = Open115Client::new_with_proxy("tok", "ref", Some("://not-a-valid-proxy"));
        assert!(matches!(bad_proxied, Err(HexError::Config(_))));

        let list_hits = Arc::new(AtomicUsize::new(0));
        let lh = list_hits.clone();
        let app = Router::new()
            .route(
                "/open/ufile/files",
                get(move || {
                    let lh = lh.clone();
                    async move {
                        let n = lh.fetch_add(1, Ordering::SeqCst);
                        if n == 1 {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({ "state": false, "code": 429, "message": "rate limited" })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({ "state": true, "code": 0, "data": [] })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/open/user/info",
                get(|| async {
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": 777888,
                            "user_name": "MatchedUser"
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let budgets = AccountBudgetRegistry::new();
        let pacers = SharedPacerRegistry::new();
        let base = format!("http://{addr}");
        let client = Open115Client::new("tok", "ref")
            .unwrap()
            .with_account_name("open-main")
            .with_base_urls(&base, &base, &base)
            .with_budget_and_limit(budgets.clone(), "uid:777888", 10)
            .with_pacer_registry(&pacers, "uid:777888", 100.0);

        // Before get_user_info, UID matching fails closed
        assert!(!client.matches_cookie_uid(777888));

        // 1st list_files succeeds and charges budget
        let _ = client.list_files("0", 0, 10).await.unwrap();
        assert_eq!(budgets.snapshot("uid:777888").used, 1);

        // 2nd list_files hits HTTP 429 -> records cooldown in shared AccountBudgetRegistry
        let rl_err = client.list_files("0", 0, 10).await.unwrap_err();
        assert!(matches!(rl_err, HexError::RateLimited(_)));
        assert!(budgets.snapshot("uid:777888").background_blocked);

        // 3rd background list_files is blocked locally by cooldown BEFORE sending HTTP
        let cd_err = client.list_files("0", 0, 10).await.unwrap_err();
        assert!(matches!(cd_err, HexError::RateLimitCooldown { .. }));
        assert_eq!(list_hits.load(Ordering::SeqCst), 2);

        // Foreground get_user_info still passes during background cooldown and populates cached_user_id
        let info = client.get_user_info().await.unwrap();
        assert_eq!(info.user_id, "777888");
        assert_eq!(client.cached_user_id().as_deref(), Some("777888"));
        assert!(client.matches_cookie_uid(777888));
        assert!(!client.matches_cookie_uid(999999));
    }

    #[tokio::test]
    async fn refresh_access_token_populates_previous_refresh_token_and_classifies_http_200_errors()
    {
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_c = mode.clone();
        let app = Router::new().route(
            "/open/refreshToken",
            post(move || {
                let m = mode_c.clone();
                async move {
                    match m.load(Ordering::SeqCst) {
                        0 => Json(json!({
                            "state": true,
                            "code": 0,
                            "data": {
                                "access_token": "new_at_1",
                                "refresh_token": "new_rt_1",
                                "expires_in": 7200
                            }
                        })),
                        _ => Json(json!({
                            "state": false,
                            "code": 429,
                            "message": "请求过于频繁，请稍后再试"
                        })),
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let base = format!("http://{addr}");

        // 1. Successful rotation emits both previous_refresh_token (old) and refresh_token (new)
        let snaps: Arc<parking_lot::Mutex<Vec<Open115TokenSnapshot>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let snaps_c = snaps.clone();
        let client_ok = Open115Client::new("initial_at", "initial_rt")
            .unwrap()
            .with_base_urls(&base, &base, &base)
            .with_token_refresh_hook(Arc::new(move |snap| {
                snaps_c.lock().push(snap.clone());
            }));
        let (at, rt) = client_ok.refresh_access_token().await.unwrap();
        assert_eq!(at, "new_at_1");
        assert_eq!(rt, "new_rt_1");
        {
            let recorded = snaps.lock();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].previous_refresh_token, "initial_rt");
            assert_eq!(recorded[0].refresh_token, "new_rt_1");
            assert_eq!(recorded[0].access_token, "new_at_1");
        }

        // 2. HTTP 200 JSON rate-limit error is classified as HexError::RateLimited (not Auth)
        //    and triggers background cooldown in AccountBudgetRegistry via observe_upstream_result!
        mode.store(1, Ordering::SeqCst);
        let budgets = AccountBudgetRegistry::new();
        let client_rl = Open115Client::new("at_2", "rt_2")
            .unwrap()
            .with_base_urls(&base, &base, &base)
            .with_budget_and_limit(budgets.clone(), "uid:refresh_rl", 10);

        let err = client_rl.refresh_access_token().await.unwrap_err();
        assert!(
            matches!(err, HexError::RateLimited(_)),
            "expected HexError::RateLimited, got {err:?}"
        );
        assert!(
            budgets.snapshot("uid:refresh_rl").background_blocked,
            "HTTP 200 rate-limit during refresh must trigger budget cooldown"
        );
    }

    #[tokio::test]
    async fn refreshes_on_http_401_and_string_encoded_codes_and_propagates_empty_token_error() {
        use axum::http::StatusCode;

        let info_calls = Arc::new(AtomicUsize::new(0));
        let ic = info_calls.clone();
        let down_calls = Arc::new(AtomicUsize::new(0));
        let dc = down_calls.clone();
        let refresh_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rf = refresh_fail.clone();

        let app = Router::new()
            .route(
                "/open/user/info",
                get(move || {
                    let ic = ic.clone();
                    async move {
                        let n = ic.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({ "state": false, "code": 401, "message": "unauthorized" })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "state": true,
                                    "code": 0,
                                    "data": { "user_id": 9001, "user_name": "Refreshed401" }
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/open/ufile/downurl",
                post(move || {
                    let dc = dc.clone();
                    async move {
                        let n = dc.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "state": false,
                                    "errcode": "40140125",
                                    "message": "string token expired"
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "state": true,
                                    "code": 0,
                                    "data": {
                                        "1": {
                                            "file_name": "Retry.mkv",
                                            "file_size": 4096,
                                            "url": { "url": "https://cdn.115.com/retry.mkv" }
                                        }
                                    }
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/open/refreshToken",
                post(move || {
                    let rf = rf.clone();
                    async move {
                        if rf.load(Ordering::SeqCst) {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "state": false,
                                    "code": 40140119,
                                    "message": "refresh token invalid"
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "state": true,
                                    "code": 0,
                                    "data": {
                                        "access_token": "fresh_at",
                                        "refresh_token": "fresh_rt",
                                        "expires_in": 7200
                                    }
                                })),
                            )
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base = format!("http://{addr}");

        // 1. HTTP 401 triggers refresh + single retry
        let client_401 = Open115Client::new("stale_at", "valid_rt")
            .unwrap()
            .with_base_urls(&base, &base, &base);
        let info = client_401.get_user_info().await.unwrap();
        assert_eq!(info.user_id, "9001");
        assert_eq!(info.user_name, "Refreshed401");
        assert_eq!(info_calls.load(Ordering::SeqCst), 2);
        assert_eq!(client_401.current_tokens().access_token, "fresh_at");

        // 2. String-encoded errcode "40140125" triggers refresh + single retry on POST
        let client_str = Open115Client::new("stale_at_2", "valid_rt_2")
            .unwrap()
            .with_base_urls(&base, &base, &base);
        let dl = client_str.download_url("pc_retry", "TestUA").await.unwrap();
        assert_eq!(dl.file_name, "Retry.mkv");
        assert_eq!(down_calls.load(Ordering::SeqCst), 2);

        // 3. Empty access_token propagates refresh failure instead of swallowing and sending empty Bearer
        refresh_fail.store(true, Ordering::SeqCst);
        let calls_before = info_calls.load(Ordering::SeqCst);
        let client_empty = Open115Client::new("", "broken_rt")
            .unwrap()
            .with_base_urls(&base, &base, &base);
        let err = client_empty.get_user_info().await.unwrap_err();
        assert!(
            matches!(err, HexError::Auth(_)),
            "expected Auth error from failed empty-token refresh, got {err:?}"
        );
        assert_eq!(
            info_calls.load(Ordering::SeqCst),
            calls_before,
            "must NOT send /open/user/info when empty-token proactive refresh fails"
        );
    }

    #[test]
    fn open115_client_accepts_direct_none_off_proxy_sentinels_and_rejects_invalid() {
        for sentinel in [
            "direct", "none", "off", " DIRECT ", "\tNone\n", "  OFF  ", "", "   ",
        ] {
            assert!(
                Open115Client::new_with_proxy("tok", "ref", Some(sentinel)).is_ok(),
                "expected Open115Client::new_with_proxy(Some({sentinel:?})) to succeed"
            );
            assert!(
                Open115Client::new("tok", "ref")
                    .unwrap()
                    .with_proxy(Some(sentinel))
                    .is_ok(),
                "expected Open115Client::with_proxy(Some({sentinel:?})) to succeed"
            );
        }
        let err = Open115Client::new_with_proxy("tok", "ref", Some("://not-a-valid-proxy"))
            .err()
            .expect("invalid proxy must fail");
        assert!(
            matches!(err, HexError::Config(_)),
            "expected HexError::Config, got {err:?}"
        );
    }
}
