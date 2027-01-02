//! Shared Emby HTTP API client used by `payment`, `economy`, `embymonitor`, and `mediasegments`.
//!
//! IMPORTANT SAFETY RULE (P0-01):
//! `delete_user` is ONLY for rolling back a half-created user during `plan_new` provisioning when
//! setting library policy fails. Local user management deletion MUST NEVER call `delete_user`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use hexgate_core::{EmbyConfig, HexError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const DEFAULT_STOP_VERIFY_DELAY: Duration = Duration::from_millis(1200);
const DEFAULT_STOP_BETWEEN_DELAY: Duration = Duration::from_millis(300);
const SHORT_HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const LONG_HTTP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyUser {
    pub id: String,
    pub name: String,
    pub is_disabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyAuthUser {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopSessionAttempt {
    pub method: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopSessionResult {
    pub ok: bool,
    pub verified: bool,
    pub session_stopped: bool,
    pub attempts: Vec<StopSessionAttempt>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyRawSession {
    pub id: String,
    pub user_id: String,
    pub user_name: String,
    pub client: String,
    pub device_name: String,
    pub remote_end_point: String,
    pub now_playing_item_id: String,
    pub now_playing_item_name: String,
    pub now_playing_series_name: String,
    pub now_playing_season: i64,
    pub now_playing_episode: i64,
    pub now_playing_path: String,
    pub position_ticks: i64,
    pub runtime_ticks: i64,
    pub has_now_playing: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub play_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub now_playing_item_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub now_playing_series_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub now_playing_primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbySeriesItem {
    pub id: String,
    pub name: String,
    pub provider_ids: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyEpisodeItem {
    pub id: String,
    pub name: String,
    pub series_id: String,
    pub series_name: String,
    pub parent_index_number: i64,
    pub index_number: i64,
    pub index_number_end: i64,
    pub path: String,
    pub provider_ids: HashMap<String, String>,
    pub date_created: Option<String>,
    pub date_last_saved: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyItemDetailMeta {
    pub id: String,
    pub item_type: String,
    pub name: String,
    pub series_id: String,
    pub series_name: String,
    pub season_number: i64,
    pub episode_number: i64,
    pub imdb_id: String,
    pub tmdb_id: i64,
    pub tvdb_id: i64,
    pub run_time_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyMediaFolder {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub collection_type: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyItemDetail {
    #[serde(rename = "Id", alias = "id", default)]
    pub id: String,
    #[serde(rename = "Name", alias = "name", default)]
    pub name: String,
    #[serde(rename = "Type", alias = "type", default)]
    pub item_type: String,
    #[serde(rename = "Path", alias = "path", default)]
    pub path: String,
    #[serde(rename = "DateCreated", alias = "date_created", default)]
    pub date_created: Option<String>,
    #[serde(rename = "SeriesId", alias = "series_id", default)]
    pub series_id: String,
    #[serde(rename = "SeriesName", alias = "series_name", default)]
    pub series_name: String,
    #[serde(rename = "SeasonId", alias = "season_id", default)]
    pub season_id: String,
    #[serde(rename = "ParentIndexNumber", alias = "parent_index_number", default)]
    pub parent_index_number: i64,
    #[serde(rename = "IndexNumber", alias = "index_number", default)]
    pub index_number: i64,
    #[serde(rename = "ProviderIds", alias = "provider_ids", default)]
    pub provider_ids: HashMap<String, String>,
    #[serde(rename = "PrimaryImageTag", alias = "primary_image_tag", default)]
    pub primary_image_tag: String,
    #[serde(rename = "RunTimeTicks", alias = "run_time_ticks", default)]
    pub run_time_ticks: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyRemoteUser {
    pub id: String,
    pub name: String,
    pub is_disabled: bool,
    #[serde(default)]
    pub is_administrator: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primary_image_tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_date: Option<String>,
    #[serde(default)]
    pub policy: Value,
}

#[derive(Clone)]
pub struct EmbyHttpClient {
    base_url: String,
    api_key: String,
    http: reqwest::Client,
    long_http: reqwest::Client,
    /// Per-client cached `/emby` prefix detection:
    /// - `Some(true)`: server uses `/emby/{path}`
    /// - `Some(false)`: server uses root `/{path}` (Jellyfin / root Emby)
    /// - `None`: auto-detect on first request
    use_emby_prefix: Arc<RwLock<Option<bool>>>,
    stop_verify_delay: Duration,
    stop_between_delay: Duration,
}

type CachedEmbyClientEntry = ((String, String), Arc<EmbyHttpClient>);

/// Reusable cache holding a shared `Arc<EmbyHttpClient>` keyed by `(base_url, api_key)`.
/// Avoids rebuilding `reqwest::Client` connection pools and re-probing `/emby` prefixes on
/// every request; rebuilds automatically whenever Emby URL or API key changes.
#[derive(Clone, Default)]
pub struct EmbyClientCache {
    inner: Arc<RwLock<Option<CachedEmbyClientEntry>>>,
}

impl EmbyClientCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.inner.write() {
            *g = None;
        }
    }

    pub fn get_or_build(&self, cfg: &EmbyConfig) -> Option<Arc<EmbyHttpClient>> {
        self.get_or_build_with(cfg, |c| c)
    }

    pub fn get_or_build_with<F>(&self, cfg: &EmbyConfig, init: F) -> Option<Arc<EmbyHttpClient>>
    where
        F: FnOnce(EmbyHttpClient) -> EmbyHttpClient,
    {
        let base_url = cfg.url.trim().trim_end_matches('/').to_owned();
        let api_key = cfg.api_key.trim().to_owned();
        if base_url.is_empty() || api_key.is_empty() {
            return None;
        }
        let key = (base_url, api_key);
        if let Ok(g) = self.inner.read()
            && let Some((cached_key, client)) = g.as_ref()
            && *cached_key == key
        {
            return Some(Arc::clone(client));
        }
        let built = Arc::new(init(EmbyHttpClient::new(&key.0, &key.1)));
        if let Ok(mut g) = self.inner.write() {
            *g = Some((key, Arc::clone(&built)));
        }
        Some(built)
    }
}

impl EmbyHttpClient {
    pub fn new(base_url: &str, api_key: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(SHORT_HTTP_TIMEOUT)
            .build()
            .unwrap_or_default();
        let long_http = reqwest::Client::builder()
            .timeout(LONG_HTTP_TIMEOUT)
            .build()
            .unwrap_or_default();
        let clean_base = base_url.trim().trim_end_matches('/').to_owned();
        let initial_prefix = if clean_base.to_ascii_lowercase().ends_with("/emby") {
            Some(true)
        } else {
            None
        };
        Self {
            base_url: clean_base,
            api_key: api_key.trim().to_owned(),
            http,
            long_http,
            use_emby_prefix: Arc::new(RwLock::new(initial_prefix)),
            stop_verify_delay: DEFAULT_STOP_VERIFY_DELAY,
            stop_between_delay: DEFAULT_STOP_BETWEEN_DELAY,
        }
    }

    pub fn from_config(cfg: &EmbyConfig) -> Option<Self> {
        let c = Self::new(&cfg.url, &cfg.api_key);
        c.is_configured().then_some(c)
    }

    pub fn with_stop_delays(mut self, verify_delay: Duration, between_delay: Duration) -> Self {
        self.stop_verify_delay = verify_delay;
        self.stop_between_delay = between_delay;
        self
    }

    /// Seed the `/emby` prefix detection hint (e.g., `true` to try `/emby/{path}` first and
    /// fall back to `/{path}` on 404; `false` for root-only Jellyfin mode).
    pub fn with_emby_prefix(self, use_prefix: bool) -> Self {
        if let Ok(mut g) = self.use_emby_prefix.write() {
            *g = Some(use_prefix);
        }
        self
    }

    pub fn use_emby_prefix(&self) -> Option<bool> {
        self.use_emby_prefix.read().ok().and_then(|g| *g)
    }

    pub fn is_configured(&self) -> bool {
        !self.base_url.is_empty() && !self.api_key.is_empty()
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn base_without_emby_suffix(&self) -> &str {
        let bytes = self.base_url.as_bytes();
        if bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b"/emby") {
            &self.base_url[..bytes.len() - 5]
        } else {
            &self.base_url
        }
    }

    fn url_for_prefix_mode(&self, path: &str, use_emby_prefix: bool) -> String {
        let root = self.base_without_emby_suffix();
        let trimmed = path.trim();
        let mut clean = if trimmed.starts_with('/') {
            trimmed
        } else {
            // Strip any accidental leading slashes before adding a single `/`
            trimmed.trim_start_matches('/')
        };
        if !clean.starts_with('/') {
            let owned = format!("/{clean}");
            return self.url_for_prefix_mode(&owned, use_emby_prefix);
        }
        if clean.len() >= 6 && clean.as_bytes()[..6].eq_ignore_ascii_case(b"/emby/") {
            clean = &clean[5..];
        } else if clean.eq_ignore_ascii_case("/emby") {
            clean = "";
        }
        if use_emby_prefix {
            format!("{root}/emby{clean}")
        } else {
            format!("{root}{clean}")
        }
    }

    /// Jellyfin & Emby compatible URL join respecting cached prefix detection:
    /// - Never doubles `/emby/emby` if both `base_url` and `path` contain `/emby`.
    /// - Never leaks `api_key` in query parameters (always passed via `X-Emby-Token` header).
    pub fn endpoint(&self, path: &str) -> String {
        match self.use_emby_prefix() {
            Some(flag) => self.url_for_prefix_mode(path, flag),
            None => join_emby_endpoint(&self.base_url, path),
        }
    }

    fn set_detected_prefix(&self, use_prefix: bool) {
        if let Ok(mut g) = self.use_emby_prefix.write() {
            *g = Some(use_prefix);
        }
    }

    pub fn primary_image_url(&self, item_id: &str, tag: Option<&str>) -> String {
        let id = item_id.trim();
        if id.is_empty() || self.base_url.is_empty() {
            return String::new();
        }
        let mut url = self.endpoint(&format!(
            "/Items/{}/Images/Primary",
            urlencoding::encode(id)
        ));
        if let Some(t) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            url.push_str("?tag=");
            url.push_str(&urlencoding::encode(t));
        }
        url
    }

    pub fn user_primary_image_url(&self, user_id: &str, tag: Option<&str>) -> String {
        let id = user_id.trim();
        if id.is_empty() || self.base_url.is_empty() {
            return String::new();
        }
        let mut url = self.endpoint(&format!(
            "/Users/{}/Images/Primary",
            urlencoding::encode(id)
        ));
        if let Some(t) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            url.push_str("?tag=");
            url.push_str(&urlencoding::encode(t));
        }
        url
    }

    fn redact_err(&self, msg: String) -> String {
        if self.api_key.is_empty() {
            msg
        } else {
            msg.replace(&self.api_key, "[REDACTED]").replace(
                &urlencoding::encode(&self.api_key).into_owned(),
                "[REDACTED]",
            )
        }
    }

    async fn send_with_emby_fallback(
        &self,
        method: reqwest::Method,
        path: &str,
        extra_auth: Option<&str>,
        payload: Option<&Value>,
        label: &str,
    ) -> Result<reqwest::Response> {
        self.send_with_client(false, method, path, extra_auth, payload, label)
            .await
    }

    async fn send_long_with_emby_fallback(
        &self,
        method: reqwest::Method,
        path: &str,
        extra_auth: Option<&str>,
        payload: Option<&Value>,
        label: &str,
    ) -> Result<reqwest::Response> {
        self.send_with_client(true, method, path, extra_auth, payload, label)
            .await
    }

    async fn send_with_client(
        &self,
        use_long: bool,
        method: reqwest::Method,
        path: &str,
        extra_auth: Option<&str>,
        payload: Option<&Value>,
        label: &str,
    ) -> Result<reqwest::Response> {
        let client = if use_long {
            &self.long_http
        } else {
            &self.http
        };
        let build = |url: String| {
            let mut req = client.request(method.clone(), url);
            if !self.api_key.is_empty() {
                req = req.header("X-Emby-Token", &self.api_key);
            }
            if let Some(auth) = extra_auth {
                req = req.header("X-Emby-Authorization", auth);
            }
            if let Some(body) = payload {
                req = req.json(body);
            }
            req
        };

        match self.use_emby_prefix() {
            Some(true) => {
                let primary_url = self.url_for_prefix_mode(path, true);
                let resp = build(primary_url).send().await.map_err(|e| {
                    HexError::Network(self.redact_err(format!("{label} failed: {e}")))
                })?;
                if resp.status().as_u16() == 404 {
                    let fallback_url = self.url_for_prefix_mode(path, false);
                    if let Ok(fb_resp) = build(fallback_url).send().await
                        && fb_resp.status().as_u16() != 404
                    {
                        self.set_detected_prefix(false);
                        return Ok(fb_resp);
                    }
                }
                Ok(resp)
            }
            Some(false) => {
                let primary_url = self.url_for_prefix_mode(path, false);
                build(primary_url)
                    .send()
                    .await
                    .map_err(|e| HexError::Network(self.redact_err(format!("{label} failed: {e}"))))
            }
            None => {
                let root_url = self.url_for_prefix_mode(path, false);
                let resp = build(root_url).send().await.map_err(|e| {
                    HexError::Network(self.redact_err(format!("{label} failed: {e}")))
                })?;
                if resp.status().as_u16() != 404 {
                    self.set_detected_prefix(false);
                    return Ok(resp);
                }
                let emby_url = self.url_for_prefix_mode(path, true);
                if let Ok(fb_resp) = build(emby_url).send().await {
                    if fb_resp.status().as_u16() != 404 {
                        self.set_detected_prefix(true);
                    }
                    return Ok(fb_resp);
                }
                Ok(resp)
            }
        }
    }

    async fn post_json(&self, path: &str, payload: Option<&Value>) -> Result<()> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::POST,
                path,
                None,
                payload,
                &format!("emby POST {path}"),
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby POST {path} returned HTTP {}", resp.status()),
            });
        }
        Ok(())
    }

    pub async fn list_users(&self) -> Result<Vec<EmbyUser>> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                "/Users",
                None,
                None,
                "emby GET /Users",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET /Users HTTP {}", resp.status()),
            });
        }
        let raw: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby users decode failed: {e}")))?;
        let mut out = Vec::with_capacity(raw.len());
        for u in raw {
            let id = u
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if id.is_empty() {
                continue;
            }
            let name = u
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let is_disabled = u
                .pointer("/Policy/IsDisabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let primary_image_tag = extract_primary_image_tag(&u);
            out.push(EmbyUser {
                id,
                name,
                is_disabled,
                primary_image_tag,
            });
        }
        Ok(out)
    }

    pub async fn get_user(&self, user_id: &str) -> Result<EmbyUser> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let path = format!("/Users/{}", urlencoding::encode(uid));
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                &path,
                None,
                None,
                "emby GET /Users/{id}",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET user HTTP {}", resp.status()),
            });
        }
        let u: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby user decode failed: {e}")))?;
        Ok(EmbyUser {
            id: u
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or(uid)
                .trim()
                .to_owned(),
            name: u
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            is_disabled: u
                .pointer("/Policy/IsDisabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            primary_image_tag: extract_primary_image_tag(&u),
        })
    }

    pub async fn authenticate_by_name(
        &self,
        username: &str,
        password: &str,
    ) -> Result<EmbyAuthUser> {
        let body = json!({ "Username": username, "Pw": password });
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::POST,
                "/Users/AuthenticateByName",
                Some(r#"MediaBrowser Client="Hexgate", Device="Web", DeviceId="hexgate-portal", Version="1.0""#),
                Some(&body),
                "emby auth",
            )
            .await?;
        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Err(HexError::Auth("emby authentication rejected".into()));
        }
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby auth HTTP {}", resp.status()),
            });
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby auth json decode failed: {e}")))?;
        let id = val
            .pointer("/User/Id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let name = val
            .pointer("/User/Name")
            .and_then(Value::as_str)
            .unwrap_or(username)
            .trim()
            .to_owned();
        let primary_image_tag = val
            .get("User")
            .map(extract_primary_image_tag)
            .unwrap_or_default();
        if id.is_empty() {
            return Err(HexError::Auth("emby auth response missing User.Id".into()));
        }
        Ok(EmbyAuthUser {
            id,
            name,
            primary_image_tag,
        })
    }

    /// Create an Emby user (`POST /Users/New`) and set their password (`POST /Users/{id}/Password`).
    pub async fn create_user(&self, username: &str, password: &str) -> Result<EmbyUser> {
        let username = username.trim();
        let password = password.trim();
        if username.is_empty() {
            return Err(HexError::InvalidInput("emby username required".into()));
        }
        if password.is_empty() {
            return Err(HexError::InvalidInput("emby password required".into()));
        }
        let path = format!("/Users/New?Name={}", urlencoding::encode(username));
        let payload = json!({ "Name": username });
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::POST,
                &path,
                None,
                Some(&payload),
                "emby create user",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby create user HTTP {}", resp.status()),
            });
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let mut user_id = body
            .get("Id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let mut resolved_name = body
            .get("Name")
            .and_then(Value::as_str)
            .unwrap_or(username)
            .trim()
            .to_owned();
        let mut primary_image_tag = extract_primary_image_tag(&body);
        if user_id.is_empty()
            && let Ok(users) = self.list_users().await
            && let Some(found) = users
                .into_iter()
                .find(|u| u.name.eq_ignore_ascii_case(username))
        {
            user_id = found.id;
            resolved_name = found.name;
            primary_image_tag = found.primary_image_tag;
        }
        if user_id.is_empty() {
            return Err(HexError::Other(
                "emby user created but user id missing".into(),
            ));
        }

        if let Err(e) = self.update_user_password(&user_id, password).await {
            // Roll back half-provisioned user so passwordless accounts are never left behind.
            let _ = self.delete_user_for_provisioning_rollback(&user_id).await;
            return Err(e);
        }
        Ok(EmbyUser {
            id: user_id,
            name: if resolved_name.is_empty() {
                username.to_owned()
            } else {
                resolved_name
            },
            is_disabled: false,
            primary_image_tag,
        })
    }

    pub async fn update_user_password(&self, user_id: &str, password: &str) -> Result<()> {
        let uid = user_id.trim();
        let pw = password.trim();
        if uid.is_empty() || pw.is_empty() {
            return Err(HexError::InvalidInput(
                "user_id and password are required".into(),
            ));
        }
        let path = format!("/Users/{}/Password", urlencoding::encode(uid));
        self.post_json(&path, Some(&json!({ "NewPw": pw }))).await
    }

    async fn fetch_user_policy(&self, user_id: &str) -> Result<serde_json::Map<String, Value>> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let path = format!("/Users/{}", urlencoding::encode(uid));
        let resp = self
            .send_with_emby_fallback(reqwest::Method::GET, &path, None, None, "emby GET user")
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET user HTTP {}", resp.status()),
            });
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby user decode failed: {e}")))?;
        Ok(val
            .get("Policy")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default())
    }

    /// Safely flip `IsDisabled` while preserving all existing Policy fields (`EnableAllFolders`,
    /// `EnabledFolders`, `IsAdministrator`, etc.).
    pub async fn set_user_disabled(&self, user_id: &str, disabled: bool) -> Result<()> {
        let mut policy = self.fetch_user_policy(user_id).await?;
        policy.insert("IsDisabled".into(), Value::Bool(disabled));
        let path = format!("/Users/{}/Policy", urlencoding::encode(user_id.trim()));
        self.post_json(&path, Some(&Value::Object(policy))).await
    }

    /// Update library visibility policy (`EnableAllFolders` / `EnabledFolders`) safely.
    pub async fn set_user_library_policy(
        &self,
        user_id: &str,
        enable_all_folders: bool,
        enabled_folder_ids: &[String],
    ) -> Result<()> {
        let mut policy = self.fetch_user_policy(user_id).await?;
        policy.insert("EnableAllFolders".into(), Value::Bool(enable_all_folders));
        if enable_all_folders {
            policy.insert("EnabledFolders".into(), Value::Array(Vec::new()));
        } else {
            let clean: Vec<Value> = enabled_folder_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_owned()))
                .collect();
            policy.insert("EnabledFolders".into(), Value::Array(clean));
        }
        let path = format!("/Users/{}/Policy", urlencoding::encode(user_id.trim()));
        self.post_json(&path, Some(&Value::Object(policy))).await
    }

    /// Rollback-only Emby user deletion used EXCLUSIVELY when `plan_new` provisioning fails
    /// mid-flight after `POST /Users/New` succeeded.
    /// NEVER call this for admin user deletion (see P0-01 local-only deletion invariant).
    pub(crate) async fn delete_user_for_provisioning_rollback(&self, user_id: &str) -> Result<()> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Ok(());
        }
        let path = format!("/Users/{}", urlencoding::encode(uid));
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::DELETE,
                &path,
                None,
                None,
                "emby rollback delete",
            )
            .await?;
        if resp.status().is_success() || resp.status().as_u16() == 404 {
            return Ok(());
        }
        Err(HexError::Upstream {
            code: resp.status().as_u16() as i64,
            message: format!("emby rollback delete HTTP {}", resp.status()),
        })
    }

    pub async fn list_sessions(&self) -> Result<Vec<EmbyRawSession>> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                "/Sessions",
                None,
                None,
                "emby GET /Sessions",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET /Sessions HTTP {}", resp.status()),
            });
        }
        let raw: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby sessions decode failed: {e}")))?;
        let mut out = Vec::with_capacity(raw.len());
        for s in raw {
            let now_playing = s.get("NowPlayingItem").filter(|v| v.is_object());
            let item_name = now_playing
                .and_then(|item| item.get("Name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let series_name = now_playing
                .and_then(|item| item.get("SeriesName"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let season = now_playing
                .and_then(|item| item.get("ParentIndexNumber"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let episode = now_playing
                .and_then(|item| item.get("IndexNumber"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let display_media = if !series_name.is_empty() && (season > 0 || episode > 0) {
                format!("{series_name} S{season:02}E{episode:02}")
            } else {
                item_name
            };
            let play_method = s
                .pointer("/PlayState/PlayMethod")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let item_type = now_playing
                .and_then(|item| item.get("Type"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let series_id = now_playing
                .and_then(|item| item.get("SeriesId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let primary_image_tag = now_playing
                .map(extract_primary_image_tag)
                .unwrap_or_default();
            out.push(EmbyRawSession {
                id: s
                    .get("Id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                user_id: s
                    .get("UserId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                user_name: s
                    .get("UserName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                client: s
                    .get("Client")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                device_name: s
                    .get("DeviceName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                remote_end_point: s
                    .get("RemoteEndPoint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                now_playing_item_id: now_playing
                    .and_then(|item| item.get("Id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                now_playing_item_name: display_media,
                now_playing_series_name: series_name,
                now_playing_season: season,
                now_playing_episode: episode,
                now_playing_path: now_playing
                    .and_then(|item| item.get("Path"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                position_ticks: s
                    .pointer("/PlayState/PositionTicks")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0),
                runtime_ticks: now_playing
                    .and_then(|item| item.get("RunTimeTicks"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0),
                has_now_playing: now_playing.is_some(),
                play_method,
                now_playing_item_type: item_type,
                now_playing_series_id: series_id,
                now_playing_primary_image_tag: primary_image_tag,
            });
        }
        Ok(out)
    }

    async fn is_session_playing(&self, session_id: &str) -> Result<bool> {
        let sessions = self.list_sessions().await?;
        Ok(sessions
            .into_iter()
            .any(|s| s.id == session_id && s.has_now_playing))
    }

    /// 4-step verified Emby session stop matching Go `emby.Client.StopSession`:
    /// 1. `POST /Sessions/{id}/Playing/Stop`
    /// 2. `POST /Sessions/{id}/Command/Stop`
    /// 3. `POST /Sessions/{id}/Command` `{"Name":"Stop"}`
    /// 4. `POST /Sessions/{id}/Logout`
    ///
    /// After each successful request, polls `/Sessions` to verify playback actually ceased.
    pub async fn stop_session_verified(&self, session_id: &str) -> Result<StopSessionResult> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err(HexError::InvalidInput("session_id is required".into()));
        }
        let escaped = urlencoding::encode(sid);
        let endpoints: [(String, Option<Value>); 4] = [
            (format!("/Sessions/{escaped}/Playing/Stop"), None),
            (format!("/Sessions/{escaped}/Command/Stop"), None),
            (
                format!("/Sessions/{escaped}/Command"),
                Some(json!({ "Name": "Stop" })),
            ),
            (format!("/Sessions/{escaped}/Logout"), None),
        ];

        let mut result = StopSessionResult::default();
        for (path, payload) in endpoints {
            let method_label = path.trim_start_matches('/').to_owned();
            match self.post_json(&path, payload.as_ref()).await {
                Err(e) => {
                    result.attempts.push(StopSessionAttempt {
                        method: method_label,
                        ok: false,
                        status: String::new(),
                        error: e.to_string(),
                    });
                    continue;
                }
                Ok(()) => {
                    result.attempts.push(StopSessionAttempt {
                        method: method_label,
                        ok: true,
                        status: "200".into(),
                        error: String::new(),
                    });
                    result.ok = true;
                }
            }

            if !self.stop_verify_delay.is_zero() {
                tokio::time::sleep(self.stop_verify_delay).await;
            }
            match self.is_session_playing(sid).await {
                Ok(active) => {
                    result.verified = true;
                    if !active {
                        result.session_stopped = true;
                        return Ok(result);
                    }
                }
                Err(_) => {
                    result.verified = false;
                    continue;
                }
            }
            if !self.stop_between_delay.is_zero() {
                tokio::time::sleep(self.stop_between_delay).await;
            }
        }

        if let Ok(active) = self.is_session_playing(sid).await {
            result.verified = true;
            result.session_stopped = !active;
            if result.session_stopped {
                result.ok = true;
            }
        }
        Ok(result)
    }

    pub async fn list_series(
        &self,
        min_date_last_saved: Option<&str>,
    ) -> Result<Vec<EmbySeriesItem>> {
        let mut out = Vec::new();
        let mut start_index = 0usize;
        let limit = 500usize;
        loop {
            let mut path = format!(
                "/Items?Recursive=true&IncludeItemTypes=Series&Fields=ProviderIds&StartIndex={start_index}&Limit={limit}"
            );
            if let Some(since) = min_date_last_saved.filter(|s| !s.trim().is_empty()) {
                path.push_str("&MinDateLastSaved=");
                path.push_str(&urlencoding::encode(since));
            }
            let resp = self
                .send_long_with_emby_fallback(
                    reqwest::Method::GET,
                    &path,
                    None,
                    None,
                    "emby list series",
                )
                .await?;
            if !resp.status().is_success() {
                return Err(HexError::Upstream {
                    code: resp.status().as_u16() as i64,
                    message: format!("emby list series HTTP {}", resp.status()),
                });
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| HexError::Parse(format!("emby list series decode failed: {e}")))?;
            let items = body
                .get("Items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let batch_len = items.len();
            for it in items {
                let id = it
                    .get("Id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if id.is_empty() {
                    continue;
                }
                out.push(EmbySeriesItem {
                    id,
                    name: it
                        .get("Name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    provider_ids: extract_provider_ids(&it),
                    primary_image_tag: extract_primary_image_tag(&it),
                });
            }
            let total = body
                .get("TotalRecordCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            start_index += batch_len;
            if batch_len < limit || (total > 0 && start_index >= total) {
                break;
            }
        }
        Ok(out)
    }

    pub async fn list_episodes_for_shadow(
        &self,
        min_date_last_saved: Option<&str>,
        series_id: Option<&str>,
    ) -> Result<Vec<EmbyEpisodeItem>> {
        let mut out = Vec::new();
        let mut start_index = 0usize;
        let limit = 500usize;
        loop {
            let mut path = format!(
                "/Items?Recursive=true&IncludeItemTypes=Episode&Fields=ProviderIds,Path,DateCreated,DateLastSaved&StartIndex={start_index}&Limit={limit}"
            );
            if let Some(since) = min_date_last_saved.filter(|s| !s.trim().is_empty()) {
                path.push_str("&MinDateLastSaved=");
                path.push_str(&urlencoding::encode(since));
            }
            if let Some(sid) = series_id.filter(|s| !s.trim().is_empty()) {
                path.push_str("&ParentId=");
                path.push_str(&urlencoding::encode(sid));
            }
            let resp = self
                .send_long_with_emby_fallback(
                    reqwest::Method::GET,
                    &path,
                    None,
                    None,
                    "emby list episodes",
                )
                .await?;
            if !resp.status().is_success() {
                return Err(HexError::Upstream {
                    code: resp.status().as_u16() as i64,
                    message: format!("emby list episodes HTTP {}", resp.status()),
                });
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| HexError::Parse(format!("emby list episodes decode failed: {e}")))?;
            let items = body
                .get("Items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let batch_len = items.len();
            for it in items {
                let id = it
                    .get("Id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if id.is_empty() {
                    continue;
                }
                out.push(EmbyEpisodeItem {
                    id,
                    name: it
                        .get("Name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    series_id: it
                        .get("SeriesId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    series_name: it
                        .get("SeriesName")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    parent_index_number: it
                        .get("ParentIndexNumber")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    index_number: it.get("IndexNumber").and_then(Value::as_i64).unwrap_or(0),
                    index_number_end: it
                        .get("IndexNumberEnd")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    path: it
                        .get("Path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    provider_ids: extract_provider_ids(&it),
                    date_created: it
                        .get("DateCreated")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    date_last_saved: it
                        .get("DateLastSaved")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    primary_image_tag: extract_primary_image_tag(&it),
                });
            }
            let total = body
                .get("TotalRecordCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            start_index += batch_len;
            if batch_len < limit || (total > 0 && start_index >= total) {
                break;
            }
        }
        Ok(out)
    }

    pub async fn fetch_items_provider_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, HashMap<String, String>>> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(100) {
            let joined = chunk
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            if joined.is_empty() {
                continue;
            }
            let path = format!(
                "/Items?Ids={}&Fields=ProviderIds",
                urlencoding::encode(&joined)
            );
            let resp = self
                .send_long_with_emby_fallback(
                    reqwest::Method::GET,
                    &path,
                    None,
                    None,
                    "emby fetch ProviderIds",
                )
                .await?;
            if !resp.status().is_success() {
                return Err(HexError::Upstream {
                    code: resp.status().as_u16() as i64,
                    message: format!("emby fetch ProviderIds HTTP {}", resp.status()),
                });
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| HexError::Parse(format!("emby ProviderIds decode failed: {e}")))?;
            if let Some(items) = body.get("Items").and_then(Value::as_array) {
                for it in items {
                    if let Some(id) = it
                        .get("Id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.insert(id.to_owned(), extract_provider_ids(it));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Fetch item metadata for MediaSegments resolution. For Episodes, prefers parent Series
    /// IMDb/TMDB/TVDB ProviderIds over episode-level IDs (matching Go `ItemDetailMetadata`).
    pub async fn item_detail_metadata(&self, item_id: &str) -> Result<Option<EmbyItemDetailMeta>> {
        let id = item_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let path = format!(
            "/Items?Ids={}&Fields=ProviderIds,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,RunTimeTicks",
            urlencoding::encode(id)
        );
        let resp = self
            .send_with_emby_fallback(reqwest::Method::GET, &path, None, None, "emby item detail")
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby item detail HTTP {}", resp.status()),
            });
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby item detail decode failed: {e}")))?;
        let Some(it) = body
            .get("Items")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(None);
        };
        let pids = extract_provider_ids(it);
        let mut meta = EmbyItemDetailMeta {
            id: it
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .trim()
                .to_owned(),
            item_type: it
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            name: it
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            series_id: it
                .get("SeriesId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            series_name: it
                .get("SeriesName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            season_number: it
                .get("ParentIndexNumber")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            episode_number: it.get("IndexNumber").and_then(Value::as_i64).unwrap_or(0),
            imdb_id: provider_id_ignore_case(&pids, "Imdb"),
            tmdb_id: parse_i64_safe(&provider_id_ignore_case(&pids, "Tmdb")),
            tvdb_id: parse_i64_safe(&provider_id_ignore_case(&pids, "Tvdb")),
            run_time_ms: it.get("RunTimeTicks").and_then(Value::as_i64).unwrap_or(0) / 10_000,
            primary_image_tag: extract_primary_image_tag(it),
        };
        if meta.item_type.eq_ignore_ascii_case("Episode")
            && !meta.series_id.is_empty()
            && let Ok(parent_map) = self
                .fetch_items_provider_ids(std::slice::from_ref(&meta.series_id))
                .await
            && let Some(parent_pids) = parent_map.get(&meta.series_id)
        {
            let imdb = provider_id_ignore_case(parent_pids, "Imdb");
            if !imdb.is_empty() {
                meta.imdb_id = imdb;
            }
            let tmdb = parse_i64_safe(&provider_id_ignore_case(parent_pids, "Tmdb"));
            if tmdb > 0 {
                meta.tmdb_id = tmdb;
            }
            let tvdb = parse_i64_safe(&provider_id_ignore_case(parent_pids, "Tvdb"));
            if tvdb > 0 {
                meta.tvdb_id = tvdb;
            }
        }
        Ok(Some(meta))
    }

    // -------------------------------------------------------------------------
    // Go Parity Helper Methods (MediaFolders, ItemDetail, Delete, Refresh, User, Policy, ServerInfo)
    // -------------------------------------------------------------------------

    /// Fetch media libraries via `/Library/VirtualFolders`, falling back to `/Library/MediaFolders`
    /// when virtual folders fail, are empty, or lack location paths (matching Go `Client.MediaFolders`).
    pub async fn get_media_folders(&self) -> Result<Vec<EmbyMediaFolder>> {
        let vf_res = self.fetch_virtual_folders().await;
        if let Ok(ref vfolders) = vf_res
            && !vfolders.is_empty()
            && vfolders
                .iter()
                .any(|f| !f.path.is_empty() || !f.paths.is_empty())
        {
            return Ok(vfolders.clone());
        }

        let mf_res = self.fetch_media_folders_legacy().await;
        match (vf_res, mf_res) {
            (Ok(vfolders), Ok(mfolders)) => {
                if !mfolders.is_empty()
                    && (vfolders.is_empty()
                        || mfolders
                            .iter()
                            .any(|f| !f.path.is_empty() || !f.paths.is_empty()))
                {
                    Ok(mfolders)
                } else {
                    Ok(vfolders)
                }
            }
            (Err(_), Ok(mfolders)) => Ok(mfolders),
            (Ok(vfolders), Err(_)) => Ok(vfolders),
            (Err(_), Err(merr)) => Err(merr),
        }
    }

    async fn fetch_virtual_folders(&self) -> Result<Vec<EmbyMediaFolder>> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                "/Library/VirtualFolders",
                None,
                None,
                "emby GET /Library/VirtualFolders",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET /Library/VirtualFolders HTTP {}", resp.status()),
            });
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby virtual folders decode failed: {e}")))?;
        let arr = body
            .as_array()
            .or_else(|| body.get("Items").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();
        Ok(arr.iter().map(parse_media_folder_value).collect())
    }

    async fn fetch_media_folders_legacy(&self) -> Result<Vec<EmbyMediaFolder>> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                "/Library/MediaFolders",
                None,
                None,
                "emby GET /Library/MediaFolders",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET /Library/MediaFolders HTTP {}", resp.status()),
            });
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby media folders decode failed: {e}")))?;
        let arr = body
            .get("Items")
            .and_then(Value::as_array)
            .or_else(|| body.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr.iter().map(parse_media_folder_value).collect())
    }

    /// Heavy paginated `/Items` query using the 60s `long_http` client for full library/shadow syncs.
    pub async fn get_items_paged(
        &self,
        include_item_types: &str,
        parent_id: Option<&str>,
        fields: &str,
        start_index: usize,
        limit: usize,
        min_date_last_saved: Option<&str>,
    ) -> Result<(Vec<Value>, usize)> {
        let mut path = format!(
            "/Items?Recursive=true&StartIndex={start_index}&Limit={}",
            limit.max(1)
        );
        if !include_item_types.trim().is_empty() {
            path.push_str("&IncludeItemTypes=");
            path.push_str(&urlencoding::encode(include_item_types.trim()));
        }
        if !fields.trim().is_empty() {
            path.push_str("&Fields=");
            path.push_str(&urlencoding::encode(fields.trim()));
        }
        if let Some(pid) = parent_id.map(str::trim).filter(|s| !s.is_empty()) {
            path.push_str("&ParentId=");
            path.push_str(&urlencoding::encode(pid));
        }
        if let Some(since) = min_date_last_saved.map(str::trim).filter(|s| !s.is_empty()) {
            path.push_str("&MinDateLastSaved=");
            path.push_str(&urlencoding::encode(since));
        }

        let resp = self
            .send_long_with_emby_fallback(
                reqwest::Method::GET,
                &path,
                None,
                None,
                "emby paged /Items",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby paged /Items HTTP {}", resp.status()),
            });
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby paged items decode failed: {e}")))?;
        let items = body
            .get("Items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = body
            .get("TotalRecordCount")
            .and_then(Value::as_u64)
            .unwrap_or(items.len() as u64) as usize;
        Ok((items, total))
    }

    /// Fetch rich `EmbyItemDetail` for a single Emby/Jellyfin item by ID.
    pub async fn get_item_detail(&self, item_id: &str) -> Result<Option<EmbyItemDetail>> {
        let id = item_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let path = format!(
            "/Items?Ids={}&Fields=ProviderIds,Path,DateCreated,SeriesId,SeriesName,SeasonId,ParentIndexNumber,IndexNumber,RunTimeTicks",
            urlencoding::encode(id)
        );
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                &path,
                None,
                None,
                "emby GET item detail",
            )
            .await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET item detail HTTP {}", resp.status()),
            });
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby item detail decode failed: {e}")))?;
        let Some(it) = body
            .get("Items")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(None);
        };
        Ok(Some(EmbyItemDetail {
            id: it
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .trim()
                .to_owned(),
            name: it
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            item_type: it
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            path: it
                .get("Path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            date_created: it
                .get("DateCreated")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            series_id: it
                .get("SeriesId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            series_name: it
                .get("SeriesName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            season_id: it
                .get("SeasonId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            parent_index_number: it
                .get("ParentIndexNumber")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            index_number: it.get("IndexNumber").and_then(Value::as_i64).unwrap_or(0),
            provider_ids: extract_provider_ids(it),
            primary_image_tag: extract_primary_image_tag(it),
            run_time_ticks: it.get("RunTimeTicks").and_then(Value::as_i64).unwrap_or(0),
        }))
    }

    /// Delete an Emby/Jellyfin media item (`DELETE /Items/{item_id}`).
    pub async fn delete_item(&self, item_id: &str) -> Result<()> {
        let id = item_id.trim();
        if id.is_empty() {
            return Err(HexError::InvalidInput("item_id is required".into()));
        }
        let path = format!("/Items/{}", urlencoding::encode(id));
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::DELETE,
                &path,
                None,
                None,
                "emby DELETE /Items/{id}",
            )
            .await?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(HexError::Upstream {
            code: resp.status().as_u16() as i64,
            message: format!("emby DELETE item HTTP {}", resp.status()),
        })
    }

    /// Trigger a full library refresh (`POST /Library/Refresh`).
    pub async fn refresh_library(&self) -> Result<()> {
        let resp = self
            .send_long_with_emby_fallback(
                reqwest::Method::POST,
                "/Library/Refresh",
                None,
                None,
                "emby POST /Library/Refresh",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby POST /Library/Refresh HTTP {}", resp.status()),
            });
        }
        Ok(())
    }

    /// Fetch a remote Emby/Jellyfin user by ID (`GET /Users/{user_id}`), returning `Ok(None)` on 404.
    pub async fn get_user_by_id(&self, user_id: &str) -> Result<Option<EmbyRemoteUser>> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Ok(None);
        }
        let path = format!("/Users/{}", urlencoding::encode(uid));
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                &path,
                None,
                None,
                "emby GET /Users/{id}",
            )
            .await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET user HTTP {}", resp.status()),
            });
        }
        let u: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("emby user decode failed: {e}")))?;
        let policy = u.get("Policy").cloned().unwrap_or(Value::Null);
        Ok(Some(EmbyRemoteUser {
            id: u
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or(uid)
                .trim()
                .to_owned(),
            name: u
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            is_disabled: policy
                .get("IsDisabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_administrator: policy
                .get("IsAdministrator")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            primary_image_tag: extract_primary_image_tag(&u),
            last_activity_date: u
                .get("LastActivityDate")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            policy,
        }))
    }

    /// Replace a user's full policy JSON (`POST /Users/{user_id}/Policy`).
    pub async fn set_user_policy(&self, user_id: &str, policy: &Value) -> Result<()> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("user_id is required".into()));
        }
        let path = format!("/Users/{}/Policy", urlencoding::encode(uid));
        self.post_json(&path, Some(policy)).await
    }

    /// Fetch server metadata JSON (`GET /System/Info`).
    pub async fn get_server_info(&self) -> Result<Value> {
        let resp = self
            .send_with_emby_fallback(
                reqwest::Method::GET,
                "/System/Info",
                None,
                None,
                "emby GET /System/Info",
            )
            .await?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("emby GET /System/Info HTTP {}", resp.status()),
            });
        }
        resp.json()
            .await
            .map_err(|e| HexError::Parse(format!("emby /System/Info decode failed: {e}")))
    }
}

fn parse_media_folder_value(item: &Value) -> EmbyMediaFolder {
    let id = ["ItemId", "Id", "Guid"]
        .iter()
        .find_map(|k| {
            item.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_owned();
    let name = item
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let collection_type = item
        .get("CollectionType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut push_path = |raw: &str| {
        let t = raw.trim();
        if !t.is_empty() && seen.insert(t.to_owned()) {
            paths.push(t.to_owned());
        }
    };
    if let Some(locs) = item.get("Locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(s) = loc.as_str() {
                push_path(s);
            }
        }
    }
    if let Some(pinfos) = item
        .pointer("/LibraryOptions/PathInfos")
        .and_then(Value::as_array)
    {
        for pi in pinfos {
            if let Some(s) = pi.get("Path").and_then(Value::as_str) {
                push_path(s);
            }
        }
    }
    if let Some(p) = item.get("Path").and_then(Value::as_str) {
        push_path(p);
    }
    let path = paths.first().cloned().unwrap_or_default();
    EmbyMediaFolder {
        id,
        name,
        collection_type,
        path,
        paths,
        primary_image_tag: extract_primary_image_tag(item),
    }
}

pub fn join_emby_endpoint(base_url: &str, path: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let mut clean = path.trim();
    if base.to_ascii_lowercase().ends_with("/emby") {
        if let Some(rest) = clean
            .strip_prefix("/emby/")
            .or_else(|| clean.strip_prefix("/EMBY/"))
        {
            return format!("{base}/{rest}");
        }
        if clean.eq_ignore_ascii_case("/emby") {
            return base.to_owned();
        }
    }
    if clean.starts_with('/') {
        format!("{base}{clean}")
    } else {
        clean = clean.trim_start_matches('/');
        format!("{base}/{clean}")
    }
}

pub fn extract_primary_image_tag(val: &Value) -> String {
    val.get("PrimaryImageTag")
        .and_then(Value::as_str)
        .or_else(|| val.pointer("/ImageTags/Primary").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_owned()
}

pub fn extract_provider_ids(item: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(obj) = item.get("ProviderIds").and_then(Value::as_object) {
        for (k, v) in obj {
            let val = match v {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            if !val.is_empty() {
                map.insert(k.clone(), val);
            }
        }
    }
    map
}

pub fn provider_id_ignore_case(map: &HashMap<String, String>, key: &str) -> String {
    for (k, v) in map {
        if k.trim().eq_ignore_ascii_case(key) {
            return v.trim().to_owned();
        }
    }
    String::new()
}

pub fn parse_i64_safe(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    s.parse::<i64>().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d6_p0_3_utf8_safe_base_and_path_endpoint_building() {
        let client_prefixed =
            EmbyHttpClient::new("http://localhost/影音", "key").with_emby_prefix(true);
        assert_eq!(
            client_prefixed.base_without_emby_suffix(),
            "http://localhost/影音"
        );
        assert_eq!(
            client_prefixed.endpoint("/测试"),
            "http://localhost/影音/emby/测试"
        );
        assert_eq!(
            client_prefixed.endpoint("/Emby/测试"),
            "http://localhost/影音/emby/测试"
        );

        let client_root =
            EmbyHttpClient::new("http://localhost/影音", "key").with_emby_prefix(false);
        assert_eq!(client_root.endpoint("/测试"), "http://localhost/影音/测试");
        assert_eq!(
            client_root.endpoint("/emby/测试"),
            "http://localhost/影音/测试"
        );

        let client_with_suffix =
            EmbyHttpClient::new("http://localhost/影音/Emby", "key").with_emby_prefix(false);
        assert_eq!(
            client_with_suffix.base_without_emby_suffix(),
            "http://localhost/影音"
        );
        assert_eq!(
            client_with_suffix.endpoint("/测试"),
            "http://localhost/影音/测试"
        );

        // Unset prefix mode delegates to join_emby_endpoint without panicking on UTF-8
        let client_auto = EmbyHttpClient::new("http://localhost/影音", "key");
        assert_eq!(client_auto.endpoint("/测试"), "http://localhost/影音/测试");
    }
}
