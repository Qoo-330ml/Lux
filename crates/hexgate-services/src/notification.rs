//! Multi-channel notification dispatcher (Telegram, Bark POST JSON, ServerChan³ `ft07.com`,
//! DingTalk, WeCom Webhook, WeChat Work Self-Built App API + XML AES-256-CBC callback decrypt,
//! Custom Template Webhook), `ArrivalCoalescer` (5s/15s batching), `Notification.Events` filter,
//! mandatory share-secret redaction, and bounded + SQLite-persistent anomaly throttle.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use aes::Aes256;
use base64::Engine as _;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use chrono::Utc;
use dashmap::DashMap;
use hexgate_core::config::{
    BarkNotificationConfig, GoNotificationConfig, ServerChanNotificationConfig,
    WeChatWorkAppNotificationConfig, WebhookNotificationConfig,
};
use hexgate_core::hexlog::redact_sensitive_share_secrets;
use hexgate_core::{HexError, HostNotificationBridge, HostNotificationEvent, Result};
use hexgate_db::{AnomalyThrottleDecision, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha1::{Digest as _, Sha1};

type Aes256CbcDec = cbc::Decryptor<Aes256>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

const MAX_THROTTLE_ENTRIES: usize = 4096;
const WECOM_PKCS7_BLOCK_SIZE: usize = 32;
const DEFAULT_WECOM_API_BASE: &str = "https://qyapi.weixin.qq.com";
const DEFAULT_WECOM_NEWS_URL: &str = "https://work.weixin.qq.com";
const WECOM_NEWS_TITLE_MAX_BYTES: usize = 128;
const WECOM_NEWS_DESC_MAX_BYTES: usize = 512;
const DEFAULT_COALESCE_QUIET: Duration = Duration::from_secs(5);
const DEFAULT_COALESCE_MAX_WAIT: Duration = Duration::from_secs(15);
pub const COALESCE_MAX_BATCH_FILES: usize = 200;
pub const COALESCE_MAX_BATCH_TITLES: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationChannel {
    Telegram { bot_token: String, chat_id: String },
    Bark { endpoint: String },
    ServerChan { send_key: String },
    DingTalk { webhook_url: String },
    WeCom { webhook_url: String },
    Webhook { url: String, secret: Option<String> },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotificationMessage {
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub throttle_key: Option<String>,
    #[serde(default)]
    pub throttle_secs: u64,
}

/// Rich Go-parity notification payload supporting image, icon, and deep-link card rendering.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RichNotificationMessage {
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "body")]
    pub content: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub link: String,
}

/// Structured rich card notification payload for `NotificationService::send_rich_notification`.
/// Supports WeCom `news` 图文 card format (with optional cover image), Telegram photo/caption or
/// HTML link, Bark `icon`/`url`, and Webhook JSON with `image_url`/`detail_url`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RichNotificationPayload {
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "body")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    #[serde(default)]
    pub markdown: bool,
}

impl RichNotificationPayload {
    pub fn new(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn with_image_url(mut self, url: impl Into<String>) -> Self {
        let u = url.into().trim().to_owned();
        self.image_url = (!u.is_empty()).then_some(u);
        self
    }

    pub fn with_detail_url(mut self, url: impl Into<String>) -> Self {
        let u = url.into().trim().to_owned();
        self.detail_url = (!u.is_empty()).then_some(u);
        self
    }

    pub fn with_event_type(mut self, event: impl Into<String>) -> Self {
        let e = event.into().trim().to_owned();
        self.event_type = (!e.is_empty()).then_some(e);
        self
    }

    pub fn with_markdown(mut self, markdown: bool) -> Self {
        self.markdown = markdown;
        self
    }
}

impl From<&RichNotificationPayload> for RichNotificationMessage {
    fn from(p: &RichNotificationPayload) -> Self {
        Self {
            title: p.title.clone(),
            content: p.content.clone(),
            image: p.image_url.clone().unwrap_or_default(),
            icon: p.image_url.clone().unwrap_or_default(),
            link: p.detail_url.clone().unwrap_or_default(),
        }
    }
}

/// Request payload for `POST /api/notification/test` supporting both `content` and legacy `body`,
/// plus optional `image`, `icon`, and `link`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestNotificationRequest {
    #[serde(default)]
    pub title: String,
    #[serde(default, alias = "body")]
    pub content: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub link: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestNotificationResult {
    pub sent: usize,
    pub message: String,
}

impl From<&NotificationMessage> for RichNotificationMessage {
    fn from(m: &NotificationMessage) -> Self {
        Self {
            title: m.title.clone(),
            content: m.body.clone(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeChatWorkArticle {
    pub title: String,
    pub description: String,
    pub url: String,
    pub picurl: String,
}

#[derive(Clone)]
struct CachedWeComToken {
    token: String,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct NotificationService {
    http: Arc<RwLock<reqwest::Client>>,
    proxy_url: Arc<RwLock<String>>,
    throttle: Arc<DashMap<String, Instant>>,
    wecom_tokens: Arc<DashMap<String, CachedWeComToken>>,
    store: Arc<RwLock<Option<Store>>>,
    channels: Arc<RwLock<Vec<NotificationChannel>>>,
    go_config: Arc<RwLock<Option<GoNotificationConfig>>>,
    host_notifications: Arc<RwLock<Option<Arc<dyn HostNotificationBridge>>>>,
    serverchan_host_override: Arc<RwLock<Option<String>>>,
    telegram_api_base_override: Arc<RwLock<Option<String>>>,
}

fn redact_url_for_error(url: &str) -> String {
    let trimmed = url.trim();
    if let Ok(parsed) = reqwest::Url::parse(trimmed)
        && let Some(host) = parsed.host_str()
    {
        return match parsed.port() {
            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
            None => format!("{}://{host}", parsed.scheme()),
        };
    }
    "<redacted-url>".to_owned()
}

fn build_notification_http_client(proxy: &str) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(15));
    let trimmed = proxy.trim();
    if !trimmed.is_empty() {
        let p = reqwest::Proxy::all(trimmed).map_err(|e| {
            HexError::Config(format!(
                "invalid notification proxy '{}': {}",
                redact_url_for_error(trimmed),
                e.without_url()
            ))
        })?;
        builder = builder.proxy(p);
    }
    builder.build().map_err(|e| {
        HexError::Network(format!(
            "build notification http client failed: {}",
            e.without_url()
        ))
    })
}

impl Default for NotificationService {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationService {
    pub fn new() -> Self {
        let http = build_notification_http_client("").unwrap_or_default();
        Self {
            http: Arc::new(RwLock::new(http)),
            proxy_url: Arc::new(RwLock::new(String::new())),
            throttle: Arc::new(DashMap::new()),
            wecom_tokens: Arc::new(DashMap::new()),
            store: Arc::new(RwLock::new(None)),
            channels: Arc::new(RwLock::new(Vec::new())),
            go_config: Arc::new(RwLock::new(None)),
            host_notifications: Arc::new(RwLock::new(None)),
            serverchan_host_override: Arc::new(RwLock::new(None)),
            telegram_api_base_override: Arc::new(RwLock::new(None)),
        }
    }

    /// Dynamically rebuild the internal HTTP client using `proxy` (e.g. `system.proxy`).
    /// Passing an empty string reverts to a direct (no-proxy) client.
    pub fn set_proxy(&self, proxy: &str) {
        let trimmed = proxy.trim();
        let current = self.proxy_url.read().map(|g| g.clone()).unwrap_or_default();
        if current == trimmed {
            return;
        }
        match build_notification_http_client(trimmed) {
            Ok(client) => {
                if let Ok(mut g) = self.http.write() {
                    *g = client;
                }
                if let Ok(mut p) = self.proxy_url.write() {
                    *p = trimmed.to_owned();
                }
            }
            Err(e) => {
                tracing::warn!(
                    proxy = %redact_url_for_error(trimmed),
                    error = %e,
                    "failed to rebuild notification HTTP client with proxy; keeping existing client"
                );
            }
        }
    }

    pub fn with_proxy(self, proxy: &str) -> Self {
        self.set_proxy(proxy);
        self
    }

    pub fn proxy_url(&self) -> String {
        self.proxy_url.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn http_client(&self) -> reqwest::Client {
        self.http
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| reqwest::Client::new())
    }

    pub fn with_store(self, store: Store) -> Self {
        if let Ok(mut g) = self.store.write() {
            *g = Some(store);
        }
        self
    }

    pub fn with_channels(self, channels: Vec<NotificationChannel>) -> Self {
        self.set_channels(channels);
        self
    }

    pub fn set_channels(&self, channels: Vec<NotificationChannel>) {
        if let Ok(mut g) = self.channels.write() {
            *g = channels;
        }
    }

    pub fn with_go_config(self, cfg: GoNotificationConfig) -> Self {
        self.set_go_config(cfg);
        self
    }

    pub fn set_go_config(&self, cfg: GoNotificationConfig) {
        if let Ok(mut g) = self.go_config.write() {
            *g = Some(cfg);
        }
    }

    pub fn set_host_notifications(&self, bridge: Option<Arc<dyn HostNotificationBridge>>) {
        if let Ok(mut g) = self.host_notifications.write() {
            *g = bridge;
        }
    }

    pub fn host_notifications(&self) -> Option<Arc<dyn HostNotificationBridge>> {
        self.host_notifications.read().ok().and_then(|g| g.clone())
    }

    /// Dispatches a notification through the host bridge (Lux unified plugin notifiers) when
    /// running embedded. Returns `None` in standalone mode so callers fall back to legacy channels.
    pub async fn send_host_notification(
        &self,
        event_name: Option<&str>,
        msg: &RichNotificationMessage,
        dedupe_key: Option<String>,
    ) -> Option<Result<usize>> {
        let bridge = self.host_notifications()?;
        let mut safe = sanitize_rich_message(msg);
        if safe.title.is_empty() {
            safe.title = "Lux 通知".into();
        }
        if safe.content.is_empty() {
            safe.content = safe.title.clone();
        }
        let image_url = (!safe.image.trim().is_empty()).then(|| safe.image.trim().to_owned());
        let detail_url = (!safe.link.trim().is_empty()).then(|| safe.link.trim().to_owned());
        let event = HostNotificationEvent {
            source_event: event_name.unwrap_or("system").trim().to_owned(),
            title: safe.title,
            content: safe.content,
            image_url,
            detail_url,
            dedupe_key,
        };
        Some(bridge.dispatch_notification(event).await)
    }

    /// Override ServerChan³ base URL (e.g. `http://127.0.0.1:PORT`) for local integration tests.
    pub fn with_serverchan_base_override(self, base: impl Into<String>) -> Self {
        if let Ok(mut g) = self.serverchan_host_override.write() {
            *g = Some(base.into().trim().trim_end_matches('/').to_owned());
        }
        self
    }

    /// Override Telegram Bot API base URL (e.g. `http://127.0.0.1:PORT`) for local integration tests.
    pub fn with_telegram_base_override(self, base: impl Into<String>) -> Self {
        if let Ok(mut g) = self.telegram_api_base_override.write() {
            *g = Some(base.into().trim().trim_end_matches('/').to_owned());
        }
        self
    }

    fn telegram_api_base(&self) -> String {
        self.telegram_api_base_override
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "https://api.telegram.org".to_owned())
    }

    /// Bounded in-memory anomaly suppression check (capped at 4096 keys).
    pub fn should_suppress(&self, key: &str, window_secs: u64) -> bool {
        if key.is_empty() || window_secs == 0 {
            return false;
        }
        let now = Instant::now();
        let window = Duration::from_secs(window_secs);
        if let Some(prev) = self.throttle.get(key)
            && now.saturating_duration_since(*prev) < window
        {
            return true;
        }
        if self.throttle.len() >= MAX_THROTTLE_ENTRIES {
            self.throttle
                .retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(3600));
            if self.throttle.len() >= MAX_THROTTLE_ENTRIES {
                let to_drop: Vec<String> = self
                    .throttle
                    .iter()
                    .take(MAX_THROTTLE_ENTRIES / 4)
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.throttle.remove(&k);
                }
            }
        }
        self.throttle.insert(key.to_owned(), now);
        false
    }

    /// Persistent anomaly throttle backed by Stage 1B `Store::evaluate_log_anomaly_throttle`
    /// (falling back to bounded in-memory throttle when no `Store` is attached).
    pub async fn evaluate_anomaly_throttle(
        &self,
        fingerprint: &str,
        category: &str,
        sample_title: &str,
        cooldown_secs: i64,
    ) -> Result<AnomalyThrottleDecision> {
        let store_opt = self.store.read().ok().and_then(|g| g.clone());
        if let Some(store) = store_opt {
            return store
                .evaluate_log_anomaly_throttle(fingerprint, category, sample_title, cooldown_secs)
                .await;
        }
        let suppressed = self.should_suppress(fingerprint, cooldown_secs.max(1) as u64);
        Ok(AnomalyThrottleDecision {
            allow: !suppressed,
            suppressed_before: if suppressed { 1 } else { 0 },
        })
    }

    /// Send via legacy `NotificationChannel`, applying mandatory share-secret redaction across
    /// ALL channels, Bark POST JSON, and ServerChan³ URL resolution.
    pub async fn send(
        &self,
        channel: &NotificationChannel,
        msg: &NotificationMessage,
    ) -> Result<bool> {
        if let Some(key) = msg.throttle_key.as_deref()
            && self.should_suppress(key, msg.throttle_secs.max(60))
        {
            return Ok(false);
        }

        let safe_title = redact_sensitive_share_secrets(msg.title.trim());
        let safe_body = redact_sensitive_share_secrets(msg.body.trim());
        let text = format!("{safe_title}\n{safe_body}");

        match channel {
            NotificationChannel::Telegram { bot_token, chat_id } => {
                let url = format!("{}/bot{bot_token}/sendMessage", self.telegram_api_base());
                self.post_json(&url, &json!({ "chat_id": chat_id, "text": text }))
                    .await?;
            }
            NotificationChannel::Bark { endpoint } => {
                self.post_json(
                    endpoint.trim(),
                    &json!({
                        "title": safe_title,
                        "body": safe_body,
                        "group": "Lux"
                    }),
                )
                .await?;
            }
            NotificationChannel::ServerChan { send_key } => {
                let url = self.resolve_legacy_serverchan_url(send_key);
                self.post_json(&url, &json!({ "title": safe_title, "desp": safe_body }))
                    .await?;
            }
            NotificationChannel::DingTalk { webhook_url } => {
                self.post_json(
                    webhook_url,
                    &json!({ "msgtype": "text", "text": { "content": text } }),
                )
                .await?;
            }
            NotificationChannel::WeCom { webhook_url } => {
                let article = build_wecom_news_article(&safe_title, &safe_body, None, None);
                self.post_json(
                    webhook_url,
                    &json!({
                        "msgtype": "news",
                        "news": { "articles": [article] }
                    }),
                )
                .await?;
            }
            NotificationChannel::Webhook { url, secret } => {
                let safe_msg = NotificationMessage {
                    title: safe_title,
                    body: safe_body,
                    throttle_key: msg.throttle_key.clone(),
                    throttle_secs: msg.throttle_secs,
                };
                let mut req = self.http_client().post(url).json(&safe_msg);
                if let Some(s) = secret.as_deref().filter(|s| !s.is_empty()) {
                    req = req.header("X-Hexgate-Secret", s);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| HexError::Network(e.without_url().to_string()))?;
                if !resp.status().is_success() {
                    return Err(HexError::Upstream {
                        code: resp.status().as_u16() as i64,
                        message: "webhook notification failed".into(),
                    });
                }
            }
        }
        Ok(true)
    }

    /// Send a rich card notification to a specific [`NotificationChannel`]:
    /// - **WeCom**: always sends `news` 图文 card (attaching `picurl` when `image_url` is set).
    /// - **Telegram**: sends `sendPhoto` with caption when `image_url` is set, else `sendMessage`
    ///   with HTML title/content and `<a href="...">` detail link.
    /// - **Bark**: includes `icon`/`image` and `url` fields.
    /// - **Webhook**: sends rich JSON including `image_url`, `detail_url`, `event_type`, `markdown`.
    /// - **DingTalk / ServerChan**: renders Markdown image & link blocks.
    pub async fn send_rich_to_channel(
        &self,
        channel: &NotificationChannel,
        payload: &RichNotificationPayload,
    ) -> Result<bool> {
        let safe_title = redact_sensitive_share_secrets(payload.title.trim());
        let safe_content = redact_sensitive_share_secrets(payload.content.trim());
        let image_url = payload
            .image_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let detail_url = payload
            .detail_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let event_type = payload
            .event_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match channel {
            NotificationChannel::WeCom { webhook_url } => {
                let article =
                    build_wecom_news_article(&safe_title, &safe_content, detail_url, image_url);
                let body = json!({
                    "msgtype": "news",
                    "news": {
                        "articles": [article]
                    }
                });
                self.post_json(webhook_url.trim(), &body).await?;
            }
            NotificationChannel::Telegram { bot_token, chat_id } => {
                let tg_base = self.telegram_api_base();
                let mut html_body = format!(
                    "<b>{}</b>\n{}",
                    html_escape(&safe_title),
                    html_escape(&safe_content)
                );
                if let Some(link) = detail_url {
                    html_body
                        .push_str(&format!("\n<a href=\"{}\">查看详情</a>", html_escape(link)));
                }
                if let Some(img) = image_url {
                    let url = format!("{tg_base}/bot{bot_token}/sendPhoto");
                    let caption: String = html_body.chars().take(1024).collect();
                    self.post_json(
                        &url,
                        &json!({
                            "chat_id": chat_id,
                            "photo": img,
                            "caption": caption,
                            "parse_mode": "HTML",
                        }),
                    )
                    .await?;
                } else {
                    let url = format!("{tg_base}/bot{bot_token}/sendMessage");
                    self.post_json(
                        &url,
                        &json!({
                            "chat_id": chat_id,
                            "text": html_body,
                            "parse_mode": "HTML",
                        }),
                    )
                    .await?;
                }
            }
            NotificationChannel::Bark { endpoint } => {
                let mut body = serde_json::Map::new();
                body.insert("title".into(), json!(safe_title));
                body.insert("body".into(), json!(safe_content));
                body.insert("group".into(), json!("Lux"));
                if let Some(img) = image_url {
                    body.insert("icon".into(), json!(img));
                    body.insert("image".into(), json!(img));
                }
                if let Some(link) = detail_url {
                    body.insert("url".into(), json!(link));
                }
                self.post_json(endpoint.trim(), &serde_json::Value::Object(body))
                    .await?;
            }
            NotificationChannel::ServerChan { send_key } => {
                let url = self.resolve_legacy_serverchan_url(send_key);
                let mut desp = safe_content;
                if let Some(img) = image_url {
                    desp.push_str(&format!("\n\n![]({img})"));
                }
                if let Some(link) = detail_url {
                    desp.push_str(&format!("\n\n[查看详情]({link})"));
                }
                self.post_json(&url, &json!({ "title": safe_title, "desp": desp }))
                    .await?;
            }
            NotificationChannel::DingTalk { webhook_url } => {
                let body = if payload.markdown || image_url.is_some() || detail_url.is_some() {
                    let mut md = format!("### {safe_title}\n\n{safe_content}");
                    if let Some(img) = image_url {
                        md.push_str(&format!("\n\n![cover]({img})"));
                    }
                    if let Some(link) = detail_url {
                        md.push_str(&format!("\n\n[查看详情]({link})"));
                    }
                    json!({
                        "msgtype": "markdown",
                        "markdown": { "title": safe_title, "text": md }
                    })
                } else {
                    json!({
                        "msgtype": "text",
                        "text": { "content": format!("{safe_title}\n{safe_content}") }
                    })
                };
                self.post_json(webhook_url.trim(), &body).await?;
            }
            NotificationChannel::Webhook { url, secret } => {
                let body = json!({
                    "source": "lux",
                    "title": safe_title,
                    "content": safe_content,
                    "body": safe_content,
                    "image_url": image_url.unwrap_or(""),
                    "detail_url": detail_url.unwrap_or(""),
                    "image": image_url.unwrap_or(""),
                    "link": detail_url.unwrap_or(""),
                    "event_type": event_type.unwrap_or(""),
                    "markdown": payload.markdown,
                    "timestamp": Utc::now().to_rfc3339(),
                });
                let mut req = self
                    .http_client()
                    .post(url.trim())
                    .header("User-Agent", "Hexgate")
                    .json(&body);
                if let Some(s) = secret.as_deref().filter(|s| !s.is_empty()) {
                    req = req.header("X-Hexgate-Secret", s);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| HexError::Network(e.without_url().to_string()))?;
                if !resp.status().is_success() {
                    return Err(HexError::Upstream {
                        code: resp.status().as_u16() as i64,
                        message: "rich webhook notification failed".into(),
                    });
                }
            }
        }
        Ok(true)
    }

    /// Dispatch a [`RichNotificationPayload`] across all channels and/or `GoNotificationConfig`
    /// attached to this `NotificationService`.
    pub async fn send_rich_notification(&self, payload: &RichNotificationPayload) -> Result<usize> {
        let rich_msg = RichNotificationMessage::from(payload);
        if let Some(res) = self
            .send_host_notification(payload.event_type.as_deref(), &rich_msg, None)
            .await
        {
            return res;
        }
        let channels = self.channels.read().map(|g| g.clone()).unwrap_or_default();
        let go_cfg = self.go_config.read().ok().and_then(|g| g.clone());

        let mut sent = 0usize;
        let mut errs: Vec<String> = Vec::new();

        for ch in &channels {
            match self.send_rich_to_channel(ch, payload).await {
                Ok(true) => sent += 1,
                Ok(false) => {}
                Err(e) => errs.push(e.to_string()),
            }
        }

        if let Some(ref cfg) = go_cfg
            && cfg.enabled
        {
            match self.send_rich_with_go_config(cfg, payload).await {
                Ok(n) => sent += n,
                Err(e) => errs.push(e.to_string()),
            }
        }

        if !errs.is_empty() && sent == 0 {
            return Err(HexError::Upstream {
                code: 0,
                message: errs.join("; "),
            });
        }
        Ok(sent)
    }

    /// Dispatch a [`RichNotificationPayload`] using an explicit `GoNotificationConfig`.
    pub async fn send_rich_with_go_config(
        &self,
        cfg: &GoNotificationConfig,
        payload: &RichNotificationPayload,
    ) -> Result<usize> {
        let rich_msg = RichNotificationMessage::from(payload);
        self.send_go_config(cfg, payload.event_type.as_deref(), &rich_msg)
            .await
    }

    /// Dispatch a notification using full Go `GoNotificationConfig` with `events` whitelist filter,
    /// mandatory share-secret redaction, Bark POST JSON, ServerChan³ `ft07.com`, custom-template
    /// Webhook, and WeChat Work Self-Built App API.
    pub async fn send_go_config(
        &self,
        cfg: &GoNotificationConfig,
        event_name: Option<&str>,
        msg: &RichNotificationMessage,
    ) -> Result<usize> {
        if !cfg.enabled {
            return Ok(0);
        }
        if let Some(ev) = event_name
            && !is_notification_event_enabled(cfg, ev)
        {
            return Ok(0);
        }

        let mut safe = sanitize_rich_message(msg);
        if safe.title.is_empty() {
            safe.title = "Lux 通知".into();
        }
        if safe.content.is_empty() {
            safe.content = safe.title.clone();
        }

        let typ = cfg.channel_type.trim().to_ascii_lowercase();
        let mut sent = 0usize;
        let mut errs: Vec<String> = Vec::new();

        if typ.is_empty() || typ == "all" || typ == "bark" {
            for b in &cfg.barks {
                if !b.enabled || b.url.trim().is_empty() {
                    continue;
                }
                match self.send_bark_config(b, &safe).await {
                    Ok(()) => sent += 1,
                    Err(e) => errs.push(format!("{}: {e}", label_or(&b.name, "bark"))),
                }
            }
        }
        if typ.is_empty() || typ == "all" || typ == "webhook" {
            for w in &cfg.webhooks {
                if !w.enabled || w.url.trim().is_empty() {
                    continue;
                }
                match self.send_webhook_config(w, &safe).await {
                    Ok(()) => sent += 1,
                    Err(e) => errs.push(format!("{}: {e}", label_or(&w.name, "webhook"))),
                }
            }
        }
        if typ.is_empty() || typ == "all" || typ == "serverchan" {
            for s in &cfg.serverchans {
                if !s.enabled || s.sendkey.trim().is_empty() || s.uid.trim().is_empty() {
                    continue;
                }
                match self.send_serverchan3_config(s, &safe).await {
                    Ok(()) => sent += 1,
                    Err(e) => errs.push(format!("{}: {e}", label_or(&s.name, "serverchan"))),
                }
            }
        }
        if typ.is_empty() || typ == "all" || typ == "wechat_work_app" {
            for wc in &cfg.wechat_work_apps {
                if !wc.enabled
                    || wc.corp_id.trim().is_empty()
                    || wc.secret.trim().is_empty()
                    || wc.agent_id.trim().is_empty()
                {
                    continue;
                }
                let to_user = wechat_work_to_user(&wc.admin_users);
                match self.send_wechat_work_app_to(wc, &to_user, &safe).await {
                    Ok(()) => sent += 1,
                    Err(e) => errs.push(format!("{}: {e}", label_or(&wc.name, "wechat_work_app"))),
                }
            }
        }

        if sent == 0 && errs.is_empty() {
            return Err(HexError::Config(
                "no enabled notification channels configured".into(),
            ));
        }
        if !errs.is_empty() {
            return Err(HexError::Upstream {
                code: 0,
                message: errs.join("; "),
            });
        }
        Ok(sent)
    }

    /// Dispatch a test notification matching Go `testNotification`:
    /// accepts `content` (or compat `body`) and optional `image` URL, fills sensible defaults,
    /// and returns a human-readable `message`.
    pub async fn send_test_notification(
        &self,
        cfg: &GoNotificationConfig,
        req: &TestNotificationRequest,
    ) -> Result<TestNotificationResult> {
        if !cfg.enabled {
            return Err(HexError::InvalidInput("通知未启用".into()));
        }
        let title = if req.title.trim().is_empty() {
            "🔔 Lux 通知测试成功".to_owned()
        } else {
            req.title.trim().to_owned()
        };
        let content = if req.content.trim().is_empty() {
            "当前通知通道配置正常，可正常接收 Lux 入库与系统提醒。".to_owned()
        } else {
            req.content.trim().to_owned()
        };
        let msg = RichNotificationMessage {
            title,
            content,
            image: req.image.trim().to_owned(),
            icon: req.icon.trim().to_owned(),
            link: req.link.trim().to_owned(),
        };
        let sent = self.send_go_config(cfg, None, &msg).await?;
        let message = if sent == 1 {
            "测试通知已发送".to_owned()
        } else {
            format!("测试通知已发送到 {sent} 个通道")
        };
        Ok(TestNotificationResult { sent, message })
    }

    pub async fn send_bark_config(
        &self,
        cfg: &BarkNotificationConfig,
        msg: &RichNotificationMessage,
    ) -> Result<()> {
        let safe = sanitize_rich_message(msg);
        let endpoint = cfg.url.trim();
        if endpoint.is_empty() {
            return Err(HexError::Config("bark url not configured".into()));
        }
        let mut payload = serde_json::Map::new();
        payload.insert("title".into(), json!(safe.title));
        payload.insert("body".into(), json!(safe.content));
        payload.insert("group".into(), json!("Lux"));
        if !safe.image.is_empty() {
            payload.insert("image".into(), json!(safe.image));
        }
        if !safe.icon.is_empty() {
            payload.insert("icon".into(), json!(safe.icon));
        }
        if !safe.link.is_empty() {
            payload.insert("url".into(), json!(safe.link));
        }
        self.post_json(endpoint, &serde_json::Value::Object(payload))
            .await
    }

    pub async fn send_webhook_config(
        &self,
        cfg: &WebhookNotificationConfig,
        msg: &RichNotificationMessage,
    ) -> Result<()> {
        let safe = sanitize_rich_message(msg);
        let endpoint = cfg.url.trim();
        if endpoint.is_empty() {
            return Err(HexError::Config("webhook url not configured".into()));
        }
        let timestamp = Utc::now().to_rfc3339();
        if !cfg.body.trim().is_empty() {
            let raw = render_webhook_body(&cfg.body, &safe, &timestamp)?;
            return self.post_raw_json(endpoint, raw).await;
        }
        let payload = json!({
            "source": "lux",
            "title": safe.title,
            "content": safe.content,
            "body": safe.content,
            "image": safe.image,
            "image_url": safe.image,
            "icon": safe.icon,
            "link": safe.link,
            "detail_url": safe.link,
            "timestamp": timestamp,
        });
        self.post_json(endpoint, &payload).await
    }

    pub async fn send_serverchan3_config(
        &self,
        cfg: &ServerChanNotificationConfig,
        msg: &RichNotificationMessage,
    ) -> Result<()> {
        let safe = sanitize_rich_message(msg);
        let uid = cfg.uid.trim();
        let sendkey = cfg.sendkey.trim();
        if uid.is_empty() || sendkey.is_empty() {
            return Err(HexError::Config(
                "ServerChan3 uid and sendkey are required".into(),
            ));
        }
        let endpoint = self.build_serverchan3_url(uid, sendkey);
        let desp = if !safe.image.is_empty() {
            format!("{}\n\n![]({})", safe.content, safe.image)
        } else {
            safe.content
        };
        let mut payload = serde_json::Map::new();
        payload.insert("title".into(), json!(safe.title));
        payload.insert("desp".into(), json!(desp));
        if !cfg.tags.trim().is_empty() {
            payload.insert("tags".into(), json!(cfg.tags.trim()));
        }
        if !cfg.short.trim().is_empty() {
            payload.insert("short".into(), json!(cfg.short.trim()));
        }
        self.post_json(&endpoint, &serde_json::Value::Object(payload))
            .await
    }

    pub async fn send_wechat_work_app_to(
        &self,
        cfg: &WeChatWorkAppNotificationConfig,
        to_user: &str,
        msg: &RichNotificationMessage,
    ) -> Result<()> {
        let safe = sanitize_rich_message(msg);
        let corp_id = cfg.corp_id.trim();
        let secret = cfg.secret.trim();
        let agent_id_str = cfg.agent_id.trim();
        if corp_id.is_empty() || secret.is_empty() || agent_id_str.is_empty() {
            return Err(HexError::Config(
                "WeChat Work corp_id, secret, and agent_id are required".into(),
            ));
        }
        let agent_id: i64 = agent_id_str
            .parse()
            .map_err(|_| HexError::Config("WeChat Work agent_id must be numeric".into()))?;
        let target_user = if to_user.trim().is_empty() {
            "@all"
        } else {
            to_user.trim()
        };

        let article = build_wecom_news_article(
            &safe.title,
            &safe.content,
            Some(safe.link.as_str()),
            Some(safe.image.as_str()),
        );
        let payload = json!({
            "touser": target_user,
            "msgtype": "news",
            "agentid": agent_id,
            "news": {
                "articles": [article]
            }
        });

        self.post_wechat_work_message_with_retry(cfg, &payload, "send wechat work app message")
            .await
    }

    pub async fn send_wechat_work_app_news(
        &self,
        cfg: &WeChatWorkAppNotificationConfig,
        to_user: &str,
        articles: &[WeChatWorkArticle],
    ) -> Result<()> {
        if articles.is_empty() {
            return Err(HexError::InvalidInput("articles cannot be empty".into()));
        }
        let agent_id: i64 = cfg
            .agent_id
            .trim()
            .parse()
            .map_err(|_| HexError::Config("WeChat Work agent_id must be numeric".into()))?;
        let safe_articles: Vec<serde_json::Value> = articles
            .iter()
            .map(|a| {
                let title = redact_sensitive_share_secrets(a.title.trim());
                let description = redact_sensitive_share_secrets(a.description.trim());
                build_wecom_news_article(&title, &description, Some(&a.url), Some(&a.picurl))
            })
            .collect();
        let target = if to_user.trim().is_empty() {
            "@all"
        } else {
            to_user.trim()
        };
        let payload = json!({
            "touser": target,
            "msgtype": "news",
            "agentid": agent_id,
            "news": { "articles": safe_articles },
        });
        self.post_wechat_work_message_with_retry(cfg, &payload, "send wechat work news")
            .await
    }

    /// Replace a WeChat Work self-built application's custom menu (Go `ReplaceWeChatWorkAppMenu`):
    /// deletes any existing menu (tolerating `errcode == 46003` when no menu exists) and creates
    /// the replacement menu using `self.http_client()` (proxy-aware, gzip-enabled).
    pub async fn replace_wechat_work_app_menu(
        &self,
        app: &WeChatWorkAppNotificationConfig,
        menu_payload: &serde_json::Value,
    ) -> Result<()> {
        let corp_id = app.corp_id.trim();
        let secret = app.secret.trim();
        let agent_id = app.agent_id.trim();
        if corp_id.is_empty() || secret.is_empty() || agent_id.is_empty() {
            return Err(HexError::Config(
                "企业微信应用企业ID、Secret 或 AgentId 未配置".into(),
            ));
        }
        match self
            .replace_wechat_work_app_menu_once(app, agent_id, menu_payload)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if is_wecom_token_invalid_err(&err) => {
                self.invalidate_wechat_work_access_token(app);
                self.replace_wechat_work_app_menu_once(app, agent_id, menu_payload)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn replace_wechat_work_app_menu_once(
        &self,
        app: &WeChatWorkAppNotificationConfig,
        agent_id: &str,
        menu_payload: &serde_json::Value,
    ) -> Result<()> {
        let token = self.get_wechat_work_access_token(app).await?;
        let base = wechat_work_api_base(app);
        let query = format!(
            "access_token={}&agentid={}",
            urlencoding::encode(&token),
            urlencoding::encode(agent_id)
        );

        let del_url = format!("{base}/cgi-bin/menu/delete?{query}");
        let del_resp = self
            .http_client()
            .get(&del_url)
            .header("User-Agent", "Hexgate")
            .send()
            .await
            .map_err(|e| {
                HexError::Network(format!("删除企业微信应用菜单失败: {}", e.without_url()))
            })?;
        let del_status = del_resp.status().as_u16();
        let del_body: serde_json::Value = del_resp
            .json()
            .await
            .unwrap_or_else(|_| json!({ "errcode": 0 }));
        if !(200..300).contains(&del_status) {
            return Err(HexError::Upstream {
                code: del_status as i64,
                message: format!("删除企业微信应用菜单 HTTP {del_status}"),
            });
        }
        let del_code = del_body
            .get("errcode")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        // errcode 46003 = menu data not exist (safe to continue to create)
        if del_code != 0 && del_code != 46003 {
            let errmsg = del_body
                .get("errmsg")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(HexError::Upstream {
                code: del_code,
                message: format!("删除企业微信应用菜单失败 ({del_code}): {errmsg}"),
            });
        }

        let create_url = format!("{base}/cgi-bin/menu/create?{query}");
        self.post_wechat_work_json(&create_url, menu_payload, "创建企业微信应用菜单")
            .await
    }

    fn wechat_work_token_cache_key(cfg: &WeChatWorkAppNotificationConfig) -> String {
        format!(
            "{}|{}|{}|{}",
            wechat_work_api_base(cfg),
            cfg.corp_id.trim(),
            cfg.agent_id.trim(),
            cfg.secret.trim()
        )
    }

    fn invalidate_wechat_work_access_token(&self, cfg: &WeChatWorkAppNotificationConfig) {
        let cache_key = Self::wechat_work_token_cache_key(cfg);
        self.wecom_tokens.remove(&cache_key);
    }

    async fn post_wechat_work_message_with_retry(
        &self,
        cfg: &WeChatWorkAppNotificationConfig,
        payload: &serde_json::Value,
        action: &str,
    ) -> Result<()> {
        let base = wechat_work_api_base(cfg);
        let token = self.get_wechat_work_access_token(cfg).await?;
        let endpoint = format!(
            "{base}/cgi-bin/message/send?access_token={}",
            urlencoding::encode(&token)
        );
        match self.post_wechat_work_json(&endpoint, payload, action).await {
            Ok(()) => Ok(()),
            Err(err) if is_wecom_token_invalid_err(&err) => {
                self.invalidate_wechat_work_access_token(cfg);
                let fresh_token = self.get_wechat_work_access_token(cfg).await?;
                let retry_endpoint = format!(
                    "{base}/cgi-bin/message/send?access_token={}",
                    urlencoding::encode(&fresh_token)
                );
                self.post_wechat_work_json(&retry_endpoint, payload, action)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Fetch and cache a WeChat Work app `access_token` per `(api_base, corp_id, agent_id, secret)`.
    pub async fn get_wechat_work_access_token(
        &self,
        cfg: &WeChatWorkAppNotificationConfig,
    ) -> Result<String> {
        let base = wechat_work_api_base(cfg);
        let corp_id = cfg.corp_id.trim();
        let secret = cfg.secret.trim();
        let cache_key = Self::wechat_work_token_cache_key(cfg);
        let now = Instant::now();
        if let Some(hit) = self.wecom_tokens.get(&cache_key)
            && now < hit.expires_at
            && !hit.token.is_empty()
        {
            return Ok(hit.token.clone());
        }

        let endpoint = format!(
            "{base}/cgi-bin/gettoken?corpid={}&corpsecret={}",
            urlencoding::encode(corp_id),
            urlencoding::encode(secret)
        );
        let resp = self
            .http_client()
            .get(&endpoint)
            .header("User-Agent", "Hexgate")
            .send()
            .await
            .map_err(|e| {
                HexError::Network(format!("wecom gettoken failed: {}", e.without_url()))
            })?;
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.map_err(|e| {
            HexError::Parse(format!("wecom gettoken decode failed: {}", e.without_url()))
        })?;
        if !(200..300).contains(&status) {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("wecom gettoken HTTP {status}"),
            });
        }
        let errcode = body.get("errcode").and_then(|v| v.as_i64()).unwrap_or(0);
        if errcode != 0 {
            let errmsg = body
                .get("errmsg")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(HexError::Upstream {
                code: errcode,
                message: format!("wecom gettoken failed: {errmsg}"),
            });
        }
        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HexError::Upstream {
                code: 0,
                message: "wecom gettoken returned empty access_token".into(),
            })?
            .to_owned();
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(7200)
            .max(60);
        let skew = (expires_in / 10).min(120);
        let ttl = expires_in.saturating_sub(skew).max(30);
        self.wecom_tokens.insert(
            cache_key,
            CachedWeComToken {
                token: token.clone(),
                expires_at: Instant::now() + Duration::from_secs(ttl),
            },
        );
        Ok(token)
    }

    async fn post_wechat_work_json(
        &self,
        endpoint: &str,
        payload: &serde_json::Value,
        action: &str,
    ) -> Result<()> {
        let resp = self
            .http_client()
            .post(endpoint)
            .header("User-Agent", "Hexgate")
            .json(payload)
            .send()
            .await
            .map_err(|e| {
                HexError::Network(format!("{action} network error: {}", e.without_url()))
            })?;
        let status = resp.status().as_u16();
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("{action} decode failed: {}", e.without_url())))?;
        if !(200..300).contains(&status) {
            return Err(HexError::Upstream {
                code: status as i64,
                message: format!("{action} HTTP {status}"),
            });
        }
        let errcode = body.get("errcode").and_then(|v| v.as_i64()).unwrap_or(0);
        if errcode != 0 {
            let errmsg = body
                .get("errmsg")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(HexError::Upstream {
                code: errcode,
                message: format!("{action} failed: {errmsg}"),
            });
        }
        Ok(())
    }

    fn build_serverchan3_url(&self, uid: &str, sendkey: &str) -> String {
        if let Ok(g) = self.serverchan_host_override.read()
            && let Some(ref base) = *g
        {
            return format!(
                "{base}/{}/send/{}.send",
                urlencoding::encode(uid),
                urlencoding::encode(sendkey)
            );
        }
        serverchan3_endpoint(uid, sendkey)
    }

    fn resolve_legacy_serverchan_url(&self, raw_send_key: &str) -> String {
        let trimmed = raw_send_key.trim();
        if let Some((uid, key)) = trimmed.split_once(':')
            && !uid.trim().is_empty()
            && !key.trim().is_empty()
        {
            return self.build_serverchan3_url(uid.trim(), key.trim());
        }
        if let Some(uid) = extract_serverchan3_uid(trimmed) {
            return self.build_serverchan3_url(&uid, trimmed);
        }
        if let Ok(g) = self.serverchan_host_override.read()
            && let Some(ref base) = *g
        {
            return format!("{base}/send/{}.send", urlencoding::encode(trimmed));
        }
        format!(
            "https://sctapi.ftqq.com/{}.send",
            urlencoding::encode(trimmed)
        )
    }

    async fn post_json(&self, url: &str, payload: &serde_json::Value) -> Result<()> {
        let raw =
            serde_json::to_vec(payload).map_err(|e| HexError::Serialization(e.to_string()))?;
        self.post_raw_json(url, raw).await
    }

    async fn post_raw_json(&self, url: &str, body: Vec<u8>) -> Result<()> {
        let resp = self
            .http_client()
            .post(url)
            .header("Content-Type", "application/json")
            .header("User-Agent", "Hexgate")
            .body(body)
            .send()
            .await
            .map_err(|e| HexError::Network(e.without_url().to_string()))?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!(
                    "notification failed for {} (HTTP {})",
                    redact_url_for_error(url),
                    resp.status()
                ),
            });
        }
        Ok(())
    }
}

// =============================================================================
// ArrivalCoalescer (5s Quiet / 15s Max Wait Batch Coalescing)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArrivalItem {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub episode: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub source: String,
}

type ArrivalEmitter = Arc<dyn Fn(RichNotificationMessage) + Send + Sync>;

struct CoalescerInner {
    items: Vec<ArrivalItem>,
    generation: u64,
    quiet_handle: Option<tokio::task::JoinHandle<()>>,
    max_handle: Option<tokio::task::JoinHandle<()>>,
}

/// Coalesces rapid media-arrival notifications into per-title grouped messages (default 5s quiet
/// window / 15s max wait), degrading to a single batch summary when `> 200` files or `> 20` titles.
#[derive(Clone)]
pub struct ArrivalCoalescer {
    quiet: Duration,
    max_wait: Duration,
    emit: ArrivalEmitter,
    state: Arc<Mutex<CoalescerInner>>,
}

impl ArrivalCoalescer {
    pub fn new<F>(quiet: Duration, max_wait: Duration, emit: F) -> Self
    where
        F: Fn(RichNotificationMessage) + Send + Sync + 'static,
    {
        Self {
            quiet: if quiet.is_zero() {
                DEFAULT_COALESCE_QUIET
            } else {
                quiet
            },
            max_wait: if max_wait.is_zero() {
                DEFAULT_COALESCE_MAX_WAIT
            } else {
                max_wait
            },
            emit: Arc::new(emit),
            state: Arc::new(Mutex::new(CoalescerInner {
                items: Vec::new(),
                generation: 0,
                quiet_handle: None,
                max_handle: None,
            })),
        }
    }

    pub fn add(&self, items: &[ArrivalItem]) {
        if items.is_empty() {
            return;
        }
        let overflow_items: Option<Vec<ArrivalItem>> = {
            let mut st = self.state.lock().unwrap();
            let was_empty = st.items.is_empty();
            st.items.extend_from_slice(items);

            if st.items.len() > COALESCE_MAX_BATCH_FILES {
                if let Some(h) = st.quiet_handle.take() {
                    h.abort();
                }
                if let Some(h) = st.max_handle.take() {
                    h.abort();
                }
                st.generation += 1;
                Some(std::mem::take(&mut st.items))
            } else {
                if was_empty {
                    st.generation += 1;
                    let generation = st.generation;
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let me = self.clone();
                        let max_wait = self.max_wait;
                        st.max_handle = Some(handle.spawn(async move {
                            tokio::time::sleep(max_wait).await;
                            me.flush_if_generation(generation);
                        }));
                    }
                }
                // Reset quiet debounce timer on every new arrival
                if let Some(h) = st.quiet_handle.take() {
                    h.abort();
                }
                let generation = st.generation;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let me = self.clone();
                    let quiet = self.quiet;
                    st.quiet_handle = Some(handle.spawn(async move {
                        tokio::time::sleep(quiet).await;
                        me.flush_if_generation(generation);
                    }));
                }
                None
            }
        };

        if let Some(batch) = overflow_items {
            self.deliver(&batch);
        }
    }

    pub fn flush_now(&self) {
        let batch = {
            let mut st = self.state.lock().unwrap();
            if let Some(h) = st.quiet_handle.take() {
                h.abort();
            }
            if let Some(h) = st.max_handle.take() {
                h.abort();
            }
            st.generation += 1;
            std::mem::take(&mut st.items)
        };
        if !batch.is_empty() {
            self.deliver(&batch);
        }
    }

    fn flush_if_generation(&self, expected_gen: u64) {
        let batch = {
            let mut st = self.state.lock().unwrap();
            if st.generation != expected_gen || st.items.is_empty() {
                return;
            }
            if let Some(h) = st.quiet_handle.take() {
                h.abort();
            }
            if let Some(h) = st.max_handle.take() {
                h.abort();
            }
            st.generation += 1;
            std::mem::take(&mut st.items)
        };
        self.deliver(&batch);
    }

    fn deliver(&self, items: &[ArrivalItem]) {
        for msg in build_coalesced_arrival_messages(items) {
            (self.emit)(msg);
        }
    }
}

/// Pure function grouping `ArrivalItem`s into coalesced notifications with sorted/compacted
/// episode ranges, rich metadata lines, and cover/link preservation.
pub fn build_coalesced_arrival_messages(items: &[ArrivalItem]) -> Vec<RichNotificationMessage> {
    if items.is_empty() {
        return Vec::new();
    }
    struct Group {
        title: String,
        media_type: String,
        episodes: Vec<String>,
        count: usize,
        image: String,
        link: String,
        year: Option<i32>,
        rating: Option<f64>,
        overview: String,
        quality: String,
        source: String,
    }
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Group> = HashMap::new();
    for it in items {
        let key = if !it.key.trim().is_empty() {
            it.key.trim().to_owned()
        } else if !it.title.trim().is_empty() {
            it.title.trim().to_owned()
        } else {
            "_unknown".to_owned()
        };
        let g = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Group {
                title: it.title.clone(),
                media_type: it.media_type.trim().to_ascii_lowercase(),
                episodes: Vec::new(),
                count: 0,
                image: it.image.trim().to_owned(),
                link: it.link.trim().to_owned(),
                year: it.year.filter(|y| *y > 0),
                rating: it.rating.filter(|r| r.is_finite() && *r > 0.0),
                overview: it.overview.trim().to_owned(),
                quality: it.quality.trim().to_owned(),
                source: it.source.trim().to_owned(),
            }
        });
        g.count += 1;
        if !it.episode.trim().is_empty() {
            g.episodes.push(it.episode.trim().to_owned());
        }
        if g.media_type.is_empty() && !it.media_type.trim().is_empty() {
            g.media_type = it.media_type.trim().to_ascii_lowercase();
        }
        if g.image.is_empty() && !it.image.trim().is_empty() {
            g.image = it.image.trim().to_owned();
        }
        if g.link.is_empty() && !it.link.trim().is_empty() {
            g.link = it.link.trim().to_owned();
        }
        if g.year.is_none() {
            g.year = it.year.filter(|y| *y > 0);
        }
        if g.rating.is_none() {
            g.rating = it.rating.filter(|r| r.is_finite() && *r > 0.0);
        }
        if g.overview.is_empty() && !it.overview.trim().is_empty() {
            g.overview = it.overview.trim().to_owned();
        }
        if g.quality.is_empty() && !it.quality.trim().is_empty() {
            g.quality = it.quality.trim().to_owned();
        }
        if g.source.is_empty() && !it.source.trim().is_empty() {
            g.source = it.source.trim().to_owned();
        }
    }

    if items.len() > COALESCE_MAX_BATCH_FILES || order.len() > COALESCE_MAX_BATCH_TITLES {
        let mut lines: Vec<String> = order
            .iter()
            .take(5)
            .map(|k| {
                let g = &groups[k];
                let name = if g.title.trim().is_empty() {
                    k.as_str()
                } else {
                    g.title.trim()
                };
                if g.count > 1 {
                    format!("· {name}（{} 个文件）", g.count)
                } else {
                    format!("· {name}")
                }
            })
            .collect();
        if order.len() > 5 {
            lines.push(format!(
                "· … 等共 {} 部作品（{} 个文件）",
                order.len(),
                items.len()
            ));
        }
        let first_image = order
            .iter()
            .find_map(|k| {
                let img = groups[k].image.trim();
                (!img.is_empty()).then(|| img.to_owned())
            })
            .unwrap_or_default();
        let first_link = order
            .iter()
            .find_map(|k| {
                let link = groups[k].link.trim();
                (!link.is_empty()).then(|| link.to_owned())
            })
            .unwrap_or_default();
        return vec![RichNotificationMessage {
            title: format!(
                "✨ 媒体入库汇总（{} 部作品 · {} 个文件）",
                order.len(),
                items.len()
            ),
            content: lines.join("\n"),
            image: first_image,
            icon: String::new(),
            link: first_link,
        }];
    }

    let mut out = Vec::with_capacity(order.len());
    for k in order {
        let g = &groups[&k];
        let raw_title = if g.title.trim().is_empty() {
            k.as_str()
        } else {
            g.title.trim()
        };
        let is_tv = g.media_type == "tv" || !g.episodes.is_empty();
        let is_movie = !is_tv && g.media_type == "movie";
        let is_upload = !is_tv && g.media_type == "upload";

        let unique_ep_count = count_unique_episodes(&g.episodes);
        let title = if is_tv {
            if unique_ep_count > 1 {
                format!("📺 新剧入库 · {raw_title}（+{unique_ep_count} 集）")
            } else {
                format!("📺 新剧入库 · {raw_title}")
            }
        } else if is_movie {
            let with_year = match g.year {
                Some(y)
                    if !raw_title.ends_with(&format!("({y})"))
                        && !raw_title.ends_with(&format!("（{y}）")) =>
                {
                    format!("{raw_title}（{y}）")
                }
                _ => raw_title.to_owned(),
            };
            format!("🎬 新片入库 · {with_year}")
        } else if is_upload {
            format!("📦 文件入库 · {raw_title}")
        } else {
            format!("✨ 新媒体入库 · {raw_title}")
        };

        let mut lines = Vec::new();
        if is_tv {
            if unique_ep_count > 1 {
                let compact = compact_arrival_episodes(&g.episodes);
                lines.push(format!("已更新：{compact}（共 {unique_ep_count} 集）"));
            } else if let Some(ep) = g.episodes.first() {
                lines.push(format_single_arrival_episode(ep));
            } else if g.count > 1 {
                lines.push(format!("新增 {} 个文件", g.count));
            }
        } else if g.count > 1 {
            lines.push(format!("新增 {} 个文件", g.count));
        }

        let mut meta_parts = Vec::new();
        if is_tv {
            meta_parts.push("剧集".to_owned());
        } else if is_movie {
            meta_parts.push("电影".to_owned());
        }
        if let Some(y) = g.year {
            meta_parts.push(y.to_string());
        }
        if let Some(r) = g.rating {
            meta_parts.push(format!("★ {r:.1}"));
        }
        if !g.quality.is_empty() {
            meta_parts.push(g.quality.clone());
        }
        if !meta_parts.is_empty() {
            lines.push(meta_parts.join(" · "));
        }
        if !g.source.is_empty() {
            lines.push(format!("来源：{}", g.source));
        }
        if !g.overview.is_empty() {
            lines.push(format!("简介：{}", truncate_chars_compact(&g.overview, 90)));
        }
        if lines.is_empty() {
            lines.push("新媒体已整理入库".to_owned());
        }

        out.push(RichNotificationMessage {
            title,
            content: lines.join("\n"),
            image: g.image.clone(),
            icon: String::new(),
            link: g.link.clone(),
        });
    }
    out
}

fn parse_arrival_se_code(raw: &str) -> Option<(u32, u32)> {
    let upper = raw.trim().to_ascii_uppercase();
    let rest = upper.strip_prefix('S')?;
    let (s_str, e_str) = rest.split_once('E')?;
    if s_str.is_empty()
        || e_str.is_empty()
        || !s_str.bytes().all(|b| b.is_ascii_digit())
        || !e_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((s_str.parse::<u32>().ok()?, e_str.parse::<u32>().ok()?))
}

fn count_unique_episodes(raw: &[String]) -> usize {
    let mut parsed: Vec<(u32, u32)> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pair) = parse_arrival_se_code(trimmed) {
            parsed.push(pair);
        } else if !other.iter().any(|existing| existing == trimmed) {
            other.push(trimmed.to_owned());
        }
    }
    parsed.sort_unstable();
    parsed.dedup();
    parsed.len() + other.len()
}

fn format_single_arrival_episode(raw: &str) -> String {
    if let Some((season, episode)) = parse_arrival_se_code(raw) {
        if season == 0 {
            format!("特别篇 第{episode}集（S00E{episode:02}）")
        } else {
            format!("第{season}季 第{episode}集（S{season:02}E{episode:02}）")
        }
    } else {
        format!("新增剧集：{}", raw.trim())
    }
}

fn compact_arrival_episodes(raw: &[String]) -> String {
    let mut parsed: Vec<(u32, u32)> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pair) = parse_arrival_se_code(trimmed) {
            parsed.push(pair);
        } else if !other.iter().any(|existing| existing == trimmed) {
            other.push(trimmed.to_owned());
        }
    }
    parsed.sort_unstable();
    parsed.dedup();

    let mut segments: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < parsed.len() {
        let (season, start_ep) = parsed[idx];
        let mut end_ep = start_ep;
        while idx + 1 < parsed.len()
            && parsed[idx + 1].0 == season
            && parsed[idx + 1].1 == end_ep.saturating_add(1)
        {
            idx += 1;
            end_ep = parsed[idx].1;
        }
        if end_ep > start_ep {
            segments.push(format!("S{season:02}E{start_ep:02}–E{end_ep:02}"));
        } else {
            segments.push(format!("S{season:02}E{start_ep:02}"));
        }
        idx += 1;
    }
    segments.extend(other);
    if segments.len() > 6 {
        format!("{} 等", segments[..6].join("、"))
    } else {
        segments.join("、")
    }
}

fn truncate_chars_compact(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn valid_http_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then_some(trimmed)
}

fn build_wecom_news_article(
    title: &str,
    description: &str,
    link: Option<&str>,
    image: Option<&str>,
) -> serde_json::Value {
    let title = {
        let trimmed = title.trim();
        let effective = if trimmed.is_empty() {
            "Lux 通知"
        } else {
            trimmed
        };
        truncate_utf8_bytes(effective, WECOM_NEWS_TITLE_MAX_BYTES)
    };
    let description = truncate_utf8_bytes(description, WECOM_NEWS_DESC_MAX_BYTES);
    let picurl = image.and_then(valid_http_url);
    let url = link
        .and_then(valid_http_url)
        .or(picurl)
        .unwrap_or(DEFAULT_WECOM_NEWS_URL);
    let mut article = serde_json::Map::new();
    article.insert("title".into(), json!(title));
    article.insert("description".into(), json!(description));
    article.insert("url".into(), json!(url));
    if let Some(pic) = picurl {
        article.insert("picurl".into(), json!(pic));
    }
    serde_json::Value::Object(article)
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    const ELLIPSIS: &str = "…";
    let budget = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > budget {
            break;
        }
        out.push(ch);
    }
    out.push_str(ELLIPSIS);
    out
}

// =============================================================================
// Formatting, Whitelist, ServerChan³ & WeChat Work Crypto Helpers
// =============================================================================

/// Official ServerChan³ endpoint format: `https://{uid}.push.ft07.com/send/{sendkey}.send`.
pub fn serverchan3_endpoint(uid: &str, send_key: &str) -> String {
    format!(
        "https://{}.push.ft07.com/send/{}.send",
        urlencoding::encode(uid.trim()),
        urlencoding::encode(send_key.trim())
    )
}

/// Extract numeric UID from a ServerChan³ SendKey (`sctp{uid}t...`).
pub fn extract_serverchan3_uid(send_key: &str) -> Option<String> {
    let lower = send_key.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("sctp")?;
    let t_pos = rest.find('t')?;
    let uid = &rest[..t_pos];
    if !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()) {
        Some(uid.to_owned())
    } else {
        None
    }
}

/// Map any Hexgate notification category or event name to Go's canonical notification event keys
/// (`playback`, `strm`, `organizer`, `upload`, `resource_subscriber`, `account`, `emby`, `system`).
///
/// Ensures domain events such as `media_arrival`, `115`, `pt`, `subscription`,
/// `playback.start`, and `library.new` are properly matched against `Notification.Events`
/// instead of being silently dropped.
pub fn canonical_notification_event(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    if lower == "*" || lower == "all" {
        return lower;
    }
    match lower.as_str() {
        // Organizer & media arrival
        "organizer" | "media_arrival" | "media_arrived" | "arrival" | "share_transfer"
        | "share" | "pipeline" => "organizer".to_owned(),
        // STRM & life events
        "strm" | "life_event" | "life_events" => "strm".to_owned(),
        // Upload
        "upload" => "upload".to_owned(),
        // Resource subscriber / subscriptions / PT / downloader
        "resource_subscriber"
        | "subscription"
        | "subscriptions"
        | "pt"
        | "downloader"
        | "download"
        | "media_request"
        | "request" => "resource_subscriber".to_owned(),
        // Account / 115 / cookies
        "account" | "115" | "115open" | "p115" | "user" | "profile" | "cookie" | "cookiesync"
        | "cookiecloud" | "auth" => "account".to_owned(),
        // Emby / library / segments / Lux core media library events
        "emby" | "mediasegments" | "segments" | "library.new" | "media_added" | "media_removed"
        | "scan_completed" | "scan_failed" | "metadata_updated" => "emby".to_owned(),
        // Playback / monitor / risk / ban
        "playback" | "ban" | "risk" | "monitor" | "emby_monitor" | "emby_risk" => {
            "playback".to_owned()
        }
        // System / hexpool / infra / Lux background jobs
        "system" | "hexpool" | "backup" | "config" | "license" | "server" | "storage"
        | "filemanager" | "job_failed" => "system".to_owned(),
        _ => {
            if lower.starts_with("playback.")
                || lower.starts_with("playback_")
                || lower.starts_with("ban.")
                || lower.starts_with("ban_")
                || lower.starts_with("risk.")
                || lower.starts_with("risk_")
            {
                "playback".to_owned()
            } else if lower.starts_with("strm.") || lower.starts_with("strm_") {
                "strm".to_owned()
            } else if lower.starts_with("organizer.")
                || lower.starts_with("organizer_")
                || lower.starts_with("share.")
                || lower.starts_with("media_arrival")
            {
                "organizer".to_owned()
            } else if lower.starts_with("upload.") || lower.starts_with("upload_") {
                "upload".to_owned()
            } else if lower.starts_with("subscription.")
                || lower.starts_with("subscription_")
                || lower.starts_with("pt.")
                || lower.starts_with("pt_")
                || lower.starts_with("resource_subscriber.")
            {
                "resource_subscriber".to_owned()
            } else if lower.starts_with("account.")
                || lower.starts_with("115.")
                || lower.starts_with("115_")
                || lower.starts_with("p115.")
                || lower.starts_with("cookie")
            {
                "account".to_owned()
            } else if lower.starts_with("emby.")
                || lower.starts_with("library.")
                || lower.starts_with("item.")
            {
                "emby".to_owned()
            } else if lower.starts_with("system.") || lower.starts_with("hexpool.") {
                "system".to_owned()
            } else {
                lower
            }
        }
    }
}

/// Normalize a media title + optional episode tag (e.g. `S01E11`) into a shared cross-path
/// arrival deduplication key used between Hexgate `ArrivalCoalescer` and Emby `library.new`
/// webhook notifications so standalone setups do not alert twice for the same episode/movie.
pub fn normalize_arrival_dedupe_key(title: &str, episode: &str) -> Option<String> {
    let mut cleaned = title.trim().to_owned();
    // Strip trailing year in ASCII or full-width parentheses, e.g. `Title (2025)` / `标题（2025）`.
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(pos) = cleaned.rfind(open)
            && cleaned.ends_with(close)
        {
            let inner = cleaned[pos + open.len_utf8()..cleaned.len() - close.len_utf8()].trim();
            if inner.len() == 4 && inner.chars().all(|c| c.is_ascii_digit()) {
                cleaned.truncate(pos);
                cleaned = cleaned.trim().to_owned();
            }
        }
    }
    let norm_title: String = cleaned
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if norm_title.is_empty() {
        return None;
    }
    let ep_upper = episode.trim().to_ascii_uppercase();
    let norm_ep: String = ep_upper
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    Some(format!("arrival_cross:{norm_title}:{norm_ep}"))
}

/// Check `Notification.Events` whitelist using canonical Go event mapping
/// (explicit empty list mutes all non-empty events, matching Go `notificationEventAllowed`;
/// `"*"` / `"all"` matches all; empty `event` is always allowed).
pub fn is_notification_event_enabled(cfg: &GoNotificationConfig, event: &str) -> bool {
    let ev = event.trim();
    if ev.is_empty() {
        return true;
    }
    if cfg.events.is_empty() {
        return false;
    }
    let canonical_ev = canonical_notification_event(ev);
    cfg.events.iter().any(|allowed| {
        let a = allowed.trim();
        if a.is_empty() {
            return false;
        }
        if a == "*" || a.eq_ignore_ascii_case("all") || a.eq_ignore_ascii_case(ev) {
            return true;
        }
        canonical_notification_event(a) == canonical_ev
    })
}

/// Render custom Webhook JSON template replacing `{{source}}`, `{{title}}`, `{{content}}`,
/// `{{body}}`, `{{image}}`, `{{icon}}`, `{{link}}`, `{{timestamp}}` with JSON-safe escaped values.
pub fn render_webhook_body(
    template: &str,
    msg: &RichNotificationMessage,
    timestamp: &str,
) -> Result<Vec<u8>> {
    let safe = sanitize_rich_message(msg);
    let replacements = [
        ("{{source}}", json_string_content("lux")),
        ("{{title}}", json_string_content(&safe.title)),
        ("{{content}}", json_string_content(&safe.content)),
        ("{{body}}", json_string_content(&safe.content)),
        ("{{image}}", json_string_content(&safe.image)),
        ("{{icon}}", json_string_content(&safe.icon)),
        ("{{link}}", json_string_content(&safe.link)),
        ("{{timestamp}}", json_string_content(timestamp)),
    ];
    let mut rendered = template.to_owned();
    for (pat, val) in replacements {
        rendered = rendered.replace(pat, &val);
    }
    let _: serde_json::Value = serde_json::from_str(&rendered).map_err(|e| {
        HexError::InvalidInput(format!("webhook body template rendered invalid JSON: {e}"))
    })?;
    Ok(rendered.into_bytes())
}

fn wechat_work_card_div_class(line_index: usize, line: &str) -> &'static str {
    let is_secondary = [
        "媒体库：",
        "来源：",
        "设备：",
        "IP：",
        "路径：",
        "大小：",
        "码率：",
        "字幕：",
        "匹配：",
        "处理 ",
        "处理：",
        "总耗时：",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix));
    if is_secondary {
        return "gray";
    }
    let is_highlight = line.starts_with("错误：")
        || line.starts_with("失败")
        || line.starts_with("异常")
        || (line_index == 0
            && (line.starts_with("已更新：")
                || line.starts_with("第")
                || line.starts_with("特别篇")
                || line.starts_with('●')
                || line.starts_with('○')
                || line.starts_with('█')
                || line.starts_with('░')
                || line.contains("★ ")));
    if is_highlight { "highlight" } else { "normal" }
}

/// Convert multi-line text into WeChat Work `textcard` HTML (`highlight` / `normal` / `gray`)
/// strictly capped at 512 bytes without breaking UTF-8 codepoints or HTML entities.
pub fn safe_wechat_work_card_description(text: &str) -> String {
    const LIMIT: usize = 512;
    const CLOSE: &str = "</div>";
    let mut parts: Vec<String> = Vec::new();
    let mut used_len = 0usize;

    for (line_index, raw_line) in text
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let css_class = wechat_work_card_div_class(line_index, raw_line);
        let open = format!(r#"<div class="{css_class}">"#);
        let overhead = open.len() + CLOSE.len();
        if used_len + overhead + 3 >= LIMIT {
            break;
        }
        let avail = LIMIT - used_len - overhead;
        let mut escaped = html_escape(raw_line);
        if escaped.len() > avail {
            let mut chars: Vec<char> = raw_line.chars().collect();
            while !chars.is_empty() {
                let cand: String = chars.iter().collect();
                let esc = html_escape(&cand);
                if esc.len() + "…".len() <= avail {
                    escaped = format!("{esc}…");
                    break;
                }
                chars.pop();
            }
            if chars.is_empty() {
                escaped = "…".to_owned();
            }
        }
        let block = format!("{open}{escaped}{CLOSE}");
        used_len += block.len();
        parts.push(block);
    }

    if parts.is_empty() {
        r#"<div class="normal">Lux 通知</div>"#.to_owned()
    } else {
        parts.join("")
    }
}

/// Verify WeChat Work callback `msg_signature = hex(SHA1(sort([token, timestamp, nonce, encrypted])))`.
pub fn verify_wechat_work_signature(
    token: &str,
    timestamp: &str,
    nonce: &str,
    encrypted: &str,
    msg_signature: &str,
) -> bool {
    let mut parts = [
        token.trim(),
        timestamp.trim(),
        nonce.trim(),
        encrypted.trim(),
    ];
    parts.sort_unstable();
    let joined = parts.concat();
    let expected = hex::encode(Sha1::digest(joined.as_bytes()));
    let provided = msg_signature.trim();
    if expected.len() != provided.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(provided.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Extract `<Encrypt>...</Encrypt>` inner payload (with or without `<![CDATA[...]]>`) from WeCom XML.
pub fn extract_wechat_work_xml_encrypt(xml_body: &str) -> Result<String> {
    let start_tag = xml_body
        .find("<Encrypt>")
        .ok_or_else(|| HexError::Parse("missing <Encrypt> tag in WeChat Work XML".into()))?;
    let content_start = start_tag + "<Encrypt>".len();
    let end_rel = xml_body[content_start..]
        .find("</Encrypt>")
        .ok_or_else(|| HexError::Parse("missing </Encrypt> closing tag".into()))?;
    let inner = xml_body[content_start..content_start + end_rel].trim();
    let stripped = inner
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(inner)
        .trim();
    if stripped.is_empty() {
        return Err(HexError::Parse("empty <Encrypt> content".into()));
    }
    Ok(stripped.to_owned())
}

/// Verify signature and decrypt a WeChat Work AES-256-CBC callback message (32-byte PKCS#7 padding,
/// 16-byte random prefix + 4-byte big-endian `msg_len` + `msg` + `corp_id`).
pub fn decrypt_wechat_work_callback(
    token: &str,
    encoding_aes_key: &str,
    msg_signature: &str,
    timestamp: &str,
    nonce: &str,
    encrypted: &str,
) -> Result<String> {
    decrypt_wechat_work_callback_with_corp_id(
        token,
        encoding_aes_key,
        msg_signature,
        timestamp,
        nonce,
        encrypted,
        "",
    )
}

/// Verify signature, decrypt a WeChat Work AES-256-CBC callback message, and strictly verify the
/// trailing `receiveid == expected_corp_id` when `expected_corp_id` is non-empty (P1-36).
pub fn decrypt_wechat_work_callback_with_corp_id(
    token: &str,
    encoding_aes_key: &str,
    msg_signature: &str,
    timestamp: &str,
    nonce: &str,
    encrypted: &str,
    expected_corp_id: &str,
) -> Result<String> {
    let enc = encrypted.trim();
    if !verify_wechat_work_signature(token, timestamp, nonce, enc, msg_signature) {
        return Err(HexError::Auth("invalid WeChat Work msg_signature".into()));
    }
    let key = decode_wechat_work_aes_key(encoding_aes_key)?;
    let mut raw = base64::engine::general_purpose::STANDARD
        .decode(enc)
        .map_err(|e| HexError::Parse(format!("decode encrypted message failed: {e}")))?;
    if raw.is_empty() || !raw.len().is_multiple_of(16) {
        return Err(HexError::Parse(
            "invalid encrypted message block size".into(),
        ));
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&key[..16]);
    Aes256CbcDec::new(&key.into(), &iv.into())
        .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut raw)
        .map_err(|_| HexError::Auth("WeChat Work AES-256-CBC decrypt failed".into()))?;

    let unpadded = pkcs7_unpad_block(&raw, WECOM_PKCS7_BLOCK_SIZE)?;
    if unpadded.len() < 20 {
        return Err(HexError::Parse(
            "decrypted WeChat Work payload too short".into(),
        ));
    }
    let msg_len =
        u32::from_be_bytes([unpadded[16], unpadded[17], unpadded[18], unpadded[19]]) as usize;
    if 20 + msg_len > unpadded.len() {
        return Err(HexError::Parse(
            "invalid decrypted WeChat Work message length".into(),
        ));
    }
    let expected_corp = expected_corp_id.trim();
    if !expected_corp.is_empty() {
        let receive_id = std::str::from_utf8(&unpadded[20 + msg_len..])
            .map_err(|e| HexError::Auth(format!("invalid utf-8 in WeChat Work receiveid: {e}")))?
            .trim();
        if receive_id != expected_corp {
            return Err(HexError::Auth(format!(
                "WeChat Work CorpID mismatch (expected '{expected_corp}', got '{receive_id}')"
            )));
        }
    }
    String::from_utf8(unpadded[20..20 + msg_len].to_vec())
        .map_err(|e| HexError::Parse(format!("invalid utf-8 in WeChat Work message: {e}")))
}

/// Encrypt a WeChat Work callback message (helper for tests & XML reply signing).
pub fn encrypt_wechat_work_callback(
    token: &str,
    encoding_aes_key: &str,
    corp_id: &str,
    timestamp: &str,
    nonce: &str,
    plaintext: &str,
) -> Result<(String, String)> {
    let key = decode_wechat_work_aes_key(encoding_aes_key)?;
    let mut buf = Vec::with_capacity(20 + plaintext.len() + corp_id.len() + WECOM_PKCS7_BLOCK_SIZE);
    buf.extend_from_slice(&[0x41u8; 16]); // 16-byte random prefix
    buf.extend_from_slice(&(plaintext.len() as u32).to_be_bytes());
    buf.extend_from_slice(plaintext.as_bytes());
    buf.extend_from_slice(corp_id.as_bytes());

    let pad_len = WECOM_PKCS7_BLOCK_SIZE - (buf.len() % WECOM_PKCS7_BLOCK_SIZE);
    buf.extend(std::iter::repeat_n(pad_len as u8, pad_len));

    let mut iv = [0u8; 16];
    iv.copy_from_slice(&key[..16]);
    let buf_len = buf.len();
    Aes256CbcEnc::new(&key.into(), &iv.into())
        .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut buf, buf_len)
        .map_err(|_| HexError::Other("WeChat Work AES-256-CBC encrypt failed".into()))?;
    let encrypted = base64::engine::general_purpose::STANDARD.encode(&buf);

    let mut parts = [
        token.trim(),
        timestamp.trim(),
        nonce.trim(),
        encrypted.as_str(),
    ];
    parts.sort_unstable();
    let sig = hex::encode(Sha1::digest(parts.concat().as_bytes()));
    Ok((encrypted, sig))
}

fn decode_wechat_work_aes_key(encoding_aes_key: &str) -> Result<[u8; 32]> {
    let key = encoding_aes_key.trim();
    if key.len() != 43 {
        return Err(HexError::Config(
            "EncodingAESKey must be exactly 43 characters".into(),
        ));
    }
    let lenient_b64 = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    let decoded = lenient_b64
        .decode(format!("{key}="))
        .map_err(|e| HexError::Config(format!("invalid EncodingAESKey base64: {e}")))?;
    if decoded.len() != 32 {
        return Err(HexError::Config(
            "decoded EncodingAESKey must be 32 bytes".into(),
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn pkcs7_unpad_block(data: &[u8], block_size: usize) -> Result<&[u8]> {
    if data.is_empty() || !data.len().is_multiple_of(block_size) {
        return Err(HexError::Parse("invalid PKCS#7 padded length".into()));
    }
    let pad = *data.last().unwrap() as usize;
    if pad == 0 || pad > block_size || pad > data.len() {
        return Err(HexError::Parse("invalid PKCS#7 pad byte".into()));
    }
    if !data[data.len() - pad..].iter().all(|&b| b as usize == pad) {
        return Err(HexError::Parse("corrupted PKCS#7 padding".into()));
    }
    Ok(&data[..data.len() - pad])
}

fn sanitize_rich_message(msg: &RichNotificationMessage) -> RichNotificationMessage {
    RichNotificationMessage {
        title: redact_sensitive_share_secrets(msg.title.trim()),
        content: redact_sensitive_share_secrets(msg.content.trim()),
        image: msg.image.trim().to_owned(),
        icon: msg.icon.trim().to_owned(),
        link: msg.link.trim().to_owned(),
    }
}

fn is_wecom_token_invalid_err(err: &HexError) -> bool {
    matches!(
        err,
        HexError::Upstream { code, .. } if matches!(*code, 40001 | 40014 | 42001)
    )
}

fn wechat_work_api_base(cfg: &WeChatWorkAppNotificationConfig) -> String {
    let base = cfg.proxy_url.trim().trim_end_matches('/');
    if base.is_empty() {
        DEFAULT_WECOM_API_BASE.to_owned()
    } else {
        base.to_owned()
    }
}

pub fn wechat_work_to_user(users: &str) -> String {
    users
        .split([',', '，', ';', '；', '\n', '\r', '\t', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("|")
}

fn json_string_content(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    if encoded.len() >= 2 {
        encoded[1..encoded.len() - 1].to_owned()
    } else {
        String::new()
    }
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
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

fn label_or<'a>(name: &'a str, fallback: &'a str) -> &'a str {
    let t = name.trim();
    if t.is_empty() { fallback } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serverchan3_url_and_redaction_and_wecom_callback_crypto() {
        assert_eq!(
            serverchan3_endpoint("12345", "sctp12345tabc"),
            "https://12345.push.ft07.com/send/sctp12345tabc.send"
        );
        assert_eq!(
            extract_serverchan3_uid("sctp98765tXYZ").as_deref(),
            Some("98765")
        );

        let desc = safe_wechat_work_card_description("Line 1 <script>\nLine 2 & ok");
        assert!(desc.len() <= 512);
        assert!(desc.contains("&lt;script&gt;"));
        assert!(desc.contains("&amp; ok"));

        let aes_key = base64::engine::general_purpose::STANDARD_NO_PAD.encode([0x2bu8; 32]);
        assert_eq!(aes_key.len(), 43);
        let (enc, sig) = encrypt_wechat_work_callback(
            "myToken",
            &aes_key,
            "ww123456",
            "1700000000",
            "nonce99",
            "<xml><Content>hello</Content></xml>",
        )
        .unwrap();
        let xml = format!("<xml><Encrypt><![CDATA[{enc}]]></Encrypt></xml>");
        let extracted = extract_wechat_work_xml_encrypt(&xml).unwrap();
        let plain = decrypt_wechat_work_callback(
            "myToken",
            &aes_key,
            &sig,
            "1700000000",
            "nonce99",
            &extracted,
        )
        .unwrap();
        assert_eq!(plain, "<xml><Content>hello</Content></xml>");

        // P1-36: matching CorpID succeeds; mismatched CorpID is rejected with HexError::Auth
        let verified = decrypt_wechat_work_callback_with_corp_id(
            "myToken",
            &aes_key,
            &sig,
            "1700000000",
            "nonce99",
            &extracted,
            "ww123456",
        )
        .unwrap();
        assert_eq!(verified, "<xml><Content>hello</Content></xml>");

        let mismatch = decrypt_wechat_work_callback_with_corp_id(
            "myToken",
            &aes_key,
            &sig,
            "1700000000",
            "nonce99",
            &extracted,
            "ww_other_corp",
        );
        assert!(matches!(mismatch, Err(HexError::Auth(_))));

        // Audit-5 P2-4: dynamic proxy refresh updates and resets proxy cleanly
        let svc = NotificationService::new();
        assert_eq!(svc.proxy_url(), "");
        svc.set_proxy("http://127.0.0.1:7890");
        assert_eq!(svc.proxy_url(), "http://127.0.0.1:7890");
        svc.set_proxy("");
        assert_eq!(svc.proxy_url(), "");
    }

    #[test]
    fn d5_p1_8_and_p2_2_canonical_event_mapping_and_should_suppress() {
        assert_eq!(canonical_notification_event("emby_risk"), "playback");
        assert_eq!(canonical_notification_event("risk_multi_ip"), "playback");
        assert_eq!(
            canonical_notification_event("risk_concurrent_stream"),
            "playback"
        );
        assert_eq!(canonical_notification_event("job_failed"), "system");
        assert_eq!(canonical_notification_event("hexpool.offline"), "system");

        let cfg = GoNotificationConfig {
            events: vec!["playback".into(), "system".into()],
            ..Default::default()
        };
        assert!(is_notification_event_enabled(&cfg, "emby_risk"));
        assert!(is_notification_event_enabled(&cfg, "risk_ban"));
        assert!(is_notification_event_enabled(&cfg, "job_failed"));
        assert!(is_notification_event_enabled(&cfg, "system.alert"));

        let svc = NotificationService::new();
        assert!(!svc.should_suppress("", 60));
        assert!(!svc.should_suppress("k1", 0));
        assert!(!svc.should_suppress("k1", 60));
        assert!(
            svc.should_suppress("k1", 60),
            "immediate repeat within throttle window must be suppressed"
        );
        assert!(
            !svc.should_suppress("k2", 60),
            "distinct key must not be suppressed"
        );
    }

    #[tokio::test]
    async fn d5_p2_1_replace_wechat_work_app_menu_deletes_and_creates_via_http_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = calls.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_owned();
                calls_srv.lock().unwrap().push(first_line.clone());
                let body = if first_line.contains("/cgi-bin/gettoken") {
                    r#"{"errcode":0,"errmsg":"ok","access_token":"tok_menu_1","expires_in":7200}"#
                } else if first_line.contains("/cgi-bin/menu/delete") {
                    // errcode 46003 (menu data not exist) must be tolerated
                    r#"{"errcode":46003,"errmsg":"menu data not exist"}"#
                } else {
                    r#"{"errcode":0,"errmsg":"ok"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let svc = NotificationService::new();
        let app = WeChatWorkAppNotificationConfig {
            corp_id: "ww_corp".into(),
            secret: "ww_sec".into(),
            agent_id: "1000002".into(),
            proxy_url: format!("http://{addr}"),
            ..Default::default()
        };
        let menu = json!({ "button": [{ "type": "click", "name": "状态", "key": "status" }] });
        svc.replace_wechat_work_app_menu(&app, &menu).await.unwrap();
        server.await.unwrap();

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].contains("/cgi-bin/gettoken"));
        assert!(
            recorded[1].contains("/cgi-bin/menu/delete?access_token=tok_menu_1&agentid=1000002")
        );
        assert!(
            recorded[2].contains("/cgi-bin/menu/create?access_token=tok_menu_1&agentid=1000002")
        );
    }

    #[test]
    fn d5_p1_5_empty_events_mutes_all_while_wildcard_and_defaults_allow() {
        let muted = GoNotificationConfig {
            events: Vec::new(),
            ..Default::default()
        };
        assert!(!is_notification_event_enabled(&muted, "playback"));
        assert!(!is_notification_event_enabled(&muted, "system"));
        assert!(!is_notification_event_enabled(&muted, "emby_risk"));
        assert!(
            is_notification_event_enabled(&muted, ""),
            "empty event name matches Go notificationEventAllowed"
        );

        let wildcard = GoNotificationConfig {
            events: vec!["*".into()],
            ..Default::default()
        };
        assert!(is_notification_event_enabled(&wildcard, "playback"));
        assert!(is_notification_event_enabled(&wildcard, "custom_event"));

        let default_cfg = GoNotificationConfig::default();
        for ev in [
            "playback",
            "strm",
            "organizer",
            "upload",
            "resource_subscriber",
            "account",
            "emby",
            "system",
        ] {
            assert!(is_notification_event_enabled(&default_cfg, ev));
        }
    }

    #[tokio::test]
    async fn d5_p1_6_wecom_invalidates_token_and_retries_once_on_40001_40014_42001() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let token_seq = Arc::new(AtomicUsize::new(0));
        let send_seq = Arc::new(AtomicUsize::new(0));

        let calls_srv = calls.clone();
        let token_srv = token_seq.clone();
        let send_srv = send_seq.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_owned();
                calls_srv.lock().unwrap().push(first_line.clone());

                let body = if first_line.contains("/cgi-bin/gettoken") {
                    let seq = token_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    format!(
                        r#"{{"errcode":0,"errmsg":"ok","access_token":"tok_{seq}","expires_in":7200}}"#
                    )
                } else if first_line.contains("/cgi-bin/message/send") {
                    let s = send_srv.fetch_add(1, Ordering::SeqCst);
                    match s {
                        // 1st send: 42001 expired token -> must refresh & retry
                        0 => r#"{"errcode":42001,"errmsg":"access_token expired"}"#.to_owned(),
                        // 2nd send (retry with tok_2): success
                        1 => r#"{"errcode":0,"errmsg":"ok"}"#.to_owned(),
                        // 3rd send (cached tok_2): success without extra gettoken
                        2 => r#"{"errcode":0,"errmsg":"ok"}"#.to_owned(),
                        // 4th send: 40001 invalid credential -> must refresh & retry
                        3 => r#"{"errcode":40001,"errmsg":"invalid credential"}"#.to_owned(),
                        // 5th send (retry with tok_3): success
                        4 => r#"{"errcode":0,"errmsg":"ok"}"#.to_owned(),
                        // 6th send: 40014 invalid access_token -> must refresh & retry
                        5 => r#"{"errcode":40014,"errmsg":"invalid access_token"}"#.to_owned(),
                        // 7th send (retry with tok_4): success
                        6 => r#"{"errcode":0,"errmsg":"ok"}"#.to_owned(),
                        // 8th send: 40003 non-token error -> must NOT retry
                        _ => r#"{"errcode":40003,"errmsg":"invalid userid"}"#.to_owned(),
                    }
                } else {
                    r#"{"errcode":0,"errmsg":"ok"}"#.to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let svc = NotificationService::new();
        let app = WeChatWorkAppNotificationConfig {
            corp_id: "ww_retry_corp".into(),
            secret: "ww_retry_sec".into(),
            agent_id: "1000099".into(),
            proxy_url: format!("http://{addr}"),
            ..Default::default()
        };
        let msg = RichNotificationMessage {
            title: "Alert".into(),
            content: "Body".into(),
            ..Default::default()
        };

        // 42001 -> invalidate tok_1 -> fetch tok_2 -> retry succeeds
        svc.send_wechat_work_app_to(&app, "@all", &msg)
            .await
            .unwrap();
        // Next send reuses cached tok_2 without calling gettoken
        svc.send_wechat_work_app_to(&app, "@all", &msg)
            .await
            .unwrap();
        // 40001 -> invalidate tok_2 -> fetch tok_3 -> retry succeeds
        svc.send_wechat_work_app_to(&app, "@all", &msg)
            .await
            .unwrap();
        // 40014 -> invalidate tok_3 -> fetch tok_4 -> retry succeeds
        svc.send_wechat_work_app_to(&app, "@all", &msg)
            .await
            .unwrap();
        // 40003 -> non-token error must fail without retrying or fetching tok_5
        let err = svc
            .send_wechat_work_app_to(&app, "@all", &msg)
            .await
            .unwrap_err();
        assert!(matches!(err, HexError::Upstream { code: 40003, .. }));

        server.abort();

        assert_eq!(token_seq.load(Ordering::SeqCst), 4);
        assert_eq!(send_seq.load(Ordering::SeqCst), 8);
        let recorded = calls.lock().unwrap();
        assert!(recorded[1].contains("access_token=tok_1"));
        assert!(recorded[3].contains("access_token=tok_2"));
        assert!(recorded[4].contains("access_token=tok_2"));
    }

    #[test]
    fn coalesced_arrival_messages_beautify_single_and_multi_episodes_movies_and_overflow() {
        let single_ep = build_coalesced_arrival_messages(&[ArrivalItem {
            key: "tv:999".into(),
            title: "古乐风华录".into(),
            media_type: "tv".into(),
            episode: "S01E11".into(),
            image: "https://image.tmdb.org/t/p/w780/backdrop.jpg".into(),
            link: "https://lux.example.com".into(),
            year: Some(2026),
            rating: Some(8.4),
            overview: "一部古风音乐奇幻剧集。".into(),
            quality: "2160P · DV · HEVC".into(),
            source: "每日更新".into(),
        }]);
        assert_eq!(single_ep.len(), 1);
        assert_eq!(single_ep[0].title, "📺 新剧入库 · 古乐风华录");
        assert_eq!(
            single_ep[0].image,
            "https://image.tmdb.org/t/p/w780/backdrop.jpg"
        );
        assert_eq!(single_ep[0].link, "https://lux.example.com");
        assert_eq!(
            single_ep[0].content,
            "第1季 第11集（S01E11）\n剧集 · 2026 · ★ 8.4 · 2160P · DV · HEVC\n来源：每日更新\n简介：一部古风音乐奇幻剧集。"
        );

        let multi_ep = build_coalesced_arrival_messages(&[
            ArrivalItem {
                key: "tv:999".into(),
                title: "古乐风华录".into(),
                media_type: "tv".into(),
                episode: "S01E17".into(),
                ..Default::default()
            },
            ArrivalItem {
                key: "tv:999".into(),
                title: "古乐风华录".into(),
                media_type: "tv".into(),
                episode: "S01E15".into(),
                ..Default::default()
            },
            ArrivalItem {
                key: "tv:999".into(),
                title: "古乐风华录".into(),
                media_type: "tv".into(),
                episode: "S01E16".into(),
                ..Default::default()
            },
            ArrivalItem {
                key: "tv:999".into(),
                title: "古乐风华录".into(),
                media_type: "tv".into(),
                episode: "S01E11".into(),
                ..Default::default()
            },
            ArrivalItem {
                key: "tv:999".into(),
                title: "古乐风华录".into(),
                media_type: "tv".into(),
                episode: "S01E15".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(multi_ep.len(), 1);
        assert_eq!(multi_ep[0].title, "📺 新剧入库 · 古乐风华录（+4 集）");
        assert!(
            multi_ep[0]
                .content
                .starts_with("已更新：S01E11、S01E15–E17（共 4 集）")
        );

        let movie = build_coalesced_arrival_messages(&[ArrivalItem {
            key: "movie:27205".into(),
            title: "盗梦空间".into(),
            media_type: "movie".into(),
            year: Some(2010),
            rating: Some(8.8),
            overview: "盗梦团队深入潜意识。".into(),
            image: "https://image.tmdb.org/t/p/w780/inception.jpg".into(),
            ..Default::default()
        }]);
        assert_eq!(movie.len(), 1);
        assert_eq!(movie[0].title, "🎬 新片入库 · 盗梦空间（2010）");
        assert_eq!(
            movie[0].content,
            "电影 · 2010 · ★ 8.8\n简介：盗梦团队深入潜意识。"
        );

        let overflow: Vec<ArrivalItem> = (1..=22)
            .map(|i| ArrivalItem {
                key: format!("movie:{i}"),
                title: format!("作品 {i}"),
                image: if i == 2 {
                    "https://img.example/cover.jpg".into()
                } else {
                    String::new()
                },
                link: if i == 3 {
                    "https://lux.example".into()
                } else {
                    String::new()
                },
                ..Default::default()
            })
            .collect();
        let summary = build_coalesced_arrival_messages(&overflow);
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].title, "✨ 媒体入库汇总（22 部作品 · 22 个文件）");
        assert_eq!(summary[0].image, "https://img.example/cover.jpg");
        assert_eq!(summary[0].link, "https://lux.example");
        assert!(summary[0].content.contains("· 作品 1"));
        assert!(summary[0].content.contains("· … 等共 22 部作品"));
    }

    #[test]
    fn wechat_work_card_description_styles_hierarchy_and_respects_byte_limit() {
        let html = safe_wechat_work_card_description(
            "第1季 第11集（S01E11）\n剧集 · 2026 · ★ 8.4\n来源：每日更新\n简介：测试 <script>&\"引号\"",
        );
        assert!(html.contains(r#"<div class="highlight">第1季 第11集（S01E11）</div>"#));
        assert!(html.contains(r#"<div class="normal">剧集 · 2026 · ★ 8.4</div>"#));
        assert!(html.contains(r#"<div class="gray">来源：每日更新</div>"#));
        assert!(html.contains("&lt;script&gt;&amp;&quot;引号&quot;"));
        assert!(html.len() <= 512);

        let long_text = format!("第1季 第1集\n简介：{}", "中".repeat(400));
        let truncated = safe_wechat_work_card_description(&long_text);
        assert!(truncated.len() <= 512);
        assert!(truncated.is_char_boundary(truncated.len()));

        let cut = truncate_utf8_bytes("📺 新剧入库 · 古乐风华录", 16);
        assert!(cut.len() <= 16);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn lux_events_map_to_canonical_hexgate_event_categories() {
        assert_eq!(canonical_notification_event("MEDIA_ADDED"), "emby");
        assert_eq!(canonical_notification_event("MEDIA_REMOVED"), "emby");
        assert_eq!(canonical_notification_event("SCAN_COMPLETED"), "emby");
        assert_eq!(canonical_notification_event("SCAN_FAILED"), "emby");
        assert_eq!(canonical_notification_event("METADATA_UPDATED"), "emby");
        assert_eq!(canonical_notification_event("JOB_FAILED"), "system");
        assert_eq!(canonical_notification_event("PLAYBACK_STARTED"), "playback");

        let cfg = GoNotificationConfig {
            enabled: true,
            events: vec!["emby".into(), "playback".into(), "system".into()],
            ..Default::default()
        };
        assert!(is_notification_event_enabled(&cfg, "MEDIA_ADDED"));
        assert!(is_notification_event_enabled(&cfg, "METADATA_UPDATED"));
        assert!(is_notification_event_enabled(&cfg, "JOB_FAILED"));
        assert!(is_notification_event_enabled(&cfg, "PLAYBACK_STOPPED"));
    }

    #[test]
    fn normalize_arrival_dedupe_key_matches_hexgate_and_emby_forms() {
        assert_eq!(
            normalize_arrival_dedupe_key("古乐风华录 (2026)", "S01E11"),
            normalize_arrival_dedupe_key("古乐风华录", "s01e11")
        );
        assert_eq!(
            normalize_arrival_dedupe_key("盗梦空间（2010）", ""),
            normalize_arrival_dedupe_key("盗梦空间", "")
        );
        assert_ne!(
            normalize_arrival_dedupe_key("古乐风华录", "S01E11"),
            normalize_arrival_dedupe_key("古乐风华录", "S01E12")
        );
        assert!(normalize_arrival_dedupe_key("   ", "").is_none());
    }

    #[test]
    fn wecom_news_article_always_uses_valid_url_and_omits_empty_picurl() {
        let plain = build_wecom_news_article("停止播放", "第一行\n第二行", None, None);
        assert_eq!(plain["title"], "停止播放");
        assert_eq!(plain["description"], "第一行\n第二行");
        assert_eq!(plain["url"], DEFAULT_WECOM_NEWS_URL);
        assert!(plain.get("picurl").is_none());

        let with_link = build_wecom_news_article(
            "停止播放",
            "第一行",
            Some("https://lux.example.com/item/1"),
            Some(""),
        );
        assert_eq!(with_link["url"], "https://lux.example.com/item/1");
        assert!(with_link.get("picurl").is_none());

        let with_image_only = build_wecom_news_article(
            "新剧入库",
            "更新 1 集",
            None,
            Some("https://image.tmdb.org/t/p/w780/backdrop.jpg"),
        );
        assert_eq!(
            with_image_only["url"],
            "https://image.tmdb.org/t/p/w780/backdrop.jpg"
        );
        assert_eq!(
            with_image_only["picurl"],
            "https://image.tmdb.org/t/p/w780/backdrop.jpg"
        );

        let empty_title = build_wecom_news_article("   ", "内容", None, None);
        assert_eq!(empty_title["title"], "Lux 通知");
    }

    #[tokio::test]
    async fn wecom_channels_and_app_always_send_news_format() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let captured: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cap_srv = captured.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                let Some(body_start) = header_end else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&raw[..body_start]).into_owned();
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < body_start + content_len {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let first_line = headers.lines().next().unwrap_or("");
                let resp_body = if first_line.contains("/cgi-bin/gettoken") {
                    r#"{"errcode":0,"errmsg":"ok","access_token":"tok-news-only","expires_in":7200}"#
                } else {
                    let kind = if first_line.contains("/cgi-bin/message/send") {
                        "app"
                    } else {
                        "webhook"
                    };
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(
                        &raw[body_start..body_start + content_len],
                    ) {
                        cap_srv.lock().unwrap().push((kind.into(), v));
                    }
                    r#"{"errcode":0,"errmsg":"ok"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let base = format!("http://{addr}");

        let svc = NotificationService::new();
        let wecom_app = WeChatWorkAppNotificationConfig {
            enabled: true,
            name: "qmby".into(),
            corp_id: "ww123".into(),
            agent_id: "1000002".into(),
            secret: "sec".into(),
            proxy_url: base.clone(),
            ..Default::default()
        };

        // 1. WeCom self-built app without image or link -> news (never text bubble)
        svc.send_wechat_work_app_to(
            &wecom_app,
            "@all",
            &RichNotificationMessage {
                title: "停止播放".into(),
                content: "进度 4.3%".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 2. WeCom self-built app with link only -> news (never textcard)
        svc.send_wechat_work_app_to(
            &wecom_app,
            "u1",
            &RichNotificationMessage {
                title: "扫描完成".into(),
                content: "新增 3 项".into(),
                link: "https://lux.example.com".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 3. WeCom group robot webhook plain send -> news
        let hook = NotificationChannel::WeCom {
            webhook_url: format!("{base}/wecom-webhook"),
        };
        svc.send(
            &hook,
            &NotificationMessage {
                title: "普通通知".into(),
                body: "纯文本内容".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // 4. WeCom group robot webhook rich send without image -> news
        svc.send_rich_to_channel(
            &hook,
            &RichNotificationPayload::new("系统告警", "无图内容").with_markdown(true),
        )
        .await
        .unwrap();

        server.abort();

        let records = captured.lock().unwrap();
        assert_eq!(records.len(), 4);
        for (kind, payload) in records.iter() {
            assert_eq!(
                payload["msgtype"], "news",
                "{kind} payload must always use news: {payload}"
            );
            let article = &payload["news"]["articles"][0];
            assert!(
                article["url"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://")),
                "news article url must be valid http(s): {payload}"
            );
            assert!(
                article.get("picurl").is_none(),
                "picurl should be omitted when absent: {payload}"
            );
        }
        assert_eq!(
            records[1].1["news"]["articles"][0]["url"],
            "https://lux.example.com"
        );
    }

    #[tokio::test]
    async fn f33_redact_url_for_error_strips_tokens_and_post_errors_never_leak_secrets() {
        let tg_secret = "123456:AAH-TG-TOP-SECRET-TOKEN";
        let tg_url = format!("https://api.telegram.org/bot{tg_secret}/sendMessage?chat_id=1");
        let tg_redacted = redact_url_for_error(&tg_url);
        assert_eq!(tg_redacted, "https://api.telegram.org");
        assert!(!tg_redacted.contains(tg_secret));

        let sc_key = "SCT999888SERVERCHANSECRET";
        let sc_url = format!("https://12345.push.ft07.com/send/{sc_key}.send");
        let sc_redacted = redact_url_for_error(&sc_url);
        assert_eq!(sc_redacted, "https://12345.push.ft07.com");
        assert!(!sc_redacted.contains(sc_key));

        let wecom_secret = "WECOM_SUPER_SECRET_XYZ";
        let wecom_url = format!(
            "https://qyapi.weixin.qq.com/cgi-bin/gettoken?corpid=ww123&corpsecret={wecom_secret}"
        );
        let wecom_redacted = redact_url_for_error(&wecom_url);
        assert_eq!(wecom_redacted, "https://qyapi.weixin.qq.com");
        assert!(!wecom_redacted.contains(wecom_secret));

        let custom_port_url =
            format!("https://qyapi.weixin.qq.com:8443/cgi-bin/gettoken?corpsecret={wecom_secret}");
        assert_eq!(
            redact_url_for_error(&custom_port_url),
            "https://qyapi.weixin.qq.com:8443"
        );

        // Verify malformed URL never echoes raw secrets either
        assert_eq!(
            redact_url_for_error("not-a-url?corpsecret=SECRET"),
            "<redacted-url>"
        );

        // Verify HTTP error from `post_raw_json` redacts bot token from error string
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let svc = NotificationService::new();
        let err = svc
            .post_raw_json(
                &format!("http://{addr}/bot{tg_secret}/sendMessage?corpsecret={wecom_secret}"),
                b"{}".to_vec(),
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains(tg_secret), "error leaked TG token: {msg}");
        assert!(
            !msg.contains(wecom_secret),
            "error leaked WeCom secret: {msg}"
        );
        assert!(
            msg.contains(&format!("http://{addr}")),
            "expected host in error: {msg}"
        );
        srv.abort();
    }
}
