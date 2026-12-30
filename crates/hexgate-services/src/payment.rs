//! Payment gateway, order ledger, AES-256-GCM provisioning crypto, Emby fulfillment,
//! partial/full refunds, and background reconciliation service (Go 1:1 parity).

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use chrono::{Duration as ChronoDuration, Local, NaiveTime, TimeZone, Utc};
use hexgate_core::crypto_util::{hash_portal_password, hmac_sha256};
use hexgate_core::host_bridges::{
    HostClearDisabledOutcome, HostProvisionUserRequest, HostUserProvisioningBridge,
};
use hexgate_core::{EmbyConfig, HexError, PaymentConfig, PaymentXorPayConfig, Result};
use hexgate_db::{PaymentEventRow, Store};
use md5::{Digest as _, Md5};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::FromRow;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, warn};
use uuid::Uuid;

use crate::economy::{
    AdjustGranulesRequest, BAN_REASON_EXPIRED_GRACE, BAN_REASON_REFUND_REVOKED, EconomyService,
    OrderRefundedPointsEvent, TX_TYPE_ORDER_POINTS_HOLD, TX_TYPE_ORDER_POINTS_UNHOLD,
    adjust_granules_tx, calculate_points_discount, enable_emby_user_with_retry,
};
use crate::emby_client::EmbyHttpClient;
use crate::notification::{NotificationService, RichNotificationPayload};

const PROVISIONING_HKDF_INFO: &[u8] = b"hexgate-payment-provisioning-v1";
const ORDER_ID_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const MAX_AUTO_GRANT_ATTEMPTS: i64 = 5;

/// Grace delay before the reconciler pulls a `pay_status='paid' AND grant_status='none'` order
/// so an in-flight synchronous/background grant is not raced immediately after callback commit.
pub const UNGRANTED_PAID_GRACE_SECS: i64 = 15;

/// Threshold after which a `pay_status='paid' AND grant_status='pending'` order is considered stuck.
pub const STUCK_PENDING_GRANT_SECS: i64 = 300;

/// Exponential backoff intervals for failed grant retries (attempts 1..=4, stops at 5).
pub const GRANT_RETRY_BACKOFF_SECS: [i64; 4] = [60, 300, 900, 3600];

// Normalized remote payment statuses returned by upstream gateway query.
pub const REMOTE_STATUS_NOT_EXIST: &str = "not_exist";
pub const REMOTE_STATUS_PENDING: &str = "pending";
pub const REMOTE_STATUS_PAID: &str = "paid";
pub const REMOTE_STATUS_EXPIRED: &str = "expired";
pub const REMOTE_STATUS_FEE_ERROR: &str = "fee_error";

// Payment event types
pub const EVENT_CREATED: &str = "created";
pub const EVENT_PROVIDER_CREATED: &str = "provider_created";
pub const EVENT_NOTIFY_RECEIVED: &str = "notify_received";
pub const EVENT_NOTIFY_REJECTED: &str = "notify_rejected";
pub const EVENT_QUERY_SYNCED: &str = "query_synced";
pub const EVENT_PAID: &str = "paid";
pub const EVENT_LATE_PAID: &str = "late_paid";
pub const EVENT_EXPIRED: &str = "expired";
pub const EVENT_CLOSED: &str = "closed";
pub const EVENT_GRANT_STARTED: &str = "grant_started";
pub const EVENT_GRANT_SUCCEEDED: &str = "grant_succeeded";
pub const EVENT_GRANT_FAILED: &str = "grant_failed";
pub const EVENT_ECONOMY_SETTLED: &str = "economy_settled";
pub const EVENT_REFUNDED: &str = "refunded";
pub const EVENT_PARTIAL_REFUNDED: &str = "partial_refunded";
pub const EVENT_REFUND_FAILED: &str = "refund_failed";
pub const EVENT_ENTITLEMENT_REVOKED: &str = "entitlement_revoked";

/// Built-in reserved usernames blocked on `plan_new` registration (case-insensitive).
pub const DEFAULT_RESERVED_USERNAMES: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "system",
    "emby",
    "jellyfin",
    "hexgate",
    "guest",
    "anonymous",
    "support",
    "staff",
    "moderator",
    "mod",
    "superadmin",
    "owner",
    "operator",
    "null",
    "undefined",
];

/// Returns true if `username` matches a built-in or configured reserved username (case-insensitive).
pub fn is_reserved_username(username: &str, extra_reserved: &[String]) -> bool {
    let u = username.trim();
    if u.is_empty() {
        return true;
    }
    if DEFAULT_RESERVED_USERNAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(u))
    {
        return true;
    }
    extra_reserved
        .iter()
        .any(|r| !r.trim().is_empty() && r.trim().eq_ignore_ascii_case(u))
}

/// Validate `plan_new` username characters & length matching Go `UsernamePattern` (`2..=40` chars,
/// ASCII letters/digits, `.`, `_`, `-`, or CJK unified ideographs).
pub fn is_valid_plan_new_username(username: &str) -> bool {
    let u = username.trim();
    let char_count = u.chars().count();
    if !(2..=40).contains(&char_count) {
        return false;
    }
    u.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | '_' | '-')
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
    })
}

// =============================================================================
// AES-256-GCM Provisioning Crypto (Go crypto.go 1:1 parity)
// =============================================================================

/// Short-lived credentials for a `plan_new` order, encrypted with AES-256-GCM at creation
/// and wiped permanently once provisioned or expired/closed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisioningPayload {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
}

/// Derive a 32-byte AES-256 key from `master_secret` using RFC 5869 HKDF-SHA256
/// with empty salt and info `"hexgate-payment-provisioning-v1"` (identical to Go `hkdf.Key`).
pub fn derive_provisioning_key(master_secret: &[u8]) -> Result<[u8; 32]> {
    if master_secret.is_empty() {
        return Err(HexError::InvalidInput("master secret is empty".into()));
    }
    // HKDF-Extract(salt=0^32, IKM=master_secret)
    let zero_salt = [0u8; 32];
    let prk = hmac_sha256(&zero_salt, master_secret);
    // HKDF-Expand(PRK, info, L=32) -> T(1) = HMAC(PRK, info || 0x01)
    let mut msg = Vec::with_capacity(PROVISIONING_HKDF_INFO.len() + 1);
    msg.extend_from_slice(PROVISIONING_HKDF_INFO);
    msg.push(1u8);
    Ok(hmac_sha256(&prk, &msg))
}

/// Encrypt a [`ProvisioningPayload`] using AES-256-GCM, returning base64url (no padding)
/// of `12-byte nonce || ciphertext || 16-byte tag`.
pub fn encrypt_provisioning_payload(
    key: &[u8; 32],
    payload: &ProvisioningPayload,
) -> Result<String> {
    let plaintext = serde_json::to_vec(payload)
        .map_err(|e| HexError::Serialization(format!("marshal provisioning payload: {e}")))?;
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| HexError::Other(format!("aes-256-gcm init: {e}")))?;
    let mut nonce_bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_ref())
        .map_err(|_| HexError::Other("aes-256-gcm encryption failed".into()))?;
    let mut sealed = Vec::with_capacity(12 + ciphertext.len());
    sealed.extend_from_slice(&nonce_bytes);
    sealed.extend_from_slice(&ciphertext);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed))
}

/// Decrypt a base64url AES-256-GCM provisioning payload.
pub fn decrypt_provisioning_payload(key: &[u8; 32], encoded: &str) -> Result<ProvisioningPayload> {
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return Err(HexError::InvalidInput(
            "provisioning payload is empty".into(),
        ));
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|e| HexError::Parse(format!("decode provisioning payload: {e}")))?;
    if raw.len() < 12 + 16 {
        return Err(HexError::Parse("provisioning payload is truncated".into()));
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| HexError::Other(format!("aes-256-gcm init: {e}")))?;
    let nonce_bytes: [u8; 12] = raw[..12]
        .try_into()
        .map_err(|_| HexError::Parse("invalid provisioning nonce length".into()))?;
    let nonce = Nonce::from(nonce_bytes);
    let plaintext = cipher
        .decrypt(&nonce, &raw[12..])
        .map_err(|_| HexError::Auth("decrypt provisioning payload failed".into()))?;
    serde_json::from_slice(&plaintext)
        .map_err(|e| HexError::Parse(format!("unmarshal provisioning payload: {e}")))
}

pub fn generate_order_id() -> String {
    let mut b = [0u8; 6];
    rand::rngs::OsRng.fill_bytes(&mut b);
    let suffix: String = b
        .iter()
        .map(|byte| ORDER_ID_ALPHABET[(*byte as usize) % ORDER_ID_ALPHABET.len()] as char)
        .collect();
    format!("HG{}{}", Utc::now().format("%y%m%d%H%M%S"), suffix)
}

pub fn generate_refund_id() -> String {
    let mut b = [0u8; 6];
    rand::rngs::OsRng.fill_bytes(&mut b);
    let suffix: String = b
        .iter()
        .map(|byte| ORDER_ID_ALPHABET[(*byte as usize) % ORDER_ID_ALPHABET.len()] as char)
        .collect();
    format!("RF{}{}", Utc::now().format("%y%m%d%H%M%S"), suffix)
}

/// Format integer cents as exact 2-decimal Yuan string (`1500 -> "15.00"`, `1 -> "0.01"`).
pub fn cents_to_yuan(cents: i64) -> String {
    let neg = cents < 0;
    let abs = cents.unsigned_abs();
    let yuan = abs / 100;
    let rem = abs % 100;
    if neg {
        format!("-{yuan}.{rem:02}")
    } else {
        format!("{yuan}.{rem:02}")
    }
}

/// Build an Alipay mobile app launch deeplink from a QR URL.
pub fn alipay_deeplink(qr_url: &str) -> String {
    let trimmed = qr_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(
        "alipays://platformapi/startapp?appId=20000067&url={}",
        urlencoding::encode(trimmed)
    )
}

/// Normalize a configured public base URL by trimming whitespace/trailing slashes and
/// prepending `http://` when no scheme (`http://` / `https://`) is present.
pub fn normalize_public_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let candidate = if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return String::new();
        }
        trimmed.to_owned()
    } else {
        // Reject non-HTTP URI schemes such as `javascript:...` or `data:...` while still
        // accepting bare `host:port` values.
        if let Some((prefix, rest)) = trimmed.split_once(':')
            && !prefix.is_empty()
            && prefix.bytes().all(|b| b.is_ascii_alphabetic())
            && !rest.starts_with(|c: char| c.is_ascii_digit())
            && !trimmed.starts_with('[')
        {
            return String::new();
        }
        format!("http://{trimmed}")
    };
    let Ok(parsed) = reqwest::Url::parse(&candidate) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return String::new();
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    if host.is_empty() {
        return String::new();
    }
    match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    }
}

/// Classify a payment callback URL for go-live readiness: `"pass" | "warn" | "fail"`.
pub fn inspect_notify_url(raw_url: &str) -> (&'static str, String) {
    let s = raw_url.trim();
    if s.is_empty() {
        return (
            "fail",
            "未配置回调公网地址（notify_base_url 或系统公网地址），支付平台无法回调".into(),
        );
    }
    let Ok(parsed) = reqwest::Url::parse(s) else {
        return ("fail", format!("回调地址格式无效: {s}"));
    };
    let scheme = parsed.scheme();
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return ("fail", format!("回调地址格式无效: {s}"));
    };
    if (scheme != "http" && scheme != "https") || host.is_empty() {
        return ("fail", format!("回调地址格式无效: {s}"));
    }
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".lan") {
        return (
            "fail",
            format!("回调地址指向本机/局域网域名（{host}），外网支付平台无法访问"),
        );
    }
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        let is_private = match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                let is_ula = (seg0 & 0xfe00) == 0xfc00;
                let is_link_local = (seg0 & 0xffc0) == 0xfe80;
                let mapped_private = v6.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
                });
                v6.is_loopback() || v6.is_unspecified() || is_ula || is_link_local || mapped_private
            }
        };
        if is_private {
            return (
                "fail",
                format!("回调地址指向内网/回环 IP（{host}），外网支付平台无法访问"),
            );
        }
    }
    if scheme == "http" {
        return (
            "warn",
            format!("回调地址使用明文 HTTP（{s}），建议升级为 HTTPS 以保障回调传输安全"),
        );
    }
    ("pass", format!("回调地址已就绪（公网 HTTPS）：{s}"))
}

// =============================================================================
// Outbound XorPayClient & EPay Gateway Helpers
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreatePayRequest {
    pub order_id: String,
    pub name: String,
    pub pay_type: String,
    pub amount_cents: i64,
    pub notify_url: String,
    #[serde(default)]
    pub order_uid: String,
    #[serde(default)]
    pub more: String,
    #[serde(default)]
    pub expire_seconds: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreatePayResponse {
    pub provider_order_id: String,
    pub qr_code: String,
    pub pay_url: String,
    pub expire_in: i64,
    pub raw: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryPayResponse {
    pub status: String,
    pub raw_status: String,
    pub provider_order_id: String,
    pub raw: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotifyPayload {
    pub provider_order_id: String,
    pub order_id: String,
    pub pay_price_cents: i64,
    pub pay_price_raw: String,
    pub pay_time_raw: String,
    pub more: String,
    pub detail: String,
    pub raw: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefundGatewayResponse {
    pub success: bool,
    pub message: String,
    pub raw: String,
}

/// Real outbound HTTP client for XorPay (`POST /api/pay/{aid}`, `GET /api/query2/{aid}`,
/// `POST /api/refund/{aoid}`).
#[derive(Clone)]
pub struct XorPayClient {
    cfg: PaymentXorPayConfig,
    http: reqwest::Client,
}

impl XorPayClient {
    pub fn new(cfg: PaymentXorPayConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_default();
        Self { cfg, http }
    }

    pub fn with_http(cfg: PaymentXorPayConfig, http: reqwest::Client) -> Self {
        Self { cfg, http }
    }

    pub fn is_configured(&self) -> bool {
        !self.cfg.aid.trim().is_empty() && !self.cfg.app_secret.trim().is_empty()
    }

    pub fn sign_create(
        &self,
        name: &str,
        pay_type: &str,
        price: &str,
        order_id: &str,
        notify_url: &str,
    ) -> String {
        md5_lower_hex(&[
            name,
            pay_type,
            price,
            order_id,
            notify_url,
            self.cfg.app_secret.trim(),
        ])
    }

    pub fn sign_notify(
        &self,
        aoid: &str,
        order_id: &str,
        pay_price: &str,
        pay_time: &str,
    ) -> String {
        sign_xorpay_callback(
            aoid,
            order_id,
            pay_price,
            pay_time,
            self.cfg.app_secret.trim(),
        )
    }

    pub fn sign_query(&self, order_id: &str) -> String {
        md5_lower_hex(&[order_id, self.cfg.app_secret.trim()])
    }

    pub fn sign_refund(&self, price: &str) -> String {
        md5_lower_hex(&[price, self.cfg.app_secret.trim()])
    }

    pub async fn create_order(&self, req: &CreatePayRequest) -> Result<CreatePayResponse> {
        let aid = self.cfg.aid.trim();
        let secret = self.cfg.app_secret.trim();
        if aid.is_empty() || secret.is_empty() {
            return Err(HexError::Config("XorPay 未配置 aid 或 app_secret".into()));
        }
        if req.amount_cents <= 0 {
            return Err(HexError::InvalidInput("订单金额必须大于 0".into()));
        }
        let pay_type = if req.pay_type.trim().is_empty() {
            self.cfg.effective_pay_type()
        } else {
            req.pay_type.trim().to_ascii_lowercase()
        };
        let price = cents_to_yuan(req.amount_cents);
        let sign = self.sign_create(&req.name, &pay_type, &price, &req.order_id, &req.notify_url);

        let mut form: Vec<(&str, String)> = vec![
            ("name", req.name.clone()),
            ("pay_type", pay_type.clone()),
            ("price", price),
            ("order_id", req.order_id.clone()),
            ("notify_url", req.notify_url.clone()),
            ("sign", sign),
        ];
        if !req.order_uid.trim().is_empty() {
            form.push(("order_uid", req.order_uid.trim().to_owned()));
        }
        if !req.more.trim().is_empty() {
            form.push(("more", req.more.trim().to_owned()));
        }
        if req.expire_seconds > 0 {
            form.push(("expire", req.expire_seconds.to_string()));
        }

        let endpoint = format!(
            "{}/api/pay/{}",
            self.cfg.effective_api_base(),
            urlencoding::encode(aid)
        );
        let resp = self
            .http
            .post(&endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("调用 XorPay 下单失败: {e}")))?;
        let status_code = resp.status().as_u16();
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(format!("读取 XorPay 响应失败: {e}")))?;
        if !(200..300).contains(&status_code) {
            return Err(HexError::Upstream {
                code: status_code as i64,
                message: format!("XorPay HTTP {status_code}: {}", raw.trim()),
            });
        }

        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| HexError::Parse(format!("解析 XorPay 下单响应失败: {e}")))?;
        let status = parsed
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match status.as_str() {
            "ok" => {
                let qr = parsed
                    .pointer("/info/qr")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let aoid = parsed
                    .get("aoid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let expire_in = parsed.get("expire_in").and_then(Value::as_i64).unwrap_or(0);
                let pay_url = if pay_type == "alipay" && !qr.is_empty() {
                    alipay_deeplink(&qr)
                } else {
                    String::new()
                };
                Ok(CreatePayResponse {
                    provider_order_id: aoid,
                    qr_code: qr,
                    pay_url,
                    expire_in,
                    raw,
                })
            }
            "fee_error" => Err(HexError::Upstream {
                code: 402,
                message: "支付通道手续费余额不足 (fee_error)".into(),
            }),
            "sign_error" => Err(HexError::Auth("支付通道签名错误 (sign_error)".into())),
            "order_exist" => Err(HexError::InvalidInput(
                "支付通道订单号已存在 (order_exist)".into(),
            )),
            "app_off" => Err(HexError::Config("支付通道应用未启用 (app_off)".into())),
            other => {
                let msg = parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(other);
                Err(HexError::Upstream {
                    code: 0,
                    message: format!("XorPay 下单拒绝: {msg}"),
                })
            }
        }
    }

    pub async fn query_order(&self, order_id: &str) -> Result<QueryPayResponse> {
        let aid = self.cfg.aid.trim();
        let secret = self.cfg.app_secret.trim();
        let order_id = order_id.trim();
        if aid.is_empty() || secret.is_empty() {
            return Err(HexError::Config("XorPay 未配置 aid 或 app_secret".into()));
        }
        if order_id.is_empty() {
            return Err(HexError::InvalidInput("order_id 不能为空".into()));
        }
        let sign = self.sign_query(order_id);
        let endpoint = format!(
            "{}/api/query2/{}?order_id={}&sign={}",
            self.cfg.effective_api_base(),
            urlencoding::encode(aid),
            urlencoding::encode(order_id),
            urlencoding::encode(&sign),
        );
        let resp = self
            .http
            .get(&endpoint)
            .send()
            .await
            .map_err(|e| HexError::Network(format!("调用 XorPay 查询失败: {e}")))?;
        let status_code = resp.status().as_u16();
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(format!("读取 XorPay 查询响应失败: {e}")))?;
        if !(200..300).contains(&status_code) {
            return Err(HexError::Upstream {
                code: status_code as i64,
                message: format!("XorPay 查询 HTTP {status_code}: {}", raw.trim()),
            });
        }
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| HexError::Parse(format!("解析 XorPay 查询响应失败: {e}")))?;
        let raw_status = parsed
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let aoid = parsed
            .get("aoid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let normalized = match raw_status.as_str() {
            "payed" | "success" => REMOTE_STATUS_PAID,
            "new" => REMOTE_STATUS_PENDING,
            "expire" => REMOTE_STATUS_EXPIRED,
            "fee_error" => REMOTE_STATUS_FEE_ERROR,
            "not_exist" => REMOTE_STATUS_NOT_EXIST,
            "sign_error" => return Err(HexError::Auth("支付通道签名错误 (sign_error)".into())),
            other => {
                return Err(HexError::Upstream {
                    code: 0,
                    message: format!("XorPay 返回未知订单状态: {other}"),
                });
            }
        };
        Ok(QueryPayResponse {
            status: normalized.into(),
            raw_status,
            provider_order_id: aoid,
            raw,
        })
    }

    pub fn verify_notify(&self, params: &BTreeMap<String, String>) -> Result<NotifyPayload> {
        verify_xorpay_notify_params(params, self.cfg.app_secret.trim())
    }

    pub async fn refund(
        &self,
        provider_order_id: &str,
        amount_cents: i64,
    ) -> Result<RefundGatewayResponse> {
        let secret = self.cfg.app_secret.trim();
        let aoid = provider_order_id.trim();
        if secret.is_empty() {
            return Err(HexError::Config("XorPay 未配置 app_secret".into()));
        }
        if aoid.is_empty() {
            return Err(HexError::InvalidInput("缺少渠道订单号 aoid".into()));
        }
        if amount_cents <= 0 {
            return Err(HexError::InvalidInput("退款金额必须大于 0".into()));
        }
        let price = cents_to_yuan(amount_cents);
        let sign = self.sign_refund(&price);
        let endpoint = format!(
            "{}/api/refund/{}",
            self.cfg.effective_api_base(),
            urlencoding::encode(aoid)
        );
        let resp = self
            .http
            .post(&endpoint)
            .form(&[("price", price.as_str()), ("sign", sign.as_str())])
            .send()
            .await
            .map_err(|e| HexError::Network(format!("调用 XorPay 退款失败: {e}")))?;
        let status_code = resp.status().as_u16();
        let raw = resp
            .text()
            .await
            .map_err(|e| HexError::Network(format!("读取 XorPay 退款响应失败: {e}")))?;
        if !(200..300).contains(&status_code) {
            return Err(HexError::Upstream {
                code: status_code as i64,
                message: format!("XorPay 退款 HTTP {status_code}: {}", raw.trim()),
            });
        }
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| HexError::Parse(format!("解析 XorPay 退款响应失败: {e}")))?;
        let status = parsed
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let msg = parsed
            .get("message")
            .or_else(|| parsed.get("info"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if status == "ok" || status == "success" {
            return Ok(RefundGatewayResponse {
                success: true,
                message: msg,
                raw,
            });
        }
        if status == "sign_error" {
            return Err(HexError::Auth("支付通道签名错误 (sign_error)".into()));
        }
        let err_msg = if msg.is_empty() { status } else { msg };
        Err(HexError::Upstream {
            code: 0,
            message: format!("XorPay 退款失败: {err_msg}"),
        })
    }
}

/// Build a signed EPay redirect checkout URL (`submit.php`).
pub fn build_epay_pay_url(
    gateway_base: &str,
    pid: &str,
    secret: &str,
    req: &CreatePayRequest,
    return_url: &str,
) -> String {
    let mut params = BTreeMap::new();
    params.insert("pid".into(), pid.trim().to_owned());
    params.insert("type".into(), req.pay_type.trim().to_owned());
    params.insert("out_trade_no".into(), req.order_id.trim().to_owned());
    params.insert("notify_url".into(), req.notify_url.trim().to_owned());
    if !return_url.trim().is_empty() {
        params.insert("return_url".into(), return_url.trim().to_owned());
    }
    params.insert("name".into(), req.name.trim().to_owned());
    params.insert("money".into(), cents_to_yuan(req.amount_cents));
    let sign = sign_epay_params(&params, secret);
    params.insert("sign".into(), sign);
    params.insert("sign_type".into(), "MD5".into());
    let qs = params
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let mut base = gateway_base.trim().trim_end_matches('/');
    const SUBMIT_SUFFIX: &[u8] = b"/submit.php";
    let base_bytes = base.as_bytes();
    if base_bytes.len() >= SUBMIT_SUFFIX.len()
        && base_bytes[base_bytes.len() - SUBMIT_SUFFIX.len()..].eq_ignore_ascii_case(SUBMIT_SUFFIX)
    {
        base = base[..base_bytes.len() - SUBMIT_SUFFIX.len()].trim_end_matches('/');
    }
    format!("{base}/submit.php?{qs}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpayNotifyPayload {
    pub out_trade_no: String,
    pub trade_no: String,
    pub trade_status: String,
    pub money_cents: i64,
    pub money_raw: String,
}

/// Strictly verify an EPay callback payload:
/// - Signature must match.
/// - `out_trade_no` must be non-empty.
/// - `money` MUST be present and parse to positive cents (NEVER optional!).
pub fn verify_epay_notify_params(
    params: &BTreeMap<String, String>,
    secret: &str,
) -> Result<EpayNotifyPayload> {
    if secret.trim().is_empty() {
        return Err(HexError::Config("EPay secret is not configured".into()));
    }
    let sign = params.get("sign").map(String::as_str).unwrap_or("").trim();
    if sign.is_empty() || !verify_epay_signature(params, secret, sign) {
        return Err(HexError::Auth("invalid epay signature".into()));
    }
    let out_trade_no = params
        .get("out_trade_no")
        .map(|s| s.trim())
        .unwrap_or_default()
        .to_owned();
    if out_trade_no.is_empty() {
        return Err(HexError::InvalidInput("out_trade_no is required".into()));
    }
    let money_raw = params
        .get("money")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HexError::InvalidInput("missing required money parameter in callback".into())
        })?
        .to_owned();
    let money_cents = parse_yuan_to_cents(&money_raw)?;
    if money_cents <= 0 {
        return Err(HexError::InvalidInput(
            "callback money must be positive".into(),
        ));
    }
    let trade_no = params
        .get("trade_no")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let trade_status = params
        .get("trade_status")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    Ok(EpayNotifyPayload {
        out_trade_no,
        trade_no,
        trade_status,
        money_cents,
        money_raw,
    })
}

/// Strictly verify a XorPay callback payload:
/// - `aoid`, `order_id`, `pay_price`, `pay_time`, `sign` must all be non-empty.
/// - Signature must match in constant time.
/// - `pay_price` must parse to positive cents.
pub fn verify_xorpay_notify_params(
    params: &BTreeMap<String, String>,
    app_secret: &str,
) -> Result<NotifyPayload> {
    if app_secret.trim().is_empty() {
        return Err(HexError::Config(
            "XorPay app_secret is not configured".into(),
        ));
    }
    let aoid = params.get("aoid").map(|s| s.trim()).unwrap_or_default();
    let order_id = params.get("order_id").map(|s| s.trim()).unwrap_or_default();
    let pay_price = params
        .get("pay_price")
        .or_else(|| params.get("money"))
        .map(|s| s.trim())
        .unwrap_or_default();
    let pay_time = params.get("pay_time").map(|s| s.trim()).unwrap_or_default();
    let sign = params.get("sign").map(|s| s.trim()).unwrap_or_default();
    if aoid.is_empty()
        || order_id.is_empty()
        || pay_price.is_empty()
        || pay_time.is_empty()
        || sign.is_empty()
    {
        return Err(HexError::InvalidInput(
            "missing required XorPay callback fields (aoid/order_id/pay_price/pay_time/sign)"
                .into(),
        ));
    }
    if !verify_xorpay_signature(aoid, order_id, pay_price, pay_time, app_secret.trim(), sign) {
        return Err(HexError::Auth("invalid xorpay callback signature".into()));
    }
    let cents = parse_yuan_to_cents(pay_price)?;
    if cents <= 0 {
        return Err(HexError::InvalidInput(
            "xorpay pay_price must be positive".into(),
        ));
    }
    Ok(NotifyPayload {
        provider_order_id: aoid.to_owned(),
        order_id: order_id.to_owned(),
        pay_price_cents: cents,
        pay_price_raw: pay_price.to_owned(),
        pay_time_raw: pay_time.to_owned(),
        more: params.get("more").cloned().unwrap_or_default(),
        detail: params.get("detail").cloned().unwrap_or_default(),
        raw: serde_json::to_string(params).unwrap_or_default(),
    })
}

// =============================================================================
// Sliding Window Rate Limiter (Go payment.SlidingWindowLimiter)
// =============================================================================

#[derive(Clone)]
pub struct SlidingWindowLimiter {
    limit: usize,
    window: Duration,
    hits: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
}

impl SlidingWindowLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn allow(&self, key: &str) -> bool {
        self.allow_at(key, Instant::now())
    }

    pub fn allow_at(&self, key: &str, now: Instant) -> bool {
        if self.limit == 0 {
            return true;
        }
        let Ok(mut map) = self.hits.lock() else {
            return true;
        };
        let cutoff = now.checked_sub(self.window);
        let entry = map.entry(key.to_owned()).or_default();
        if let Some(c) = cutoff {
            entry.retain(|ts| *ts > c);
        }
        if entry.len() >= self.limit {
            return false;
        }
        entry.push(now);
        if map.len() > 4096
            && let Some(c) = cutoff
        {
            map.retain(|_, v| v.last().is_some_and(|t| *t > c));
        }
        true
    }
}

// =============================================================================
// Public Data Models (Existing Preserved + Extended Go Parity Structs)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PaymentProductRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub product_type: String,
    pub price_cents: i64,
    pub currency: String,
    pub duration_days: i64,
    pub group_id: String,
    pub library_scope: String,
    pub badge: String,
    pub features_json: String,
    pub enabled: bool,
    pub sort_order: i64,
    pub stock: i64,
    pub reserved: i64,
    pub sold: i64,
    pub per_user_limit: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PaymentOrderRow {
    pub order_id: String,
    pub product_id: String,
    pub product_name: String,
    pub product_type: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub original_amount_cents: i64,
    pub points_used: i64,
    pub points_discount_cents: i64,
    pub amount_cents: i64,
    pub refunded_cents: i64,
    pub currency: String,
    pub provider: String,
    pub pay_type: String,
    pub provider_order_id: String,
    pub pay_status: String,
    pub grant_status: String,
    pub expires_at: String,
    pub paid_at: Option<String>,
    pub granted_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateOrderRequest {
    pub product_id: String,
    #[serde(default)]
    pub product_name: String,
    #[serde(default = "default_product_type")]
    pub product_type: String,
    pub emby_user_id: String,
    #[serde(default)]
    pub emby_user_name: String,
    /// Deprecated client hint; ignored in favor of authoritative DB product price.
    #[serde(default)]
    pub amount_cents: i64,
    #[serde(default)]
    pub points_used: i64,
    /// Deprecated client hint; ignored in favor of server-computed discount.
    #[serde(default)]
    pub points_discount_cents: i64,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_pay_type")]
    pub pay_type: String,
}

/// Extended checkout request supporting `plan_new` provisioning (AES-256-GCM encrypted credentials),
/// IP rate-limiting, pending-order limits, and live gateway order creation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateOrderFullRequest {
    pub product_id: String,
    #[serde(default)]
    pub emby_user_id: String,
    #[serde(default)]
    pub emby_user_name: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub client_ip: String,
    #[serde(default)]
    pub points_used: i64,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub pay_type: String,
    #[serde(default)]
    pub call_gateway: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateOrderFullOutput {
    pub summary: OrderSummary,
    pub provider_order_id: String,
    pub qr_code: String,
    pub pay_url: String,
    pub alipay_deeplink: String,
}

fn default_provider() -> String {
    "epay".into()
}
fn default_pay_type() -> String {
    "alipay".into()
}
fn default_product_type() -> String {
    "renew".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderSummary {
    pub order_id: String,
    pub order_no: String,
    pub pay_status: String,
    pub grant_status: String,
    pub original_amount_cents: i64,
    pub points_used: i64,
    pub points_discount_cents: i64,
    pub payable_cents: i64,
    pub provider: String,
    pub query_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscountPreview {
    pub product_id: String,
    pub original_amount_cents: i64,
    pub points_used: i64,
    pub points_discount_cents: i64,
    pub payable_cents: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentStats {
    pub total_orders: i64,
    pub paid_orders: i64,
    pub total_revenue_cents: i64,
    pub total_refunded_cents: i64,
    pub pending_grant_orders: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkPaidOutcome {
    pub order_id: String,
    pub transitioned: bool,
    pub already_paid: bool,
    pub late_payment: bool,
    #[serde(default)]
    pub manual_review: bool,
    #[serde(default)]
    pub grant_status: String,
    pub verify_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyHandleResult {
    pub order_id: String,
    pub transitioned: bool,
    pub already_paid: bool,
    pub late_payment: bool,
    pub granted: bool,
    pub ignored_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefundOrderRequest {
    pub order_id: String,
    /// `<= 0` defaults to full remaining refundable amount.
    #[serde(default)]
    pub amount_cents: i64,
    #[serde(default)]
    pub reason: String,
    #[serde(default = "default_true_flag")]
    pub revoke_entitlement: bool,
    #[serde(default = "default_true_flag")]
    pub call_gateway: bool,
    #[serde(default)]
    pub operator: String,
}

impl Default for RefundOrderRequest {
    fn default() -> Self {
        Self {
            order_id: String::new(),
            amount_cents: 0,
            reason: String::new(),
            revoke_entitlement: true,
            call_gateway: true,
            operator: String::new(),
        }
    }
}

fn default_true_flag() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RevokeResult {
    pub action: String,
    pub restored_expiry: Option<String>,
    pub never_expires: bool,
    pub removed_from_group: String,
    pub user_disabled: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefundOrderOutput {
    pub refund_id: String,
    pub order_id: String,
    pub refunded_amount_cents: i64,
    pub total_refunded_cents: i64,
    pub pay_status: String,
    pub gateway_called: bool,
    pub revoke: Option<RevokeResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyReconcileRow {
    pub date: String,
    pub created_orders: i64,
    pub paid_orders: i64,
    pub fulfilled_orders: i64,
    pub failed_grant_orders: i64,
    pub late_payment_orders: i64,
    pub paid_by_notify: i64,
    pub paid_by_query: i64,
    pub gmv_cents: i64,
    pub refunded_cents: i64,
    pub net_cents: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileTotals {
    pub created_orders: i64,
    pub paid_orders: i64,
    pub fulfilled_orders: i64,
    pub failed_grant_orders: i64,
    pub late_payment_orders: i64,
    pub paid_by_notify: i64,
    pub paid_by_query: i64,
    pub gmv_cents: i64,
    pub refunded_cents: i64,
    pub net_cents: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnomalyOrderItem {
    pub order_id: String,
    pub provider_order_id: String,
    pub product_name: String,
    pub product_type: String,
    pub emby_user_name: String,
    pub amount_cents: i64,
    pub pay_status: String,
    pub grant_status: String,
    pub grant_attempts: i64,
    pub last_error: String,
    pub late_payment: bool,
    pub verify_source: String,
    pub created_at: String,
    pub paid_at: Option<String>,
    pub updated_at: String,
    pub issue_code: String,
    pub issue_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StockDriftItem {
    pub product_id: String,
    pub product_name: String,
    pub stock: i64,
    pub recorded_reserved: i64,
    pub actual_reserved: i64,
    pub sold: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct RefundAnomalyItem {
    pub id: String,
    pub order_id: String,
    pub provider: String,
    pub provider_order_id: String,
    pub amount_cents: i64,
    pub status: String,
    pub revoke_entitlement: bool,
    pub revoke_result_json: String,
    pub reason: String,
    pub operator: String,
    pub provider_raw: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileAnomalies {
    pub total_count: usize,
    pub failed_grants: Vec<AnomalyOrderItem>,
    pub stuck_grants: Vec<AnomalyOrderItem>,
    pub late_payments: Vec<AnomalyOrderItem>,
    pub refund_issues_count: usize,
    #[serde(default)]
    pub refund_issues: Vec<RefundAnomalyItem>,
    pub stock_drifts: Vec<StockDriftItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconciliationReport {
    pub days: i64,
    pub generated_at: String,
    pub last_paid_at: Option<String>,
    pub days_since_last_paid: i64,
    pub totals: ReconcileTotals,
    pub daily: Vec<DailyReconcileRow>,
    pub anomalies: ReconcileAnomalies,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaymentAnomalyAlert {
    pub order_id: String,
    pub provider_order_id: String,
    /// `"fee_error"` | `"grant_exhausted"` | `"late_payment"` | `"stock_drift"`
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileSummary {
    pub expired_checked: usize,
    pub expired_closed: usize,
    pub stale_checked: usize,
    pub paid_recovered: usize,
    pub grants_retried: usize,
    pub grants_exhausted: usize,
    pub fee_errors: usize,
    #[serde(default)]
    pub anomalies_count: usize,
    #[serde(default)]
    pub detected_anomalies: Vec<PaymentAnomalyAlert>,
}

pub type ReconcileReport = ReconcileSummary;
pub type PaymentAnomalyHook = Arc<dyn Fn(&ReconcileReport) + Send + Sync>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcilerStatus {
    pub running: bool,
    pub interval_seconds: u64,
    pub last_run_at: Option<String>,
    pub last_duration_ms: i64,
    pub run_count: u64,
    pub last_summary: ReconcileSummary,
}

struct PaymentRuntimeConfig {
    payment_cfg: PaymentConfig,
    emby_cfg: Option<EmbyConfig>,
    notify_base_url: String,
    api_prefix: String,
    reserved_usernames: Vec<String>,
    provisioning_key: [u8; 32],
    order_limiter: SlidingWindowLimiter,
    refresh_limiter: SlidingWindowLimiter,
    notifier: Option<NotificationService>,
}

impl Default for PaymentRuntimeConfig {
    fn default() -> Self {
        let mut fallback_key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut fallback_key);
        let payment_cfg = PaymentConfig::default();
        Self {
            order_limiter: SlidingWindowLimiter::new(
                payment_cfg.effective_rate_limit_per_ip(),
                Duration::from_secs(60),
            ),
            refresh_limiter: SlidingWindowLimiter::new(1, Duration::from_secs(10)),
            payment_cfg,
            emby_cfg: None,
            notify_base_url: String::new(),
            api_prefix: "/api".to_owned(),
            reserved_usernames: Vec::new(),
            provisioning_key: fallback_key,
            notifier: None,
        }
    }
}

#[derive(Clone)]
pub struct PaymentService {
    store: Store,
    runtime: Arc<RwLock<PaymentRuntimeConfig>>,
    economy: Arc<RwLock<Option<EconomyService>>>,
    host_users: Arc<RwLock<Option<Arc<dyn HostUserProvisioningBridge>>>>,
    notify_async_fulfill: Arc<AtomicBool>,
}

impl PaymentService {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            runtime: Arc::new(RwLock::new(PaymentRuntimeConfig::default())),
            economy: Arc::new(RwLock::new(None)),
            host_users: Arc::new(RwLock::new(None)),
            notify_async_fulfill: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn set_host_users(&self, bridge: Option<Arc<dyn HostUserProvisioningBridge>>) {
        if let Ok(mut g) = self.host_users.write() {
            *g = bridge;
        }
    }

    fn host_users(&self) -> Option<Arc<dyn HostUserProvisioningBridge>> {
        self.host_users.read().ok().and_then(|g| g.clone())
    }

    /// Attach a shared [`EconomyService`] instance so payment fulfillment/refund hooks share
    /// the exact same per-user `unban_locks` and Emby client configuration as the rest of the app.
    pub fn with_economy(self, economy: EconomyService) -> Self {
        self.set_economy(economy);
        self
    }

    pub fn set_economy(&self, economy: EconomyService) {
        if let Ok(mut g) = self.economy.write() {
            *g = Some(economy);
        }
    }

    /// Attach a [`NotificationService`] for real-time payment anomaly alerts
    /// (`grant_failed`, `late_payment`, `amount_mismatch`, `provider_mismatch`, `refund_conflict`).
    pub fn with_notifier(self, notifier: NotificationService) -> Self {
        self.set_notifier(notifier);
        self
    }

    pub fn set_notifier(&self, notifier: NotificationService) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.notifier = Some(notifier);
        }
    }

    /// Control whether webhook callbacks (`handle_epay_notify` / `handle_xorpay_notify`) dispatch
    /// `grant_order` asynchronously via `tokio::spawn` (default `true` so slow Emby provisioning
    /// never times out payment gateway webhook retries).
    pub fn with_notify_async_fulfill(self, enabled: bool) -> Self {
        self.set_notify_async_fulfill(enabled);
        self
    }

    pub fn set_notify_async_fulfill(&self, enabled: bool) {
        self.notify_async_fulfill.store(enabled, Ordering::SeqCst);
    }

    pub fn notify_async_fulfill(&self) -> bool {
        self.notify_async_fulfill.load(Ordering::Relaxed)
    }

    fn emit_payment_alert(&self, kind: &str, order_id: &str, title: &str, detail: &str) {
        if matches!(
            kind,
            "grant_failed" | "refund_conflict" | "late_points_insufficient"
        ) {
            error!(kind = %kind, order_id = %order_id, "{title}: {detail}");
        } else {
            warn!(kind = %kind, order_id = %order_id, "{title}: {detail}");
        }
        let notifier = self.runtime.read().ok().and_then(|rt| rt.notifier.clone());
        let Some(notifier) = notifier else {
            return;
        };
        let throttle_key = format!("pay_alert:{kind}:{order_id}");
        if notifier.should_suppress(&throttle_key, 300) {
            return;
        }
        let formatted_title = if title
            .chars()
            .next()
            .is_some_and(|c| !c.is_ascii_alphanumeric() && c as u32 > 0x2000)
        {
            title.trim().to_owned()
        } else {
            format!("💳 {}", title.trim())
        };
        let formatted_body = if order_id.trim().is_empty() {
            detail.trim().to_owned()
        } else {
            format!("订单号：{}\n详情：{}", order_id.trim(), detail.trim())
        };
        let payload = RichNotificationPayload::new(formatted_title, formatted_body)
            .with_event_type("payment");
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(e) = notifier.send_rich_notification(&payload).await {
                    warn!(error = %e, "payment anomaly realtime notification dispatch failed");
                }
            });
        }
    }

    pub fn with_config(
        store: Store,
        payment_cfg: PaymentConfig,
        emby_cfg: Option<EmbyConfig>,
        notify_base_url: impl Into<String>,
        master_secret: &[u8],
    ) -> Result<Self> {
        let svc = Self::new(store);
        svc.configure(payment_cfg, emby_cfg, notify_base_url, master_secret)?;
        Ok(svc)
    }

    pub fn configure(
        &self,
        payment_cfg: PaymentConfig,
        emby_cfg: Option<EmbyConfig>,
        notify_base_url: impl Into<String>,
        master_secret: &[u8],
    ) -> Result<()> {
        let key = if !master_secret.is_empty() {
            derive_provisioning_key(master_secret)?
        } else {
            self.runtime
                .read()
                .map(|r| r.provisioning_key)
                .unwrap_or([0u8; 32])
        };
        if let Ok(mut rt) = self.runtime.write() {
            let new_rate_limit = payment_cfg.effective_rate_limit_per_ip();
            if new_rate_limit != rt.payment_cfg.effective_rate_limit_per_ip() {
                rt.order_limiter =
                    SlidingWindowLimiter::new(new_rate_limit, Duration::from_secs(60));
            }
            rt.payment_cfg = payment_cfg;
            rt.emby_cfg = emby_cfg.clone();
            rt.notify_base_url = notify_base_url.into();
            rt.provisioning_key = key;
        }
        if let Some(emby) = emby_cfg
            && let Ok(g) = self.economy.read()
            && let Some(ref eco) = *g
        {
            eco.configure_emby(emby);
        }
        Ok(())
    }

    pub fn configure_emby(&self, emby_cfg: EmbyConfig) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.emby_cfg = Some(emby_cfg.clone());
        }
        if let Ok(g) = self.economy.read()
            && let Some(ref eco) = *g
        {
            eco.configure_emby(emby_cfg);
        }
    }

    pub fn set_reserved_usernames(&self, names: Vec<String>) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.reserved_usernames = names;
        }
    }

    /// Override the HTTP API mount prefix used when constructing external webhook callback URLs
    /// (defaults to `"/api"`, set to `"/api/hex"` when embedded inside Lux).
    pub fn set_api_prefix(&self, prefix: impl Into<String>) {
        let raw = prefix.into();
        let trimmed = raw.trim().trim_end_matches('/');
        let normalized = if trimmed.is_empty() {
            "/api".to_owned()
        } else if trimmed.starts_with('/') {
            trimmed.to_owned()
        } else {
            format!("/{trimmed}")
        };
        if let Ok(mut rt) = self.runtime.write() {
            rt.api_prefix = normalized;
        }
    }

    pub fn api_prefix(&self) -> String {
        self.runtime
            .read()
            .map(|r| r.api_prefix.clone())
            .unwrap_or_else(|_| "/api".to_owned())
    }

    pub fn payment_config(&self) -> PaymentConfig {
        self.runtime
            .read()
            .map(|r| r.payment_cfg.clone())
            .unwrap_or_default()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn provisioning_key(&self) -> [u8; 32] {
        self.runtime
            .read()
            .map(|r| r.provisioning_key)
            .unwrap_or([0u8; 32])
    }

    pub fn xorpay_client(&self) -> Option<XorPayClient> {
        let rt = self.runtime.read().ok()?;
        let client = XorPayClient::new(rt.payment_cfg.xorpay.clone());
        client.is_configured().then_some(client)
    }

    pub fn notify_callback_url(&self) -> String {
        let Ok(rt) = self.runtime.read() else {
            return String::new();
        };
        let raw_base = if !rt.payment_cfg.xorpay.notify_base_url.trim().is_empty() {
            rt.payment_cfg.xorpay.notify_base_url.as_str()
        } else {
            rt.notify_base_url.as_str()
        };
        let base = normalize_public_base_url(raw_base);
        if base.is_empty() {
            String::new()
        } else {
            let prefix = rt.api_prefix.trim_end_matches('/');
            format!("{base}{prefix}/public/pay/callback/xorpay")
        }
    }

    fn emby_client(&self) -> Option<EmbyHttpClient> {
        self.runtime
            .read()
            .ok()
            .and_then(|r| r.emby_cfg.as_ref().and_then(EmbyHttpClient::from_config))
    }

    async fn enable_remote_user_with_retry(&self, uid: &str, reason: &str) -> Result<bool> {
        if let Some(host) = self.host_users() {
            match host.set_user_enabled(uid, true, reason).await {
                Ok(()) => return Ok(true),
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    host.set_user_enabled(uid, true, reason).await?;
                    return Ok(true);
                }
            }
        }
        if let Some(client) = self.emby_client() {
            enable_emby_user_with_retry(&client, uid).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn disable_remote_user(&self, uid: &str, reason: &str) -> Option<Result<()>> {
        if let Some(host) = self.host_users() {
            return Some(host.set_user_enabled(uid, false, reason).await);
        }
        if let Some(client) = self.emby_client() {
            return Some(client.set_user_disabled(uid, true).await);
        }
        None
    }

    fn economy_service(&self) -> EconomyService {
        if let Ok(g) = self.economy.read()
            && let Some(ref eco) = *g
        {
            return eco.clone();
        }
        if let Ok(rt) = self.runtime.read()
            && let Some(ref emby) = rt.emby_cfg
        {
            return EconomyService::with_emby(self.store.clone(), emby.clone());
        }
        EconomyService::new(self.store.clone())
    }

    async fn record_event(
        &self,
        order_id: &str,
        event_type: &str,
        actor: &str,
        message: &str,
        payload_json: &str,
    ) {
        let _ = self
            .store
            .insert_payment_event(&PaymentEventRow {
                id: 0,
                order_id: order_id.to_owned(),
                event_type: event_type.to_owned(),
                actor: actor.to_owned(),
                message: message.to_owned(),
                payload_json: if payload_json.trim().is_empty() {
                    "{}".into()
                } else {
                    payload_json.to_owned()
                },
                created_at: String::new(),
            })
            .await;
    }

    pub async fn list_payment_events(&self, order_id: &str) -> Result<Vec<PaymentEventRow>> {
        self.store.list_payment_events_by_order(order_id).await
    }

    // -------------------------------------------------------------------------
    // Products CRUD & Non-Destructive Seed
    // -------------------------------------------------------------------------

    pub async fn list_products(&self, include_disabled: bool) -> Result<Vec<PaymentProductRow>> {
        let sql = if include_disabled {
            "SELECT id, name, description, product_type, price_cents, currency, duration_days, group_id, library_scope, badge, features_json, enabled, sort_order, stock, reserved, sold, per_user_limit FROM payment_products WHERE deleted_at IS NULL ORDER BY sort_order ASC, id ASC"
        } else {
            "SELECT id, name, description, product_type, price_cents, currency, duration_days, group_id, library_scope, badge, features_json, enabled, sort_order, stock, reserved, sold, per_user_limit FROM payment_products WHERE deleted_at IS NULL AND enabled = 1 ORDER BY sort_order ASC, id ASC"
        };
        sqlx::query_as(sql)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn save_product(&self, p: &PaymentProductRow) -> Result<String> {
        let id = if p.id.trim().is_empty() {
            format!("prod_{}", &Uuid::now_v7().simple().to_string()[..10])
        } else {
            p.id.clone()
        };
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO payment_products
               (id, name, description, product_type, price_cents, currency, duration_days,
                group_id, library_scope, badge, features_json, enabled, sort_order, stock,
                reserved, sold, per_user_limit, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 description = excluded.description,
                 product_type = excluded.product_type,
                 price_cents = excluded.price_cents,
                 currency = excluded.currency,
                 duration_days = excluded.duration_days,
                 group_id = excluded.group_id,
                 library_scope = excluded.library_scope,
                 badge = excluded.badge,
                 features_json = excluded.features_json,
                 enabled = excluded.enabled,
                 sort_order = excluded.sort_order,
                 stock = excluded.stock,
                 per_user_limit = excluded.per_user_limit,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&id)
        .bind(&p.name)
        .bind(&p.description)
        .bind(&p.product_type)
        .bind(p.price_cents)
        .bind(if p.currency.is_empty() {
            "CNY"
        } else {
            &p.currency
        })
        .bind(p.duration_days)
        .bind(&p.group_id)
        .bind(if p.library_scope.is_empty() {
            "all"
        } else {
            &p.library_scope
        })
        .bind(&p.badge)
        .bind(if p.features_json.is_empty() {
            "[]"
        } else {
            &p.features_json
        })
        .bind(p.enabled)
        .bind(p.sort_order)
        .bind(p.stock)
        .bind(p.reserved)
        .bind(p.sold)
        .bind(p.per_user_limit)
        .bind(&now)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(id)
    }

    /// Strictly create a new product; returns `HexError::InvalidInput` if an active product with
    /// the same ID already exists.
    pub async fn create_product(&self, p: &PaymentProductRow) -> Result<String> {
        let id = if p.id.trim().is_empty() {
            format!("prod_{}", &Uuid::now_v7().simple().to_string()[..10])
        } else {
            p.id.trim().to_owned()
        };
        let now = Utc::now().to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;
        let existing: Option<(Option<String>,)> =
            sqlx::query_as("SELECT deleted_at FROM payment_products WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        if let Some((deleted_at,)) = existing {
            if deleted_at.is_none() {
                return Err(HexError::InvalidInput(format!("商品 ID 已存在: {id}")));
            }
            // Reactivate a previously soft-deleted ID cleanly with fresh counters.
            sqlx::query(
                r#"UPDATE payment_products
                   SET name = ?, description = ?, product_type = ?, price_cents = ?, currency = ?,
                       duration_days = ?, group_id = ?, library_scope = ?, badge = ?,
                       features_json = ?, enabled = ?, sort_order = ?, stock = ?,
                       per_user_limit = ?, deleted_at = NULL, updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(&p.name)
            .bind(&p.description)
            .bind(&p.product_type)
            .bind(p.price_cents)
            .bind(if p.currency.is_empty() {
                "CNY"
            } else {
                &p.currency
            })
            .bind(p.duration_days)
            .bind(&p.group_id)
            .bind(if p.library_scope.is_empty() {
                "all"
            } else {
                &p.library_scope
            })
            .bind(&p.badge)
            .bind(if p.features_json.is_empty() {
                "[]"
            } else {
                &p.features_json
            })
            .bind(p.enabled)
            .bind(p.sort_order)
            .bind(p.stock)
            .bind(p.per_user_limit)
            .bind(&now)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        } else {
            sqlx::query(
                r#"INSERT INTO payment_products
                   (id, name, description, product_type, price_cents, currency, duration_days,
                    group_id, library_scope, badge, features_json, enabled, sort_order, stock,
                    reserved, sold, per_user_limit, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(&id)
            .bind(&p.name)
            .bind(&p.description)
            .bind(&p.product_type)
            .bind(p.price_cents)
            .bind(if p.currency.is_empty() {
                "CNY"
            } else {
                &p.currency
            })
            .bind(p.duration_days)
            .bind(&p.group_id)
            .bind(if p.library_scope.is_empty() {
                "all"
            } else {
                &p.library_scope
            })
            .bind(&p.badge)
            .bind(if p.features_json.is_empty() {
                "[]"
            } else {
                &p.features_json
            })
            .bind(p.enabled)
            .bind(p.sort_order)
            .bind(p.stock)
            .bind(p.reserved)
            .bind(p.sold)
            .bind(p.per_user_limit)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(id)
    }

    /// Strictly update an existing non-deleted product; returns `Ok(false)` when not found.
    pub async fn update_product(&self, id: &str, p: &PaymentProductRow) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            r#"UPDATE payment_products
               SET name = ?, description = ?, product_type = ?, price_cents = ?, currency = ?,
                   duration_days = ?, group_id = ?, library_scope = ?, badge = ?,
                   features_json = ?, enabled = ?, sort_order = ?, stock = ?,
                   per_user_limit = ?, updated_at = ?
               WHERE id = ? AND deleted_at IS NULL"#,
        )
        .bind(&p.name)
        .bind(&p.description)
        .bind(&p.product_type)
        .bind(p.price_cents)
        .bind(if p.currency.is_empty() {
            "CNY"
        } else {
            &p.currency
        })
        .bind(p.duration_days)
        .bind(&p.group_id)
        .bind(if p.library_scope.is_empty() {
            "all"
        } else {
            &p.library_scope
        })
        .bind(&p.badge)
        .bind(if p.features_json.is_empty() {
            "[]"
        } else {
            &p.features_json
        })
        .bind(p.enabled)
        .bind(p.sort_order)
        .bind(p.stock)
        .bind(p.per_user_limit)
        .bind(&now)
        .bind(id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_product(&self, id: &str) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE payment_products SET enabled = 0, deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    /// Non-destructive product seeding (`INSERT OR IGNORE`) matching Go's 5 starter products:
    /// 3 `plan_renew` tiers + `permanent` + `plan_new`.
    /// Skips seeding when any active product already exists (e.g. Go-migrated or customized store).
    pub async fn seed_default_products(&self) -> Result<usize> {
        let (existing_active,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM payment_products WHERE deleted_at IS NULL")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        if existing_active > 0 {
            return Ok(0);
        }
        let defaults = [
            (
                "prod_month",
                "月度观影会员",
                "30天全库4K直连播放，到期日自动顺延累加",
                "plan_renew",
                1500_i64,
                30_i64,
                "热门",
                r#"["有效期 +30 天","到期日自动顺延累加","付款后秒级生效"]"#,
                10_i64,
            ),
            (
                "prod_quarter",
                "季度观影会员",
                "90天畅享，折合日均更划算",
                "plan_renew",
                4000_i64,
                90_i64,
                "超值",
                r#"["有效期 +90 天","约合 ¥0.44 / 天","支持在剩余时长上顺延"]"#,
                20_i64,
            ),
            (
                "prod_year",
                "年度观影会员",
                "全年无忧续期，最超值年卡方案",
                "plan_renew",
                12800_i64,
                365_i64,
                "推荐",
                r#"["有效期 +365 天","约合 ¥0.35 / 天","全年免频繁续费"]"#,
                30_i64,
            ),
            (
                "prod_permanent",
                "永久观影会员",
                "一次买断，账号永久有效不再到期",
                "permanent",
                39800_i64,
                0_i64,
                "买断",
                r#"["账号标记为永久有效","免去到期停用烦恼","立即可用"]"#,
                40_i64,
            ),
            (
                "prod_new_month",
                "新用户开号 · 月度",
                "自动创建全新 Emby 账号并附带 30 天初始时长",
                "plan_new",
                1500_i64,
                30_i64,
                "新客",
                r#"["全程免登录自助开号","付款后自动创建账号","含 30 天初始有效期"]"#,
                50_i64,
            ),
        ];
        let now = Utc::now().to_rfc3339();
        let mut inserted = 0usize;
        for (id, name, desc, kind, price, days, badge, features_json, sort_order) in defaults {
            let res = sqlx::query(
                r#"INSERT OR IGNORE INTO payment_products
                   (id, name, description, product_type, price_cents, currency, duration_days,
                    group_id, library_scope, badge, features_json, enabled, sort_order, stock,
                    reserved, sold, per_user_limit, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, 'CNY', ?, '', 'all', ?, ?, 1, ?, 0, 0, 0, 0, ?, ?)"#,
            )
            .bind(id)
            .bind(name)
            .bind(desc)
            .bind(kind)
            .bind(price)
            .bind(days)
            .bind(badge)
            .bind(features_json)
            .bind(sort_order)
            .bind(&now)
            .bind(&now)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if res.rows_affected() > 0 {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    /// Preview points discount using the shared authoritative `EconomyService` settings &
    /// `calculate_points_discount` formula (identical to `economy.quote_points_discount` and
    /// `create_order`, honoring `cfg.enabled`, `points_per_yuan`, and `max_points_discount_pct`).
    /// `_fallback_points_per_yuan` is retained for signature compatibility only.
    pub async fn preview_discount(
        &self,
        product_id: &str,
        points_to_use: i64,
        _fallback_points_per_yuan: i64,
    ) -> Result<DiscountPreview> {
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT price_cents, product_type FROM payment_products WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(product_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (orig_cents, ptype) =
            row.ok_or_else(|| HexError::NotFound(format!("product not found: {product_id}")))?;
        if matches!(
            ptype.trim().to_ascii_lowercase().as_str(),
            "plan_new" | "new"
        ) {
            return Err(HexError::InvalidInput(
                "新用户开号套餐不支持积分抵扣".into(),
            ));
        }

        let cfg = self.economy_service().get_economy_settings().await?;
        let quote = calculate_points_discount(&cfg, orig_cents, points_to_use, None);
        Ok(DiscountPreview {
            product_id: product_id.to_owned(),
            original_amount_cents: quote.original_amount_cents,
            points_used: quote.applied_points,
            points_discount_cents: quote.discount_cents,
            payable_cents: quote.final_amount_cents,
        })
    }

    // -------------------------------------------------------------------------
    // Order Creation (Authoritative Pricing, AES-256-GCM Provisioning, Rate Limit)
    // -------------------------------------------------------------------------

    pub async fn create_order(&self, req: &CreateOrderRequest) -> Result<OrderSummary> {
        let out = self
            .create_order_internal(
                &CreateOrderFullRequest {
                    product_id: req.product_id.clone(),
                    emby_user_id: req.emby_user_id.clone(),
                    emby_user_name: req.emby_user_name.clone(),
                    password: String::new(),
                    email: String::new(),
                    client_ip: String::new(),
                    points_used: req.points_used,
                    provider: req.provider.clone(),
                    pay_type: req.pay_type.clone(),
                    call_gateway: false,
                },
                false,
            )
            .await?;
        Ok(out.summary)
    }

    /// Full Go-parity order creation:
    /// - Enforces IP sliding-window rate limit & pending order limits.
    /// - Validates min/max amount bounds from `PaymentConfig`.
    /// - Encrypts `plan_new` credentials into `provisioning_payload_enc` using AES-256-GCM.
    /// - Optionally calls `XorPayClient::create_order` and attaches `aoid`, `qr_code`, `pay_url`,
    ///   aborting & releasing stock/points if gateway rejects!
    pub async fn create_order_full(
        &self,
        req: &CreateOrderFullRequest,
    ) -> Result<CreateOrderFullOutput> {
        self.create_order_internal(req, true).await
    }

    async fn create_order_internal(
        &self,
        req: &CreateOrderFullRequest,
        enforce_governance: bool,
    ) -> Result<CreateOrderFullOutput> {
        let product_id = req.product_id.trim();
        if product_id.is_empty() {
            return Err(HexError::InvalidInput("product_id is required".into()));
        }

        let (payment_cfg, prov_key, order_limiter, reserved_usernames) = {
            let rt = self
                .runtime
                .read()
                .map_err(|_| HexError::Other("payment runtime lock poisoned".into()))?;
            (
                rt.payment_cfg.clone(),
                rt.provisioning_key,
                rt.order_limiter.clone(),
                rt.reserved_usernames.clone(),
            )
        };

        if !payment_cfg.enabled {
            return Err(HexError::InvalidInput("在线支付暂未开启".into()));
        }

        let client_ip = req.client_ip.trim();
        if enforce_governance {
            let ip_key = if client_ip.is_empty() {
                "unknown"
            } else {
                client_ip
            };
            if !order_limiter.allow(ip_key) {
                return Err(HexError::RateLimited("操作过于频繁，请稍后再试".into()));
            }
            let pending_limit = payment_cfg.effective_pending_limit() as i64;
            let now_check = Utc::now().to_rfc3339();
            if !client_ip.is_empty() {
                let (ip_pending,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM payment_orders WHERE client_ip = ? AND pay_status = 'unpaid' AND expires_at > ?",
                )
                .bind(client_ip)
                .bind(&now_check)
                .fetch_one(self.store.pool())
                .await
                .unwrap_or((0,));
                if ip_pending >= pending_limit {
                    return Err(HexError::RateLimited(
                        "待支付订单数量过多，请先完成或等待旧订单过期".into(),
                    ));
                }
            }
            if !req.emby_user_id.trim().is_empty() {
                let (user_pending,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM payment_orders WHERE emby_user_id = ? AND pay_status = 'unpaid' AND expires_at > ?",
                )
                .bind(req.emby_user_id.trim())
                .bind(&now_check)
                .fetch_one(self.store.pool())
                .await
                .unwrap_or((0,));
                if user_pending >= pending_limit {
                    return Err(HexError::RateLimited(
                        "待支付订单数量过多，请先完成或等待旧订单过期".into(),
                    ));
                }
            }
        }

        let eco_cfg = self.economy_service().get_economy_settings().await?;

        // Pre-check product type & `plan_new` username availability (reserved names + remote Emby)
        // BEFORE acquiring the SQLite write transaction so we never hold a DB lock across HTTP I/O.
        let pre_product_type: Option<String> = sqlx::query_scalar(
            "SELECT product_type FROM payment_products WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(product_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if let Some(ref ptype) = pre_product_type
            && matches!(
                ptype.trim().to_ascii_lowercase().as_str(),
                "plan_new" | "new"
            )
        {
            let candidate_name = if !req.emby_user_name.trim().is_empty() {
                req.emby_user_name.trim()
            } else {
                req.emby_user_id.trim()
            };
            if !is_valid_plan_new_username(candidate_name) {
                return Err(HexError::InvalidInput(
                    "用户名需为 2-40 位字母、数字、中文或 ._- 字符".into(),
                ));
            }
            if is_reserved_username(candidate_name, &reserved_usernames) {
                return Err(HexError::InvalidInput(
                    "该用户名已被保留或占用，请更换用户名".into(),
                ));
            }
            if req.password.trim().len() < 6 || req.password.trim().len() > 128 {
                return Err(HexError::InvalidInput("密码长度需在 6-128 位之间".into()));
            }
            if let Some(host) = self.host_users() {
                let existing = host.find_user_by_name(candidate_name).await.map_err(|e| {
                    HexError::Upstream {
                        code: 502,
                        message: format!("检查用户名可用性失败: {e}"),
                    }
                })?;
                if existing.is_some() {
                    return Err(HexError::InvalidInput(
                        "该用户名已被占用，请更换用户名".into(),
                    ));
                }
            } else if let Some(client) = self.emby_client() {
                let remote_users = client.list_users().await.map_err(|e| HexError::Upstream {
                    code: 502,
                    message: format!("检查 Emby 用户名可用性失败: {e}"),
                })?;
                if remote_users
                    .iter()
                    .any(|u| u.name.trim().eq_ignore_ascii_case(candidate_name))
                {
                    return Err(HexError::InvalidInput(
                        "该用户名已被占用，请更换用户名".into(),
                    ));
                }
            } else if enforce_governance && req.call_gateway {
                return Err(HexError::Config("Emby 服务未配置，暂无法自助开号".into()));
            }
        }

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let expire_secs = payment_cfg.effective_expire_seconds();
        let expires_at = (now + ChronoDuration::seconds(expire_secs as i64)).to_rfc3339();

        let mut tx = self.store.begin_immediate().await?;

        let product: PaymentProductRow = sqlx::query_as(
            "SELECT id, name, description, product_type, price_cents, currency, duration_days, group_id, library_scope, badge, features_json, enabled, sort_order, stock, reserved, sold, per_user_limit FROM payment_products WHERE id = ? AND deleted_at IS NULL AND enabled = 1",
        )
        .bind(product_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?
        .ok_or_else(|| {
            HexError::NotFound(format!("product not found or disabled: {product_id}"))
        })?;

        if product.price_cents <= 0 {
            return Err(HexError::InvalidInput(
                "product has invalid non-positive price".into(),
            ));
        }

        let kind_lc = product.product_type.trim().to_ascii_lowercase();
        let is_plan_new = matches!(kind_lc.as_str(), "plan_new" | "new");

        let emby_user_id = req.emby_user_id.trim();
        let emby_user_name = if !req.emby_user_name.trim().is_empty() {
            req.emby_user_name.trim()
        } else {
            emby_user_id
        };

        let mut provisioning_payload_enc = String::new();
        if is_plan_new {
            if !is_valid_plan_new_username(emby_user_name) {
                return Err(HexError::InvalidInput(
                    "用户名需为 2-40 位字母、数字、中文或 ._- 字符".into(),
                ));
            }
            if is_reserved_username(emby_user_name, &reserved_usernames) {
                return Err(HexError::InvalidInput(
                    "该用户名已被保留或占用，请更换用户名".into(),
                ));
            }
            if req.password.trim().len() < 6 || req.password.trim().len() > 128 {
                return Err(HexError::InvalidInput("密码长度需在 6-128 位之间".into()));
            }
            let (acct_exists,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM emby_user_accounts WHERE LOWER(TRIM(emby_user_name)) = LOWER(?)",
            )
            .bind(emby_user_name)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if acct_exists > 0 {
                return Err(HexError::InvalidInput("该用户名已被占用".into()));
            }
            let (inflight_exists,): (i64,) = sqlx::query_as(
                r#"SELECT COUNT(*) FROM payment_orders
                   WHERE product_type IN ('plan_new', 'new')
                     AND LOWER(TRIM(emby_user_name)) = LOWER(?)
                     AND ((pay_status = 'unpaid' AND expires_at > ?) OR (pay_status = 'paid' AND grant_status IN ('none', 'pending')))"#,
            )
            .bind(emby_user_name)
            .bind(&now_iso)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if inflight_exists > 0 {
                return Err(HexError::InvalidInput("该用户名已有在途开号订单".into()));
            }
            provisioning_payload_enc = encrypt_provisioning_payload(
                &prov_key,
                &ProvisioningPayload {
                    username: emby_user_name.to_owned(),
                    password: req.password.trim().to_owned(),
                    email: req.email.trim().to_owned(),
                },
            )?;
        } else if emby_user_id.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id is required".into()));
        }

        // D5-P1-1: Block new renew/permanent/whitelist orders for accounts under an active
        // non-grace ban. Accounts with only `expired_grace_exhausted` remain eligible to renew.
        if matches!(
            kind_lc.as_str(),
            "plan_renew" | "renew" | "permanent" | "whitelist"
        ) && !emby_user_id.is_empty()
        {
            let non_grace_ban: Option<String> = if let Some(host) = self.host_users() {
                host.get_user(emby_user_id)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?
                    .filter(|u| {
                        u.is_disabled && u.disabled_reason.trim() != BAN_REASON_EXPIRED_GRACE
                    })
                    .map(|u| u.disabled_reason)
            } else {
                sqlx::query_scalar(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1 AND TRIM(reason) <> ? LIMIT 1",
                )
                .bind(emby_user_id)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?
            };
            if let Some(reason) = non_grace_ban {
                let label = if reason.trim().is_empty() {
                    "风控或管理员封禁"
                } else {
                    reason.trim()
                };
                return Err(HexError::InvalidInput(format!(
                    "该账号当前处于非宽限封禁状态（{label}），暂不允许购买续费或永久套餐，请联系管理员处理"
                )));
            }
        }

        // Prevent permanent users from accidentally buying a renewal package
        if matches!(kind_lc.as_str(), "plan_renew" | "renew") && !emby_user_id.is_empty() {
            let never_exp: Option<bool> = sqlx::query_scalar(
                "SELECT never_expires FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if never_exp == Some(true) {
                return Err(HexError::InvalidInput(
                    "该账号已是永久有效，无需购买续费套餐".into(),
                ));
            }
        }

        if product.per_user_limit > 0 && !emby_user_id.is_empty() {
            let (existing_count,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM payment_orders WHERE emby_user_id = ? AND product_id = ? AND (pay_status IN ('paid', 'partial_refunded') OR (pay_status = 'unpaid' AND expires_at > ?))",
            )
            .bind(emby_user_id)
            .bind(&product.id)
            .bind(&now_iso)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if existing_count >= product.per_user_limit {
                return Err(HexError::InvalidInput(
                    "per-user purchase limit reached for this product".into(),
                ));
            }
        }

        let stock_reserved = if product.stock > 0 {
            let res = sqlx::query(
                "UPDATE payment_products SET reserved = reserved + 1, updated_at = ? WHERE id = ? AND deleted_at IS NULL AND enabled = 1 AND (sold + reserved) < stock",
            )
            .bind(&now_iso)
            .bind(&product.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            if res.rows_affected() == 0 {
                return Err(HexError::InvalidInput("product out of stock".into()));
            }
            1_i64
        } else {
            0_i64
        };

        let order_id = generate_order_id();
        let query_token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let query_token_hash = hex::encode(Sha256::digest(query_token.as_bytes()));

        let mut actual_points = 0_i64;
        let mut discount_cents = 0_i64;
        let mut points_held = 0_i64;
        if req.points_used > 0
            && !is_plan_new
            && !emby_user_id.is_empty()
            && eco_cfg.enabled
            && eco_cfg.max_points_discount_pct > 0
        {
            let user_bal: i64 = sqlx::query_scalar(
                "SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .unwrap_or(0);
            let quote = calculate_points_discount(
                &eco_cfg,
                product.price_cents,
                req.points_used,
                Some(user_bal),
            );
            if quote.applied_points > 0 && quote.discount_cents > 0 {
                actual_points = quote.applied_points;
                discount_cents = quote.discount_cents;
                let _ = adjust_granules_tx(
                    &mut tx,
                    &AdjustGranulesRequest {
                        emby_user_id: emby_user_id.to_owned(),
                        emby_user_name: emby_user_name.to_owned(),
                        delta: -actual_points,
                        tx_type: TX_TYPE_ORDER_POINTS_HOLD.into(),
                        related_type: "payment_order".into(),
                        related_id: order_id.clone(),
                        related_order_id: order_id.clone(),
                        idempotency_key: format!("hold:{order_id}"),
                        note: format!("订单 {order_id} 积分抵扣冻结"),
                        operator: emby_user_id.to_owned(),
                        allow_clamp_to_zero: false,
                    },
                    &now_iso,
                )
                .await?;
                points_held = 1;
            }
        }

        let payable = (product.price_cents - discount_cents).max(1);
        // P1-32: enforce min/max governance bounds on final post-discount payable amount.
        // Returning Err before tx.commit() automatically rolls back stock reservation & points hold.
        if enforce_governance {
            let min_cents = payment_cfg.effective_min_amount_cents();
            let max_cents = payment_cfg.effective_max_amount_cents();
            if payable < min_cents || payable > max_cents {
                return Err(HexError::InvalidInput(format!(
                    "实付金额超出允许范围（¥{} ~ ¥{}）",
                    cents_to_yuan(min_cents),
                    cents_to_yuan(max_cents)
                )));
            }
        }
        let allowed_lib_ids_raw: Option<String> = sqlx::query_scalar(
            "SELECT allowed_library_ids_json FROM payment_products WHERE id = ?",
        )
        .bind(&product.id)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten();
        let allowed_lib_ids: Vec<String> = allowed_lib_ids_raw
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();

        let entitlement_snapshot = json!({
            "product_type": product.product_type,
            "duration_days": product.duration_days,
            "group_id": product.group_id,
            "library_scope": product.library_scope,
            "allowed_library_ids": allowed_lib_ids,
        })
        .to_string();

        let provider = if req.provider.trim().is_empty() {
            if !payment_cfg.provider.trim().is_empty() {
                payment_cfg.effective_provider()
            } else {
                "epay".to_owned()
            }
        } else {
            req.provider.trim().to_ascii_lowercase()
        };
        let pay_type = if req.pay_type.trim().is_empty() {
            payment_cfg.xorpay.effective_pay_type()
        } else {
            req.pay_type.trim().to_ascii_lowercase()
        };

        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, entitlement_snapshot_json,
                emby_user_id, emby_user_name, original_amount_cents, points_used,
                points_discount_cents, amount_cents, points_held, currency, provider, pay_type,
                pay_status, grant_status, query_token_hash, provisioning_payload_enc, client_ip,
                stock_reserved, expires_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'unpaid', 'none', ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&order_id)
        .bind(&product.id)
        .bind(&product.name)
        .bind(&product.product_type)
        .bind(&entitlement_snapshot)
        .bind(emby_user_id)
        .bind(emby_user_name)
        .bind(product.price_cents)
        .bind(actual_points)
        .bind(discount_cents)
        .bind(payable)
        .bind(points_held)
        .bind(if product.currency.is_empty() {
            "CNY"
        } else {
            &product.currency
        })
        .bind(&provider)
        .bind(&pay_type)
        .bind(&query_token_hash)
        .bind(&provisioning_payload_enc)
        .bind(client_ip)
        .bind(stock_reserved)
        .bind(&expires_at)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        self.record_event(
            &order_id,
            EVENT_CREATED,
            "user",
            &format!("创建订单（{} · ¥{}）", product.name, cents_to_yuan(payable)),
            "{}",
        )
        .await;

        let mut provider_order_id = String::new();
        let mut qr_code = String::new();
        let mut pay_url = String::new();

        if req.call_gateway && provider == "xorpay" {
            let Some(xorpay) = self.xorpay_client() else {
                let _ = self.close_order(&order_id).await;
                return Err(HexError::Config("XorPay 未配置 aid 或 app_secret".into()));
            };
            let notify_url = self.notify_callback_url();
            if notify_url.is_empty() {
                let _ = self.close_order(&order_id).await;
                return Err(HexError::Config("管理员尚未配置支付回调公网地址".into()));
            }
            match xorpay
                .create_order(&CreatePayRequest {
                    order_id: order_id.clone(),
                    name: product.name.clone(),
                    pay_type: pay_type.clone(),
                    amount_cents: payable,
                    notify_url,
                    order_uid: emby_user_id.to_owned(),
                    more: product.product_type.clone(),
                    expire_seconds: expire_secs,
                })
                .await
            {
                Ok(pay_resp) => {
                    provider_order_id = pay_resp.provider_order_id.clone();
                    qr_code = pay_resp.qr_code.clone();
                    pay_url = pay_resp.pay_url.clone();
                    let mut ptx = self.store.begin_immediate().await?;
                    sqlx::query(
                        "UPDATE payment_orders SET provider_order_id = ?, pay_url = ?, qr_code = ?, updated_at = ? WHERE order_id = ?",
                    )
                    .bind(&provider_order_id)
                    .bind(&pay_url)
                    .bind(&qr_code)
                    .bind(Utc::now().to_rfc3339())
                    .bind(&order_id)
                    .execute(&mut *ptx)
                    .await
                    .map_err(|e| HexError::Other(format!("保存支付单号失败: {e}")))?;
                    ptx.commit()
                        .await
                        .map_err(|e| HexError::Other(format!("提交支付单号失败: {e}")))?;
                    self.record_event(
                        &order_id,
                        EVENT_PROVIDER_CREATED,
                        "system",
                        &format!("已创建 XorPay 支付单（{provider_order_id}）"),
                        &pay_resp.raw,
                    )
                    .await;
                }
                Err(e) => {
                    let _ = self.close_order(&order_id).await;
                    return Err(e);
                }
            }
        }

        let summary = OrderSummary {
            order_no: order_id.clone(),
            order_id,
            pay_status: "unpaid".into(),
            grant_status: "none".into(),
            original_amount_cents: product.price_cents,
            points_used: actual_points,
            points_discount_cents: discount_cents,
            payable_cents: payable,
            provider,
            query_token,
        };
        let deeplink = if !pay_url.is_empty() {
            pay_url.clone()
        } else if pay_type == "alipay" && !qr_code.is_empty() {
            alipay_deeplink(&qr_code)
        } else {
            String::new()
        };
        Ok(CreateOrderFullOutput {
            summary,
            provider_order_id,
            qr_code,
            pay_url,
            alipay_deeplink: deeplink,
        })
    }

    /// Constant-time verification of a public order lookup token against stored `query_token_hash`.
    pub async fn verify_query_token(&self, order_id: &str, token: &str) -> Result<bool> {
        let token = token.trim();
        if token.is_empty() {
            return Ok(false);
        }
        let stored: Option<(String,)> =
            sqlx::query_as("SELECT query_token_hash FROM payment_orders WHERE order_id = ?")
                .bind(order_id)
                .fetch_optional(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let Some((expected_hash,)) = stored else {
            return Ok(false);
        };
        let actual_hash = hex::encode(Sha256::digest(token.as_bytes()));
        Ok(constant_time_eq(
            expected_hash.as_bytes(),
            actual_hash.as_bytes(),
        ))
    }

    pub async fn get_order(&self, order_id: &str) -> Result<Option<PaymentOrderRow>> {
        sqlx::query_as(
            r#"SELECT order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                      original_amount_cents, points_used, points_discount_cents, amount_cents,
                      refunded_cents, currency, provider, pay_type, provider_order_id, pay_status,
                      grant_status, expires_at, paid_at, granted_at, created_at
               FROM payment_orders WHERE order_id = ?"#,
        )
        .bind(order_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn list_orders(
        &self,
        emby_user_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<PaymentOrderRow>> {
        if let Some(uid) = emby_user_id {
            sqlx::query_as(
                r#"SELECT order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                          original_amount_cents, points_used, points_discount_cents, amount_cents,
                          refunded_cents, currency, provider, pay_type, provider_order_id, pay_status,
                          grant_status, expires_at, paid_at, granted_at, created_at
                   FROM payment_orders WHERE emby_user_id = ? ORDER BY created_at DESC LIMIT ?"#,
            )
            .bind(uid)
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        } else {
            sqlx::query_as(
                r#"SELECT order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                          original_amount_cents, points_used, points_discount_cents, amount_cents,
                          refunded_cents, currency, provider, pay_type, provider_order_id, pay_status,
                          grant_status, expires_at, paid_at, granted_at, created_at
                   FROM payment_orders ORDER BY created_at DESC LIMIT ?"#,
            )
            .bind(limit.clamp(1, 500))
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        }
    }

    // -------------------------------------------------------------------------
    // Payment Callbacks, Strict Amount Validation & Late-Payment CAS
    // -------------------------------------------------------------------------

    /// Idempotently mark an order paid (internal/admin call without callback money field).
    pub async fn mark_order_paid(&self, order_id: &str, provider_order_id: &str) -> Result<bool> {
        let out = self
            .mark_order_paid_core(
                order_id,
                provider_order_id,
                None,
                false,
                None,
                None,
                "manual",
                "{}",
            )
            .await?;
        Ok(out.transitioned)
    }

    /// Idempotently mark an order paid, rejecting any amount mismatch (`paid_cents != amount_cents`)
    /// and supporting late-payment CAS (`expired`/`closed` -> `paid`).
    pub async fn mark_order_paid_checked(
        &self,
        order_id: &str,
        provider_order_id: &str,
        paid_cents: Option<i64>,
    ) -> Result<bool> {
        let out = self
            .mark_order_paid_core(
                order_id,
                provider_order_id,
                paid_cents,
                false,
                None,
                None,
                "notify",
                "{}",
            )
            .await?;
        Ok(out.transitioned)
    }

    /// Strict paid CAS for gateway webhooks:
    /// - REJECTS missing `paid_cents` (`None`)!
    /// - REJECTS any mismatch (`paid_cents != order.amount_cents`)!
    /// - Safely transitions `unpaid`, `expired`, OR `closed` orders to `paid` (flagging
    ///   `late_payment = 1`, re-holding refunded discount points on late payments, and writing
    ///   `late_paid` audit event when previously expired/closed).
    pub async fn mark_order_paid_strict(
        &self,
        order_id: &str,
        provider_order_id: &str,
        paid_cents: Option<i64>,
        verify_source: &str,
        raw_payload: &str,
    ) -> Result<MarkPaidOutcome> {
        self.mark_order_paid_core(
            order_id,
            provider_order_id,
            paid_cents,
            true,
            None,
            None,
            verify_source,
            raw_payload,
        )
        .await
    }

    /// Strict paid CAS additionally verifying that the callback channel `expected_provider`
    /// matches `payment_orders.provider` (case-insensitive, P1-32).
    pub async fn mark_order_paid_strict_for_provider(
        &self,
        order_id: &str,
        provider_order_id: &str,
        paid_cents: Option<i64>,
        expected_provider: Option<&str>,
        verify_source: &str,
        raw_payload: &str,
    ) -> Result<MarkPaidOutcome> {
        self.mark_order_paid_core(
            order_id,
            provider_order_id,
            paid_cents,
            true,
            expected_provider,
            None,
            verify_source,
            raw_payload,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn mark_order_paid_core(
        &self,
        order_id: &str,
        provider_order_id: &str,
        paid_cents: Option<i64>,
        require_amount: bool,
        expected_provider: Option<&str>,
        paid_at_override: Option<&str>,
        verify_source: &str,
        raw_payload: &str,
    ) -> Result<MarkPaidOutcome> {
        if require_amount && paid_cents.is_none() {
            self.record_event(
                order_id,
                EVENT_NOTIFY_REJECTED,
                verify_source,
                "回调缺少金额字段，已拒绝入账",
                raw_payload,
            )
            .await;
            return Err(HexError::InvalidInput(format!(
                "missing payment amount for order {order_id}"
            )));
        }

        let now = Utc::now().to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;

        type OrderPayMeta = (
            String,
            String,
            String,
            i64,
            i64,
            String,
            String,
            i64,
            i64,
            String,
        );
        let meta: Option<OrderPayMeta> = sqlx::query_as(
            r#"SELECT product_id, provider, pay_status, stock_reserved, amount_cents,
                      emby_user_id, emby_user_name, points_used, points_held, grant_status
               FROM payment_orders WHERE order_id = ?"#,
        )
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let Some((
            product_id,
            order_provider,
            pay_status,
            stock_reserved,
            expected_cents,
            emby_user_id,
            emby_user_name,
            points_used,
            points_held,
            current_grant_status,
        )) = meta
        else {
            return Err(HexError::NotFound(format!("order not found: {order_id}")));
        };

        // P1-32: Reject cross-provider callback spoofing (e.g. EPay callback for a XorPay order)
        if let Some(exp_prov) = expected_provider.map(str::trim).filter(|s| !s.is_empty())
            && !order_provider.trim().eq_ignore_ascii_case(exp_prov)
        {
            drop(tx);
            let msg = format!(
                "回调渠道 {exp_prov} 与订单归属渠道 {order_provider} 不匹配（order={order_id}）"
            );
            self.record_event(
                order_id,
                EVENT_NOTIFY_REJECTED,
                verify_source,
                &msg,
                raw_payload,
            )
            .await;
            self.emit_payment_alert(
                "provider_mismatch",
                order_id,
                "支付回调渠道不匹配告警",
                &msg,
            );
            return Err(HexError::InvalidInput(msg));
        }

        if matches!(
            pay_status.as_str(),
            "paid" | "partial_refunded" | "refunded"
        ) {
            let manual_review = current_grant_status == "manual_review";
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            return Ok(MarkPaidOutcome {
                order_id: order_id.to_owned(),
                transitioned: false,
                already_paid: true,
                late_payment: false,
                manual_review,
                grant_status: current_grant_status,
                verify_source: verify_source.to_owned(),
            });
        }

        if let Some(actual_cents) = paid_cents
            && actual_cents != expected_cents
        {
            drop(tx);
            let msg = format!(
                "回调金额 ¥{} 与订单金额 ¥{} 不一致（order={order_id}）",
                cents_to_yuan(actual_cents),
                cents_to_yuan(expected_cents)
            );
            self.record_event(
                order_id,
                EVENT_NOTIFY_REJECTED,
                verify_source,
                &msg,
                raw_payload,
            )
            .await;
            self.emit_payment_alert("amount_mismatch", order_id, "支付回调金额不一致告警", &msg);
            return Err(HexError::InvalidInput(msg));
        }

        if !matches!(pay_status.as_str(), "unpaid" | "expired" | "closed") {
            return Err(HexError::InvalidInput(format!(
                "cannot mark order {order_id} paid from status {pay_status}"
            )));
        }

        let is_late = matches!(pay_status.as_str(), "expired" | "closed");
        // P1-33: On late payments whose held discount points were already refunded on expiry/close,
        // atomically re-deduct `points_used` using idempotency key `late_hold:{order_id}`. If the
        // user no longer has sufficient balance, STILL book `pay_status = 'paid'` (money arrived)
        // but mark `grant_status = 'manual_review'` to block automatic entitlement fulfillment!
        let mut next_points_held = points_held;
        let mut late_points_insufficient = false;
        if is_late && points_used > 0 && points_held == 0 && !emby_user_id.trim().is_empty() {
            match adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: emby_user_id.clone(),
                    emby_user_name: emby_user_name.clone(),
                    delta: -points_used,
                    tx_type: TX_TYPE_ORDER_POINTS_HOLD.into(),
                    related_type: "payment_order".into(),
                    related_id: order_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("late_hold:{order_id}"),
                    note: format!("晚到款订单 {order_id} 补扣已退回的抵扣积分"),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                },
                &now,
            )
            .await
            {
                Ok(_) => {
                    next_points_held = 1;
                }
                Err(_) => {
                    late_points_insufficient = true;
                }
            }
        }

        let paid_at_ts = paid_at_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&now);

        let res = if late_points_insufficient {
            sqlx::query(
                r#"UPDATE payment_orders
                   SET pay_status = 'paid',
                       grant_status = 'manual_review',
                       last_error = '晚到款积分余额不足以补扣抵扣积分，需人工核查',
                       provider_order_id = CASE WHEN ? <> '' THEN ? ELSE provider_order_id END,
                       verify_source = ?,
                       late_payment = 1,
                       paid_at = ?,
                       stock_reserved = 0,
                       points_held = 0,
                       updated_at = ?
                   WHERE order_id = ? AND pay_status IN ('unpaid', 'expired', 'closed')"#,
            )
            .bind(provider_order_id.trim())
            .bind(provider_order_id.trim())
            .bind(verify_source)
            .bind(paid_at_ts)
            .bind(&now)
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
        } else {
            sqlx::query(
                r#"UPDATE payment_orders
                   SET pay_status = 'paid',
                       provider_order_id = CASE WHEN ? <> '' THEN ? ELSE provider_order_id END,
                       verify_source = ?,
                       late_payment = ?,
                       paid_at = ?,
                       stock_reserved = 0,
                       points_held = ?,
                       updated_at = ?
                   WHERE order_id = ? AND pay_status IN ('unpaid', 'expired', 'closed')"#,
            )
            .bind(provider_order_id.trim())
            .bind(provider_order_id.trim())
            .bind(verify_source)
            .bind(if is_late { 1_i64 } else { 0_i64 })
            .bind(paid_at_ts)
            .bind(next_points_held)
            .bind(&now)
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
        };

        if res.rows_affected() == 0 {
            let latest_grant_status: String =
                sqlx::query_scalar("SELECT grant_status FROM payment_orders WHERE order_id = ?")
                    .bind(order_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(current_grant_status);
            let manual_review = latest_grant_status == "manual_review";
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            return Ok(MarkPaidOutcome {
                order_id: order_id.to_owned(),
                transitioned: false,
                already_paid: true,
                late_payment: false,
                manual_review,
                grant_status: latest_grant_status,
                verify_source: verify_source.to_owned(),
            });
        }

        if stock_reserved > 0 {
            let _ = sqlx::query(
                "UPDATE payment_products SET reserved = MAX(reserved - 1, 0), sold = sold + 1, updated_at = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(&product_id)
            .execute(&mut *tx)
            .await;
        } else {
            let _ = sqlx::query(
                "UPDATE payment_products SET sold = sold + 1, updated_at = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(&product_id)
            .execute(&mut *tx)
            .await;
        }

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        if late_points_insufficient {
            let msg = format!(
                "订单 {order_id} 晚到款已记账，但用户积分余额不足以补扣已退回的 {points_used} 抵扣积分，已阻断自动履约并转入人工核查（manual_review）"
            );
            self.record_event(order_id, EVENT_LATE_PAID, verify_source, &msg, raw_payload)
                .await;
            self.emit_payment_alert(
                "late_points_insufficient",
                order_id,
                "晚到款积分不足阻断履约告警",
                &msg,
            );
        } else if is_late {
            let msg = if points_used > 0 && next_points_held > 0 {
                format!(
                    "订单超时/关闭后收到晚到款（来源：{verify_source}），已补扣 {points_used} 抵扣积分并安全转入已支付等待履约"
                )
            } else {
                format!(
                    "订单超时/关闭后收到晚到款（来源：{verify_source}），已安全转入已支付等待履约"
                )
            };
            self.record_event(order_id, EVENT_LATE_PAID, verify_source, &msg, raw_payload)
                .await;
            self.emit_payment_alert("late_payment", order_id, "订单晚到款告警", &msg);
        } else {
            self.record_event(
                order_id,
                EVENT_PAID,
                verify_source,
                &format!("支付成功确认（来源：{verify_source}）"),
                raw_payload,
            )
            .await;
        }

        Ok(MarkPaidOutcome {
            order_id: order_id.to_owned(),
            transitioned: true,
            already_paid: false,
            late_payment: is_late,
            manual_review: late_points_insufficient,
            grant_status: if late_points_insufficient {
                "manual_review".into()
            } else {
                current_grant_status
            },
            verify_source: verify_source.to_owned(),
        })
    }

    /// Complete EPay webhook handler: verifies signature, enforces non-empty exact `money`,
    /// requires `trade_status == TRADE_SUCCESS`, verifies channel ownership (`epay`), performs
    /// late-payment CAS, records `payment_events`, and dispatches entitlement fulfillment
    /// (asynchronously via `tokio::spawn` by default so slow Emby never times out the gateway).
    pub async fn handle_epay_notify(
        &self,
        params: &BTreeMap<String, String>,
        secret: &str,
    ) -> Result<NotifyHandleResult> {
        let raw_json = serde_json::to_string(params).unwrap_or_default();
        let parsed = match verify_epay_notify_params(params, secret) {
            Ok(p) => p,
            Err(e) => {
                if let Some(oid) = params
                    .get("out_trade_no")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    self.record_event(
                        oid,
                        EVENT_NOTIFY_REJECTED,
                        "epay",
                        &e.to_string(),
                        &raw_json,
                    )
                    .await;
                }
                return Err(e);
            }
        };

        // P1-32: Strictly require `TRADE_SUCCESS` (case-insensitive); NEVER allow empty status!
        if !parsed.trade_status.eq_ignore_ascii_case("TRADE_SUCCESS") {
            let status_label = if parsed.trade_status.is_empty() {
                "<empty>"
            } else {
                parsed.trade_status.as_str()
            };
            let msg = format!(
                "EPay 回调 trade_status 无效（{status_label}，必须为 TRADE_SUCCESS），已拒绝入账"
            );
            self.record_event(
                &parsed.out_trade_no,
                EVENT_NOTIFY_REJECTED,
                "epay",
                &msg,
                &raw_json,
            )
            .await;
            return Err(HexError::InvalidInput(msg));
        }

        self.record_event(
            &parsed.out_trade_no,
            EVENT_NOTIFY_RECEIVED,
            "epay",
            &format!(
                "收到 EPay 回调（trade_no={}, money={}）",
                parsed.trade_no, parsed.money_raw
            ),
            &raw_json,
        )
        .await;

        let mark = self
            .mark_order_paid_strict_for_provider(
                &parsed.out_trade_no,
                &parsed.trade_no,
                Some(parsed.money_cents),
                Some("epay"),
                "notify",
                &raw_json,
            )
            .await?;

        let granted = if (mark.transitioned || (mark.already_paid && mark.grant_status == "none"))
            && !mark.manual_review
        {
            if self.notify_async_fulfill() {
                let svc = self.clone();
                let oid = parsed.out_trade_no.clone();
                tokio::spawn(async move {
                    if let Err(e) = svc.grant_order(&oid).await {
                        warn!(order_id = %oid, error = %e, "async epay notify grant_order failed");
                    }
                });
                false
            } else {
                self.grant_order(&parsed.out_trade_no)
                    .await
                    .unwrap_or(false)
            }
        } else {
            false
        };

        Ok(NotifyHandleResult {
            order_id: parsed.out_trade_no,
            transitioned: mark.transitioned,
            already_paid: mark.already_paid,
            late_payment: mark.late_payment,
            granted,
            ignored_status: None,
        })
    }

    /// Complete XorPay webhook handler: verifies signature, enforces non-empty exact `pay_price`,
    /// verifies channel ownership (`xorpay`), performs late-payment CAS, records `payment_events`,
    /// and dispatches entitlement fulfillment (asynchronously via `tokio::spawn` by default).
    pub async fn handle_xorpay_notify(
        &self,
        params: &BTreeMap<String, String>,
        app_secret: &str,
    ) -> Result<NotifyHandleResult> {
        let raw_json = serde_json::to_string(params).unwrap_or_default();
        let parsed = match verify_xorpay_notify_params(params, app_secret) {
            Ok(p) => p,
            Err(e) => {
                if let Some(oid) = params
                    .get("order_id")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    self.record_event(
                        oid,
                        EVENT_NOTIFY_REJECTED,
                        "xorpay",
                        &e.to_string(),
                        &raw_json,
                    )
                    .await;
                }
                return Err(e);
            }
        };

        self.record_event(
            &parsed.order_id,
            EVENT_NOTIFY_RECEIVED,
            "xorpay",
            &format!(
                "收到 XorPay 回调（aoid={}, pay_price={}）",
                parsed.provider_order_id, parsed.pay_price_raw
            ),
            &parsed.raw,
        )
        .await;

        let paid_at_override =
            hexgate_db::parse_compat_timestamp(&parsed.pay_time_raw).map(|dt| dt.to_rfc3339());
        let mark = self
            .mark_order_paid_core(
                &parsed.order_id,
                &parsed.provider_order_id,
                Some(parsed.pay_price_cents),
                true,
                Some("xorpay"),
                paid_at_override.as_deref(),
                "notify",
                &parsed.raw,
            )
            .await?;

        let granted = if (mark.transitioned || (mark.already_paid && mark.grant_status == "none"))
            && !mark.manual_review
        {
            if self.notify_async_fulfill() {
                let svc = self.clone();
                let oid = parsed.order_id.clone();
                tokio::spawn(async move {
                    if let Err(e) = svc.grant_order(&oid).await {
                        warn!(order_id = %oid, error = %e, "async xorpay notify grant_order failed");
                    }
                });
                false
            } else {
                self.grant_order(&parsed.order_id).await.unwrap_or(false)
            }
        } else {
            false
        };

        Ok(NotifyHandleResult {
            order_id: parsed.order_id,
            transitioned: mark.transitioned,
            already_paid: mark.already_paid,
            late_payment: mark.late_payment,
            granted,
            ignored_status: None,
        })
    }

    // -------------------------------------------------------------------------
    // Full Entitlement Fulfillment (`grant_order` with Emby + Economy + Rollback)
    // -------------------------------------------------------------------------

    /// Idempotently fulfill a paid order:
    /// - Acquires CAS lock (`none`/`failed` -> `pending`).
    /// - `plan_new`/`new`: decrypts AES-256-GCM `provisioning_payload_enc`, calls Emby
    ///   `POST /Users/New` + `POST /Users/{id}/Password` + `POST /Users/{id}/Policy`
    ///   (rolling back via `DELETE /Users/{id}` if Policy fails!), saves local account + PBKDF2 hash.
    /// - `plan_renew`/`renew`/`permanent`/`whitelist`: extends expiry, re-enables Emby user,
    ///   clears `grace_deducted_days`/`grace_started_at` and grace ban.
    /// - Credits cashback + 10% inviter first-pay rebate via `EconomyService::on_order_fulfilled`.
    /// - Wipes `provisioning_payload_enc` and records `payment_events`.
    pub async fn grant_order(&self, order_id: &str) -> Result<bool> {
        self.grant_order_with_options(order_id, false).await
    }

    /// Idempotently fulfill a paid order, optionally allowing `grant_status = 'manual_review'`
    /// to be claimed and fulfilled by explicit admin retry (D5-P1-4).
    pub async fn grant_order_with_options(
        &self,
        order_id: &str,
        allow_manual_review: bool,
    ) -> Result<bool> {
        let now = Utc::now();
        let now_iso = now.to_rfc3339();

        // 1. Atomic CAS claim: none/failed (and optionally manual_review) -> pending
        let claim_sql = if allow_manual_review {
            r#"UPDATE payment_orders
               SET grant_status = 'pending', grant_attempts = grant_attempts + 1, updated_at = ?
               WHERE order_id = ? AND pay_status = 'paid' AND grant_status IN ('none', 'failed', 'manual_review')"#
        } else {
            r#"UPDATE payment_orders
               SET grant_status = 'pending', grant_attempts = grant_attempts + 1, updated_at = ?
               WHERE order_id = ? AND pay_status = 'paid' AND grant_status IN ('none', 'failed')"#
        };
        let claimed = sqlx::query(claim_sql)
            .bind(&now_iso)
            .bind(order_id)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        if claimed.rows_affected() == 0 {
            return Ok(false);
        }

        self.record_event(
            order_id,
            EVENT_GRANT_STARTED,
            "system",
            "开始执行权益发放",
            "{}",
        )
        .await;

        type GrantOrderMeta = (String, String, String, String, String, String, i64);
        let order_meta: GrantOrderMeta = sqlx::query_as(
            r#"SELECT product_id, product_type, emby_user_id, emby_user_name,
                      entitlement_snapshot_json, provisioning_payload_enc, amount_cents
               FROM payment_orders WHERE order_id = ?"#,
        )
        .bind(order_id)
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let (
            product_id,
            product_type,
            mut emby_user_id,
            mut emby_user_name,
            snapshot_json,
            prov_enc,
            amount_cents,
        ) = order_meta;

        let snapshot: Value = serde_json::from_str(&snapshot_json).unwrap_or_else(|_| json!({}));

        let prod_fallback: Option<(i64, String, String)> = sqlx::query_as(
            "SELECT duration_days, group_id, library_scope FROM payment_products WHERE id = ?",
        )
        .bind(&product_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let duration_days = snapshot["duration_days"]
            .as_i64()
            .filter(|&d| d > 0)
            .or_else(|| prod_fallback.as_ref().map(|p| p.0))
            .unwrap_or(0);
        let group_id = snapshot["group_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| prod_fallback.as_ref().map(|p| p.1.clone()))
            .unwrap_or_default();
        let library_scope = snapshot["library_scope"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| prod_fallback.as_ref().map(|p| p.2.clone()))
            .unwrap_or_else(|| "all".into());
        let allowed_lib_ids: Vec<String> = snapshot["allowed_library_ids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let kind_lc = product_type.trim().to_ascii_lowercase();
        let fulfill_res: Result<(Value, Option<String>)> = match kind_lc.as_str() {
            "plan_new" | "new" => {
                self.fulfill_plan_new(
                    order_id,
                    &prov_enc,
                    duration_days,
                    &group_id,
                    &library_scope,
                    &allowed_lib_ids,
                )
                .await
            }
            "points" | "granules" => {
                self.fulfill_points_pack(
                    order_id,
                    &emby_user_id,
                    &emby_user_name,
                    duration_days.max(1),
                )
                .await
            }
            "permanent" | "whitelist" => {
                self.fulfill_permanent_or_whitelist(
                    &kind_lc,
                    &emby_user_id,
                    &emby_user_name,
                    &group_id,
                )
                .await
            }
            "plan_renew" | "renew" => {
                self.fulfill_plan_renew(&emby_user_id, &emby_user_name, duration_days, &group_id)
                    .await
            }
            _ => Err(HexError::InvalidInput(format!(
                "unsupported product_type: {kind_lc}"
            ))),
        };

        let (grant_result, newly_created_uid) = match fulfill_res {
            Ok(v) => v,
            Err(e) => {
                let err_msg = e.to_string();
                let fail_ts = Utc::now().to_rfc3339();
                let _ = sqlx::query(
                    "UPDATE payment_orders SET grant_status = 'failed', last_error = ?, updated_at = ? WHERE order_id = ? AND grant_status = 'pending'",
                )
                .bind(&err_msg)
                .bind(&fail_ts)
                .bind(order_id)
                .execute(self.store.pool())
                .await;
                self.record_event(
                    order_id,
                    EVENT_GRANT_FAILED,
                    "system",
                    &format!("权益发放失败: {err_msg}"),
                    "{}",
                )
                .await;
                self.emit_payment_alert(
                    "grant_failed",
                    order_id,
                    "支付订单权益发放失败告警",
                    &format!("订单 {order_id} 权益发放失败：{err_msg}"),
                );
                return Err(e);
            }
        };

        if let Some(new_uid) = newly_created_uid.filter(|s| !s.trim().is_empty()) {
            emby_user_id = new_uid;
        }
        if let Some(uname) = grant_result
            .get("emby_user_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            emby_user_name = uname.to_owned();
        }

        // Complete grant CAS and permanently wipe `provisioning_payload_enc`.
        // Guard `pay_status = 'paid'` so a concurrent refund cannot race with in-flight grant.
        let done_iso = Utc::now().to_rfc3339();
        let grant_result_str = grant_result.to_string();
        let complete_cas = sqlx::query(
            r#"UPDATE payment_orders
               SET grant_status = 'done',
                   emby_user_id = CASE WHEN ? <> '' THEN ? ELSE emby_user_id END,
                   grant_result_json = ?,
                   granted_at = ?,
                   last_error = '',
                   provisioning_payload_enc = '',
                   updated_at = ?
               WHERE order_id = ? AND pay_status = 'paid' AND grant_status = 'pending'"#,
        )
        .bind(&emby_user_id)
        .bind(&emby_user_id)
        .bind(&grant_result_str)
        .bind(&done_iso)
        .bind(&done_iso)
        .bind(order_id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if complete_cas.rows_affected() == 0 {
            let msg = format!(
                "订单 {order_id} 发权完成 CAS 影响 0 行（可能并发退款或状态已变更），已跳过返现结算并需人工核查"
            );
            warn!(order_id = %order_id, "{msg}");
            self.record_event(
                order_id,
                EVENT_GRANT_FAILED,
                "system",
                &msg,
                &grant_result_str,
            )
            .await;
            self.emit_payment_alert("grant_conflict", order_id, "支付发权状态冲突告警", &msg);
            return Ok(false);
        }

        self.record_event(
            order_id,
            EVENT_GRANT_SUCCEEDED,
            "system",
            "权益发放完成",
            &grant_result_str,
        )
        .await;

        // Economy post-fulfillment settlement: grace reset, auto-unban, cashback, 10% invite rebate
        if !emby_user_id.trim().is_empty() && !matches!(kind_lc.as_str(), "points" | "granules") {
            let eco = self.economy_service();
            match eco
                .on_order_fulfilled(order_id, &emby_user_id, &emby_user_name, amount_cents)
                .await
            {
                Ok(settled) => {
                    if settled.cashback_granules > 0
                        || settled.invite_rebate_granules > 0
                        || settled.auto_unbanned
                    {
                        self.record_event(
                            order_id,
                            EVENT_ECONOMY_SETTLED,
                            "system",
                            &format!(
                                "积分联动结算完成（返积分 +{}，邀请首单返利 +{}，自动解封={}）",
                                settled.cashback_granules,
                                settled.invite_rebate_granules,
                                settled.auto_unbanned
                            ),
                            &serde_json::to_string(&settled).unwrap_or_else(|_| "{}".into()),
                        )
                        .await;
                    }
                }
                Err(err) => {
                    warn!(
                        order_id = %order_id,
                        emby_user_id = %emby_user_id,
                        error = %err,
                        "economy post-fulfillment hook failed"
                    );
                    self.record_event(
                        order_id,
                        EVENT_ECONOMY_SETTLED,
                        "system",
                        &format!("积分联动结算失败: {err}"),
                        "{}",
                    )
                    .await;
                }
            }
        }

        Ok(true)
    }

    async fn fulfill_plan_new(
        &self,
        _order_id: &str,
        prov_enc: &str,
        duration_days: i64,
        group_id: &str,
        library_scope: &str,
        allowed_lib_ids: &[String],
    ) -> Result<(Value, Option<String>)> {
        let host = self.host_users();
        let client = if host.is_none() {
            self.emby_client()
        } else {
            None
        };
        if host.is_none() && client.is_none() {
            return Err(HexError::Config("Emby 服务未配置，无法创建账号".into()));
        }
        let key = self.provisioning_key();
        let payload = decrypt_provisioning_payload(&key, prov_enc)?;
        let days = if duration_days > 0 { duration_days } else { 30 };
        let enable_all = !library_scope.eq_ignore_ascii_case("selected");

        let (user_id, user_name) = if let Some(ref host_bridge) = host {
            if host_bridge
                .find_user_by_name(payload.username.trim())
                .await?
                .is_some()
            {
                return Err(HexError::InvalidInput(format!(
                    "用户名已存在: {}",
                    payload.username
                )));
            }
            let created = host_bridge
                .create_user(HostProvisionUserRequest {
                    username: payload.username.clone(),
                    password: payload.password.clone(),
                    display_name: Some(payload.username.clone()),
                    is_admin: false,
                    all_libraries_allowed: enable_all,
                    allowed_library_ids: allowed_lib_ids.to_vec(),
                })
                .await?;
            (created.id, created.username)
        } else if let Some(ref emby_cli) = client {
            // Check remote duplicate username before creating
            if let Ok(remote_users) = emby_cli.list_users().await
                && remote_users
                    .iter()
                    .any(|u| u.name.eq_ignore_ascii_case(payload.username.trim()))
            {
                return Err(HexError::InvalidInput(format!(
                    "Emby 用户名已存在: {}",
                    payload.username
                )));
            }
            let created = emby_cli
                .create_user(&payload.username, &payload.password)
                .await?;
            if let Err(policy_err) = emby_cli
                .set_user_library_policy(&created.id, enable_all, allowed_lib_ids)
                .await
            {
                // Rollback half-created user so unrestricted accounts are never left behind!
                let _ = emby_cli
                    .delete_user_for_provisioning_rollback(&created.id)
                    .await;
                return Err(HexError::Other(format!(
                    "写入媒体库权限失败，已安全回滚 Emby 用户: {policy_err}"
                )));
            }
            (created.id, created.name)
        } else {
            return Err(HexError::Config("Emby 服务未配置，无法创建账号".into()));
        };

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let new_exp = (now + ChronoDuration::days(days)).to_rfc3339();
        let pass_hash = hash_portal_password(&payload.password);

        let local_persist_res: Result<()> = async {
            let mut tx = self.store.begin_immediate().await?;
            sqlx::query(
                r#"INSERT INTO emby_user_accounts
                   (emby_user_id, emby_user_name, display_name, email, enabled, expires_at,
                    never_expires, portal_pass_hash, created_at, updated_at)
                   VALUES (?, ?, ?, ?, 1, ?, 0, ?, ?, ?)
                   ON CONFLICT(emby_user_id) DO UPDATE SET
                     emby_user_name = excluded.emby_user_name,
                     email = CASE WHEN excluded.email <> '' THEN excluded.email ELSE emby_user_accounts.email END,
                     enabled = 1,
                     expires_at = excluded.expires_at,
                     portal_pass_hash = excluded.portal_pass_hash,
                     updated_at = excluded.updated_at"#,
            )
            .bind(&user_id)
            .bind(&user_name)
            .bind(&user_name)
            .bind(&payload.email)
            .bind(&new_exp)
            .bind(&pass_hash)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            if !group_id.trim().is_empty() {
                sqlx::query(
                    "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                )
                .bind(group_id.trim())
                .bind(&user_id)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            }
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            Ok(())
        }
        .await;

        if let Err(db_err) = local_persist_res {
            if let Some(ref host_bridge) = host {
                let _ = host_bridge.rollback_provisioned_user(&user_id).await;
            } else if let Some(ref emby_cli) = client {
                let _ = emby_cli
                    .delete_user_for_provisioning_rollback(&user_id)
                    .await;
            }
            return Err(HexError::Other(format!(
                "写入本地账号记录失败，已安全回滚用户: {db_err}"
            )));
        }

        let result = json!({
            "product_type": "plan_new",
            "emby_user_id": user_id,
            "emby_user_name": user_name,
            "duration_days": days,
            "new_expires_at": new_exp,
            "group_id": group_id,
            "summary": format!("已创建 Emby 账号 {user_name}，有效期 +{days} 天"),
        });
        Ok((result, Some(user_id)))
    }

    async fn fulfill_plan_renew(
        &self,
        emby_user_id: &str,
        emby_user_name: &str,
        duration_days: i64,
        group_id: &str,
    ) -> Result<(Value, Option<String>)> {
        if duration_days <= 0 {
            return Err(HexError::InvalidInput(
                "续期套餐 duration_days 必须大于 0".into(),
            ));
        }
        let uid = emby_user_id.trim();
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let mut prev_exp: Option<String> = None;
        let mut prev_never = false;
        let mut new_exp_out: Option<String> = None;
        let mut re_enable_skipped_reason: Option<String> = None;
        let mut grace_ban_cleared = false;

        if !uid.is_empty() {
            if let Some(host) = self.host_users() {
                // Lux single-source mode: atomically clear `expired_grace_exhausted` on Lux `users`
                // without touching `emby_user_ban_states`.
                let allow_enable = match host
                    .clear_user_disabled_if_reason(uid, BAN_REASON_EXPIRED_GRACE)
                    .await
                    .map_err(|e| HexError::Other(format!("恢复账号状态失败: {e}")))?
                {
                    HostClearDisabledOutcome::Cleared => {
                        grace_ban_cleared = true;
                        true
                    }
                    HostClearDisabledOutcome::NotDisabled | HostClearDisabledOutcome::NotFound => {
                        true
                    }
                    HostClearDisabledOutcome::DifferentReason(reason) => {
                        re_enable_skipped_reason = Some(if reason.trim().is_empty() {
                            "manual_disabled".to_owned()
                        } else {
                            reason
                        });
                        false
                    }
                };

                let mut tx = self.store.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT OR IGNORE INTO emby_user_accounts
                       (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?)"#,
                )
                .bind(uid)
                .bind(emby_user_name)
                .bind(emby_user_name)
                .bind(if allow_enable { 1_i64 } else { 0_i64 })
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

                let current: (Option<String>, bool) = sqlx::query_as(
                    "SELECT expires_at, never_expires FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                prev_exp = current.0;
                prev_never = current.1;

                if duration_days > 0 {
                    let base = prev_exp
                        .as_deref()
                        .and_then(hexgate_db::parse_emby_account_expiry_end)
                        .filter(|dt| *dt > now)
                        .unwrap_or(now);
                    let new_exp = (base + ChronoDuration::days(duration_days)).to_rfc3339();
                    if allow_enable {
                        sqlx::query(
                            "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                        )
                        .bind(&new_exp)
                        .bind(&now_iso)
                        .bind(uid)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                    } else {
                        sqlx::query(
                            "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                        )
                        .bind(&new_exp)
                        .bind(&now_iso)
                        .bind(uid)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| HexError::Other(e.to_string()))?;
                    }
                    new_exp_out = Some(new_exp);
                } else if allow_enable {
                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }

                if !group_id.trim().is_empty() {
                    sqlx::query(
                        "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                    )
                    .bind(group_id.trim())
                    .bind(uid)
                    .bind(&now_iso)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            } else {
                // D5-P1-1: Pre-check active bans and local `enabled` before touching Emby.
                // Never re-enable an account with an active non-grace ban or non-grace manual disable.
                let pre_active_bans: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(uid)
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let pre_enabled: Option<bool> = sqlx::query_scalar(
                    "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_optional(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let pre_decision = classify_fulfillment_enable_state(
                    &pre_active_bans,
                    pre_enabled.unwrap_or(true),
                );

                let mut emby_re_enabled = false;
                if pre_decision.allow_enable {
                    // D5-P1-8: Re-enable user BEFORE committing local expiry extension so that
                    // transient failures mark `grant_status = 'failed'` for reconciler retry without
                    // silently locking out a paid user or double-extending expiry on retry.
                    emby_re_enabled = self
                        .enable_remote_user_with_retry(uid, "payment_plan_renew")
                        .await
                        .map_err(|e| HexError::Other(format!("恢复账号状态失败: {e}")))?;
                }

                let mut tx = self.store.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT OR IGNORE INTO emby_user_accounts
                   (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?)"#,
                )
                .bind(uid)
                .bind(emby_user_name)
                .bind(emby_user_name)
                .bind(if pre_decision.allow_enable {
                    1_i64
                } else {
                    0_i64
                })
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

                let current: (Option<String>, bool, bool) = sqlx::query_as(
                "SELECT expires_at, never_expires, enabled FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
                prev_exp = current.0;
                prev_never = current.1;
                let tx_enabled = current.2;

                // Re-check ban state & enabled inside the IMMEDIATE transaction to catch concurrent
                // non-grace ban escalations or manual disables that occurred during Emby I/O.
                let tx_active_bans: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(uid)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let tx_decision = classify_fulfillment_enable_state(&tx_active_bans, tx_enabled);
                let allow_enable = pre_decision.allow_enable && tx_decision.allow_enable;
                re_enable_skipped_reason = if allow_enable {
                    None
                } else {
                    tx_decision.skipped_reason.or(pre_decision.skipped_reason)
                };

                if duration_days > 0 {
                    let base = prev_exp
                        .as_deref()
                        .and_then(hexgate_db::parse_emby_account_expiry_end)
                        .filter(|dt| *dt > now)
                        .unwrap_or(now);
                    let new_exp = (base + ChronoDuration::days(duration_days)).to_rfc3339();
                    if allow_enable {
                        sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&new_exp)
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                    } else {
                        sqlx::query(
                        "UPDATE emby_user_accounts SET expires_at = ?, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&new_exp)
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                    }
                    new_exp_out = Some(new_exp);
                } else if allow_enable {
                    sqlx::query(
                    "UPDATE emby_user_accounts SET enabled = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                }

                if allow_enable {
                    let cleared = sqlx::query(
                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
                )
                .bind(&now_iso)
                .bind(&now_iso)
                .bind(uid)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                    grace_ban_cleared = cleared.rows_affected() > 0;
                }

                if !group_id.trim().is_empty() {
                    sqlx::query(
                    "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                )
                .bind(group_id.trim())
                .bind(uid)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;

                // If we optimistically re-enabled user before tx, but a concurrent non-grace ban or
                // manual disable landed before commit, re-disable immediately after commit.
                if emby_re_enabled
                    && !allow_enable
                    && let Some(Err(e)) = self
                        .disable_remote_user(uid, "concurrent_ban_during_plan_renew")
                        .await
                {
                    warn!(
                        emby_user_id = %uid,
                        reason = ?re_enable_skipped_reason,
                        error = %e,
                        "fulfill_plan_renew failed to re-disable user after concurrent ban/disable change"
                    );
                }
            }
        }

        let mut result = json!({
            "product_type": "plan_renew",
            "emby_user_id": uid,
            "emby_user_name": emby_user_name,
            "duration_days": duration_days,
            "prev_expires_at": prev_exp,
            "prev_never_expires": prev_never,
            "new_expires_at": new_exp_out,
            "expires_at": new_exp_out,
            "group_id": group_id,
            "grace_ban_cleared": grace_ban_cleared,
        });
        if let Some(reason) = re_enable_skipped_reason {
            result["re_enable_skipped_reason"] = json!(reason);
        }
        Ok((result, None))
    }

    async fn fulfill_permanent_or_whitelist(
        &self,
        kind: &str,
        emby_user_id: &str,
        emby_user_name: &str,
        group_id: &str,
    ) -> Result<(Value, Option<String>)> {
        let uid = emby_user_id.trim();
        let now_iso = Utc::now().to_rfc3339();
        let mut prev_exp: Option<String> = None;
        let mut prev_never = false;
        let mut re_enable_skipped_reason: Option<String> = None;
        let mut grace_ban_cleared = false;

        if !uid.is_empty() {
            if let Some(host) = self.host_users() {
                let allow_enable = match host
                    .clear_user_disabled_if_reason(uid, BAN_REASON_EXPIRED_GRACE)
                    .await
                    .map_err(|e| HexError::Other(format!("恢复账号状态失败: {e}")))?
                {
                    HostClearDisabledOutcome::Cleared => {
                        grace_ban_cleared = true;
                        true
                    }
                    HostClearDisabledOutcome::NotDisabled | HostClearDisabledOutcome::NotFound => {
                        true
                    }
                    HostClearDisabledOutcome::DifferentReason(reason) => {
                        re_enable_skipped_reason = Some(if reason.trim().is_empty() {
                            "manual_disabled".to_owned()
                        } else {
                            reason
                        });
                        false
                    }
                };

                let mut tx = self.store.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT OR IGNORE INTO emby_user_accounts
                       (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?)"#,
                )
                .bind(uid)
                .bind(emby_user_name)
                .bind(emby_user_name)
                .bind(if allow_enable { 1_i64 } else { 0_i64 })
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

                let current: (Option<String>, bool) = sqlx::query_as(
                    "SELECT expires_at, never_expires FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                prev_exp = current.0;
                prev_never = current.1;

                if allow_enable {
                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 1, never_expires = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                } else {
                    sqlx::query(
                        "UPDATE emby_user_accounts SET never_expires = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }

                if !group_id.trim().is_empty() {
                    sqlx::query(
                        "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                    )
                    .bind(group_id.trim())
                    .bind(uid)
                    .bind(&now_iso)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            } else {
                // D5-P1-1: Pre-check active bans and local `enabled` before touching Emby.
                let pre_active_bans: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(uid)
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let pre_enabled: Option<bool> = sqlx::query_scalar(
                    "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_optional(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let pre_decision = classify_fulfillment_enable_state(
                    &pre_active_bans,
                    pre_enabled.unwrap_or(true),
                );

                let mut emby_re_enabled = false;
                if pre_decision.allow_enable {
                    // D5-P1-8: Ensure user re-enable succeeds before marking permanent fulfillment done.
                    emby_re_enabled = self
                        .enable_remote_user_with_retry(uid, "payment_permanent_or_whitelist")
                        .await
                        .map_err(|e| HexError::Other(format!("恢复账号状态失败: {e}")))?;
                }

                let mut tx = self.store.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT OR IGNORE INTO emby_user_accounts
                   (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?)"#,
                )
                .bind(uid)
                .bind(emby_user_name)
                .bind(emby_user_name)
                .bind(if pre_decision.allow_enable {
                    1_i64
                } else {
                    0_i64
                })
                .bind(&now_iso)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

                let current: (Option<String>, bool, bool) = sqlx::query_as(
                "SELECT expires_at, never_expires, enabled FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
                prev_exp = current.0;
                prev_never = current.1;
                let tx_enabled = current.2;

                let tx_active_bans: Vec<(String,)> = sqlx::query_as(
                    "SELECT reason FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
                )
                .bind(uid)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                let tx_decision = classify_fulfillment_enable_state(&tx_active_bans, tx_enabled);
                let allow_enable = pre_decision.allow_enable && tx_decision.allow_enable;
                re_enable_skipped_reason = if allow_enable {
                    None
                } else {
                    tx_decision.skipped_reason.or(pre_decision.skipped_reason)
                };

                if allow_enable {
                    sqlx::query(
                    "UPDATE emby_user_accounts SET enabled = 1, never_expires = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

                    let cleared = sqlx::query(
                    "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1 AND reason = ?",
                )
                .bind(&now_iso)
                .bind(&now_iso)
                .bind(uid)
                .bind(BAN_REASON_EXPIRED_GRACE)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                    grace_ban_cleared = cleared.rows_affected() > 0;
                } else {
                    sqlx::query(
                    "UPDATE emby_user_accounts SET never_expires = 1, grace_deducted_days = 0, grace_started_at = NULL, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                }

                if !group_id.trim().is_empty() {
                    sqlx::query(
                    "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
                )
                .bind(group_id.trim())
                .bind(uid)
                .bind(&now_iso)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;

                if emby_re_enabled
                    && !allow_enable
                    && let Some(Err(e)) = self
                        .disable_remote_user(uid, "concurrent_ban_during_permanent_fulfill")
                        .await
                {
                    warn!(
                        emby_user_id = %uid,
                        reason = ?re_enable_skipped_reason,
                        error = %e,
                        "fulfill_permanent_or_whitelist failed to re-disable user after concurrent ban/disable change"
                    );
                }
            }
        }

        let mut result = json!({
            "product_type": kind,
            "emby_user_id": uid,
            "emby_user_name": emby_user_name,
            "prev_expires_at": prev_exp,
            "prev_never_expires": prev_never,
            "never_expires": true,
            "group_id": group_id,
            "grace_ban_cleared": grace_ban_cleared,
        });
        if let Some(reason) = re_enable_skipped_reason {
            result["re_enable_skipped_reason"] = json!(reason);
        }
        Ok((result, None))
    }

    async fn fulfill_points_pack(
        &self,
        order_id: &str,
        emby_user_id: &str,
        emby_user_name: &str,
        credit: i64,
    ) -> Result<(Value, Option<String>)> {
        let now_iso = Utc::now().to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;
        let (bal, _, _) = adjust_granules_tx(
            &mut tx,
            &AdjustGranulesRequest {
                emby_user_id: emby_user_id.to_owned(),
                emby_user_name: emby_user_name.to_owned(),
                delta: credit,
                tx_type: "purchase".into(),
                related_type: "payment_order".into(),
                related_id: order_id.to_owned(),
                related_order_id: order_id.to_owned(),
                idempotency_key: format!("order-grant:{order_id}"),
                note: format!("支付订单 {order_id} 发放积分"),
                operator: "system".into(),
                allow_clamp_to_zero: false,
            },
            &now_iso,
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok((
            json!({
                "product_type": "points",
                "credited_granules": credit,
                "balance_after": bal,
            }),
            None,
        ))
    }

    // -------------------------------------------------------------------------
    // Close / Expire Order (Wipes Provisioning Payload, Releases Stock & Points)
    // -------------------------------------------------------------------------

    pub async fn close_order(&self, order_id: &str) -> Result<bool> {
        self.transition_unpaid_to_terminal(order_id, "closed", EVENT_CLOSED, "system", "关闭订单")
            .await
    }

    pub async fn close_order_with_reason(
        &self,
        order_id: &str,
        actor: &str,
        reason: &str,
    ) -> Result<bool> {
        let eff_actor = if actor.trim().is_empty() {
            "admin"
        } else {
            actor.trim()
        };
        let eff_reason = if reason.trim().is_empty() {
            "管理员手动关闭订单"
        } else {
            reason.trim()
        };
        self.transition_unpaid_to_terminal(order_id, "closed", EVENT_CLOSED, eff_actor, eff_reason)
            .await
    }

    pub async fn expire_order(&self, order_id: &str, actor: &str, reason: &str) -> Result<bool> {
        self.transition_unpaid_to_terminal(order_id, "expired", EVENT_EXPIRED, actor, reason)
            .await
    }

    async fn transition_unpaid_to_terminal(
        &self,
        order_id: &str,
        target_status: &str,
        event_type: &str,
        actor: &str,
        reason: &str,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self.store.begin_immediate().await?;

        type CloseMeta = (String, String, String, i64, i64, i64);
        let meta: Option<CloseMeta> = sqlx::query_as(
            "SELECT product_id, emby_user_id, emby_user_name, stock_reserved, points_held, points_used FROM payment_orders WHERE order_id = ? AND pay_status = 'unpaid'",
        )
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let Some((
            product_id,
            emby_user_id,
            emby_user_name,
            stock_reserved,
            points_held,
            points_used,
        )) = meta
        else {
            return Ok(false);
        };

        // Immediately wipe `provisioning_payload_enc` on close or expire so credentials never linger.
        let res = sqlx::query(
            r#"UPDATE payment_orders
               SET pay_status = ?,
                   provisioning_payload_enc = '',
                   stock_reserved = 0,
                   points_held = 0,
                   last_error = ?,
                   updated_at = ?
               WHERE order_id = ? AND pay_status = 'unpaid'"#,
        )
        .bind(target_status)
        .bind(reason)
        .bind(&now)
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if res.rows_affected() == 0 {
            return Ok(false);
        }

        if stock_reserved > 0 {
            let _ = sqlx::query(
                "UPDATE payment_products SET reserved = MAX(reserved - 1, 0), updated_at = ? WHERE id = ?",
            )
            .bind(&now)
            .bind(&product_id)
            .execute(&mut *tx)
            .await;
        }

        if points_held > 0 && points_used > 0 && !emby_user_id.trim().is_empty() {
            let _ = adjust_granules_tx(
                &mut tx,
                &AdjustGranulesRequest {
                    emby_user_id: emby_user_id.clone(),
                    emby_user_name,
                    delta: points_used,
                    tx_type: TX_TYPE_ORDER_POINTS_UNHOLD.into(),
                    related_type: "payment_order".into(),
                    related_id: order_id.to_owned(),
                    related_order_id: order_id.to_owned(),
                    idempotency_key: format!("unhold:{order_id}"),
                    note: format!("订单 {order_id} 未支付退回预扣积分（{reason}）"),
                    operator: "system".into(),
                    allow_clamp_to_zero: false,
                },
                &now,
            )
            .await?;
        }

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        self.record_event(order_id, event_type, actor, reason, "{}")
            .await;
        Ok(true)
    }

    /// Close all unpaid orders whose `expires_at` timestamp is due, checking upstream gateway
    /// first (when configured) to prevent closing already-paid orders!
    pub async fn expire_unpaid_orders(&self, limit: i64) -> Result<usize> {
        const PAGE_SIZE: i64 = 200;
        let now = Utc::now();
        let target = limit.clamp(1, 500) as usize;
        let xorpay = self.xorpay_client();
        let mut expired = 0usize;
        let mut due_handled = 0usize;
        let mut last_id = String::new();

        while due_handled < target {
            let candidates: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT order_id, expires_at, provider, provider_order_id FROM payment_orders WHERE pay_status = 'unpaid' AND expires_at IS NOT NULL AND expires_at != '' AND order_id > ? ORDER BY order_id ASC LIMIT ?",
            )
            .bind(&last_id)
            .bind(PAGE_SIZE)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            if candidates.is_empty() {
                break;
            }
            let batch_len = candidates.len();
            for (order_id, expires_at, provider, provider_order_id) in candidates {
                last_id = order_id.clone();
                if due_handled >= target {
                    break;
                }
                if !hexgate_db::is_timestamp_due(&expires_at, now) {
                    continue;
                }
                due_handled += 1;
                if provider.trim().eq_ignore_ascii_case("xorpay")
                    && !provider_order_id.trim().is_empty()
                    && let Some(ref client) = xorpay
                    && let Ok(q) = client.query_order(&order_id).await
                    && q.status == REMOTE_STATUS_PAID
                {
                    if let Ok(mark) = self
                        .mark_order_paid_core(
                            &order_id,
                            &q.provider_order_id,
                            None,
                            false,
                            Some("xorpay"),
                            None,
                            "query",
                            &q.raw,
                        )
                        .await
                        && (mark.transitioned || (mark.already_paid && mark.grant_status == "none"))
                        && !mark.manual_review
                    {
                        let _ = self.grant_order(&order_id).await;
                    }
                    continue;
                }
                if self
                    .expire_order(&order_id, "system", "订单支付超时自动过期")
                    .await
                    .unwrap_or(false)
                {
                    expired += 1;
                }
            }
            if (batch_len as i64) < PAGE_SIZE {
                break;
            }
        }
        Ok(expired)
    }

    // -------------------------------------------------------------------------
    // Full & Partial Refund (Gateway + Emby Entitlement Revoke + Economy Clawback)
    // -------------------------------------------------------------------------

    pub async fn refund_order(
        &self,
        order_id: &str,
        reason: &str,
        operator: &str,
    ) -> Result<String> {
        let out = self
            .refund_order_full(&RefundOrderRequest {
                order_id: order_id.to_owned(),
                amount_cents: 0,
                reason: reason.to_owned(),
                revoke_entitlement: true,
                call_gateway: true,
                operator: operator.to_owned(),
            })
            .await?;
        Ok(out.refund_id)
    }

    pub async fn refund_order_full(&self, req: &RefundOrderRequest) -> Result<RefundOrderOutput> {
        let payment_cfg = self.payment_config();
        if !payment_cfg.refund_enabled {
            return Err(HexError::InvalidInput("系统未开启退款功能".into()));
        }
        if !req.call_gateway {
            return Err(HexError::InvalidInput(
                "禁止跳过支付通道执行本地假退款".into(),
            ));
        }

        let order_id = req.order_id.trim();
        let now = Utc::now().to_rfc3339();
        let operator = if req.operator.trim().is_empty() {
            "admin"
        } else {
            req.operator.trim()
        };
        let reason = if req.reason.trim().is_empty() {
            "管理员后台退款"
        } else {
            req.reason.trim()
        };

        // P0-6: Acquire SQLite immediate write lock BEFORE reading refunded balance & in-flight
        // pending refunds, and atomically commit the `status = 'pending'` mutex row BEFORE calling
        // upstream real-money gateway refund!
        let mut init_tx = self.store.begin_immediate().await?;

        type RefundOrderMeta = (
            String,
            String,
            String,
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
            String,
            String,
            String,
            String,
        );
        let order: Option<RefundOrderMeta> = sqlx::query_as(
            r#"SELECT provider, provider_order_id, product_type, emby_user_id, emby_user_name,
                      amount_cents, refunded_cents, points_used, points_held, cashback_granules,
                      pay_status, grant_status, entitlement_snapshot_json, grant_result_json
               FROM payment_orders WHERE order_id = ?"#,
        )
        .bind(order_id)
        .fetch_optional(&mut *init_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let Some((
            provider,
            provider_order_id,
            product_type,
            emby_user_id,
            emby_user_name,
            amount_cents,
            already_refunded,
            points_used,
            points_held,
            cashback_granules,
            pay_status,
            grant_status,
            snapshot_json,
            grant_result_json,
        )) = order
        else {
            return Err(HexError::NotFound(format!("order not found: {order_id}")));
        };

        if !matches!(pay_status.as_str(), "paid" | "partial_refunded") {
            return Err(HexError::InvalidInput(
                "only paid or partial_refunded orders can be refunded".into(),
            ));
        }
        if grant_status == "pending" {
            return Err(HexError::InvalidInput(
                "订单正在发放权益中，请稍候待发权结束后再发起退款".into(),
            ));
        }

        let (pending_sum, pending_count): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(amount_cents), 0), COUNT(*) FROM payment_refunds WHERE order_id = ? AND status = 'pending'",
        )
        .bind(order_id)
        .fetch_one(&mut *init_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if pending_count > 0 {
            return Err(HexError::InvalidInput(
                "该订单有正在处理中的退款，请稍候再试".into(),
            ));
        }

        let remaining = amount_cents - already_refunded - pending_sum;
        if remaining <= 0 {
            return Err(HexError::InvalidInput(
                "order already fully refunded".into(),
            ));
        }
        let refund_amt = if req.amount_cents <= 0 {
            remaining
        } else {
            req.amount_cents
        };
        if refund_amt > remaining || already_refunded + pending_sum + refund_amt > amount_cents {
            return Err(HexError::InvalidInput(format!(
                "refund amount {refund_amt} exceeds remaining refundable {remaining}"
            )));
        }
        if provider_order_id.trim().is_empty() {
            return Err(HexError::InvalidInput(
                "订单缺少渠道交易号 (aoid)，无法发起线上退款".into(),
            ));
        }

        let refund_id = generate_refund_id();
        sqlx::query(
            r#"INSERT INTO payment_refunds
               (id, order_id, provider, provider_order_id, amount_cents, status, revoke_entitlement,
                reason, operator, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?)"#,
        )
        .bind(&refund_id)
        .bind(order_id)
        .bind(&provider)
        .bind(&provider_order_id)
        .bind(refund_amt)
        .bind(if req.revoke_entitlement { 1_i64 } else { 0_i64 })
        .bind(reason)
        .bind(operator)
        .bind(&now)
        .bind(&now)
        .execute(&mut *init_tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        init_tx
            .commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        // Strictly require a real upstream gateway refund — NEVER fall back to a silent local fake refund!
        let (gateway_called, provider_raw) = if provider.eq_ignore_ascii_case("xorpay") {
            let Some(client) = self.xorpay_client() else {
                self.mark_refund_failed(&refund_id, order_id, operator, "XorPay 未配置", "")
                    .await;
                return Err(HexError::Config("XorPay 未配置，无法发起线上退款".into()));
            };
            match client.refund(&provider_order_id, refund_amt).await {
                Ok(resp) => (true, resp.raw),
                Err(e) => {
                    let msg = e.to_string();
                    self.mark_refund_failed(&refund_id, order_id, operator, &msg, "")
                        .await;
                    return Err(e);
                }
            }
        } else {
            let msg = format!("支付通道 '{provider}' 不支持线上退款，已拒绝本地假退款");
            self.mark_refund_failed(&refund_id, order_id, operator, &msg, "")
                .await;
            return Err(HexError::Unsupported(msg));
        };

        // Revoke entitlement if requested and order was previously granted
        let revoke_res =
            if req.revoke_entitlement && matches!(grant_status.as_str(), "done" | "granted") {
                Some(
                    self.revoke_entitlement(
                        &product_type,
                        &emby_user_id,
                        &snapshot_json,
                        &grant_result_json,
                    )
                    .await,
                )
            } else {
                None
            };
        let revoke_done = matches!(revoke_res, Some(Ok(ref r)) if r.action != "noop");
        let revoke_json = match &revoke_res {
            Some(Ok(r)) => serde_json::to_string(r).unwrap_or_default(),
            Some(Err(e)) => {
                warn!(
                    order_id = %order_id,
                    error = %e,
                    "refund succeeded upstream but entitlement revocation failed; preserving grant_status"
                );
                json!({ "error": e.to_string() }).to_string()
            }
            None => String::new(),
        };

        // Atomic CAS update of payment_orders & payment_refunds (setting grant_status = 'revoked' on revoke)
        let mut tx = self.store.begin_immediate().await?;
        let next_refunded = already_refunded + refund_amt;
        let full_refund = next_refunded >= amount_cents;
        let next_pay_status = if full_refund {
            "refunded"
        } else {
            "partial_refunded"
        };
        let done_ts = Utc::now().to_rfc3339();

        let cas = if revoke_done {
            sqlx::query(
                r#"UPDATE payment_orders
                   SET pay_status = ?, refunded_cents = ?, grant_status = 'revoked', updated_at = ?
                   WHERE order_id = ? AND pay_status IN ('paid', 'partial_refunded') AND refunded_cents = ?"#,
            )
            .bind(next_pay_status)
            .bind(next_refunded)
            .bind(&done_ts)
            .bind(order_id)
            .bind(already_refunded)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
        } else {
            sqlx::query(
                r#"UPDATE payment_orders
                   SET pay_status = ?, refunded_cents = ?, updated_at = ?
                   WHERE order_id = ? AND pay_status IN ('paid', 'partial_refunded') AND refunded_cents = ?"#,
            )
            .bind(next_pay_status)
            .bind(next_refunded)
            .bind(&done_ts)
            .bind(order_id)
            .bind(already_refunded)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
        };
        if cas.rows_affected() == 0 {
            // P0-6: NEVER leave a zombie `'pending'` row when upstream already refunded money!
            error!(
                order_id = %order_id,
                refund_id = %refund_id,
                amount_cents = refund_amt,
                "CRITICAL: upstream gateway refund succeeded but payment_orders CAS affected 0 rows; marking refund conflict_manual_review"
            );
            let _ = sqlx::query(
                "UPDATE payment_refunds SET status = 'conflict_manual_review', revoke_result_json = ?, provider_raw = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&revoke_json)
            .bind(&provider_raw)
            .bind(&done_ts)
            .bind(&refund_id)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
            let conflict_msg = format!(
                "上游已退款 ¥{}，但订单状态 CAS 冲突（refund_id={refund_id}），已标记 conflict_manual_review 需立即人工核查",
                cents_to_yuan(refund_amt)
            );
            self.record_event(
                order_id,
                EVENT_REFUND_FAILED,
                operator,
                &conflict_msg,
                &provider_raw,
            )
            .await;
            self.emit_payment_alert(
                "refund_conflict",
                order_id,
                "支付退款状态冲突高危告警",
                &conflict_msg,
            );
            return Err(HexError::InvalidInput(
                "concurrent refund conflict on order; marked conflict_manual_review".into(),
            ));
        }

        sqlx::query(
            "UPDATE payment_refunds SET status = 'success', revoke_result_json = ?, provider_raw = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&revoke_json)
        .bind(&provider_raw)
        .bind(&done_ts)
        .bind(&refund_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        // Claw back cashback & inviter rebate + return held discount points
        let eco = self.economy_service();
        let _ = eco
            .on_order_refunded(&OrderRefundedPointsEvent {
                refund_id: refund_id.clone(),
                order_id: order_id.to_owned(),
                emby_user_id,
                emby_user_name,
                order_amount_cents: amount_cents,
                refund_amount_cents: refund_amt,
                full_refund,
                points_used,
                points_held: points_held > 0,
                cashback_granules,
            })
            .await;

        self.record_event(
            order_id,
            if full_refund {
                EVENT_REFUNDED
            } else {
                EVENT_PARTIAL_REFUNDED
            },
            operator,
            &format!("退款成功 ¥{}（{}）", cents_to_yuan(refund_amt), reason),
            &revoke_json,
        )
        .await;
        if revoke_done {
            self.record_event(
                order_id,
                EVENT_ENTITLEMENT_REVOKED,
                operator,
                "已同步回收订单对应权益",
                &revoke_json,
            )
            .await;
        } else if let Some(Err(ref err)) = revoke_res {
            self.record_event(
                order_id,
                EVENT_REFUND_FAILED,
                operator,
                &format!("退款已完成，但权益回收失败（需人工处理）：{err}"),
                &revoke_json,
            )
            .await;
            self.emit_payment_alert(
                "revoke_failed",
                order_id,
                "退款后权益回收失败告警",
                &format!("订单 {order_id} 已退款，但回收权益失败：{err}"),
            );
        }

        Ok(RefundOrderOutput {
            refund_id,
            order_id: order_id.to_owned(),
            refunded_amount_cents: refund_amt,
            total_refunded_cents: next_refunded,
            pay_status: next_pay_status.into(),
            gateway_called,
            revoke: revoke_res.and_then(|r| r.ok()),
        })
    }

    async fn mark_refund_failed(
        &self,
        refund_id: &str,
        order_id: &str,
        operator: &str,
        err_msg: &str,
        raw: &str,
    ) {
        let now = Utc::now().to_rfc3339();
        let _ = sqlx::query(
            "UPDATE payment_refunds SET status = 'failed', provider_raw = ?, updated_at = ? WHERE id = ?",
        )
        .bind(if raw.is_empty() { err_msg } else { raw })
        .bind(&now)
        .bind(refund_id)
        .execute(self.store.pool())
        .await;
        self.record_event(
            order_id,
            EVENT_REFUND_FAILED,
            operator,
            &format!("退款失败: {err_msg}"),
            raw,
        )
        .await;
    }

    async fn revoke_entitlement(
        &self,
        product_type: &str,
        emby_user_id: &str,
        snapshot_json: &str,
        grant_result_json: &str,
    ) -> Result<RevokeResult> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Ok(RevokeResult {
                action: "noop".into(),
                note: "订单未关联 Emby 用户 ID".into(),
                ..Default::default()
            });
        }
        let snap: Value = serde_json::from_str(snapshot_json).unwrap_or_else(|_| json!({}));
        let prev: Value = serde_json::from_str(grant_result_json).unwrap_or_else(|_| json!({}));
        let now = Utc::now();
        let now_iso = now.to_rfc3339();

        match product_type.trim().to_ascii_lowercase().as_str() {
            "plan_renew" | "renew" => {
                let days = snap["duration_days"]
                    .as_i64()
                    .filter(|&d| d > 0)
                    .or_else(|| prev["duration_days"].as_i64())
                    .unwrap_or(0);
                let mut preserved_never_expires = false;
                let mut target_exp = prev["prev_expires_at"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| now_iso.clone());

                let mut tx = self.store.begin_immediate().await?;
                let acct: Option<(Option<String>, bool)> = sqlx::query_as(
                    "SELECT expires_at, never_expires FROM emby_user_accounts WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| HexError::Other(format!("query emby account failed: {e}")))?;

                if let Some((current_exp, current_never_expires)) = acct {
                    preserved_never_expires = current_never_expires;
                    target_exp = if let Some(cur) = current_exp
                        .as_deref()
                        .and_then(hexgate_db::parse_emby_account_expiry_end)
                        && days > 0
                    {
                        (cur - ChronoDuration::days(days)).to_rfc3339()
                    } else if let Some(p) = prev["prev_expires_at"].as_str() {
                        p.to_owned()
                    } else {
                        now_iso.clone()
                    };
                }

                sqlx::query(
                    "UPDATE emby_user_accounts SET expires_at = ?, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(&target_exp)
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(format!("rollback expires_at failed: {e}")))?;

                tx.commit().await.map_err(|e| {
                    HexError::Other(format!("commit expires_at rollback failed: {e}"))
                })?;

                Ok(RevokeResult {
                    action: "rollback_days".into(),
                    restored_expiry: Some(target_exp.clone()),
                    never_expires: preserved_never_expires,
                    removed_from_group: String::new(),
                    user_disabled: false,
                    note: format!("已回退 {days} 天，当前到期日 {target_exp}"),
                })
            }
            "permanent" | "whitelist" => {
                let group_id = snap["group_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| prev["group_id"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let prev_never = prev["prev_never_expires"].as_bool().unwrap_or(false);
                let restore_exp = prev["prev_expires_at"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| now_iso.clone());

                let mut tx = self.store.begin_immediate().await?;
                if !group_id.is_empty() {
                    sqlx::query(
                        "DELETE FROM emby_user_group_members WHERE group_id = ? AND user_id = ?",
                    )
                    .bind(&group_id)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(format!("remove group member failed: {e}")))?;
                }
                sqlx::query(
                    "UPDATE emby_user_accounts SET expires_at = ?, never_expires = ?, updated_at = ? WHERE emby_user_id = ?",
                )
                .bind(&restore_exp)
                .bind(prev_never)
                .bind(&now_iso)
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(format!("restore permanent/whitelist expiry failed: {e}")))?;
                tx.commit().await.map_err(|e| {
                    HexError::Other(format!("commit permanent/whitelist revoke failed: {e}"))
                })?;

                Ok(RevokeResult {
                    action: if product_type.eq_ignore_ascii_case("whitelist") {
                        "revoke_whitelist".into()
                    } else {
                        "revoke_permanent".into()
                    },
                    restored_expiry: Some(restore_exp),
                    never_expires: prev_never,
                    removed_from_group: group_id,
                    user_disabled: false,
                    note: "已撤销永久/白名单权益".into(),
                })
            }
            "plan_new" | "new" => {
                if let Some(host) = self.host_users() {
                    host.set_user_disabled_state(
                        uid,
                        true,
                        BAN_REASON_REFUND_REVOKED,
                        "新开账号订单已退款吊销，账号已禁用",
                    )
                    .await
                    .map_err(|e| HexError::Other(format!("disable user failed: {e}")))?;

                    let mut tx = self.store.begin_immediate().await?;
                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 0, expires_at = ?, never_expires = 0, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now_iso)
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(format!("disable local emby account failed: {e}")))?;
                    tx.commit().await.map_err(|e| {
                        HexError::Other(format!("commit plan_new revoke failed: {e}"))
                    })?;
                } else {
                    match self
                        .disable_remote_user(uid, "payment_plan_new_refund_revoked")
                        .await
                    {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            return Err(HexError::Other(format!("disable user failed: {e}")));
                        }
                        None => {
                            return Err(HexError::Config(
                                "Emby 服务未配置，无法禁用新开账号".into(),
                            ));
                        }
                    }

                    let mut tx = self.store.begin_immediate().await?;
                    let acct_name: Option<String> = sqlx::query_scalar(
                        "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
                    )
                    .bind(uid)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(format!("query emby_user_name failed: {e}")))?;
                    let user_name = acct_name
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            prev["emby_user_name"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| uid.to_owned());

                    sqlx::query(
                        "UPDATE emby_user_accounts SET enabled = 0, expires_at = ?, never_expires = 0, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now_iso)
                    .bind(&now_iso)
                    .bind(uid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(format!("disable local emby account failed: {e}")))?;

                    sqlx::query(
                        r#"INSERT INTO emby_user_ban_states
                           (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                           VALUES (?, ?, ?, 1, ?, ?, ?, NULL)
                           ON CONFLICT(emby_user_id) DO UPDATE SET
                             emby_user_name = excluded.emby_user_name,
                             reason = excluded.reason,
                             active = 1,
                             message = excluded.message,
                             updated_at = excluded.updated_at,
                             cleared_at = NULL"#,
                    )
                    .bind(uid)
                    .bind(&user_name)
                    .bind(BAN_REASON_REFUND_REVOKED)
                    .bind("新开账号订单已退款吊销，账号已禁用")
                    .bind(&now_iso)
                    .bind(&now_iso)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(format!("upsert refund_revoked ban state failed: {e}")))?;

                    tx.commit().await.map_err(|e| {
                        HexError::Other(format!("commit plan_new revoke failed: {e}"))
                    })?;
                }

                Ok(RevokeResult {
                    action: "disable_new_account".into(),
                    restored_expiry: Some(now_iso),
                    never_expires: false,
                    removed_from_group: String::new(),
                    user_disabled: true,
                    note: "已将新开账号立即过期并禁用 Emby 登录".into(),
                })
            }
            _ => Ok(RevokeResult {
                action: "noop".into(),
                note: "无需回收 Emby 权益".into(),
                ..Default::default()
            }),
        }
    }

    // -------------------------------------------------------------------------
    // Active Refresh Query, Stats, Reconciliation Report, Stock Repair & 17-Col BOM CSV
    // -------------------------------------------------------------------------

    /// Poll upstream gateway for an unpaid/expired order and sync local state.
    pub async fn refresh_order_from_gateway(
        &self,
        order_id: &str,
        actor: &str,
        is_public: bool,
    ) -> Result<Option<PaymentOrderRow>> {
        let Some(ord) = self.get_order(order_id).await? else {
            return Ok(None);
        };
        if !ord.provider.trim().eq_ignore_ascii_case("xorpay") {
            return Ok(Some(ord));
        }
        if !matches!(ord.pay_status.as_str(), "unpaid" | "expired") {
            return Ok(Some(ord));
        }
        if is_public
            && let Ok(rt) = self.runtime.read()
            && !rt.refresh_limiter.allow(order_id)
        {
            return Ok(Some(ord));
        }
        let Some(client) = self.xorpay_client() else {
            return Ok(Some(ord));
        };
        let q = client.query_order(order_id).await?;
        self.record_event(
            order_id,
            EVENT_QUERY_SYNCED,
            actor,
            &format!("主动查询状态：{} (raw={})", q.status, q.raw_status),
            &q.raw,
        )
        .await;

        match q.status.as_str() {
            REMOTE_STATUS_PAID => {
                let mark = self
                    .mark_order_paid_core(
                        order_id,
                        &q.provider_order_id,
                        None,
                        false,
                        Some("xorpay"),
                        None,
                        "query",
                        &q.raw,
                    )
                    .await?;
                if (mark.transitioned || (mark.already_paid && mark.grant_status == "none"))
                    && !mark.manual_review
                {
                    let _ = self.grant_order(order_id).await;
                }
            }
            REMOTE_STATUS_FEE_ERROR => {
                let msg = format!(
                    "通道查询返回支付金额不匹配（fee_error, order_id={order_id}, provider_order_id={}）",
                    q.provider_order_id
                );
                self.record_event(order_id, EVENT_NOTIFY_REJECTED, actor, &msg, &q.raw)
                    .await;
                self.emit_payment_alert(
                    "fee_error",
                    order_id,
                    "支付金额不匹配告警 (fee_error)",
                    &msg,
                );
            }
            REMOTE_STATUS_EXPIRED => {
                let _ = self
                    .expire_order(order_id, actor, "通道查询确认订单已过期")
                    .await;
            }
            _ => {}
        }
        self.get_order(order_id).await
    }

    pub async fn stats(&self) -> Result<PaymentStats> {
        let (total_orders,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM payment_orders")
            .fetch_one(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        let (paid_orders, total_revenue_cents): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(amount_cents), 0) FROM payment_orders WHERE pay_status IN ('paid', 'partial_refunded', 'refunded')",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let (total_refunded_cents,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(refunded_cents), 0) FROM payment_orders")
                .fetch_one(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        let (pending_grant_orders,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM payment_orders WHERE pay_status = 'paid' AND grant_status NOT IN ('granted', 'done')",
        )
        .fetch_one(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(PaymentStats {
            total_orders,
            paid_orders,
            total_revenue_cents,
            total_refunded_cents,
            pending_grant_orders,
        })
    }

    /// Detect products where `payment_products.reserved` drifted from actual active unpaid orders.
    pub async fn detect_stock_drifts(&self) -> Result<Vec<StockDriftItem>> {
        let prods: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT id, name, stock, reserved, sold FROM payment_products WHERE deleted_at IS NULL AND (stock > 0 OR reserved != 0)",
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if prods.is_empty() {
            return Ok(Vec::new());
        }
        let counts: Vec<(String, i64)> = sqlx::query_as(
            "SELECT product_id, COUNT(*) FROM payment_orders WHERE pay_status = 'unpaid' AND stock_reserved = 1 GROUP BY product_id",
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let actual_map: HashMap<String, i64> = counts.into_iter().collect();

        let mut drifts = Vec::new();
        for (pid, name, stock, recorded_reserved, sold) in prods {
            let actual = actual_map.get(&pid).copied().unwrap_or(0);
            if recorded_reserved != actual || recorded_reserved < 0 {
                drifts.push(StockDriftItem {
                    product_id: pid,
                    product_name: name,
                    stock,
                    recorded_reserved,
                    actual_reserved: actual,
                    sold,
                });
            }
        }
        Ok(drifts)
    }

    /// Repair drifted `payment_products.reserved` counters atomically from active unpaid orders.
    pub async fn repair_stock_reservations(&self) -> Result<Vec<StockDriftItem>> {
        let mut tx = self.store.begin_immediate().await?;
        let prods: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT id, name, stock, reserved, sold FROM payment_products WHERE deleted_at IS NULL AND (stock > 0 OR reserved != 0)",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let counts: Vec<(String, i64)> = sqlx::query_as(
            "SELECT product_id, COUNT(*) FROM payment_orders WHERE pay_status = 'unpaid' AND stock_reserved = 1 GROUP BY product_id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let actual_map: HashMap<String, i64> = counts.into_iter().collect();
        let now = Utc::now().to_rfc3339();
        let mut repaired = Vec::new();

        for (pid, name, stock, recorded_reserved, sold) in prods {
            let actual = actual_map.get(&pid).copied().unwrap_or(0);
            if recorded_reserved != actual || recorded_reserved < 0 {
                sqlx::query(
                    "UPDATE payment_products SET reserved = ?, updated_at = ? WHERE id = ?",
                )
                .bind(actual)
                .bind(&now)
                .bind(&pid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
                repaired.push(StockDriftItem {
                    product_id: pid,
                    product_name: name,
                    stock,
                    recorded_reserved,
                    actual_reserved: actual,
                    sold,
                });
            }
        }
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(repaired)
    }

    pub async fn inspect_anomalies(&self) -> Result<ReconcileAnomalies> {
        let now = Utc::now();
        let stuck_cutoff = (now - ChronoDuration::minutes(5)).to_rfc3339();
        let late_since = (now - ChronoDuration::days(30)).to_rfc3339();

        #[derive(FromRow)]
        struct RawOrder {
            order_id: String,
            provider_order_id: String,
            product_name: String,
            product_type: String,
            emby_user_name: String,
            amount_cents: i64,
            pay_status: String,
            grant_status: String,
            grant_attempts: i64,
            last_error: String,
            late_payment: bool,
            verify_source: String,
            created_at: String,
            paid_at: Option<String>,
            updated_at: String,
        }

        let to_item = |o: RawOrder, code: &str, label: String| AnomalyOrderItem {
            order_id: o.order_id,
            provider_order_id: o.provider_order_id,
            product_name: o.product_name,
            product_type: o.product_type,
            emby_user_name: o.emby_user_name,
            amount_cents: o.amount_cents,
            pay_status: o.pay_status,
            grant_status: o.grant_status,
            grant_attempts: o.grant_attempts,
            last_error: o.last_error,
            late_payment: o.late_payment,
            verify_source: o.verify_source,
            created_at: o.created_at,
            paid_at: o.paid_at,
            updated_at: o.updated_at,
            issue_code: code.to_owned(),
            issue_label: label,
        };

        let failed_raw: Vec<RawOrder> = sqlx::query_as(
            r#"SELECT order_id, provider_order_id, product_name, product_type, emby_user_name,
                      amount_cents, pay_status, grant_status, grant_attempts, last_error,
                      late_payment, verify_source, created_at, paid_at, updated_at
               FROM payment_orders
               WHERE pay_status = 'paid' AND grant_status IN ('failed', 'manual_review')
               ORDER BY updated_at DESC LIMIT 50"#,
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let failed_grants: Vec<AnomalyOrderItem> = failed_raw
            .into_iter()
            .map(|o| {
                let (code, label) = if o.grant_status == "manual_review" {
                    (
                        "manual_review",
                        "晚到款抵扣积分不足，已阻断自动履约需人工核查".into(),
                    )
                } else if o.grant_attempts >= MAX_AUTO_GRANT_ATTEMPTS {
                    (
                        "grant_exhausted",
                        format!(
                            "自动重试已耗尽（{}/{}），需人工处理",
                            o.grant_attempts, MAX_AUTO_GRANT_ATTEMPTS
                        ),
                    )
                } else {
                    ("grant_failed", "权益发放失败".into())
                };
                to_item(o, code, label)
            })
            .collect();

        let stuck_raw: Vec<RawOrder> = sqlx::query_as(
            r#"SELECT order_id, provider_order_id, product_name, product_type, emby_user_name,
                      amount_cents, pay_status, grant_status, grant_attempts, last_error,
                      late_payment, verify_source, created_at, paid_at, updated_at
               FROM payment_orders
               WHERE pay_status = 'paid' AND grant_status IN ('none', 'pending') AND updated_at <= ?
               ORDER BY updated_at ASC LIMIT 50"#,
        )
        .bind(&stuck_cutoff)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let stuck_grants: Vec<AnomalyOrderItem> = stuck_raw
            .into_iter()
            .map(|o| to_item(o, "grant_stuck", "已支付超过 5 分钟仍未完成发放".into()))
            .collect();

        let late_raw: Vec<RawOrder> = sqlx::query_as(
            r#"SELECT order_id, provider_order_id, product_name, product_type, emby_user_name,
                      amount_cents, pay_status, grant_status, grant_attempts, last_error,
                      late_payment, verify_source, created_at, paid_at, updated_at
               FROM payment_orders
               WHERE late_payment = 1 AND updated_at >= ?
               ORDER BY updated_at DESC LIMIT 30"#,
        )
        .bind(&late_since)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        let late_payments: Vec<AnomalyOrderItem> = late_raw
            .into_iter()
            .map(|o| to_item(o, "late_payment", "订单过期后到账并自动补发".into()))
            .collect();

        let refund_issues: Vec<RefundAnomalyItem> = sqlx::query_as(
            r#"SELECT id, order_id, provider, provider_order_id, amount_cents, status,
                      revoke_entitlement, revoke_result_json, reason, operator, provider_raw,
                      created_at, updated_at
               FROM payment_refunds
               WHERE status IN ('pending', 'failed', 'conflict_manual_review') AND created_at >= ?
               ORDER BY created_at DESC LIMIT 50"#,
        )
        .bind(&late_since)
        .fetch_all(self.store.pool())
        .await
        .unwrap_or_default();
        let refund_issues_count = refund_issues.len();

        let stock_drifts = self.detect_stock_drifts().await?;
        let total_count =
            failed_grants.len() + stuck_grants.len() + refund_issues_count + stock_drifts.len();

        Ok(ReconcileAnomalies {
            total_count,
            failed_grants,
            stuck_grants,
            late_payments,
            refund_issues_count,
            refund_issues,
            stock_drifts,
        })
    }

    /// Build Go-parity daily reconciliation report + anomaly snapshot.
    pub async fn build_reconciliation_report(&self, days: i64) -> Result<ReconciliationReport> {
        let days = if days <= 0 { 14 } else { days.min(90) };
        let now_local = Local::now();
        let now_utc = Utc::now();
        let today_start_naive = now_local.date_naive().and_time(NaiveTime::MIN);
        let today_start_local = Local
            .from_local_datetime(&today_start_naive)
            .earliest()
            .unwrap_or(now_local);
        let window_start = (today_start_local - ChronoDuration::days(days - 1))
            .with_timezone(&Utc)
            .to_rfc3339();

        let mut rows = Vec::with_capacity(days as usize);
        let mut row_index = HashMap::with_capacity(days as usize);
        for i in 0..days {
            let d = (today_start_local - ChronoDuration::days(i))
                .format("%Y-%m-%d")
                .to_string();
            row_index.insert(d.clone(), i as usize);
            rows.push(DailyReconcileRow {
                date: d,
                ..Default::default()
            });
        }

        type ReportOrderRow = (String, String, i64, bool, String, String, Option<String>);
        let orders: Vec<ReportOrderRow> = sqlx::query_as(
            r#"SELECT pay_status, grant_status, amount_cents, late_payment, verify_source, created_at, paid_at
               FROM payment_orders
               WHERE created_at >= ? OR (paid_at IS NOT NULL AND paid_at >= ?)"#,
        )
        .bind(&window_start)
        .bind(&window_start)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let mut totals = ReconcileTotals::default();
        for (
            pay_status,
            grant_status,
            amount_cents,
            late_payment,
            verify_source,
            created_at,
            paid_at,
        ) in orders
        {
            if let Some(c_dt) = hexgate_db::parse_compat_timestamp(&created_at) {
                let c_date = c_dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
                if let Some(&idx) = row_index.get(&c_date) {
                    rows[idx].created_orders += 1;
                    totals.created_orders += 1;
                }
            }
            if matches!(
                pay_status.as_str(),
                "paid" | "partial_refunded" | "refunded"
            ) {
                let paid_ref = paid_at
                    .as_deref()
                    .and_then(hexgate_db::parse_compat_timestamp)
                    .or_else(|| hexgate_db::parse_compat_timestamp(&created_at));
                if let Some(p_dt) = paid_ref {
                    let p_date = p_dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
                    if let Some(&idx) = row_index.get(&p_date) {
                        rows[idx].paid_orders += 1;
                        rows[idx].gmv_cents += amount_cents;
                        totals.paid_orders += 1;
                        totals.gmv_cents += amount_cents;
                        if matches!(grant_status.as_str(), "done" | "granted") {
                            rows[idx].fulfilled_orders += 1;
                            totals.fulfilled_orders += 1;
                        }
                        if grant_status == "failed" {
                            rows[idx].failed_grant_orders += 1;
                            totals.failed_grant_orders += 1;
                        }
                        if late_payment {
                            rows[idx].late_payment_orders += 1;
                            totals.late_payment_orders += 1;
                        }
                        match verify_source.as_str() {
                            "notify" => {
                                rows[idx].paid_by_notify += 1;
                                totals.paid_by_notify += 1;
                            }
                            "query" => {
                                rows[idx].paid_by_query += 1;
                                totals.paid_by_query += 1;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        let refunds: Vec<(i64, String)> = sqlx::query_as(
            "SELECT amount_cents, updated_at FROM payment_refunds WHERE status = 'success' AND updated_at >= ?",
        )
        .bind(&window_start)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        for (amt, updated_at) in refunds {
            if let Some(dt) = hexgate_db::parse_compat_timestamp(&updated_at) {
                let r_date = dt.with_timezone(&Local).format("%Y-%m-%d").to_string();
                if let Some(&idx) = row_index.get(&r_date) {
                    rows[idx].refunded_cents += amt;
                    totals.refunded_cents += amt;
                }
            }
        }

        for r in &mut rows {
            r.net_cents = r.gmv_cents - r.refunded_cents;
        }
        totals.net_cents = totals.gmv_cents - totals.refunded_cents;

        let last_paid_at: Option<String> = sqlx::query_scalar(
            "SELECT paid_at FROM payment_orders WHERE pay_status IN ('paid', 'partial_refunded', 'refunded') AND paid_at IS NOT NULL ORDER BY paid_at DESC LIMIT 1",
        )
        .fetch_optional(self.store.pool())
        .await
        .ok()
        .flatten()
        .flatten();
        let days_since_last_paid = last_paid_at
            .as_deref()
            .and_then(hexgate_db::parse_compat_timestamp)
            .map(|t| (now_utc - t).num_days().max(0))
            .unwrap_or(-1);

        let anomalies = self.inspect_anomalies().await?;

        Ok(ReconciliationReport {
            days,
            generated_at: now_utc.to_rfc3339(),
            last_paid_at,
            days_since_last_paid,
            totals,
            daily: rows,
            anomalies,
        })
    }

    /// Render 17-column UTF-8 BOM CSV with Excel formula-injection defense (`csv_safe_cell`),
    /// matching Go `FormatReconcileCSV` 1:1.
    pub async fn export_reconcile_csv(&self) -> Result<String> {
        self.export_reconcile_csv_days(365).await
    }

    pub async fn export_reconcile_csv_days(&self, days: i64) -> Result<String> {
        let days = if days <= 0 { 30 } else { days.min(365) };
        let now_local = Local::now();
        let today_start_naive = now_local.date_naive().and_time(NaiveTime::MIN);
        let today_start_local = Local
            .from_local_datetime(&today_start_naive)
            .earliest()
            .unwrap_or(now_local);
        let window_start = (today_start_local - ChronoDuration::days(days - 1))
            .with_timezone(&Utc)
            .to_rfc3339();

        #[derive(FromRow)]
        struct ExportRow {
            order_id: String,
            provider_order_id: String,
            created_at: String,
            paid_at: Option<String>,
            product_id: String,
            product_name: String,
            product_type: String,
            emby_user_name: String,
            original_amount_cents: i64,
            points_discount_cents: i64,
            amount_cents: i64,
            refunded_cents: i64,
            pay_status: String,
            grant_status: String,
            verify_source: String,
            late_payment: bool,
        }

        let orders: Vec<ExportRow> = sqlx::query_as(
            r#"SELECT order_id, provider_order_id, created_at, paid_at, product_id, product_name,
                      product_type, emby_user_name, original_amount_cents, points_discount_cents,
                      amount_cents, refunded_cents, pay_status, grant_status, verify_source, late_payment
               FROM payment_orders
               WHERE pay_status IN ('paid', 'partial_refunded', 'refunded')
                 AND (paid_at >= ? OR (paid_at IS NULL AND created_at >= ?))
               ORDER BY paid_at DESC, created_at DESC
               LIMIT 10000"#,
        )
        .bind(&window_start)
        .bind(&window_start)
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        let mut csv = String::from("\u{FEFF}");
        csv.push_str(
            "订单号,通道单号,创建时间,支付时间,套餐ID,套餐名称,类型,Emby用户名,原价(元),积分抵扣(元),实付(元),已退(元),净额(元),支付状态,发放状态,确认来源,过期后补付\n",
        );

        for o in orders {
            let cells = [
                csv_escape(&o.order_id),
                csv_escape(&csv_safe_cell(&o.provider_order_id)),
                csv_escape(&o.created_at),
                csv_escape(o.paid_at.as_deref().unwrap_or("")),
                csv_escape(&csv_safe_cell(&o.product_id)),
                csv_escape(&csv_safe_cell(&o.product_name)),
                csv_escape(&o.product_type),
                csv_escape(&csv_safe_cell(&o.emby_user_name)),
                cents_to_yuan(o.original_amount_cents),
                cents_to_yuan(o.points_discount_cents),
                cents_to_yuan(o.amount_cents),
                cents_to_yuan(o.refunded_cents),
                cents_to_yuan(o.amount_cents - o.refunded_cents),
                csv_escape(&o.pay_status),
                csv_escape(&o.grant_status),
                csv_escape(&o.verify_source),
                if o.late_payment { "是" } else { "否" }.to_owned(),
            ];
            csv.push_str(&cells.join(","));
            csv.push('\n');
        }
        Ok(csv)
    }
}

// =============================================================================
// PaymentReconciler (Go internal/payment/reconciler.go 1:1 parity)
// =============================================================================

#[derive(Clone)]
pub struct PaymentReconciler {
    service: PaymentService,
    running: Arc<AtomicBool>,
    anomaly_hook: Arc<Mutex<Option<PaymentAnomalyHook>>>,
    state: Arc<Mutex<ReconcilerInner>>,
}

struct ReconcilerInner {
    interval_seconds: u64,
    last_run_at: Option<String>,
    last_duration_ms: i64,
    run_count: u64,
    last_summary: ReconcileSummary,
    stop_tx: Option<watch::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
}

impl PaymentReconciler {
    pub fn new(service: PaymentService) -> Self {
        Self {
            service,
            running: Arc::new(AtomicBool::new(false)),
            anomaly_hook: Arc::new(Mutex::new(None)),
            state: Arc::new(Mutex::new(ReconcilerInner {
                interval_seconds: 60,
                last_run_at: None,
                last_duration_ms: 0,
                run_count: 0,
                last_summary: ReconcileSummary::default(),
                stop_tx: None,
                handle: None,
            })),
        }
    }

    /// Attach an admin anomaly callback invoked whenever a reconciliation pass detects
    /// newly surfaced payment anomalies (fee mismatches, exhausted grants, stock drifts).
    pub fn with_anomaly_hook<F>(self, hook: F) -> Self
    where
        F: Fn(&ReconcileReport) + Send + Sync + 'static,
    {
        self.set_anomaly_hook(hook);
        self
    }

    pub fn set_anomaly_hook<F>(&self, hook: F)
    where
        F: Fn(&ReconcileReport) + Send + Sync + 'static,
    {
        if let Ok(mut g) = self.anomaly_hook.lock() {
            *g = Some(Arc::new(hook));
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn running_flag(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    /// Update live running state (e.g. when driven externally by an `AppState` scheduler loop).
    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::SeqCst);
    }

    pub fn set_interval_seconds(&self, secs: u64) {
        if let Ok(mut st) = self.state.lock() {
            st.interval_seconds = secs.max(15);
        }
    }

    pub fn start(&self, interval: Duration) {
        let interval = if interval < Duration::from_secs(15) {
            Duration::from_secs(60)
        } else {
            interval
        };
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if self.running.load(Ordering::SeqCst) {
            return;
        }
        let (tx, mut rx) = watch::channel(false);
        self.running.store(true, Ordering::SeqCst);
        st.interval_seconds = interval.as_secs();
        st.stop_tx = Some(tx);
        let rec = self.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        match tokio::time::timeout(Duration::from_secs(45), rec.run_once()).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => warn!(error = %e, "payment reconciler pass failed"),
                            Err(_) => warn!("payment reconciler pass timed out after 45s"),
                        }
                    }
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                }
            }
            rec.running.store(false, Ordering::SeqCst);
        });
        st.handle = Some(handle);
    }

    pub fn stop(&self) {
        let handle = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            self.running.store(false, Ordering::SeqCst);
            if let Some(tx) = st.stop_tx.take() {
                let _ = tx.send(true);
            }
            st.handle.take()
        };
        if let Some(h) = handle {
            h.abort();
        }
    }

    pub fn status(&self) -> ReconcilerStatus {
        let running = self.running.load(Ordering::Relaxed);
        let Ok(st) = self.state.lock() else {
            return ReconcilerStatus {
                running,
                interval_seconds: 60,
                ..Default::default()
            };
        };
        ReconcilerStatus {
            running,
            interval_seconds: st.interval_seconds,
            last_run_at: st.last_run_at.clone(),
            last_duration_ms: st.last_duration_ms,
            run_count: st.run_count,
            last_summary: st.last_summary.clone(),
        }
    }

    /// Execute one reconciliation pass:
    /// 1. Overdue unpaid orders: query upstream before expiring so already-paid orders are NEVER falsely closed!
    /// 2. Stale unpaid orders (> 60s old with `provider_order_id`): poll upstream to recover lost callbacks.
    /// 3. Failed grants (`grant_attempts < 5`): retry with exponential backoff `[1m, 5m, 15m, 60m]`.
    pub async fn run_once(&self) -> Result<ReconcileSummary> {
        let started = Instant::now();
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let stale_before = (now - ChronoDuration::seconds(60)).to_rfc3339();
        let mut sum = ReconcileSummary::default();
        let xorpay = self.service.xorpay_client();

        // 1. Overdue unpaid orders: paginate keyset by `order_id` so >50 non-expired unpaid orders
        // never starve expired ones (D5-P2-2); query upstream first before expiring.
        const OVERDUE_PAGE_SIZE: i64 = 200;
        const MAX_OVERDUE_PER_PASS: usize = 50;
        let mut last_overdue_id = String::new();
        while sum.expired_checked < MAX_OVERDUE_PER_PASS {
            let overdue: Vec<(String, String, String, String)> = sqlx::query_as(
                "SELECT order_id, provider, provider_order_id, expires_at FROM payment_orders WHERE pay_status = 'unpaid' AND expires_at IS NOT NULL AND expires_at <> '' AND order_id > ? ORDER BY order_id ASC LIMIT ?",
            )
            .bind(&last_overdue_id)
            .bind(OVERDUE_PAGE_SIZE)
            .fetch_all(self.service.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

            if overdue.is_empty() {
                break;
            }
            let batch_len = overdue.len();
            for (order_id, provider, provider_order_id, expires_at) in overdue {
                last_overdue_id = order_id.clone();
                if sum.expired_checked >= MAX_OVERDUE_PER_PASS {
                    break;
                }
                if !hexgate_db::is_timestamp_due(&expires_at, now) {
                    continue;
                }
                sum.expired_checked += 1;
                if provider.trim().eq_ignore_ascii_case("xorpay")
                    && !provider_order_id.trim().is_empty()
                    && let Some(ref client) = xorpay
                    && let Ok(q) = client.query_order(&order_id).await
                {
                    if q.status == REMOTE_STATUS_FEE_ERROR {
                        sum.fee_errors += 1;
                        let detail = format!(
                            "上游支付金额不匹配（order_id={order_id}, provider_order_id={}）",
                            q.provider_order_id
                        );
                        self.service.emit_payment_alert(
                            "fee_error",
                            &order_id,
                            "支付金额不匹配告警 (fee_error)",
                            &detail,
                        );
                        sum.detected_anomalies.push(PaymentAnomalyAlert {
                            order_id: order_id.clone(),
                            provider_order_id: q.provider_order_id.clone(),
                            kind: "fee_error".into(),
                            detail,
                        });
                    }
                    if q.status == REMOTE_STATUS_PAID {
                        if let Ok(mark) = self
                            .service
                            .mark_order_paid_core(
                                &order_id,
                                &q.provider_order_id,
                                None,
                                false,
                                Some("xorpay"),
                                None,
                                "query",
                                &q.raw,
                            )
                            .await
                            && (mark.transitioned
                                || (mark.already_paid && mark.grant_status == "none"))
                            && !mark.manual_review
                        {
                            sum.paid_recovered += 1;
                            let _ = self.service.grant_order(&order_id).await;
                        }
                        continue;
                    }
                }
                if self
                    .service
                    .expire_order(
                        &order_id,
                        "reconciler",
                        "订单支付超时自动过期并释放预占库存",
                    )
                    .await
                    .unwrap_or(false)
                {
                    sum.expired_closed += 1;
                }
            }
            if (batch_len as i64) < OVERDUE_PAGE_SIZE {
                break;
            }
        }

        // 2. Stale in-flight unpaid XorPay orders (> 60s old, not yet expired): fallback poll for missed callbacks
        if xorpay.is_some() {
            let stale: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT order_id, provider, expires_at FROM payment_orders WHERE pay_status = 'unpaid' AND LOWER(TRIM(provider)) = 'xorpay' AND provider_order_id <> '' AND created_at <= ? ORDER BY created_at ASC LIMIT 50",
            )
            .bind(&stale_before)
            .fetch_all(self.service.store.pool())
            .await
            .unwrap_or_default();
            for (order_id, provider, expires_at) in stale {
                if !provider.trim().eq_ignore_ascii_case("xorpay") {
                    continue;
                }
                if hexgate_db::is_timestamp_due(&expires_at, now) {
                    continue;
                }
                sum.stale_checked += 1;
                if let Ok(Some(updated)) = self
                    .service
                    .refresh_order_from_gateway(&order_id, "reconciler", false)
                    .await
                    && updated.pay_status == "paid"
                {
                    sum.paid_recovered += 1;
                }
            }
        }

        // 3. Grant recovery:
        //    3a. Failed grants with exponential backoff retry (< MAX_AUTO_GRANT_ATTEMPTS)
        //    3b. Paid orders still stuck in `grant_status = 'none'` past UNGRANTED_PAID_GRACE_SECS (D5-P1-3)
        //    3c. Paid orders stuck in `grant_status = 'pending'` past STUCK_PENDING_GRANT_SECS (D5-P1-3)
        let failed: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT order_id, grant_attempts, updated_at FROM payment_orders WHERE pay_status = 'paid' AND grant_status = 'failed' AND grant_attempts < ? ORDER BY updated_at ASC LIMIT 30",
        )
        .bind(MAX_AUTO_GRANT_ATTEMPTS)
        .fetch_all(self.service.store.pool())
        .await
        .unwrap_or_default();

        for (order_id, attempts, updated_at) in failed {
            let idx = (attempts - 1).clamp(0, (GRANT_RETRY_BACKOFF_SECS.len() - 1) as i64) as usize;
            let backoff_secs = GRANT_RETRY_BACKOFF_SECS[idx];
            if let Some(last_dt) = hexgate_db::parse_compat_timestamp(&updated_at)
                && (now - last_dt).num_seconds() < backoff_secs
            {
                continue;
            }
            sum.grants_retried += 1;
            if self.service.grant_order(&order_id).await.is_err() {
                let latest_attempts: i64 = sqlx::query_scalar(
                    "SELECT grant_attempts FROM payment_orders WHERE order_id = ?",
                )
                .bind(&order_id)
                .fetch_optional(self.service.store.pool())
                .await
                .ok()
                .flatten()
                .unwrap_or(0);
                if latest_attempts >= MAX_AUTO_GRANT_ATTEMPTS {
                    sum.grants_exhausted += 1;
                    sum.detected_anomalies.push(PaymentAnomalyAlert {
                        order_id: order_id.clone(),
                        provider_order_id: String::new(),
                        kind: "grant_exhausted".into(),
                        detail: format!(
                            "订单 {order_id} 权益发放重试已耗尽（{latest_attempts}/{MAX_AUTO_GRANT_ATTEMPTS} 次），需人工介入"
                        ),
                    });
                }
            }
        }

        // 3b. Paid orders never picked up by grant worker (`grant_status = 'none'`, older than 15s)
        let ungranted_none: Vec<(String, String)> = sqlx::query_as(
            "SELECT order_id, updated_at FROM payment_orders WHERE pay_status = 'paid' AND grant_status = 'none' AND grant_attempts < ? ORDER BY updated_at ASC LIMIT 30",
        )
        .bind(MAX_AUTO_GRANT_ATTEMPTS)
        .fetch_all(self.service.store.pool())
        .await
        .unwrap_or_default();

        for (order_id, updated_at) in ungranted_none {
            if let Some(last_dt) = hexgate_db::parse_compat_timestamp(&updated_at)
                && (now - last_dt).num_seconds() < UNGRANTED_PAID_GRACE_SECS
            {
                continue;
            }
            sum.grants_retried += 1;
            if self.service.grant_order(&order_id).await.is_err() {
                let latest_attempts: i64 = sqlx::query_scalar(
                    "SELECT grant_attempts FROM payment_orders WHERE order_id = ?",
                )
                .bind(&order_id)
                .fetch_optional(self.service.store.pool())
                .await
                .ok()
                .flatten()
                .unwrap_or(0);
                if latest_attempts >= MAX_AUTO_GRANT_ATTEMPTS {
                    sum.grants_exhausted += 1;
                    sum.detected_anomalies.push(PaymentAnomalyAlert {
                        order_id: order_id.clone(),
                        provider_order_id: String::new(),
                        kind: "grant_exhausted".into(),
                        detail: format!(
                            "订单 {order_id} 权益发放重试已耗尽（{latest_attempts}/{MAX_AUTO_GRANT_ATTEMPTS} 次），需人工介入"
                        ),
                    });
                }
            }
        }

        // 3c. Paid orders stuck in `grant_status = 'pending'` beyond STUCK_PENDING_GRANT_SECS (300s).
        // Pure idempotent `points`/`granules` orders (guarded by `order-grant:{order_id}`) can be
        // safely reset to `failed` and retried; non-idempotent orders (e.g. `plan_new`) are NEVER
        // blindly replayed and instead emit a `grant_stuck_pending` admin anomaly alert.
        let stuck_pending: Vec<(String, String, i64, String)> = sqlx::query_as(
            "SELECT order_id, product_type, grant_attempts, updated_at FROM payment_orders WHERE pay_status = 'paid' AND grant_status = 'pending' ORDER BY updated_at ASC LIMIT 30",
        )
        .fetch_all(self.service.store.pool())
        .await
        .unwrap_or_default();

        for (order_id, product_type, attempts, updated_at) in stuck_pending {
            let Some(last_dt) = hexgate_db::parse_compat_timestamp(&updated_at) else {
                continue;
            };
            if (now - last_dt).num_seconds() < STUCK_PENDING_GRANT_SECS {
                continue;
            }
            let kind_lc = product_type.trim().to_ascii_lowercase();
            let is_idempotent_points = matches!(kind_lc.as_str(), "points" | "granules");
            if is_idempotent_points && attempts < MAX_AUTO_GRANT_ATTEMPTS {
                let reset_iso = Utc::now().to_rfc3339();
                let reset_res = sqlx::query(
                    "UPDATE payment_orders SET grant_status = 'failed', last_error = ?, updated_at = ? WHERE order_id = ? AND pay_status = 'paid' AND grant_status = 'pending' AND updated_at = ?",
                )
                .bind("权益发放 pending 超时，自动重置重试")
                .bind(&reset_iso)
                .bind(&order_id)
                .bind(&updated_at)
                .execute(self.service.store.pool())
                .await;
                if let Ok(r) = reset_res
                    && r.rows_affected() > 0
                {
                    sum.grants_retried += 1;
                    if self.service.grant_order(&order_id).await.is_err() {
                        let latest_attempts: i64 = sqlx::query_scalar(
                            "SELECT grant_attempts FROM payment_orders WHERE order_id = ?",
                        )
                        .bind(&order_id)
                        .fetch_optional(self.service.store.pool())
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or(0);
                        if latest_attempts >= MAX_AUTO_GRANT_ATTEMPTS {
                            sum.grants_exhausted += 1;
                            sum.detected_anomalies.push(PaymentAnomalyAlert {
                                order_id: order_id.clone(),
                                provider_order_id: String::new(),
                                kind: "grant_exhausted".into(),
                                detail: format!(
                                    "订单 {order_id} 权益发放重试已耗尽（{latest_attempts}/{MAX_AUTO_GRANT_ATTEMPTS} 次），需人工介入"
                                ),
                            });
                        }
                    }
                }
            } else {
                sum.detected_anomalies.push(PaymentAnomalyAlert {
                    order_id: order_id.clone(),
                    provider_order_id: String::new(),
                    kind: "grant_stuck_pending".into(),
                    detail: format!(
                        "订单 {order_id}（类型 {product_type}）权益发放处于 pending 超时（>{STUCK_PENDING_GRANT_SECS}s），禁止自动重放，请人工核查"
                    ),
                });
            }
        }

        // 4. Detect inventory reserved-stock drifts so admin alerts surface mismatches promptly.
        if let Ok(drifts) = self.service.detect_stock_drifts().await {
            for drift in drifts {
                sum.detected_anomalies.push(PaymentAnomalyAlert {
                    order_id: drift.product_id.clone(),
                    provider_order_id: String::new(),
                    kind: "stock_drift".into(),
                    detail: format!(
                        "商品 {} 预占库存漂移：记录={} 实际={}",
                        drift.product_name, drift.recorded_reserved, drift.actual_reserved
                    ),
                });
            }
        }
        sum.anomalies_count = sum.detected_anomalies.len();

        if let Ok(mut st) = self.state.lock() {
            st.last_run_at = Some(now_iso);
            st.last_duration_ms = started.elapsed().as_millis() as i64;
            st.run_count += 1;
            st.last_summary = sum.clone();
        }
        if !sum.detected_anomalies.is_empty() {
            let hook = self.anomaly_hook.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = hook {
                cb(&sum);
            }
        }
        Ok(sum)
    }

    pub async fn run_once_report(&self) -> Result<ReconcileReport> {
        self.run_once().await
    }
}

struct FulfillmentEnableDecision {
    allow_enable: bool,
    skipped_reason: Option<String>,
}

/// D5-P1-1: Determine whether a paid renew/permanent/whitelist fulfillment is allowed to
/// re-enable an Emby account (`enabled = 1`) and clear `expired_grace_exhausted`:
/// - Any active non-grace ban (`reason != 'expired_grace_exhausted'`) -> skip re-enable.
/// - Account disabled (`enabled == false`) without an exclusive `expired_grace_exhausted` ban ->
///   treat as non-grace manual disable and skip re-enable.
/// - Otherwise (`enabled == true` or exclusive `expired_grace_exhausted` ban) -> allow re-enable.
fn classify_fulfillment_enable_state(
    active_ban_reasons: &[(String,)],
    account_enabled: bool,
) -> FulfillmentEnableDecision {
    if let Some(non_grace) = active_ban_reasons
        .iter()
        .map(|(r,)| r.trim())
        .find(|r| *r != BAN_REASON_EXPIRED_GRACE)
    {
        let label = if non_grace.is_empty() {
            "non_grace_ban"
        } else {
            non_grace
        };
        return FulfillmentEnableDecision {
            allow_enable: false,
            skipped_reason: Some(format!("active_non_grace_ban:{label}")),
        };
    }
    let has_exclusive_grace_ban = !active_ban_reasons.is_empty();
    if !account_enabled && !has_exclusive_grace_ban {
        return FulfillmentEnableDecision {
            allow_enable: false,
            skipped_reason: Some("manual_disabled".to_owned()),
        };
    }
    FulfillmentEnableDecision {
        allow_enable: true,
        skipped_reason: None,
    }
}

/// Neutralize spreadsheet CSV formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`).
pub fn csv_safe_cell(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if matches!(s.as_bytes()[0], b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r') {
        format!("'{s}")
    } else {
        s.to_owned()
    }
}

fn csv_escape(cell: &str) -> String {
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_owned()
    }
}

fn md5_lower_hex(parts: &[&str]) -> String {
    let mut hasher = Md5::new();
    for p in parts {
        hasher.update(p.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parse a decimal yuan amount string (e.g. `"15.00"`, `"0.01"`, `"15"`) into exact integer cents.
pub fn parse_yuan_to_cents(raw: &str) -> Result<i64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return Err(HexError::InvalidInput(format!(
            "invalid payment amount: {raw}"
        )));
    }
    let s = s.strip_prefix('+').unwrap_or(s);
    let mut parts = s.split('.');
    let whole_str = parts.next().unwrap_or("");
    let frac_str = parts.next();
    if parts.next().is_some()
        || whole_str.is_empty()
        || !whole_str.chars().all(|c| c.is_ascii_digit())
    {
        return Err(HexError::InvalidInput(format!(
            "invalid payment amount: {raw}"
        )));
    }
    let whole: i64 = whole_str
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("payment amount overflow: {raw}")))?;
    let frac_cents: i64 = match frac_str {
        None | Some("") => 0,
        Some(f) if f.chars().all(|c| c.is_ascii_digit()) => {
            if f.len() == 1 {
                f.parse::<i64>().unwrap_or(0) * 10
            } else if f.len() == 2 {
                f.parse::<i64>().unwrap_or(0)
            } else if f[2..].chars().all(|c| c == '0') {
                f[..2].parse::<i64>().unwrap_or(0)
            } else {
                return Err(HexError::InvalidInput(format!(
                    "payment amount has sub-cent precision: {raw}"
                )));
            }
        }
        Some(_) => {
            return Err(HexError::InvalidInput(format!(
                "invalid payment amount: {raw}"
            )));
        }
    };
    whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_cents))
        .ok_or_else(|| HexError::InvalidInput(format!("payment amount overflow: {raw}")))
}

/// Standard EPay MD5 signature: sorted non-empty `k=v` pairs joined by `&` + `secret`.
pub fn sign_epay_params(params: &BTreeMap<String, String>, secret: &str) -> String {
    let mut parts = Vec::new();
    for (k, v) in params {
        if k == "sign" || k == "sign_type" || v.trim().is_empty() {
            continue;
        }
        parts.push(format!("{k}={v}"));
    }
    let raw = format!("{}{secret}", parts.join("&"));
    let mut hasher = Md5::new();
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn verify_epay_signature(
    params: &BTreeMap<String, String>,
    secret: &str,
    provided_sign: &str,
) -> bool {
    let expected = sign_epay_params(params, secret).to_ascii_lowercase();
    let provided = provided_sign.trim().to_ascii_lowercase();
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

/// Standard XorPay callback MD5 signature: `md5(aoid + order_id + pay_price + pay_time + app_secret)`.
pub fn sign_xorpay_callback(
    aoid: &str,
    order_id: &str,
    pay_price: &str,
    pay_time: &str,
    app_secret: &str,
) -> String {
    let raw = format!("{aoid}{order_id}{pay_price}{pay_time}{app_secret}");
    let mut hasher = Md5::new();
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn verify_xorpay_signature(
    aoid: &str,
    order_id: &str,
    pay_price: &str,
    pay_time: &str,
    app_secret: &str,
    provided_sign: &str,
) -> bool {
    let expected =
        sign_xorpay_callback(aoid, order_id, pay_price, pay_time, app_secret).to_ascii_lowercase();
    let provided = provided_sign.trim().to_ascii_lowercase();
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

#[allow(dead_code)]
fn _keep_ban_reason_linked() -> &'static str {
    BAN_REASON_EXPIRED_GRACE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::economy::{
        DEFAULT_MAX_POINTS_DISCOUNT_PCT, DEFAULT_POINTS_PER_YUAN, EconomySettings,
    };
    use hexgate_db::Database;

    #[tokio::test]
    async fn p1_33_empty_db_defaults_match_between_preview_and_order_creation() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p1-33-test-secret",
        )
        .unwrap();

        // Confirm `economy_settings_v2` has NOT been saved in the empty DB.
        assert!(!eco.has_economy_settings_v2().await);
        assert_eq!(pay.seed_default_products().await.unwrap(), 5);

        eco.ensure_user_account("u-p133", "alice").await.unwrap();
        eco.admin_airdrop(&["u-p133".into()], 1000, "seed", "admin")
            .await
            .unwrap();

        // 1. Capped request (`prod_month` = 1500 cents, Go default 10 pts/CNY & 25% max -> 37 pts, 370 cents, 1130 payable)
        let quote = eco
            .quote_points_discount("u-p133", 1500, 500)
            .await
            .unwrap();
        assert!(quote.enabled);
        assert_eq!(quote.points_per_yuan, DEFAULT_POINTS_PER_YUAN);
        assert_eq!(quote.max_discount_pct, DEFAULT_MAX_POINTS_DISCOUNT_PCT);
        assert_eq!(quote.applied_points, 37);
        assert_eq!(quote.discount_cents, 370);
        assert_eq!(quote.final_amount_cents, 1130);

        let preview = pay.preview_discount("prod_month", 500, 100).await.unwrap();
        assert_eq!(preview.points_used, quote.applied_points);
        assert_eq!(preview.points_discount_cents, quote.discount_cents);
        assert_eq!(preview.payable_cents, quote.final_amount_cents);

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-p133".into(),
                emby_user_name: "alice".into(),
                points_used: 500,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ord.points_used, quote.applied_points);
        assert_eq!(ord.points_discount_cents, quote.discount_cents);
        assert_eq!(ord.payable_cents, quote.final_amount_cents);
        assert_eq!(eco.get_user_balance("u-p133").await.unwrap(), 1000 - 37);

        // 2. Uncapped request (15 pts -> 150 cents discount -> 1350 payable)
        let quote2 = eco.quote_points_discount("u-p133", 1500, 15).await.unwrap();
        let preview2 = pay.preview_discount("prod_month", 15, 100).await.unwrap();
        let ord2 = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-p133".into(),
                emby_user_name: "alice".into(),
                points_used: 15,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(quote2.applied_points, 15);
        assert_eq!(quote2.discount_cents, 150);
        assert_eq!(quote2.final_amount_cents, 1350);
        assert_eq!(preview2.points_used, 15);
        assert_eq!(preview2.points_discount_cents, 150);
        assert_eq!(preview2.payable_cents, 1350);
        assert_eq!(ord2.points_used, 15);
        assert_eq!(ord2.points_discount_cents, 150);
        assert_eq!(ord2.payable_cents, 1350);
        assert_eq!(
            eco.get_user_balance("u-p133").await.unwrap(),
            1000 - 37 - 15
        );
    }

    #[tokio::test]
    async fn p1_33_disabled_economy_prevents_points_discount_on_checkout() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p1-33-disabled-secret",
        )
        .unwrap();

        assert_eq!(pay.seed_default_products().await.unwrap(), 5);
        eco.save_economy_settings(&EconomySettings {
            enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.ensure_user_account("u-off", "bob").await.unwrap();
        eco.admin_airdrop(&["u-off".into()], 1000, "seed", "admin")
            .await
            .unwrap();

        let quote = eco.quote_points_discount("u-off", 1500, 30).await.unwrap();
        assert!(!quote.enabled);
        assert_eq!(quote.applied_points, 0);
        assert_eq!(quote.discount_cents, 0);
        assert_eq!(quote.final_amount_cents, 1500);

        let preview = pay.preview_discount("prod_month", 30, 10).await.unwrap();
        assert_eq!(preview.points_used, 0);
        assert_eq!(preview.points_discount_cents, 0);
        assert_eq!(preview.payable_cents, 1500);

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-off".into(),
                emby_user_name: "bob".into(),
                points_used: 30,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ord.points_used, 0);
        assert_eq!(ord.points_discount_cents, 0);
        assert_eq!(ord.payable_cents, 1500);
        assert_eq!(
            eco.get_user_balance("u-off").await.unwrap(),
            1000,
            "disabled economy must not deduct or hold points on checkout"
        );
    }

    #[tokio::test]
    async fn p0_6_concurrent_pending_refund_is_rejected_before_upstream_call() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                refund_enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p0-6-refund-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();
        eco.ensure_user_account("u-ref", "ref_user").await.unwrap();

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-ref".into(),
                emby_user_name: "ref_user".into(),
                provider: "xorpay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            pay.mark_order_paid(&ord.order_id, "aoid_ref_1")
                .await
                .unwrap()
        );

        // Simulate an already-in-flight pending refund row
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO payment_refunds
               (id, order_id, provider, provider_order_id, amount_cents, status, revoke_entitlement,
                reason, operator, created_at, updated_at)
               VALUES ('rf_inflight_1', ?, 'xorpay', 'aoid_ref_1', 1500, 'pending', 1, 'in flight', 'admin', ?, ?)"#,
        )
        .bind(&ord.order_id)
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        // Second concurrent refund MUST be rejected BEFORE reaching upstream gateway (even though XorPay is unconfigured)
        let err = pay
            .refund_order_full(&RefundOrderRequest {
                order_id: ord.order_id.clone(),
                amount_cents: 1500,
                reason: "double click".into(),
                revoke_entitlement: true,
                call_gateway: true,
                operator: "admin".into(),
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("正在处理中的退款"),
            "expected in-flight pending refund mutex error, got: {err}"
        );

        let (refund_rows,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM payment_refunds WHERE order_id = ?")
                .bind(&ord.order_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            refund_rows, 1,
            "must not insert a second refund row while one is pending"
        );
    }

    #[tokio::test]
    async fn p1_32_post_discount_amount_limits_provider_mismatch_and_strict_epay_trade_status() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                min_amount_cents: 1200,
                max_amount_cents: 50000,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p1-32-secret",
        )
        .unwrap()
        .with_notify_async_fulfill(false);

        pay.seed_default_products().await.unwrap();
        eco.ensure_user_account("u-p132", "buyer").await.unwrap();
        eco.admin_airdrop(&["u-p132".into()], 500, "seed", "admin")
            .await
            .unwrap();

        // prod_month is 1500 cents (>= 1200), but 37 pts discounts 370 cents -> payable = 1130 (< 1200)!
        // Must be rejected AND roll back held points & reserved stock.
        let err = pay
            .create_order_full(&CreateOrderFullRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-p132".into(),
                emby_user_name: "buyer".into(),
                points_used: 500,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                call_gateway: false,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("实付金额超出允许范围"));
        assert_eq!(
            eco.get_user_balance("u-p132").await.unwrap(),
            500,
            "rolled-back order must not deduct user points"
        );

        // Create a valid XorPay order (payable = 1500 >= 1200)
        let xor_ord = pay
            .create_order_full(&CreateOrderFullRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-p132".into(),
                emby_user_name: "buyer".into(),
                points_used: 0,
                provider: "xorpay".into(),
                pay_type: "alipay".into(),
                call_gateway: false,
                ..Default::default()
            })
            .await
            .unwrap();

        // Cross-provider callback: EPay notify attempting to mark a XorPay order paid MUST be rejected
        let mut cross_epay = BTreeMap::new();
        cross_epay.insert("out_trade_no".into(), xor_ord.summary.order_id.clone());
        cross_epay.insert("trade_no".into(), "EP_SPOOF".into());
        cross_epay.insert("money".into(), "15.00".into());
        cross_epay.insert("trade_status".into(), "TRADE_SUCCESS".into());
        cross_epay.insert("sign".into(), sign_epay_params(&cross_epay, "epsec"));
        let cross_err = pay
            .handle_epay_notify(&cross_epay, "epsec")
            .await
            .unwrap_err();
        assert!(cross_err.to_string().contains("不匹配"));

        // Create a valid EPay order and test strict trade_status enforcement
        let ep_ord = pay
            .create_order_full(&CreateOrderFullRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-p132".into(),
                emby_user_name: "buyer".into(),
                points_used: 0,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                call_gateway: false,
                ..Default::default()
            })
            .await
            .unwrap();

        // Missing/empty trade_status MUST be rejected (no longer defaulted to TRADE_SUCCESS)
        let mut empty_status = BTreeMap::new();
        empty_status.insert("out_trade_no".into(), ep_ord.summary.order_id.clone());
        empty_status.insert("trade_no".into(), "EP_EMPTY".into());
        empty_status.insert("money".into(), "15.00".into());
        empty_status.insert("sign".into(), sign_epay_params(&empty_status, "epsec"));
        assert!(
            pay.handle_epay_notify(&empty_status, "epsec")
                .await
                .is_err()
        );

        // Non-TRADE_SUCCESS status MUST also be rejected
        let mut pending_status = BTreeMap::new();
        pending_status.insert("out_trade_no".into(), ep_ord.summary.order_id.clone());
        pending_status.insert("trade_no".into(), "EP_PEND".into());
        pending_status.insert("money".into(), "15.00".into());
        pending_status.insert("trade_status".into(), "WAIT_BUYER_PAY".into());
        pending_status.insert("sign".into(), sign_epay_params(&pending_status, "epsec"));
        assert!(
            pay.handle_epay_notify(&pending_status, "epsec")
                .await
                .is_err()
        );

        // Exact TRADE_SUCCESS succeeds
        let mut ok_epay = BTreeMap::new();
        ok_epay.insert("out_trade_no".into(), ep_ord.summary.order_id.clone());
        ok_epay.insert("trade_no".into(), "EP_OK".into());
        ok_epay.insert("money".into(), "15.00".into());
        ok_epay.insert("trade_status".into(), "TRADE_SUCCESS".into());
        ok_epay.insert("sign".into(), sign_epay_params(&ok_epay, "epsec"));
        let res = pay.handle_epay_notify(&ok_epay, "epsec").await.unwrap();
        assert!(res.transitioned);
        assert!(res.granted);
    }

    #[tokio::test]
    async fn p1_33_late_payment_reholds_points_when_sufficient_and_blocks_grant_when_insufficient()
    {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p1-33-late-points-secret",
        )
        .unwrap()
        .with_notify_async_fulfill(false);

        pay.seed_default_products().await.unwrap();
        eco.ensure_user_account("u-rich", "rich").await.unwrap();
        eco.ensure_user_account("u-spent", "spent").await.unwrap();
        eco.admin_airdrop(&["u-rich".into(), "u-spent".into()], 100, "seed", "admin")
            .await
            .unwrap();

        // Case 1: Sufficient points on late payment -> re-deducts 20 pts, sets points_held=1, fulfills order
        let ord_ok = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-rich".into(),
                emby_user_name: "rich".into(),
                points_used: 20, // 200 cents discount -> payable = 1300 cents
                provider: "xorpay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(ord_ok.payable_cents, 1300);
        assert_eq!(eco.get_user_balance("u-rich").await.unwrap(), 80);

        // Expire order -> refunds 20 pts back to 100
        assert!(
            pay.expire_order(&ord_ok.order_id, "reconciler", "timeout")
                .await
                .unwrap()
        );
        assert_eq!(eco.get_user_balance("u-rich").await.unwrap(), 100);

        // Late XorPay callback arrives -> re-holds 20 pts (balance -> 80) and grants entitlement
        let mut late_ok = BTreeMap::new();
        late_ok.insert("aoid".into(), "aoid_late_rich".into());
        late_ok.insert("order_id".into(), ord_ok.order_id.clone());
        late_ok.insert("pay_price".into(), "13.00".into());
        late_ok.insert("pay_time".into(), "2026-12-26 12:00:00".into());
        late_ok.insert(
            "sign".into(),
            sign_xorpay_callback(
                "aoid_late_rich",
                &ord_ok.order_id,
                "13.00",
                "2026-12-26 12:00:00",
                "xsec",
            ),
        );
        let r_ok = pay.handle_xorpay_notify(&late_ok, "xsec").await.unwrap();
        assert!(r_ok.transitioned);
        assert!(r_ok.late_payment);
        assert!(
            r_ok.granted,
            "sufficient points on late payment must fulfill"
        );
        // 80 remaining + 5% cashback of 13.00 CNY (1300 * 10 * 5 / 10000 = 6 pts) = 86
        let (points_held_after,): (i64,) =
            sqlx::query_as("SELECT points_held FROM payment_orders WHERE order_id = ?")
                .bind(&ord_ok.order_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(points_held_after, 1);
        assert_eq!(eco.get_user_balance("u-rich").await.unwrap(), 86);

        // Case 2: User spent the refunded points before late callback arrives -> MUST book paid,
        // set grant_status='manual_review', and BLOCK automatic fulfillment!
        let ord_bad = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-spent".into(),
                emby_user_name: "spent".into(),
                points_used: 20,
                provider: "xorpay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            pay.expire_order(&ord_bad.order_id, "reconciler", "timeout")
                .await
                .unwrap()
        );
        assert_eq!(eco.get_user_balance("u-spent").await.unwrap(), 100);

        // Drain user balance below 20 pts (leaving only 5 pts)
        eco.adjust_granules(&AdjustGranulesRequest {
            emby_user_id: "u-spent".into(),
            emby_user_name: "spent".into(),
            delta: -95,
            tx_type: "admin_adjust".into(),
            idempotency_key: "drain-u-spent".into(),
            note: "spent elsewhere".into(),
            operator: "admin".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(eco.get_user_balance("u-spent").await.unwrap(), 5);

        let mut late_bad = BTreeMap::new();
        late_bad.insert("aoid".into(), "aoid_late_spent".into());
        late_bad.insert("order_id".into(), ord_bad.order_id.clone());
        late_bad.insert("pay_price".into(), "13.00".into());
        late_bad.insert("pay_time".into(), "2026-12-26 12:05:00".into());
        late_bad.insert(
            "sign".into(),
            sign_xorpay_callback(
                "aoid_late_spent",
                &ord_bad.order_id,
                "13.00",
                "2026-12-26 12:05:00",
                "xsec",
            ),
        );
        let r_bad = pay.handle_xorpay_notify(&late_bad, "xsec").await.unwrap();
        assert!(r_bad.transitioned);
        assert!(r_bad.late_payment);
        assert!(
            !r_bad.granted,
            "insufficient points on late payment MUST block auto-grant"
        );

        let ord_row = pay.get_order(&ord_bad.order_id).await.unwrap().unwrap();
        assert_eq!(ord_row.pay_status, "paid");
        assert_eq!(ord_row.grant_status, "manual_review");
        // Direct grant_order call must ALSO refuse manual_review orders
        assert!(!pay.grant_order(&ord_bad.order_id).await.unwrap());
        assert_eq!(eco.get_user_balance("u-spent").await.unwrap(), 5);
    }

    #[tokio::test]
    async fn p2_3_notify_async_fulfill_spawns_background_grant_by_default() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"p2-3-async-secret",
        )
        .unwrap();
        assert!(
            pay.notify_async_fulfill(),
            "notify_async_fulfill must default to true"
        );
        pay.seed_default_products().await.unwrap();
        eco.ensure_user_account("u-async", "async_buyer")
            .await
            .unwrap();

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-async".into(),
                emby_user_name: "async_buyer".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let mut params = BTreeMap::new();
        params.insert("out_trade_no".into(), ord.order_id.clone());
        params.insert("trade_no".into(), "EP_ASYNC_1".into());
        params.insert("money".into(), "15.00".into());
        params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        params.insert("sign".into(), sign_epay_params(&params, "epsec"));
        let res = pay.handle_epay_notify(&params, "epsec").await.unwrap();
        assert!(res.transitioned);

        // Wait briefly for spawned background grant_order to finish
        let mut granted_done = false;
        for _ in 0..40 {
            if let Some(row) = pay.get_order(&ord.order_id).await.unwrap()
                && row.grant_status == "done"
            {
                granted_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            granted_done,
            "background spawned grant_order must complete asynchronously"
        );
    }

    #[tokio::test]
    async fn d5_p1_4_grant_order_with_options_allows_manual_review_retry() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let eco = EconomyService::new(store.clone());
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"d5-p1-4-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();
        eco.ensure_user_account("u-mr", "manual_reviewer")
            .await
            .unwrap();

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-mr".into(),
                emby_user_name: "manual_reviewer".into(),
                provider: "xorpay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Simulate late payment booked as paid + manual_review
        sqlx::query(
            "UPDATE payment_orders SET pay_status = 'paid', grant_status = 'manual_review' WHERE order_id = ?",
        )
        .bind(&ord.order_id)
        .execute(store.pool())
        .await
        .unwrap();

        // Default `grant_order` MUST skip `manual_review`
        assert!(!pay.grant_order(&ord.order_id).await.unwrap());
        assert_eq!(
            pay.get_order(&ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "manual_review"
        );

        // Explicit `grant_order_with_options(..., true)` MUST claim and fulfill `manual_review`
        assert!(
            pay.grant_order_with_options(&ord.order_id, true)
                .await
                .unwrap()
        );
        let fulfilled = pay.get_order(&ord.order_id).await.unwrap().unwrap();
        assert_eq!(fulfilled.grant_status, "done");
        assert!(
            fulfilled
                .granted_at
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[tokio::test]
    async fn d5_p1_6_fulfill_plan_new_without_emby_errors_and_preserves_provisioning_payload() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"d5-p1-6-secret",
        )
        .unwrap();
        pay.set_notify_async_fulfill(false);
        pay.seed_default_products().await.unwrap();

        let created = pay
            .create_order_full(&CreateOrderFullRequest {
                product_id: "prod_new_month".into(),
                emby_user_id: String::new(),
                emby_user_name: "brandnewuser".into(),
                password: "StrongPassword123".into(),
                email: "new@example.com".into(),
                client_ip: "203.0.113.5".into(),
                points_used: 0,
                provider: "epay".into(),
                pay_type: "alipay".into(),
                call_gateway: false,
            })
            .await
            .unwrap();
        let oid = created.summary.order_id;
        let (enc_before,): (String,) = sqlx::query_as(
            "SELECT provisioning_payload_enc FROM payment_orders WHERE order_id = ?",
        )
        .bind(&oid)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!enc_before.is_empty());

        sqlx::query("UPDATE payment_orders SET pay_status = 'paid' WHERE order_id = ?")
            .bind(&oid)
            .execute(store.pool())
            .await
            .unwrap();

        let err = pay.grant_order(&oid).await.unwrap_err();
        assert!(matches!(err, HexError::Config(_)));
        assert!(err.to_string().contains("Emby 服务未配置"));

        let ord = pay.get_order(&oid).await.unwrap().unwrap();
        assert_eq!(ord.grant_status, "failed");
        assert!(
            !ord.emby_user_id.starts_with("usr_"),
            "must never fabricate fake usr_<uuid> when Emby is unconfigured"
        );
        let (enc_after,): (String,) = sqlx::query_as(
            "SELECT provisioning_payload_enc FROM payment_orders WHERE order_id = ?",
        )
        .bind(&oid)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            enc_after, enc_before,
            "provisioning_payload_enc must be preserved for retry on Emby config failure"
        );
    }

    #[tokio::test]
    async fn d5_p2_3_and_p2_4_epay_url_dedup_submit_php_and_expire_unpaid_marks_expired() {
        let req = CreatePayRequest {
            order_id: "ORD_EPAY_1".into(),
            name: "月卡".into(),
            amount_cents: 1500,
            pay_type: "alipay".into(),
            notify_url: "https://shop.example.com/notify".into(),
            order_uid: "u1".into(),
            more: String::new(),
            expire_seconds: 900,
        };
        let u1 = build_epay_pay_url(
            "https://epay.example.com/submit.php",
            "1001",
            "sec",
            &req,
            "",
        );
        let u2 = build_epay_pay_url(
            "https://epay.example.com/SUBMIT.PHP/",
            "1001",
            "sec",
            &req,
            "",
        );
        let u3 = build_epay_pay_url("https://epay.example.com/", "1001", "sec", &req, "");
        let u4 = build_epay_pay_url("https://epay.example.com/支付", "1001", "sec", &req, "");
        assert!(u1.starts_with("https://epay.example.com/submit.php?"));
        assert!(!u1.contains("/submit.php/submit.php"));
        assert_eq!(u1, u2);
        assert_eq!(u1, u3);
        assert!(u4.starts_with("https://epay.example.com/支付/submit.php?"));

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"d5-p2-4-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();
        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-exp".into(),
                emby_user_name: "expuser".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        sqlx::query(
            "UPDATE payment_orders SET expires_at = '2020-01-01T00:00:00Z' WHERE order_id = ?",
        )
        .bind(&ord.order_id)
        .execute(store.pool())
        .await
        .unwrap();

        assert_eq!(pay.expire_unpaid_orders(10).await.unwrap(), 1);
        let row = pay.get_order(&ord.order_id).await.unwrap().unwrap();
        assert_eq!(row.pay_status, "expired");
        let events = store
            .list_payment_events_by_order(&ord.order_id)
            .await
            .unwrap();
        assert!(events.iter().any(|e| e.event_type == EVENT_EXPIRED));
    }

    #[tokio::test]
    async fn d5_p1_8_renew_and_permanent_fulfillment_do_not_swallow_emby_reenable_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fail_policy = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_policy.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail_now = fail_flag.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, body) =
                        if first_line.starts_with("POST ") && first_line.contains("/Policy") {
                            if fail_now {
                                ("500 Internal Server Error", r#"{"error":"emby down"}"#)
                            } else {
                                ("204 No Content", "")
                            }
                        } else {
                            ("200 OK", r#"{"Id":"u-pay","Policy":{"IsDisabled":true}}"#)
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            Some(EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            }),
            "https://shop.example.com",
            b"d5-p1-8-secret",
        )
        .unwrap();
        pay.set_notify_async_fulfill(false);
        pay.seed_default_products().await.unwrap();

        let eco = pay.economy_service();
        eco.ensure_user_account("u-renew-fail", "renew_user")
            .await
            .unwrap();
        eco.ensure_user_account("u-perm-fail", "perm_user")
            .await
            .unwrap();

        let renew_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-renew-fail".into(),
                emby_user_name: "renew_user".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let perm_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_permanent".into(),
                emby_user_id: "u-perm-fail".into(),
                emby_user_name: "perm_user".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        sqlx::query("UPDATE payment_orders SET pay_status = 'paid' WHERE order_id IN (?, ?)")
            .bind(&renew_ord.order_id)
            .bind(&perm_ord.order_id)
            .execute(store.pool())
            .await
            .unwrap();

        // While Emby POST /Policy fails, both renew & permanent MUST return Err and mark grant_status='failed'
        assert!(pay.grant_order(&renew_ord.order_id).await.is_err());
        assert!(pay.grant_order(&perm_ord.order_id).await.is_err());
        assert_eq!(
            pay.get_order(&renew_ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "failed"
        );
        assert_eq!(
            pay.get_order(&perm_ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "failed"
        );
        let (renew_exp_before,): (Option<String>,) = sqlx::query_as(
            "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-renew-fail'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(
            renew_exp_before.is_none(),
            "expiry must not be mutated before Emby re-enable succeeds"
        );
        let (perm_never_before,): (bool,) = sqlx::query_as(
            "SELECT never_expires FROM emby_user_accounts WHERE emby_user_id = 'u-perm-fail'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!perm_never_before);

        // Once Emby recovers, retry succeeds cleanly with grant_status='done'
        fail_policy.store(false, Ordering::SeqCst);
        assert!(pay.grant_order(&renew_ord.order_id).await.unwrap());
        assert!(pay.grant_order(&perm_ord.order_id).await.unwrap());
        assert_eq!(
            pay.get_order(&renew_ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "done"
        );
        assert_eq!(
            pay.get_order(&perm_ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "done"
        );
        let (renew_exp_after,): (Option<String>,) = sqlx::query_as(
            "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-renew-fail'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(renew_exp_after.is_some());
        let (perm_never_after,): (bool,) = sqlx::query_as(
            "SELECT never_expires FROM emby_user_accounts WHERE emby_user_id = 'u-perm-fail'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(perm_never_after);

        mock_server.abort();
    }

    #[tokio::test]
    async fn d5_p2_2_payment_expiry_scans_not_starved_by_non_expired_unpaid_orders() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"d5-p2-2-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();

        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let future_exp = (now + ChronoDuration::hours(2)).to_rfc3339();
        let past_exp = (now - ChronoDuration::hours(2)).to_rfc3339();

        // Seed 60 non-expired unpaid orders sorting BEFORE the expired ones
        for i in 0..60 {
            sqlx::query(
                r#"INSERT INTO payment_orders
                   (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                    original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                    pay_status, grant_status, expires_at, created_at, updated_at)
                   VALUES (?, 'prod_month', '月卡', 'plan_renew', 'u-scan', 'scanner',
                           1500, 1500, 'epay', 'alipay', ?, 'unpaid', 'none', ?, ?, ?)"#,
            )
            .bind(format!("HX_A_{i:03}"))
            .bind(format!("tok_a_{i:03}"))
            .bind(&future_exp)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, expires_at, created_at, updated_at)
               VALUES ('HX_Z_EXPIRED_1', 'prod_month', '月卡', 'plan_renew', 'u-scan', 'scanner',
                       1500, 1500, 'epay', 'alipay', 'tok_z_exp_1', 'unpaid', 'none', ?, ?, ?)"#,
        )
        .bind(&past_exp)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // 1. `expire_unpaid_orders(5)` MUST still find and expire `HX_Z_EXPIRED_1`
        assert_eq!(pay.expire_unpaid_orders(5).await.unwrap(), 1);
        assert_eq!(
            pay.get_order("HX_Z_EXPIRED_1")
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "expired"
        );

        // 2. `PaymentReconciler::run_once` MUST still find and expire `HX_Z_EXPIRED_2` past 60 non-expired orders
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, expires_at, created_at, updated_at)
               VALUES ('HX_Z_EXPIRED_2', 'prod_month', '月卡', 'plan_renew', 'u-scan', 'scanner',
                       1500, 1500, 'epay', 'alipay', 'tok_z_exp_2', 'unpaid', 'none', ?, ?, ?)"#,
        )
        .bind(&past_exp)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let reconciler = PaymentReconciler::new(pay.clone());
        let sum = reconciler.run_once().await.unwrap();
        assert_eq!(sum.expired_checked, 1);
        assert_eq!(sum.expired_closed, 1);
        assert_eq!(
            pay.get_order("HX_Z_EXPIRED_2")
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "expired"
        );
    }

    #[tokio::test]
    async fn d5_p2_1_create_order_uses_effective_expire_seconds() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let mut pcfg = PaymentConfig {
            enabled: true,
            default_expire_seconds: 1800,
            ..Default::default()
        };
        pcfg.xorpay.default_expire_seconds = 600;
        let pay = PaymentService::with_config(
            store,
            pcfg,
            None,
            "https://shop.example.com",
            b"d5-p2-1-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();

        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-exp-cfg".into(),
                emby_user_name: "exp_cfg_user".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let row = pay.get_order(&ord.order_id).await.unwrap().unwrap();
        let created_dt = hexgate_db::parse_compat_timestamp(&row.created_at).unwrap();
        let expires_dt = hexgate_db::parse_compat_timestamp(&row.expires_at).unwrap();
        let delta_secs = (expires_dt - created_dt).num_seconds();
        assert!(
            (595..=605).contains(&delta_secs),
            "expected ~600s from xorpay.default_expire_seconds via effective_expire_seconds(), got {delta_secs}s"
        );
    }

    #[tokio::test]
    async fn wave23_a4_d5_p1_1_fulfillment_respects_non_grace_ban_manual_disable_and_grace_unban() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();
        let store_srv = store.clone();
        let race_triggered = Arc::new(AtomicBool::new(false));
        let race_srv = race_triggered.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_srv.clone();
                let st = store_srv.clone();
                let race_flag = race_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) = if first_line.starts_with("POST ")
                        && path.contains("/Policy")
                    {
                        let is_disabled = serde_json::from_str::<Value>(&body_part)
                            .ok()
                            .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                            .unwrap_or(false);
                        calls.lock().unwrap().push((uid.clone(), is_disabled));
                        if uid == "u-race-ban"
                            && !is_disabled
                            && !race_flag.swap(true, Ordering::SeqCst)
                        {
                            let ts = Utc::now().to_rfc3339();
                            let _ = sqlx::query(
                                    "UPDATE emby_user_ban_states SET reason = 'admin_manual_ban', active = 1, updated_at = ? WHERE emby_user_id = 'u-race-ban'",
                                )
                                .bind(&ts)
                                .execute(st.pool())
                                .await;
                        }
                        ("204 No Content", "")
                    } else {
                        ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":true}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            Some(EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            }),
            "https://shop.example.com",
            b"wave23-a4-d5-p1-1-secret",
        )
        .unwrap();
        pay.set_notify_async_fulfill(false);
        pay.seed_default_products().await.unwrap();

        let now_iso = Utc::now().to_rfc3339();
        // Add a whitelist product for create_order_internal verification
        sqlx::query(
            r#"INSERT INTO payment_products
               (id, name, description, product_type, price_cents, currency, duration_days,
                group_id, library_scope, badge, features_json, enabled, sort_order, stock,
                reserved, sold, per_user_limit, created_at, updated_at)
               VALUES ('prod_whitelist', '白名单', '', 'whitelist', 9900, 'CNY', 0,
                       '', 'all', '', '[]', 1, 99, 0, 0, 0, 0, ?, ?)"#,
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let eco = pay.economy_service();
        eco.save_economy_settings(&crate::economy::EconomySettings {
            enabled: true,
            points_per_yuan: 10,
            cashback_rate_pct: 5,
            invite_first_pay_pct: 10,
            ..Default::default()
        })
        .await
        .unwrap();

        for uid in [
            "u-risk-ban",
            "u-manual-off",
            "u-grace-ban",
            "u-grace-inviter",
            "u-race-ban",
        ] {
            eco.ensure_user_account(uid, uid).await.unwrap();
        }
        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = 0 WHERE emby_user_id IN ('u-risk-ban', 'u-manual-off', 'u-grace-ban', 'u-race-ban')",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET inviter_emby_user_id = 'u-grace-inviter' WHERE emby_user_id = 'u-grace-ban'",
        )
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-risk-ban', 'u-risk-ban', 'risk_ip_abuse', 1, 'risk', ?, ?, NULL)",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        for uid in ["u-grace-ban", "u-race-ban"] {
            sqlx::query(
                "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES (?, ?, ?, 1, 'grace', ?, ?, NULL)",
            )
            .bind(uid)
            .bind(uid)
            .bind(BAN_REASON_EXPIRED_GRACE)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // 1. Order creation rejects plan_renew / permanent / whitelist for active non-grace ban
        for pid in ["prod_month", "prod_permanent", "prod_whitelist"] {
            let err = pay
                .create_order(&CreateOrderRequest {
                    product_id: pid.into(),
                    emby_user_id: "u-risk-ban".into(),
                    emby_user_name: "u-risk-ban".into(),
                    provider: "epay".into(),
                    pay_type: "alipay".into(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, HexError::InvalidInput(_)),
                "non-grace banned user must be blocked from ordering {pid}, got {err:?}"
            );
        }

        // 2. Fulfillment guard for pre-existing paid orders of non-grace banned user
        for (oid, pid, ptype, days) in [
            ("HX_RISK_RENEW", "prod_month", "plan_renew", 30_i64),
            ("HX_RISK_PERM", "prod_permanent", "permanent", 0_i64),
        ] {
            let snap = json!({"duration_days": days}).to_string();
            sqlx::query(
                r#"INSERT INTO payment_orders
                   (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                    original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                    pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
                   VALUES (?, ?, 'test', ?, 'u-risk-ban', 'u-risk-ban',
                           1500, 1500, 'epay', 'alipay', ?, 'paid', 'none', ?, ?, ?, ?)"#,
            )
            .bind(oid)
            .bind(pid)
            .bind(ptype)
            .bind(format!("tok_{oid}"))
            .bind(&snap)
            .bind(&now_iso)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(store.pool())
            .await
            .unwrap();

            assert!(pay.grant_order(oid).await.unwrap());
            let ord = pay.get_order(oid).await.unwrap().unwrap();
            assert_eq!(ord.grant_status, "done");
            let grant_json: String = sqlx::query_scalar(
                "SELECT grant_result_json FROM payment_orders WHERE order_id = ?",
            )
            .bind(oid)
            .fetch_one(store.pool())
            .await
            .unwrap();
            let res: Value = serde_json::from_str(&grant_json).unwrap();
            assert_eq!(
                res["re_enable_skipped_reason"].as_str(),
                Some("active_non_grace_ban:risk_ip_abuse")
            );
        }
        let (risk_enabled, risk_exp, risk_never): (bool, Option<String>, bool) = sqlx::query_as(
            "SELECT enabled, expires_at, never_expires FROM emby_user_accounts WHERE emby_user_id = 'u-risk-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!risk_enabled, "non-grace banned user must remain enabled=0");
        assert!(
            risk_exp.is_some(),
            "paid renew must still extend expires_at"
        );
        assert!(risk_never, "paid permanent must still set never_expires=1");
        let (risk_ban_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-risk-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(risk_ban_active, 1);

        // 3. Fulfillment guard for manually disabled account (enabled=0, no grace ban)
        let manual_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-manual-off".into(),
                emby_user_name: "u-manual-off".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        sqlx::query("UPDATE payment_orders SET pay_status = 'paid' WHERE order_id = ?")
            .bind(&manual_ord.order_id)
            .execute(store.pool())
            .await
            .unwrap();
        assert!(pay.grant_order(&manual_ord.order_id).await.unwrap());
        let manual_json: String =
            sqlx::query_scalar("SELECT grant_result_json FROM payment_orders WHERE order_id = ?")
                .bind(&manual_ord.order_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        let manual_res: Value = serde_json::from_str(&manual_json).unwrap();
        assert_eq!(
            manual_res["re_enable_skipped_reason"].as_str(),
            Some("manual_disabled")
        );
        let (manual_enabled, manual_exp): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-manual-off'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(
            !manual_enabled,
            "manually disabled user must remain enabled=0"
        );
        assert!(manual_exp.is_some());

        // Verify Emby POST /Policy was NEVER called for u-risk-ban or u-manual-off
        {
            let calls = policy_calls.lock().unwrap();
            assert!(!calls.iter().any(|(u, _)| u == "u-risk-ban"));
            assert!(!calls.iter().any(|(u, _)| u == "u-manual-off"));
        }

        // 4. Exclusive grace ban user CAN order & fulfill: single Emby enable, ban cleared in tx,
        //    and on_order_fulfilled settles cashback + invite rebate without a 2nd Emby call.
        let grace_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-grace-ban".into(),
                emby_user_name: "u-grace-ban".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        sqlx::query("UPDATE payment_orders SET pay_status = 'paid' WHERE order_id = ?")
            .bind(&grace_ord.order_id)
            .execute(store.pool())
            .await
            .unwrap();
        assert!(pay.grant_order(&grace_ord.order_id).await.unwrap());
        let (grace_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-grace-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(grace_enabled);
        let (grace_ban_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-grace-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(grace_ban_active, 0);
        assert!(eco.get_user_balance("u-grace-ban").await.unwrap() > 0);
        assert!(eco.get_user_balance("u-grace-inviter").await.unwrap() > 0);
        {
            let grace_calls: Vec<bool> = policy_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(u, _)| u == "u-grace-ban")
                .map(|(_, d)| *d)
                .collect();
            assert_eq!(
                grace_calls,
                vec![false],
                "grace-banned renew must invoke Emby enable exactly once (no redundant 2nd call in on_order_fulfilled)"
            );
        }

        // 5. Concurrent non-grace ban escalation during Emby enable re-disables Emby and keeps enabled=0
        let race_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-race-ban".into(),
                emby_user_name: "u-race-ban".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        sqlx::query("UPDATE payment_orders SET pay_status = 'paid' WHERE order_id = ?")
            .bind(&race_ord.order_id)
            .execute(store.pool())
            .await
            .unwrap();
        assert!(pay.grant_order(&race_ord.order_id).await.unwrap());
        let race_json: String =
            sqlx::query_scalar("SELECT grant_result_json FROM payment_orders WHERE order_id = ?")
                .bind(&race_ord.order_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        let race_res: Value = serde_json::from_str(&race_json).unwrap();
        assert_eq!(
            race_res["re_enable_skipped_reason"].as_str(),
            Some("active_non_grace_ban:admin_manual_ban")
        );
        let (race_enabled, race_exp): (bool, Option<String>) = sqlx::query_as(
            "SELECT enabled, expires_at FROM emby_user_accounts WHERE emby_user_id = 'u-race-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!race_enabled);
        assert!(race_exp.is_some());
        {
            let race_calls: Vec<bool> = policy_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(u, _)| u == "u-race-ban")
                .map(|(_, d)| *d)
                .collect();
            assert_eq!(
                race_calls,
                vec![false, true],
                "concurrent ban escalation during renew must re-disable Emby"
            );
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave23_a4_d5_p1_3_reconciler_pulls_ungranted_none_and_handles_stuck_pending() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"wave23-a4-d5-p1-3-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();

        let eco = pay.economy_service();
        for uid in ["u-none-old", "u-none-fresh", "u-pts-stuck"] {
            eco.ensure_user_account(uid, uid).await.unwrap();
        }

        let now = Utc::now();
        let old_none_ts = (now - ChronoDuration::seconds(45)).to_rfc3339();
        let fresh_none_ts = (now - ChronoDuration::seconds(2)).to_rfc3339();
        let stuck_pending_ts = (now - ChronoDuration::seconds(400)).to_rfc3339();
        let fresh_pending_ts = (now - ChronoDuration::seconds(60)).to_rfc3339();
        let future_exp = (now + ChronoDuration::hours(1)).to_rfc3339();

        // 1. Paid + grant_status='none' older than 15s -> pulled & granted
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HX_NONE_OLD', 'prod_month', '月卡', 'plan_renew', 'u-none-old', 'u-none-old',
                       1500, 1500, 'epay', 'alipay', 'tok_none_old', 'paid', 'none',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&old_none_ts)
        .bind(&old_none_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // 2. Paid + grant_status='none' within 15s grace -> skipped for now
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HX_NONE_FRESH', 'prod_month', '月卡', 'plan_renew', 'u-none-fresh', 'u-none-fresh',
                       1500, 1500, 'epay', 'alipay', 'tok_none_fresh', 'paid', 'none',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&fresh_none_ts)
        .bind(&fresh_none_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // 3. Paid + grant_status='pending' (>300s) for idempotent points order -> reset & retried safely
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, grant_attempts, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HX_PTS_STUCK', 'prod_pts', '积分包', 'points', 'u-pts-stuck', 'u-pts-stuck',
                       1000, 1000, 'epay', 'alipay', 'tok_pts_stuck', 'paid', 'pending', 1,
                       '{"duration_days":500}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&stuck_pending_ts)
        .bind(&stuck_pending_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // 4. Paid + grant_status='pending' (>300s) for non-idempotent plan_new -> NEVER replayed, emits alert
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, grant_attempts, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HX_NEW_STUCK', 'prod_new', '新开账号', 'plan_new', '', 'new_user_1',
                       1500, 1500, 'epay', 'alipay', 'tok_new_stuck', 'paid', 'pending', 1,
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&stuck_pending_ts)
        .bind(&stuck_pending_ts)
        .execute(store.pool())
        .await
        .unwrap();

        // 5. Paid + grant_status='pending' (<300s) -> not stuck yet, no alert
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, grant_attempts, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HX_NEW_FRESH', 'prod_new', '新开账号', 'plan_new', '', 'new_user_2',
                       1500, 1500, 'epay', 'alipay', 'tok_new_fresh', 'paid', 'pending', 1,
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&fresh_pending_ts)
        .bind(&fresh_pending_ts)
        .execute(store.pool())
        .await
        .unwrap();

        let hook_alerts: Arc<Mutex<Vec<PaymentAnomalyAlert>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_ref = hook_alerts.clone();
        let reconciler = PaymentReconciler::new(pay.clone());
        reconciler.set_anomaly_hook(move |rep: &ReconcileReport| {
            hook_ref
                .lock()
                .unwrap()
                .extend(rep.detected_anomalies.clone());
        });

        let sum = reconciler.run_once().await.unwrap();
        assert_eq!(sum.grants_retried, 2);
        assert_eq!(
            pay.get_order("HX_NONE_OLD")
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "done"
        );
        assert_eq!(
            pay.get_order("HX_NONE_FRESH")
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "none"
        );
        assert_eq!(
            pay.get_order("HX_PTS_STUCK")
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "done"
        );
        assert_eq!(eco.get_user_balance("u-pts-stuck").await.unwrap(), 500);
        assert_eq!(
            pay.get_order("HX_NEW_STUCK")
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "pending",
            "non-idempotent stuck pending order must never be blindly replayed"
        );
        assert_eq!(
            pay.get_order("HX_NEW_FRESH")
                .await
                .unwrap()
                .unwrap()
                .grant_status,
            "pending"
        );

        let stuck_alerts: Vec<&PaymentAnomalyAlert> = sum
            .detected_anomalies
            .iter()
            .filter(|a| a.kind == "grant_stuck_pending")
            .collect();
        assert_eq!(stuck_alerts.len(), 1);
        assert_eq!(stuck_alerts[0].order_id, "HX_NEW_STUCK");
        assert!(
            hook_alerts
                .lock()
                .unwrap()
                .iter()
                .any(|a| a.order_id == "HX_NEW_STUCK" && a.kind == "grant_stuck_pending")
        );
    }

    #[tokio::test]
    async fn wave24_a4_d5_p1_1_plan_new_refund_revocation_records_refund_revoked_ban_and_blocks_bypass()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let policy_calls: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_srv = policy_calls.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let calls = calls_srv.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let body_part = header_end
                        .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
                        .unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let uid = path
                        .strip_prefix("/Users/")
                        .and_then(|s| s.split('/').next())
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("")
                        .to_owned();
                    let (status, body) =
                        if first_line.starts_with("POST ") && path.contains("/Policy") {
                            let is_disabled = serde_json::from_str::<Value>(&body_part)
                                .ok()
                                .and_then(|v| v.get("IsDisabled").and_then(|b| b.as_bool()))
                                .unwrap_or(false);
                            calls.lock().unwrap().push((uid, is_disabled));
                            ("204 No Content", "")
                        } else {
                            ("200 OK", r#"{"Id":"u-any","Policy":{"IsDisabled":false}}"#)
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                ..Default::default()
            },
            Some(EmbyConfig {
                url: format!("http://{addr}"),
                api_key: "test-key".into(),
                ..Default::default()
            }),
            "https://shop.example.com",
            b"wave24-a4-d5-p1-1-secret",
        )
        .unwrap();
        pay.seed_default_products().await.unwrap();

        let eco = pay.economy_service();
        eco.save_economy_settings(&EconomySettings {
            enabled: true,
            ..Default::default()
        })
        .await
        .unwrap();
        eco.seed_default_shop_items().await.unwrap();

        eco.ensure_user_account("u-new-refund", "new_refund")
            .await
            .unwrap();
        eco.admin_airdrop(&["u-new-refund".into()], 500, "seed", "admin")
            .await
            .unwrap();

        // Also seed a second account that already had an expired_grace_exhausted row to verify
        // ON CONFLICT escalation to `refund_revoked` with `active = 1, cleared_at = NULL`.
        let now_iso = Utc::now().to_rfc3339();
        eco.ensure_user_account("u-new-grace-esc", "grace_esc")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-new-grace-esc', 'grace_esc', ?, 0, 'old grace', ?, ?, ?)",
        )
        .bind(BAN_REASON_EXPIRED_GRACE)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let rev = pay
            .revoke_entitlement(
                "plan_new",
                "u-new-refund",
                r#"{"duration_days":30}"#,
                r#"{"emby_user_name":"new_refund"}"#,
            )
            .await
            .unwrap();
        assert_eq!(rev.action, "disable_new_account");
        assert!(rev.user_disabled);

        let rev_esc = pay
            .revoke_entitlement(
                "plan_new",
                "u-new-grace-esc",
                r#"{"duration_days":30}"#,
                r#"{"emby_user_name":"grace_esc"}"#,
            )
            .await
            .unwrap();
        assert_eq!(rev_esc.action, "disable_new_account");
        assert!(rev_esc.user_disabled);

        for (uid, expected_name) in [
            ("u-new-refund", "new_refund"),
            ("u-new-grace-esc", "grace_esc"),
        ] {
            let (enabled,): (bool,) =
                sqlx::query_as("SELECT enabled FROM emby_user_accounts WHERE emby_user_id = ?")
                    .bind(uid)
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            assert!(!enabled);

            let (uname, reason, active, cleared_at): (String, String, i64, Option<String>) =
                sqlx::query_as(
                    "SELECT emby_user_name, reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
                )
                .bind(uid)
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(uname, expected_name);
            assert_eq!(reason, BAN_REASON_REFUND_REVOKED);
            assert_eq!(active, 1);
            assert!(cleared_at.is_none());
        }

        // Subsequent bypass attempts via shop renew_days, unban_pack, self_unban, and cash renew order
        // MUST all be rejected by the `refund_revoked` ban state.
        let err_renew = eco
            .redeem_shop_item_by_id("u-new-refund", "shop_renew_7d")
            .await
            .unwrap_err();
        assert!(matches!(err_renew, HexError::InvalidInput(_)));

        let err_pack = eco
            .redeem_shop_item_by_id("u-new-refund", "shop_unban_pack")
            .await
            .unwrap_err();
        assert!(matches!(err_pack, HexError::InvalidInput(_)));

        let err_self = eco
            .self_unban_detailed("u-new-refund", "new_refund")
            .await
            .unwrap_err();
        assert!(matches!(err_self, HexError::InvalidInput(_)));

        let err_order = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-new-refund".into(),
                emby_user_name: "new_refund".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err_order, HexError::InvalidInput(_)));

        let (still_enabled,): (bool,) = sqlx::query_as(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-new-refund'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!still_enabled);
        let (still_active,): (i64,) = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-new-refund'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(still_active, 1);

        {
            let calls = policy_calls.lock().unwrap();
            assert!(
                calls
                    .iter()
                    .any(|(u, disabled)| u == "u-new-refund" && *disabled),
                "plan_new refund revocation must disable user on Emby"
            );
            assert!(
                !calls
                    .iter()
                    .any(|(u, disabled)| u == "u-new-refund" && !*disabled),
                "refund_revoked user must never be re-enabled on Emby by bypass attempts"
            );
        }

        mock_server.abort();
    }

    #[tokio::test]
    async fn wave26_d5_plan_renew_revoke_preserves_never_expires_and_epay_skips_xorpay_poll() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let xorpay_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = xorpay_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_xorpay = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"status":"payed","aoid":"ao_mock_1"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                xorpay: PaymentXorPayConfig {
                    aid: "test_aid".into(),
                    app_secret: "test_secret".into(),
                    api_base: format!("http://{addr}"),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"wave26-d5-secret",
        )
        .unwrap();
        assert!(pay.xorpay_client().is_some());

        // Part A (D5-P2-1): plan_renew revocation must subtract days inside BEGIN IMMEDIATE
        // without clearing `never_expires = 1`.
        let eco = pay.economy_service();
        eco.ensure_user_account("u-perm-renew", "perm_renew")
            .await
            .unwrap();
        let orig_exp = Utc::now() + ChronoDuration::days(60);
        let orig_exp_iso = orig_exp.to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 1 WHERE emby_user_id = 'u-perm-renew'",
        )
        .bind(&orig_exp_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let rev = pay
            .revoke_entitlement(
                "plan_renew",
                "u-perm-renew",
                r#"{"duration_days":30}"#,
                r#"{"duration_days":30}"#,
            )
            .await
            .unwrap();
        assert_eq!(rev.action, "rollback_days");
        assert!(
            rev.never_expires,
            "RevokeResult must preserve never_expires = true"
        );

        let (after_exp, after_never): (Option<String>, bool) = sqlx::query_as(
            "SELECT expires_at, never_expires FROM emby_user_accounts WHERE emby_user_id = 'u-perm-renew'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(
            after_never,
            "plan_renew revocation must NEVER clear never_expires = 1"
        );
        let parsed_after = after_exp
            .as_deref()
            .and_then(hexgate_db::parse_compat_timestamp)
            .expect("valid rolled-back expires_at");
        let expected_after = orig_exp - ChronoDuration::days(30);
        assert!(
            (parsed_after - expected_after).num_seconds().abs() <= 2,
            "expires_at should be rolled back by 30 days"
        );

        // Part B (D5-P2-2): EPay orders must never poll XorPay in refresh_order_from_gateway
        // or PaymentReconciler::run_once even when XorPay credentials are configured.
        let now = Utc::now();
        let overdue_exp = (now - ChronoDuration::minutes(10)).to_rfc3339();
        let future_exp = (now + ChronoDuration::minutes(30)).to_rfc3339();
        let old_created = (now - ChronoDuration::minutes(20)).to_rfc3339();

        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, provider_order_id, pay_type,
                query_token_hash, pay_status, grant_status, entitlement_snapshot_json,
                expires_at, created_at, updated_at)
               VALUES ('HX_EPAY_OVERDUE', 'prod_month', '月卡', 'plan_renew', 'u-perm-renew', 'perm_renew',
                       1500, 1500, 'epay', 'epay_ov_1', 'alipay', 'tok_epay_ov', 'unpaid', 'none',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&overdue_exp)
        .bind(&old_created)
        .bind(&old_created)
        .execute(store.pool())
        .await
        .unwrap();

        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, provider_order_id, pay_type,
                query_token_hash, pay_status, grant_status, entitlement_snapshot_json,
                expires_at, created_at, updated_at)
               VALUES ('HX_EPAY_STALE', 'prod_month', '月卡', 'plan_renew', 'u-perm-renew', 'perm_renew',
                       1500, 1500, 'epay', 'epay_st_1', 'alipay', 'tok_epay_st', 'unpaid', 'none',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&future_exp)
        .bind(&old_created)
        .bind(&old_created)
        .execute(store.pool())
        .await
        .unwrap();

        let refreshed = pay
            .refresh_order_from_gateway("HX_EPAY_STALE", "admin", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.pay_status, "unpaid");
        assert_eq!(
            xorpay_hits.load(Ordering::SeqCst),
            0,
            "refresh_order_from_gateway must skip XorPay query for epay orders"
        );

        let reconciler = PaymentReconciler::new(pay.clone());
        let sum = reconciler.run_once().await.unwrap();
        assert_eq!(
            xorpay_hits.load(Ordering::SeqCst),
            0,
            "PaymentReconciler::run_once must make zero XorPay HTTP hits for epay orders"
        );
        assert_eq!(sum.expired_closed, 1);
        assert_eq!(sum.stale_checked, 0);
        assert_eq!(
            pay.get_order("HX_EPAY_OVERDUE")
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "expired"
        );
        assert_eq!(
            pay.get_order("HX_EPAY_STALE")
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "unpaid"
        );

        mock_xorpay.abort();
    }

    #[tokio::test]
    async fn wave27_d5_expire_unpaid_orders_skips_xorpay_for_epay_and_releases_stock_and_points() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let xorpay_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = xorpay_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mock_xorpay = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"status":"payed","aoid":"ao_wrong_provider"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                xorpay: PaymentXorPayConfig {
                    aid: "test_aid".into(),
                    app_secret: "test_secret".into(),
                    api_base: format!("http://{addr}"),
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"wave27-d5-secret",
        )
        .unwrap();
        assert!(pay.xorpay_client().is_some());
        pay.seed_default_products().await.unwrap();

        let eco = pay.economy_service();
        eco.ensure_user_account("u-w27-epay", "epay_user")
            .await
            .unwrap();
        // Simulate 200 initial granules with 37 held by the unpaid EPay order (leaving 163).
        eco.admin_airdrop(&["u-w27-epay".into()], 163, "seed", "admin")
            .await
            .unwrap();

        let now = Utc::now();
        let overdue_exp = (now - ChronoDuration::minutes(10)).to_rfc3339();
        let created_at = (now - ChronoDuration::minutes(25)).to_rfc3339();

        sqlx::query("UPDATE payment_products SET stock = 10, reserved = 1 WHERE id = 'prod_month'")
            .execute(store.pool())
            .await
            .unwrap();

        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, points_used, points_discount_cents, amount_cents,
                points_held, stock_reserved, provider, provider_order_id, pay_type,
                query_token_hash, pay_status, grant_status, entitlement_snapshot_json,
                expires_at, created_at, updated_at)
               VALUES ('HX_W27_EPAY_EXPIRE', 'prod_month', '月卡', 'plan_renew', 'u-w27-epay', 'epay_user',
                       1500, 37, 370, 1130, 1, 1, 'epay', 'epay_trade_999', 'alipay',
                       'tok_w27_epay', 'unpaid', 'none', '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&overdue_exp)
        .bind(&created_at)
        .bind(&created_at)
        .execute(store.pool())
        .await
        .unwrap();

        let expired = pay.expire_unpaid_orders(50).await.unwrap();
        assert_eq!(expired, 1);
        assert_eq!(
            xorpay_hits.load(Ordering::SeqCst),
            0,
            "expire_unpaid_orders must never query XorPay for EPay orders even with provider_order_id"
        );

        let ord = pay
            .get_order("HX_W27_EPAY_EXPIRE")
            .await
            .unwrap()
            .expect("order exists");
        assert_eq!(ord.pay_status, "expired");

        let (reserved_after,): (i64,) =
            sqlx::query_as("SELECT reserved FROM payment_products WHERE id = 'prod_month'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            reserved_after, 0,
            "expired order must release reserved stock"
        );

        let balance_after = eco.get_user_balance("u-w27-epay").await.unwrap();
        assert_eq!(
            balance_after, 200,
            "expired order must unhold and return 37 held points"
        );

        mock_xorpay.abort();
    }

    #[tokio::test]
    async fn payment_audit_p0_refund_rejects_pending_grant_and_revoke_fails_closed() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                refund_enabled: true,
                provider: "epay".into(),
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"audit-p0-secret",
        )
        .unwrap();

        let now = Utc::now().to_rfc3339();
        let exp = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();

        // P0-1: Refund must be rejected while grant_status = 'pending'.
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HG_PEND_REFUND', 'prod_month', '月卡', 'plan_renew', 'u-pend', 'pend_user',
                       1500, 1500, 'epay', 'alipay', 'tok_pend', 'paid', 'pending',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&exp)
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        let refund_err = pay
            .refund_order_full(&RefundOrderRequest {
                order_id: "HG_PEND_REFUND".into(),
                amount_cents: 1500,
                reason: "test".into(),
                operator: "admin".into(),
                revoke_entitlement: false,
                call_gateway: true,
            })
            .await
            .expect_err("refund must reject grant_status = 'pending'");
        assert!(
            refund_err.to_string().contains("发放权益中")
                || refund_err.to_string().contains("pending"),
            "unexpected error: {refund_err}"
        );

        // P0-2: plan_new revocation without Emby client must fail closed and leave grant_status untouched.
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HG_NEW_REVOKE', 'prod_new', '新号', 'plan_new', 'u-new-1', 'new_user',
                       2000, 2000, 'epay', 'alipay', 'tok_new', 'paid', 'succeeded',
                       '{"duration_days":30}', ?, ?, ?)"#,
        )
        .bind(&exp)
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        assert!(
            pay.revoke_entitlement("plan_new", "u-new-1", r#"{"duration_days":30}"#, "{}")
                .await
                .is_err(),
            "plan_new revoke without Emby must fail closed"
        );
        let ord_after = pay.get_order("HG_NEW_REVOKE").await.unwrap().unwrap();
        assert_eq!(ord_after.grant_status, "succeeded");

        // P0-3 / P2-8: public_base_url normalization and IPv6 SSRF guard.
        assert_eq!(
            normalize_public_base_url("https://pay.example.com:8443/sub/path?x=1"),
            "https://pay.example.com:8443"
        );
        assert_eq!(normalize_public_base_url("javascript:alert(1)"), "");
        assert_eq!(
            normalize_public_base_url("http://user:pass@example.com"),
            ""
        );
        assert_ne!(inspect_notify_url("http://[fd00::1]/cb").0, "pass");
        assert_ne!(inspect_notify_url("http://[fe80::1]/cb").0, "pass");
        assert_ne!(inspect_notify_url("http://[::ffff:127.0.0.1]/cb").0, "pass");
        assert_eq!(
            inspect_notify_url("https://pay.example.com/api/public/pay/notify/epay").0,
            "pass"
        );
    }

    #[tokio::test]
    async fn payment_audit_p1_p2_notify_no_regrant_unknown_product_order_id_limit_and_stats() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let pay = PaymentService::with_config(
            store.clone(),
            PaymentConfig {
                enabled: true,
                provider: "epay".into(),
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"audit-p1-p2-secret",
        )
        .unwrap();

        assert_eq!(pay.seed_default_products().await.unwrap(), 5);
        // P1-15: seed_default_products skips when non-deleted products already exist.
        assert_eq!(pay.seed_default_products().await.unwrap(), 0);

        pay.economy_service()
            .ensure_user_account("u-audit-1", "audit_user")
            .await
            .unwrap();

        // P2-1: Order ID uses compact 20-char HG... format (<= 32 chars).
        let created = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-audit-1".into(),
                emby_user_name: "audit_user".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(created.order_id.starts_with("HG"));
        assert!(
            created.order_id.len() <= 24,
            "order_id must be compact: {}",
            created.order_id
        );

        // P1-4: Duplicate notify on already-paid order with grant_status = 'failed' must NOT re-grant.
        sqlx::query(
            "UPDATE payment_orders SET pay_status = 'paid', grant_status = 'failed', grant_attempts = 2, provider_order_id = 'EP_EXIST' WHERE order_id = ?",
        )
        .bind(&created.order_id)
        .execute(store.pool())
        .await
        .unwrap();
        let mut params = BTreeMap::new();
        params.insert("pid".into(), "1001".into());
        params.insert("out_trade_no".into(), created.order_id.clone());
        params.insert("trade_no".into(), "EP_EXIST".into());
        params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        params.insert(
            "money".into(),
            format!("{:.2}", created.payable_cents as f64 / 100.0),
        );
        let sig = sign_epay_params(&params, "epay_secret_key");
        params.insert("sign".into(), sig);
        let notify = pay
            .handle_epay_notify(&params, "epay_secret_key")
            .await
            .unwrap();
        assert!(notify.already_paid);
        assert!(
            !notify.granted,
            "failed grant must require manual retry, not auto-regrant on duplicate notify"
        );
        let (attempts_after,): (i64,) =
            sqlx::query_as("SELECT grant_attempts FROM payment_orders WHERE order_id = ?")
                .bind(&created.order_id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(attempts_after, 2);

        // P1-6: Unknown product_type & duration_days <= 0 fail grant_order instead of silently succeeding.
        let now = Utc::now().to_rfc3339();
        let exp = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();
        for (oid, ptype, snap) in [
            ("HG_UNKNOWN_TYPE", "mystery_plan", r#"{"duration_days":30}"#),
            ("HG_ZERO_DAYS", "plan_renew", r#"{"duration_days":0}"#),
        ] {
            sqlx::query(
                r#"INSERT INTO payment_orders
                   (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                    original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                    pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
                   VALUES (?, 'prod_zero_missing', '测试', ?, 'u-audit-1', 'audit_user',
                           1000, 1000, 'epay', 'alipay', ?, 'paid', 'none', ?, ?, ?, ?)"#,
            )
            .bind(oid)
            .bind(ptype)
            .bind(format!("tok_{oid}"))
            .bind(snap)
            .bind(&exp)
            .bind(&now)
            .bind(&now)
            .execute(store.pool())
            .await
            .unwrap();
            assert!(
                pay.grant_order(oid).await.is_err(),
                "{oid} must fail grant_order"
            );
        }

        // P2-4: per_user_limit = 1 ignores expired unpaid orders.
        pay.save_product(&PaymentProductRow {
            id: "prod_lim1".into(),
            name: "限购测试".into(),
            description: String::new(),
            product_type: "plan_renew".into(),
            price_cents: 500,
            currency: "CNY".into(),
            duration_days: 7,
            group_id: String::new(),
            library_scope: "all".into(),
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 99,
            stock: 10,
            reserved: 0,
            sold: 0,
            per_user_limit: 1,
        })
        .await
        .unwrap();
        let expired_ts = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, emby_user_id, emby_user_name,
                original_amount_cents, amount_cents, provider, pay_type, query_token_hash,
                pay_status, grant_status, entitlement_snapshot_json, expires_at, created_at, updated_at)
               VALUES ('HG_EXP_UNPAID', 'prod_lim1', '限购测试', 'plan_renew', 'u-audit-1', 'audit_user',
                       500, 500, 'epay', 'alipay', 'tok_exp_unpaid', 'unpaid', 'none',
                       '{"duration_days":7}', ?, ?, ?)"#,
        )
        .bind(&expired_ts)
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();
        let lim_ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_lim1".into(),
                emby_user_id: "u-audit-1".into(),
                emby_user_name: "audit_user".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .expect("expired unpaid order must not block per_user_limit");
        assert!(lim_ord.order_id.starts_with("HG"));

        // P2-2: stats() includes partial_refunded orders in paid_orders & total_revenue_cents.
        sqlx::query(
            "UPDATE payment_orders SET pay_status = 'partial_refunded', refunded_cents = 300 WHERE order_id = ?",
        )
        .bind(&created.order_id)
        .execute(store.pool())
        .await
        .unwrap();
        let st = pay.stats().await.unwrap();
        assert!(
            st.total_revenue_cents >= created.payable_cents,
            "partial_refunded gross revenue must remain counted: {st:?}"
        );
    }
}
