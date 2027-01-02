//! Authentication & authorization:
//! - Argon2 password hashing + Go-compatible HS256 JWT tokens (`sub`/`iat` optional)
//! - Trusted-proxy-enforced real client IP extraction (`hexgate_core::trusted_proxy::resolve_client_ip`)
//! - Bounded IP sliding-window rate limiter (`PublicRateLimiter`)
//! - 302 playback authentication (`sign_playback_url`, `verify_playback_hmac`, `verify_playback_auth`)
//!   with local `emby_user_accounts` / `emby_user_ban_states` expiry & ban enforcement.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use hexgate_core::HexgateConfig;
use hexgate_core::trusted_proxy::{IpPrefix, parse_trusted_proxy_prefixes, resolve_client_ip};
use hmac::{Hmac, Mac};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use parking_lot::Mutex;
use rand::rngs::OsRng;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::state::AppState;

type HmacSha256 = Hmac<Sha256>;

/// Default admin JWT lifetime (7 days, matching Go `auth.go`).
pub const DEFAULT_ADMIN_JWT_TTL_HOURS: i64 = 7 * 24;
/// Default Emby user portal JWT lifetime (24 hours, matching Go `auth.go`).
pub const DEFAULT_USER_JWT_TTL_HOURS: i64 = 24;
/// Default HMAC playback signature lifetime (6 hours, matching Go `strmSignatureTTL`).
pub const DEFAULT_PLAYBACK_SIGNATURE_TTL_SECS: i64 = 6 * 3600;

const EMBY_TOKEN_VALID_CACHE_TTL: Duration = Duration::from_secs(60);
const EMBY_TOKEN_INVALID_CACHE_TTL: Duration = Duration::from_secs(15);
const EMBY_HOST_DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const EMBY_HOST_DNS_ERROR_TTL: Duration = Duration::from_secs(3);
const MAX_EMBY_TOKEN_CACHE_ENTRIES: usize = 2048;
const MAX_RATE_LIMITER_BUCKETS: usize = 4096;

/// HS256 JWT claims compatible with both Rust and Go (`sessionClaims` omits `sub` and `iat`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    #[serde(default)]
    pub sub: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub emby_user_id: String,
    pub exp: usize,
    #[serde(default)]
    pub iat: usize,
}

pub fn hash_password(plain: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| format!("argon2 hash error: {e}"))
}

/// Constant-time byte comparison to prevent timing side-channels on secrets/tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Supports both Argon2 PHC hashes (`$argon2...`) and legacy plaintext config passwords.
pub fn verify_password(plain: &str, stored: &str) -> bool {
    if stored.starts_with("$argon2") {
        let Ok(parsed) = PasswordHash::new(stored) else {
            return false;
        };
        Argon2::default()
            .verify_password(plain.as_bytes(), &parsed)
            .is_ok()
    } else {
        !stored.is_empty() && constant_time_eq(plain.as_bytes(), stored.as_bytes())
    }
}

/// Issue an HS256 JWT token. If `ttl_hours <= 0`, defaults to 7 days for `"admin"` or 24 hours otherwise.
pub fn issue_token(
    secret: &str,
    subject: &str,
    role: &str,
    ttl_hours: i64,
) -> Result<String, String> {
    let effective_ttl = if ttl_hours <= 0 {
        if role == "admin" {
            DEFAULT_ADMIN_JWT_TTL_HOURS
        } else {
            DEFAULT_USER_JWT_TTL_HOURS
        }
    } else {
        ttl_hours
    };
    let now = Utc::now();
    let claims = JwtClaims {
        sub: subject.to_owned(),
        user: subject.to_owned(),
        role: role.to_owned(),
        emby_user_id: if role == "user" {
            subject.to_owned()
        } else {
            String::new()
        },
        iat: now.timestamp() as usize,
        exp: (now + ChronoDuration::hours(effective_ttl)).timestamp() as usize,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| format!("jwt encode error: {e}"))
}

/// Issue an admin HS256 JWT with the Go-aligned 7-day default lifetime.
pub fn issue_admin_token(secret: &str, username: &str) -> Result<String, String> {
    issue_token(secret, username, "admin", DEFAULT_ADMIN_JWT_TTL_HOURS)
}

/// Issue an Emby user portal HS256 JWT (defaults to 24h if `ttl_hours <= 0`).
pub fn issue_user_token(
    secret: &str,
    emby_user_id: &str,
    emby_user_name: &str,
    ttl_hours: i64,
) -> Result<String, String> {
    let effective_ttl = if ttl_hours <= 0 {
        DEFAULT_USER_JWT_TTL_HOURS
    } else {
        ttl_hours
    };
    let now = Utc::now();
    let display_user = if emby_user_name.trim().is_empty() {
        emby_user_id.trim().to_owned()
    } else {
        emby_user_name.trim().to_owned()
    };
    let claims = JwtClaims {
        sub: emby_user_id.to_owned(),
        user: display_user,
        role: "user".to_owned(),
        emby_user_id: emby_user_id.to_owned(),
        iat: now.timestamp() as usize,
        exp: (now + ChronoDuration::hours(effective_ttl)).timestamp() as usize,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| format!("jwt encode error: {e}"))
}

/// Decode and validate an HS256 JWT token, transparently normalizing Go-issued tokens that omit `sub` or `iat`.
pub fn decode_token(secret: &str, token: &str) -> Result<JwtClaims, String> {
    let mut validation = Validation::default();
    validation.required_spec_claims.clear();
    validation.validate_exp = true;
    let mut claims = decode::<JwtClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map(|data| data.claims)
    .map_err(|e| format!("jwt decode error: {e}"))?;

    // Go `sessionClaims` omits `sub` and sets `user` / `emby_user_id`.
    if claims.sub.trim().is_empty() {
        if claims.role == "user" && !claims.emby_user_id.trim().is_empty() {
            claims.sub = claims.emby_user_id.trim().to_owned();
        } else if !claims.user.trim().is_empty() {
            claims.sub = claims.user.trim().to_owned();
        }
    }
    if claims.user.trim().is_empty() && !claims.sub.trim().is_empty() {
        claims.user = claims.sub.clone();
    }
    Ok(claims)
}

pub fn extract_bearer_header(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get(header::AUTHORIZATION)
        && let Ok(s) = auth.to_str()
        && let Some(tok) = s
            .strip_prefix("Bearer ")
            .or_else(|| s.strip_prefix("bearer "))
    {
        let t = tok.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
    }
    None
}

fn extract_query_param_ci(query: Option<&str>, keys: &[&str]) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if keys.iter().any(|cand| k.eq_ignore_ascii_case(cand)) && !v.is_empty() {
            let decoded = urlencoding::decode(v)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| v.to_owned());
            let trimmed = decoded.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_bearer_or_query(parts: &Parts) -> Option<String> {
    if let Some(tok) = extract_bearer_header(&parts.headers) {
        return Some(tok);
    }
    // Only allow ?token= query authentication on SSE (/api/events), where browser EventSource
    // cannot send custom Authorization headers.
    if parts.uri.path() == "/api/events" {
        return extract_query_param_ci(parts.uri.query(), &["token"]);
    }
    None
}

/// In-process authentication principal injected by an embedding host (e.g. Lux) after verifying
/// its own session cookie, CSRF token, or API key. Because Rust request extensions cannot be
/// forged from HTTP headers, extractors trust this principal directly without requiring a second
/// Hexgate JWT login.
#[derive(Debug, Clone)]
pub struct EmbeddedAuthPrincipal {
    pub claims: JwtClaims,
}

/// Axum extractor enforcing an authenticated Admin JWT (all `/api/*` management routes).
#[derive(Debug, Clone)]
pub struct AdminAuth(pub JwtClaims);

impl FromRequestParts<AppState> for AdminAuth {
    type Rejection = (StatusCode, Json<Value>);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(embedded) = parts.extensions.get::<EmbeddedAuthPrincipal>()
            && embedded.claims.role == "admin"
        {
            return Ok(Self(embedded.claims.clone()));
        }
        if let Some(token) = extract_bearer_or_query(parts) {
            let claims = decode_token(&state.jwt_secret(), &token).map_err(|_| {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "invalid or expired token" })),
                )
            })?;
            if claims.role != "admin" {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "admin role required" })),
                ));
            }
            return Ok(Self(claims));
        }
        if parts.extensions.get::<EmbeddedAuthPrincipal>().is_some() {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "admin role required" })),
            ));
        }
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing bearer token" })),
        ))
    }
}

/// Axum extractor enforcing a valid Emby User Portal JWT (or Lux embedded user identity).
#[derive(Debug, Clone)]
pub struct UserAuth(pub JwtClaims);

impl FromRequestParts<AppState> for UserAuth {
    type Rejection = (StatusCode, Json<Value>);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(embedded) = parts.extensions.get::<EmbeddedAuthPrincipal>()
            && !embedded.claims.emby_user_id.trim().is_empty()
        {
            let mut claims = embedded.claims.clone();
            claims.role = "user".to_owned();
            return Ok(Self(claims));
        }
        let token = extract_bearer_or_query(parts).ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing bearer token" })),
            )
        })?;
        let claims = decode_token(&state.jwt_secret(), &token).map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid or expired token" })),
            )
        })?;
        if claims.role != "user" || claims.emby_user_id.trim().is_empty() {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "valid Emby user portal token required" })),
            ));
        }
        Ok(Self(claims))
    }
}

// =============================================================================
// Trusted-Proxy-Enforced Real Client IP Extraction
// =============================================================================

/// Extract the real client IP strictly via `hexgate_core::trusted_proxy::resolve_client_ip`.
/// Never blindly trusts `X-Forwarded-For` or `X-Real-IP` unless `peer_addr` matches configured `trusted_proxies`.
pub fn extract_client_ip(
    cfg: &HexgateConfig,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> String {
    extract_client_ip_from_peer(
        &cfg.system.trusted_proxies,
        headers,
        peer_addr.map(|s| s.ip()),
    )
}

/// Lower-level helper accepting an optional peer `IpAddr` and trusted-proxy list.
pub fn extract_client_ip_from_peer(
    trusted_proxies: &[String],
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> String {
    let remote_str = peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
    let xff_vals: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let x_real_ip = headers.get("x-real-ip").and_then(|v| v.to_str().ok());
    let (prefixes, _) = parse_trusted_proxy_prefixes(trusted_proxies);
    let (resolved, _) = resolve_client_ip(&remote_str, &xff_vals, x_real_ip, &prefixes);
    resolved
}

// =============================================================================
// Public Endpoint IP Sliding-Window Rate Limiter
// =============================================================================

/// Bounded per-IP sliding-window rate limiter for login and `/api/public/*`.
#[derive(Debug, Clone)]
pub struct PublicRateLimiter {
    buckets: Arc<DashMap<String, VecDeque<Instant>>>,
    max_entries: usize,
}

impl Default for PublicRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl PublicRateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: Arc::new(DashMap::new()),
            max_entries: MAX_RATE_LIMITER_BUCKETS,
        }
    }

    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            buckets: Arc::new(DashMap::new()),
            max_entries: max_entries.max(16),
        }
    }

    /// Record a hit under `(scope, key)` and return `true` if within `max_requests` per `window`.
    pub fn allow(&self, scope: &str, key: &str, max_requests: usize, window: Duration) -> bool {
        if max_requests == 0 || window.is_zero() {
            return true;
        }
        let norm_key = {
            let k = key.trim();
            if k.is_empty() {
                format!("{scope}:_unknown")
            } else {
                format!("{scope}:{k}")
            }
        };
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);

        if !self.buckets.contains_key(&norm_key) && self.buckets.len() >= self.max_entries {
            self.sweep_stale(now, Duration::from_secs(600));
            if self.buckets.len() >= self.max_entries {
                let to_drop: Vec<String> = self
                    .buckets
                    .iter()
                    .take((self.max_entries / 4).max(1))
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.buckets.remove(&k);
                }
            }
        }

        let mut entry = self.buckets.entry(norm_key).or_default();
        while entry.front().is_some_and(|&ts| ts <= cutoff) {
            entry.pop_front();
        }
        if entry.len() >= max_requests {
            return false;
        }
        entry.push_back(now);
        true
    }

    /// Return remaining quota for `(scope, key)` without consuming a slot.
    pub fn remaining(
        &self,
        scope: &str,
        key: &str,
        max_requests: usize,
        window: Duration,
    ) -> usize {
        if max_requests == 0 {
            return usize::MAX;
        }
        let k = key.trim();
        let norm_key = if k.is_empty() {
            format!("{scope}:_unknown")
        } else {
            format!("{scope}:{k}")
        };
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        match self.buckets.get(&norm_key) {
            Some(q) => {
                let active = q.iter().filter(|&&ts| ts > cutoff).count();
                max_requests.saturating_sub(active)
            }
            None => max_requests,
        }
    }

    /// Check rate limit or return a `429 Too Many Requests` Axum rejection.
    pub fn check_or_reject(
        &self,
        scope: &str,
        client_ip: &str,
        max_requests: usize,
        window: Duration,
    ) -> Result<(), (StatusCode, Json<Value>)> {
        if self.allow(scope, client_ip, max_requests, window) {
            Ok(())
        } else {
            Err((
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": "rate limit exceeded, please retry later",
                    "scope": scope,
                })),
            ))
        }
    }

    /// Convenience guard for admin login endpoint (20 attempts / 60s per IP).
    pub fn check_login(&self, client_ip: &str) -> Result<(), (StatusCode, Json<Value>)> {
        self.check_or_reject("login", client_ip, 20, Duration::from_secs(60))
    }

    /// Dedicated guard for public user portal login (10 attempts / 5min per IP, isolated from admin).
    pub fn check_my_login(&self, client_ip: &str) -> Result<(), (StatusCode, Json<Value>)> {
        self.check_or_reject("my_login", client_ip, 10, Duration::from_secs(300))
    }

    /// Convenience guard for `/api/public/*` endpoints.
    pub fn check_public(
        &self,
        client_ip: &str,
        max_per_min: usize,
    ) -> Result<(), (StatusCode, Json<Value>)> {
        self.check_or_reject(
            "public",
            client_ip,
            max_per_min.max(1),
            Duration::from_secs(60),
        )
    }

    fn sweep_stale(&self, now: Instant, max_age: Duration) {
        let cutoff = now.checked_sub(max_age).unwrap_or(now);
        self.buckets
            .retain(|_, q| q.back().is_some_and(|&ts| ts > cutoff));
    }
}

// =============================================================================
// 302 Playback Authentication, HMAC URL Signing & User Expiry/Ban Checks
// =============================================================================

#[derive(Debug, Clone)]
pub struct EmbyTokenCacheEntry {
    pub valid: bool,
    pub user_id: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbyUserAccessStatus {
    Allowed {
        user_id: String,
        user_name: String,
        group_id: String,
    },
    Expired {
        user_id: String,
        user_name: String,
        reason: String,
    },
    Banned {
        user_id: String,
        user_name: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct PlaybackAuthIdentity {
    pub method: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub emby_group_id: String,
    pub normalized_path: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PlaybackAuthRejection {
    Unauthorized(String),
    Forbidden(String),
    Expired {
        user_id: String,
        user_name: String,
        reason: String,
    },
    Banned {
        user_id: String,
        user_name: String,
        reason: String,
    },
}

fn emby_auth_param_from_header(value: &str, target_key: &str) -> Option<String> {
    let cleaned = value.replace("\\\"", "\"").replace("\\,", ",");
    for part in cleaned.split(',') {
        let Some((raw_k, raw_v)) = part.trim().split_once('=') else {
            continue;
        };
        let k = raw_k.trim();
        let matched = k.eq_ignore_ascii_case(target_key)
            || k.split_whitespace()
                .last()
                .is_some_and(|last| last.eq_ignore_ascii_case(target_key));
        if !matched {
            continue;
        }
        let val = raw_v.trim().trim_matches('\\').trim_matches('"').trim();
        if !val.is_empty() {
            return Some(val.to_owned());
        }
    }
    None
}

/// Extract an Emby/Jellyfin token from query params or standard Emby headers.
pub fn extract_emby_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(q) = extract_query_param_ci(
        query,
        &["api_key", "apikey", "x-emby-token", "x-mediabrowser-token"],
    ) {
        return Some(q);
    }
    for name in ["x-emby-token", "x-mediabrowser-token", "x-lux-api-key"] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    for name in [
        "x-emby-authorization",
        "x-mediabrowser-authorization",
        "authorization",
    ] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok())
            && let Some(tok) = emby_auth_param_from_header(v, "Token")
        {
            return Some(tok);
        }
    }
    None
}

/// Extract an Emby `UserId` / `uid` / `luxPlaybackUserId` hint from query parameters or Emby headers.
pub fn extract_emby_user_id(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(uid) = extract_query_param_ci(query, &["uid", "userid", "user_id"]) {
        return Some(uid);
    }
    for name in [
        "x-emby-authorization",
        "x-mediabrowser-authorization",
        "authorization",
    ] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok())
            && let Some(uid) = emby_auth_param_from_header(v, "UserId")
        {
            return Some(uid);
        }
    }
    if let Some(uid) = extract_query_param_ci(query, &["luxplaybackuserid"]) {
        return Some(uid);
    }
    if let Some(v) = headers
        .get("x-lux-playback-user-id")
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Extract an Emby `DeviceId` hint from query parameters or headers.
pub fn extract_emby_device_id(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(dev) = extract_query_param_ci(query, &["deviceid", "x-emby-device-id"]) {
        return Some(dev);
    }
    if let Some(v) = headers
        .get("x-emby-device-id")
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    for name in [
        "x-emby-authorization",
        "x-mediabrowser-authorization",
        "authorization",
    ] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok())
            && let Some(dev) = emby_auth_param_from_header(v, "DeviceId")
        {
            return Some(dev);
        }
    }
    None
}

/// Zero-dependency RFC 4648 URL-safe Base64 without padding (matches Go `base64.RawURLEncoding`).
fn base64url_encode_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = (bytes[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

/// Compute a 24-byte base64url HMAC-SHA256 signature matching Go `computeSTRMSignature`.
pub fn compute_playback_hmac(
    secret: &[u8],
    storage: &str,
    pick_code: &str,
    path: &str,
    uid: &str,
    exp: i64,
) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts keys of any length");
    let msg = format!("{storage}\0{pick_code}\0{path}\0{uid}\0{exp}");
    mac.update(msg.as_bytes());
    let digest = mac.finalize().into_bytes();
    base64url_encode_no_pad(&digest[..24])
}

fn extract_targets_from_url(url: &Url) -> (String, String, String) {
    let mut storage = String::new();
    let mut pick_code = String::new();
    let mut path = String::new();

    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("storage") {
            storage = v.into_owned();
        } else if k.eq_ignore_ascii_case("pickcode") || k.eq_ignore_ascii_case("pick_code") {
            pick_code = v.into_owned();
        } else if k.eq_ignore_ascii_case("path") {
            path = v.into_owned();
        }
    }

    let url_path = url.path();
    if pick_code.is_empty() && path.is_empty() {
        if let Some(rest) = url_path.strip_prefix("/d/pickcode/") {
            let pc = rest.split('/').next().unwrap_or("");
            pick_code = urlencoding::decode(pc)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| pc.to_owned());
            if storage.is_empty() {
                storage = "115".to_owned();
            }
        } else if let Some(rest) = url_path.strip_prefix("/d/")
            && let Some((st, file_path)) = rest.split_once('/')
        {
            storage = urlencoding::decode(st)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| st.to_owned());
            path = urlencoding::decode(file_path)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| file_path.to_owned());
        } else if let Some(pc) = url_path.strip_prefix("/api/v1/hls/") {
            pick_code = urlencoding::decode(pc)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| pc.to_owned());
            if storage.is_empty() {
                storage = "115".to_owned();
            }
        }
    }
    (storage, pick_code, path)
}

/// Sign a playback URL (`/strm/api/302`, `/d/pickcode/...`, `/d/{storage}/...`, `/api/v1/resolve`,
/// `/api/v1/hls/{pick_code}`) with `exp`, optional `uid`, and HMAC-SHA256 `sig`.
pub fn sign_playback_url(secret: &[u8], raw_url: &str, user_id: &str, ttl_secs: i64) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let is_relative = trimmed.starts_with('/');
    let parse_input = if is_relative {
        format!("http://hexgate.local{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let Ok(mut parsed) = Url::parse(&parse_input) else {
        return trimmed.to_owned();
    };

    let (storage, pick_code, path) = extract_targets_from_url(&parsed);
    let ttl = if ttl_secs <= 0 {
        DEFAULT_PLAYBACK_SIGNATURE_TTL_SECS
    } else {
        ttl_secs
    };
    let exp = Utc::now().timestamp() + ttl;
    let uid = user_id.trim();
    let sig = compute_playback_hmac(secret, &storage, &pick_code, &path, uid, exp);

    let existing_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("sig")
                && !k.eq_ignore_ascii_case("exp")
                && !(k.eq_ignore_ascii_case("uid") && !uid.is_empty())
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in existing_pairs {
            qp.append_pair(&k, &v);
        }
        if !uid.is_empty() {
            qp.append_pair("uid", uid);
        }
        qp.append_pair("exp", &exp.to_string());
        qp.append_pair("sig", &sig);
    }

    if is_relative {
        let mut out = parsed.path().to_owned();
        if let Some(q) = parsed.query() {
            out.push('?');
            out.push_str(q);
        }
        out
    } else {
        parsed.to_string()
    }
}

/// Verify HMAC `sig` + `exp` for a playback target. Returns `Some(normalized_path)` on match.
/// Supports Go's single-layer double-encoding recovery (`%2F` -> `%252F`) and `storage=""` vs `"115"` alias.
pub fn verify_playback_hmac(
    secret: &[u8],
    storage: &str,
    pick_code: &str,
    path: &str,
    uid: &str,
    exp_raw: &str,
    sig: &str,
) -> Option<String> {
    let sig = sig.trim();
    let exp_raw = exp_raw.trim();
    if sig.is_empty() || exp_raw.is_empty() {
        return None;
    }
    let exp = exp_raw.parse::<i64>().ok()?;
    if Utc::now().timestamp() > exp {
        return None;
    }
    let uid = uid.trim();

    let storage_candidates: Vec<&str> = if storage.is_empty() {
        vec!["", "115"]
    } else if storage.eq_ignore_ascii_case("115") {
        vec![storage, ""]
    } else {
        vec![storage]
    };

    for st in &storage_candidates {
        let expected = compute_playback_hmac(secret, st, pick_code, path, uid, exp);
        if constant_time_eq(sig.as_bytes(), expected.as_bytes()) {
            return Some(path.to_owned());
        }
    }

    if path.contains('%')
        && let Ok(unescaped) = urlencoding::decode(path)
        && unescaped.as_ref() != path
    {
        for st in &storage_candidates {
            let expected =
                compute_playback_hmac(secret, st, pick_code, unescaped.as_ref(), uid, exp);
            if constant_time_eq(sig.as_bytes(), expected.as_bytes()) {
                return Some(unescaped.into_owned());
            }
        }
    }

    None
}

/// Check local SQLite `emby_user_accounts`, `emby_user_ban_states`, and `emby_user_group_members`
/// (backed by a short-TTL in-memory cache invalidated on user/ban/group writes) to determine
/// whether an Emby user is allowed to play, expired, or banned, returning both the status and
/// the user's full group membership list in a single pass.
pub async fn check_emby_user_playback_access_with_groups(
    state: &AppState,
    user_id_or_name: &str,
) -> (EmbyUserAccessStatus, Vec<String>) {
    let key = user_id_or_name.trim();
    if key.is_empty() {
        return (
            EmbyUserAccessStatus::Allowed {
                user_id: String::new(),
                user_name: String::new(),
                group_id: String::new(),
            },
            Vec::new(),
        );
    }

    let cache_key = key.to_ascii_lowercase();
    if let Some(entry) = state.emby_user_access_cache.get(&cache_key) {
        if entry.cached_at.elapsed() < crate::state::EMBY_USER_ACCESS_CACHE_TTL {
            return (entry.status.clone(), entry.group_ids.clone());
        }
        drop(entry);
        state.emby_user_access_cache.remove(&cache_key);
    }

    let (status, group_ids) = compute_emby_user_playback_access_uncached(state, key).await;

    if state.emby_user_access_cache.len() >= crate::state::EMBY_USER_ACCESS_CACHE_MAX_ENTRIES
        && !state.emby_user_access_cache.contains_key(&cache_key)
    {
        state
            .emby_user_access_cache
            .retain(|_, v| v.cached_at.elapsed() < crate::state::EMBY_USER_ACCESS_CACHE_TTL);
        if state.emby_user_access_cache.len() >= crate::state::EMBY_USER_ACCESS_CACHE_MAX_ENTRIES {
            let to_drop: Vec<String> = state
                .emby_user_access_cache
                .iter()
                .take(crate::state::EMBY_USER_ACCESS_CACHE_MAX_ENTRIES / 4)
                .map(|e| e.key().clone())
                .collect();
            for k in to_drop {
                state.emby_user_access_cache.remove(&k);
            }
        }
    }
    let cached = crate::state::CachedEmbyUserAccess {
        status: status.clone(),
        group_ids: group_ids.clone(),
        cached_at: Instant::now(),
    };
    state
        .emby_user_access_cache
        .insert(cache_key.clone(), cached.clone());
    let resolved_uid = match &status {
        EmbyUserAccessStatus::Allowed { user_id, .. }
        | EmbyUserAccessStatus::Banned { user_id, .. }
        | EmbyUserAccessStatus::Expired { user_id, .. } => user_id.trim(),
    };
    if !resolved_uid.is_empty() {
        let uid_key = resolved_uid.to_ascii_lowercase();
        if uid_key != cache_key {
            state.emby_user_access_cache.insert(uid_key, cached);
        }
    }

    (status, group_ids)
}

async fn compute_emby_user_playback_access_uncached(
    state: &AppState,
    key: &str,
) -> (EmbyUserAccessStatus, Vec<String>) {
    let pool = state.store.pool();

    // 1. Lookup account by PK/UNIQUE `emby_user_id` first, falling back to indexed
    //    `emby_user_name COLLATE NOCASE` only on miss (eliminates unindexed `OR LOWER(...)` scan).
    let mut account_row: Option<(String, String, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT emby_user_id, emby_user_name, enabled, expires_at, never_expires \
         FROM emby_user_accounts \
         WHERE emby_user_id = ? \
         LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    if account_row.is_none() {
        account_row = sqlx::query_as(
            "SELECT emby_user_id, emby_user_name, enabled, expires_at, never_expires \
             FROM emby_user_accounts \
             WHERE emby_user_name = ? COLLATE NOCASE \
             LIMIT 1",
        )
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    }

    let (mut resolved_uid, mut resolved_name, enabled, expires_at, never_expires) =
        match account_row {
            Some(row) => row,
            None => (key.to_owned(), String::new(), 1, None, 0),
        };

    // 2. Check disabled/ban state:
    //    - In Lux embedded mode (`host_users().is_some()`), Lux `users` is the sole source of
    //      truth (`is_disabled`, `disabled_reason`, `disabled_message`).
    //    - In standalone mode, fall back to local `emby_user_ban_states` + `emby_user_accounts.enabled`.
    if let Some(host) = state.host_users() {
        let host_user = match host.get_user(&resolved_uid).await {
            Ok(Some(u)) => Some(u),
            Ok(None) => host.find_user_by_name(key).await.ok().flatten(),
            Err(_) => None,
        };
        if let Some(host_user) = host_user {
            resolved_uid = host_user.id;
            if resolved_name.trim().is_empty() {
                resolved_name = host_user.username;
            }
            if host_user.is_disabled {
                let reason = host_user.disabled_reason.trim();
                let message = host_user.disabled_message.trim();
                let detail = if !message.is_empty() {
                    message.to_owned()
                } else if !reason.is_empty() {
                    reason.to_owned()
                } else {
                    "account disabled".to_owned()
                };
                if reason.eq_ignore_ascii_case("expired_grace")
                    || reason.to_ascii_lowercase().contains("expired")
                {
                    return (
                        EmbyUserAccessStatus::Expired {
                            user_id: resolved_uid,
                            user_name: resolved_name,
                            reason: detail,
                        },
                        Vec::new(),
                    );
                }
                return (
                    EmbyUserAccessStatus::Banned {
                        user_id: resolved_uid,
                        user_name: resolved_name,
                        reason: detail,
                    },
                    Vec::new(),
                );
            }
        }
    } else {
        // Standalone mode: check active ban state by PK first, then indexed `COLLATE NOCASE` fallback.
        let mut ban_row: Option<(String, String)> = sqlx::query_as(
            "SELECT reason, message FROM emby_user_ban_states \
             WHERE emby_user_id = ? AND active = 1 \
             LIMIT 1",
        )
        .bind(&resolved_uid)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();

        if ban_row.is_none() && !resolved_name.is_empty() {
            ban_row = sqlx::query_as(
                "SELECT reason, message FROM emby_user_ban_states \
                 WHERE emby_user_name = ? COLLATE NOCASE AND active = 1 \
                 LIMIT 1",
            )
            .bind(&resolved_name)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
        }

        if let Some((reason, message)) = ban_row {
            let detail = if !message.trim().is_empty() {
                message
            } else if !reason.trim().is_empty() {
                reason.clone()
            } else {
                "account banned".to_owned()
            };
            if reason.eq_ignore_ascii_case("expired_grace")
                || reason.to_ascii_lowercase().contains("expired")
            {
                return (
                    EmbyUserAccessStatus::Expired {
                        user_id: resolved_uid,
                        user_name: resolved_name,
                        reason: detail,
                    },
                    Vec::new(),
                );
            }
            return (
                EmbyUserAccessStatus::Banned {
                    user_id: resolved_uid,
                    user_name: resolved_name,
                    reason: detail,
                },
                Vec::new(),
            );
        }

        // Standalone mode: check disabled account flag
        if enabled == 0 {
            return (
                EmbyUserAccessStatus::Banned {
                    user_id: resolved_uid,
                    user_name: resolved_name,
                    reason: "account disabled".to_owned(),
                },
                Vec::new(),
            );
        }
    }

    // 4. Check expiry date (`never_expires == 0` and local expiry date < today, Go parity)
    if is_emby_account_expired(
        expires_at.as_deref(),
        never_expires != 0,
        chrono::Local::now(),
    ) {
        let exp_str = expires_at.as_deref().unwrap_or("");
        return (
            EmbyUserAccessStatus::Expired {
                user_id: resolved_uid,
                user_name: resolved_name,
                reason: format!("account expired at {exp_str}"),
            },
            Vec::new(),
        );
    }

    // 5. Fetch ALL group memberships in one query for V2 4-tier routing (avoiding 3x duplicate queries).
    let group_ids: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM emby_user_group_members WHERE user_id = ? ORDER BY id ASC",
    )
    .bind(&resolved_uid)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let group_id = group_ids.first().cloned().unwrap_or_default();

    (
        EmbyUserAccessStatus::Allowed {
            user_id: resolved_uid,
            user_name: resolved_name,
            group_id,
        },
        group_ids,
    )
}

/// Check local SQLite `emby_user_accounts`, `emby_user_ban_states`, and `emby_user_group_members`
/// to determine whether an Emby user is allowed to play, expired, or banned.
pub async fn check_emby_user_playback_access(
    state: &AppState,
    user_id_or_name: &str,
) -> EmbyUserAccessStatus {
    check_emby_user_playback_access_with_groups(state, user_id_or_name)
        .await
        .0
}

/// Determine whether an Emby user account has expired:
/// an account expiring today (local calendar date) remains valid for the entire day; it is only
/// expired once `expiry_local_date < today_local_date`.
pub fn is_emby_account_expired(
    expires_at: Option<&str>,
    never_expires: bool,
    now_local: chrono::DateTime<chrono::Local>,
) -> bool {
    hexgate_db::is_emby_account_expired(expires_at, never_expires, now_local)
}

fn is_safe_emby_user_id(uid: &str) -> bool {
    let trimmed = uid.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("me")
        && !trimmed.contains("..")
        && !trimmed.contains(['/', '\\', '?', '#', ' ', '\t', '\r', '\n'])
}

/// Verify an Emby/Jellyfin token against an upstream Emby server with a bounded 60s/15s cache.
/// Returns `Some(resolved_user_id)` if valid (where `resolved_user_id` may be empty if unknown),
/// or `None` if invalid/unreachable.
pub async fn verify_emby_token_for_upstream(
    state: &AppState,
    emby_url: &str,
    emby_api_key: &str,
    token: &str,
    candidate_uid: Option<&str>,
    device_id: Option<&str>,
) -> Option<String> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let admin_key = emby_api_key.trim();
    if !admin_key.is_empty() && constant_time_eq(token.as_bytes(), admin_key.as_bytes()) {
        return Some(candidate_uid.unwrap_or("").trim().to_owned());
    }

    let base = emby_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }

    let cache_key = {
        let mut h = Sha256::new();
        h.update(base.as_bytes());
        h.update([0u8]);
        h.update(token.as_bytes());
        hex::encode(h.finalize())
    };

    let now = Instant::now();
    // D6-P1-1: Copy out cached scalar fields and immediately release the DashMap shard read lock
    // BEFORE performing any upstream HTTP `.await` or `insert()` writeback (prevents same-shard
    // read->write deadlock under concurrent token verification).
    let cached = state
        .emby_token_cache
        .get(&cache_key)
        .map(|entry| (entry.valid, entry.user_id.clone(), entry.expires_at));
    let mut previous_uid: Option<String> = None;
    if let Some((cached_valid, cached_user_id, cached_expires_at)) = cached {
        if now < cached_expires_at {
            if cached_valid {
                // If cached token had no resolved UID yet and caller supplied a safe candidate UID,
                // verify candidate UID against upstream `/Users/{id}` (never blindly trust claimed UID).
                if cached_user_id.is_empty()
                    && let Some(cand) = candidate_uid.filter(|u| is_safe_emby_user_id(u))
                {
                    let suffix = format!("/Users/{}", urlencoding::encode(cand.trim()));
                    match get_emby_endpoint_with_jellyfin_fallback(
                        &state.proxy_http,
                        base,
                        &suffix,
                        token,
                    )
                    .await
                    {
                        Ok(resp) if resp.status() == StatusCode::OK => {
                            if let Ok(v) = resp.json::<Value>().await
                                && let Some(id) = v.get("Id").and_then(Value::as_str).map(str::trim)
                                && !id.is_empty()
                            {
                                let verified = id.to_owned();
                                let write_now = Instant::now();
                                insert_emby_token_cache_with_limits(
                                    &state.emby_token_cache,
                                    cache_key,
                                    EmbyTokenCacheEntry {
                                        valid: true,
                                        user_id: verified.clone(),
                                        expires_at: write_now + EMBY_TOKEN_VALID_CACHE_TTL,
                                    },
                                    write_now,
                                    MAX_EMBY_TOKEN_CACHE_ENTRIES,
                                );
                                return Some(verified);
                            }
                        }
                        Ok(resp) if resp.status() == StatusCode::UNAUTHORIZED => {
                            let write_now = Instant::now();
                            insert_emby_token_cache_with_limits(
                                &state.emby_token_cache,
                                cache_key,
                                EmbyTokenCacheEntry {
                                    valid: false,
                                    user_id: String::new(),
                                    expires_at: write_now + EMBY_TOKEN_INVALID_CACHE_TTL,
                                },
                                write_now,
                                MAX_EMBY_TOKEN_CACHE_ENTRIES,
                            );
                            return None;
                        }
                        _ => {}
                    }
                }
                return Some(cached_user_id);
            }
            return None;
        }
        // D1-P1-1: Preserve previously verified UserId when a cached valid entry expires so
        // re-probing can verify via `/Users/{previous_uid}` even if the request omits UserId.
        if cached_valid && !cached_user_id.is_empty() {
            previous_uid = Some(cached_user_id);
        }
    }

    let effective_candidate = candidate_uid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(previous_uid.as_deref());

    let (valid, resolved_uid, cacheable) = probe_emby_token_upstream(
        &state.proxy_http,
        base,
        token,
        effective_candidate,
        device_id,
    )
    .await;

    if cacheable {
        let write_now = Instant::now();
        let ttl = if valid {
            EMBY_TOKEN_VALID_CACHE_TTL
        } else {
            EMBY_TOKEN_INVALID_CACHE_TTL
        };
        insert_emby_token_cache_with_limits(
            &state.emby_token_cache,
            cache_key,
            EmbyTokenCacheEntry {
                valid,
                user_id: resolved_uid.clone(),
                expires_at: write_now + ttl,
            },
            write_now,
            MAX_EMBY_TOKEN_CACHE_ENTRIES,
        );
    }

    valid.then_some(resolved_uid)
}

/// Insert into `emby_token_cache` with TTL pruning and a hard capacity cap (D6-P2-1):
/// 1. First prune expired entries (`now < v.expires_at`).
/// 2. If still at/above `max_entries`, evict the earliest-expiring entries (ascending `expires_at`)
///    until length is strictly below `max_entries` before inserting the new entry.
fn insert_emby_token_cache_with_limits(
    cache: &dashmap::DashMap<String, EmbyTokenCacheEntry>,
    key: String,
    entry: EmbyTokenCacheEntry,
    now: Instant,
    max_entries: usize,
) {
    if cache.len() >= max_entries {
        cache.retain(|_, v| now < v.expires_at);
    }
    if max_entries > 0 {
        let target_len = if cache.contains_key(&key) {
            max_entries
        } else {
            max_entries.saturating_sub(1)
        };
        if cache.len() > target_len {
            let mut entries: Vec<(String, Instant)> = cache
                .iter()
                .filter(|e| e.key() != &key)
                .map(|e| (e.key().clone(), e.value().expires_at))
                .collect();
            entries.sort_by_key(|(_, expires_at)| *expires_at);
            let to_evict = cache.len().saturating_sub(target_len);
            for (old_key, _) in entries.into_iter().take(to_evict) {
                cache.remove(&old_key);
            }
        }
    }
    cache.insert(key, entry);
}

/// Send an Emby/Jellyfin GET request to `/emby{suffix}`, automatically falling back to
/// `{suffix}` without the `/emby` prefix on HTTP 404 (P1-04: Jellyfin 10.9+ compatibility).
async fn get_emby_endpoint_with_jellyfin_fallback(
    http: &reqwest::Client,
    emby_url: &str,
    suffix: &str,
    token: &str,
) -> std::result::Result<reqwest::Response, reqwest::Error> {
    let base = emby_url.trim_end_matches('/');
    let has_emby_suffix =
        base.len() >= 5 && base.as_bytes()[base.len() - 5..].eq_ignore_ascii_case(b"/emby");
    let primary_url = if has_emby_suffix {
        format!("{base}{suffix}")
    } else {
        format!("{base}/emby{suffix}")
    };
    let resp = http
        .get(&primary_url)
        .header("X-Emby-Token", token)
        .timeout(Duration::from_secs(5))
        .send()
        .await?;
    if resp.status() == StatusCode::NOT_FOUND && !has_emby_suffix {
        let fallback_url = format!("{base}{suffix}");
        return http
            .get(&fallback_url)
            .header("X-Emby-Token", token)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }
    Ok(resp)
}

async fn probe_emby_token_upstream(
    http: &reqwest::Client,
    emby_url: &str,
    token: &str,
    candidate_uid: Option<&str>,
    device_id: Option<&str>,
) -> (bool, String, bool) {
    // 1. Verify token + candidate UserId together via GET /emby/Users/{id} (with /Users/{id} 404 fallback)
    if let Some(uid) = candidate_uid.filter(|u| is_safe_emby_user_id(u)) {
        let suffix = format!("/Users/{}", urlencoding::encode(uid.trim()));
        match get_emby_endpoint_with_jellyfin_fallback(http, emby_url, &suffix, token).await {
            Ok(resp) if resp.status() == StatusCode::OK => {
                if let Ok(v) = resp.json::<Value>().await
                    && let Some(id) = v.get("Id").and_then(Value::as_str).map(str::trim)
                    && !id.is_empty()
                {
                    return (true, id.to_owned(), true);
                }
            }
            Ok(resp) if resp.status() == StatusCode::UNAUTHORIZED => {
                return (false, String::new(), true);
            }
            Err(_) => return (false, String::new(), false),
            _ => {}
        }
    }

    // 2. Verify token via GET /emby/Sessions (with /Sessions 404 fallback) and extract UserId by DeviceId or sole session
    match get_emby_endpoint_with_jellyfin_fallback(http, emby_url, "/Sessions", token).await {
        Ok(resp) if resp.status() == StatusCode::OK => {
            if let Ok(sessions) = resp.json::<Vec<Value>>().await {
                let target_dev = device_id.unwrap_or("").trim();
                let mut matched_uid = String::new();
                if !target_dev.is_empty() {
                    for s in &sessions {
                        let dev = s
                            .get("DeviceId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !dev.eq_ignore_ascii_case(target_dev) {
                            continue;
                        }
                        let uid = s.get("UserId").and_then(Value::as_str).unwrap_or("").trim();
                        if uid.is_empty() {
                            continue;
                        }
                        if matched_uid.is_empty() {
                            matched_uid = uid.to_owned();
                        } else if matched_uid != uid {
                            matched_uid.clear();
                            break;
                        }
                    }
                }
                if matched_uid.is_empty() {
                    let mut sole = String::new();
                    for s in &sessions {
                        let uid = s.get("UserId").and_then(Value::as_str).unwrap_or("").trim();
                        if uid.is_empty() {
                            continue;
                        }
                        if sole.is_empty() {
                            sole = uid.to_owned();
                        } else if sole != uid {
                            sole.clear();
                            break;
                        }
                    }
                    matched_uid = sole;
                }
                return (true, matched_uid, true);
            }
        }
        Ok(resp) if resp.status() == StatusCode::UNAUTHORIZED => {
            return (false, String::new(), true);
        }
        Err(_) => return (false, String::new(), false),
        _ => {}
    }

    // 3. Emby 4.8+ / Jellyfin fallback: GET /emby/System/Endpoint (with /System/Endpoint 404 fallback)
    match get_emby_endpoint_with_jellyfin_fallback(http, emby_url, "/System/Endpoint", token).await
    {
        Ok(resp) if resp.status() == StatusCode::OK => {
            if let Ok(v) = resp.json::<Value>().await
                && (v.get("IsLocal").is_some() || v.get("IsInNetwork").is_some())
            {
                return (true, String::new(), true);
            }
        }
        Ok(resp)
            if resp.status() == StatusCode::UNAUTHORIZED
                || resp.status() == StatusCode::FORBIDDEN =>
        {
            return (false, String::new(), true);
        }
        Err(_) => return (false, String::new(), false),
        _ => {}
    }

    // 4. Jellyfin fallback: GET /emby/Users/Me (with /Users/Me 404 fallback)
    match get_emby_endpoint_with_jellyfin_fallback(http, emby_url, "/Users/Me", token).await {
        Ok(resp) if resp.status() == StatusCode::OK => {
            if let Ok(v) = resp.json::<Value>().await
                && let Some(id) = v.get("Id").and_then(Value::as_str).map(str::trim)
                && !id.is_empty()
            {
                return (true, id.to_owned(), true);
            }
        }
        Ok(resp)
            if resp.status() == StatusCode::UNAUTHORIZED
                || resp.status() == StatusCode::FORBIDDEN =>
        {
            return (false, String::new(), true);
        }
        _ => {}
    }

    (false, String::new(), false)
}

fn is_private_non_loopback_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_link_local() {
                return false;
            }
            let octets = v4.octets();
            // RFC1918 (10/8, 172.16/12, 192.168/16) or CGNAT (100.64/10)
            v4.is_private() || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            // Unique Local Address fc00::/7
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

const LOCAL_NETWORK_TOPOLOGY_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
struct LocalNetworkTopology {
    in_container: bool,
    local_addrs: Vec<IpAddr>,
    local_prefixes: Vec<IpPrefix>,
    container_bridges: Vec<IpPrefix>,
    default_gateways: Vec<IpAddr>,
}

fn is_container_bridge_interface_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    ["docker", "br-", "podman", "cni", "nerdctl", "lxcbr"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn prefix_from_addr_and_mask(addr: IpAddr, mask: IpAddr) -> Option<IpPrefix> {
    match (addr.to_canonical(), mask.to_canonical()) {
        (IpAddr::V4(ip), IpAddr::V4(m)) => {
            let bits = u32::from(m);
            let ones = bits.leading_ones() as u8;
            let expected = if ones == 0 {
                0u32
            } else {
                !0u32 << (32 - ones)
            };
            if bits != expected {
                return None;
            }
            IpPrefix::parse(&format!("{ip}/{ones}")).ok()
        }
        (IpAddr::V6(ip), IpAddr::V6(m)) => {
            let bits = u128::from(m);
            let ones = bits.leading_ones() as u8;
            let expected = if ones == 0 {
                0u128
            } else {
                !0u128 << (128 - ones)
            };
            if bits != expected {
                return None;
            }
            IpPrefix::parse(&format!("{ip}/{ones}")).ok()
        }
        _ => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn enumerate_up_interface_addrs() -> Vec<(String, IpAddr, Option<IpPrefix>)> {
    use std::ffi::{CStr, c_char, c_int, c_void};

    #[cfg(target_os = "linux")]
    mod sys {
        pub const AF_INET: u16 = 2;
        pub const AF_INET6: u16 = 10;
        pub const IFF_UP: u32 = 0x1;

        #[repr(C)]
        pub struct SockAddr {
            pub sa_family: u16,
            pub sa_data: [u8; 14],
        }

        #[repr(C)]
        pub struct SockAddrIn {
            pub sin_family: u16,
            pub sin_port: u16,
            pub sin_addr: [u8; 4],
            pub sin_zero: [u8; 8],
        }

        #[repr(C)]
        pub struct SockAddrIn6 {
            pub sin6_family: u16,
            pub sin6_port: u16,
            pub sin6_flowinfo: u32,
            pub sin6_addr: [u8; 16],
            pub sin6_scope_id: u32,
        }
    }

    #[cfg(target_os = "macos")]
    mod sys {
        pub const AF_INET: u8 = 2;
        pub const AF_INET6: u8 = 30;
        pub const IFF_UP: u32 = 0x1;

        #[repr(C)]
        pub struct SockAddr {
            pub sa_len: u8,
            pub sa_family: u8,
            pub sa_data: [u8; 14],
        }

        #[repr(C)]
        pub struct SockAddrIn {
            pub sin_len: u8,
            pub sin_family: u8,
            pub sin_port: u16,
            pub sin_addr: [u8; 4],
            pub sin_zero: [u8; 8],
        }

        #[repr(C)]
        pub struct SockAddrIn6 {
            pub sin6_len: u8,
            pub sin6_family: u8,
            pub sin6_port: u16,
            pub sin6_flowinfo: u32,
            pub sin6_addr: [u8; 16],
            pub sin6_scope_id: u32,
        }
    }

    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *const c_char,
        ifa_flags: u32,
        ifa_addr: *const sys::SockAddr,
        ifa_netmask: *const sys::SockAddr,
        ifa_ifu: *const c_void,
        ifa_data: *const c_void,
    }

    unsafe extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }

    #[cfg(target_os = "linux")]
    unsafe fn decode_sockaddr(
        ptr: *const sys::SockAddr,
        expected_family: Option<u16>,
    ) -> Option<IpAddr> {
        if ptr.is_null() {
            return None;
        }
        let sa = unsafe { std::ptr::read_unaligned(ptr) };
        let family = if sa.sa_family == 0 {
            expected_family.unwrap_or(0)
        } else {
            sa.sa_family
        };
        match family {
            sys::AF_INET => {
                let sin = unsafe { std::ptr::read_unaligned(ptr.cast::<sys::SockAddrIn>()) };
                Some(IpAddr::V4(Ipv4Addr::from(sin.sin_addr)))
            }
            sys::AF_INET6 => {
                let sin6 = unsafe { std::ptr::read_unaligned(ptr.cast::<sys::SockAddrIn6>()) };
                Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr)).to_canonical())
            }
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    unsafe fn decode_sockaddr(
        ptr: *const sys::SockAddr,
        expected_family: Option<u8>,
    ) -> Option<IpAddr> {
        if ptr.is_null() {
            return None;
        }
        let len_and_fam = unsafe { std::ptr::read_unaligned(ptr.cast::<[u8; 2]>()) };
        let sa_len = len_and_fam[0] as usize;
        let family = if len_and_fam[1] == 0 {
            expected_family.unwrap_or(0)
        } else {
            len_and_fam[1]
        };
        match family {
            sys::AF_INET => {
                // BSD/macOS netmasks can be compact (sa_len < 16); zero-pad trailing bytes safely.
                let mut buf = [0u8; std::mem::size_of::<sys::SockAddrIn>()];
                let copy_len = if sa_len == 0 {
                    buf.len()
                } else {
                    sa_len.min(buf.len())
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), buf.as_mut_ptr(), copy_len);
                }
                let octets = [buf[4], buf[5], buf[6], buf[7]];
                Some(IpAddr::V4(Ipv4Addr::from(octets)))
            }
            sys::AF_INET6 => {
                let mut buf = [0u8; std::mem::size_of::<sys::SockAddrIn6>()];
                let copy_len = if sa_len == 0 {
                    buf.len()
                } else {
                    sa_len.min(buf.len())
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), buf.as_mut_ptr(), copy_len);
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[8..24]);
                Some(IpAddr::V6(Ipv6Addr::from(octets)).to_canonical())
            }
            _ => None,
        }
    }

    let mut out = Vec::new();
    let mut head: *mut IfAddrs = std::ptr::null_mut();
    if unsafe { getifaddrs(&mut head) } != 0 || head.is_null() {
        return out;
    }

    let mut cur = head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if (ifa.ifa_flags & sys::IFF_UP) != 0 && !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null()
        {
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            if let Some(addr) = unsafe { decode_sockaddr(ifa.ifa_addr, None) } {
                let expected_fam = match addr {
                    IpAddr::V4(_) => Some(sys::AF_INET),
                    IpAddr::V6(_) => Some(sys::AF_INET6),
                };
                let prefix = unsafe { decode_sockaddr(ifa.ifa_netmask, expected_fam) }
                    .and_then(|mask| prefix_from_addr_and_mask(addr, mask));
                out.push((name, addr, prefix));
            }
        }
        cur = ifa.ifa_next;
    }

    unsafe { freeifaddrs(head) };
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn enumerate_up_interface_addrs() -> Vec<(String, IpAddr, Option<IpPrefix>)> {
    Vec::new()
}

fn probe_local_network_topology() -> LocalNetworkTopology {
    let mut topo = LocalNetworkTopology {
        in_container: is_running_in_container(),
        ..Default::default()
    };
    for (name, raw_addr, maybe_prefix) in enumerate_up_interface_addrs() {
        let addr = raw_addr.to_canonical();
        if !topo.local_addrs.contains(&addr) {
            topo.local_addrs.push(addr);
        }
        let is_bridge = is_container_bridge_interface_name(&name);
        if let Some(pfx) = maybe_prefix {
            if !topo.local_prefixes.contains(&pfx) {
                topo.local_prefixes.push(pfx);
            }
            if is_bridge
                && is_private_non_loopback_ip(addr)
                && !topo.container_bridges.contains(&pfx)
            {
                topo.container_bridges.push(pfx);
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/proc/net/route") {
        topo.default_gateways = parse_proc_net_route_default_gateways(&raw);
    }
    topo
}

fn get_local_network_topology() -> LocalNetworkTopology {
    static CACHE: OnceLock<Mutex<Option<(LocalNetworkTopology, Instant)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let now = Instant::now();
    {
        let guard = cache.lock();
        if let Some((ref snap, until)) = *guard
            && now < until
        {
            return snap.clone();
        }
    }
    let fresh = probe_local_network_topology();
    let mut guard = cache.lock();
    *guard = Some((fresh.clone(), now + LOCAL_NETWORK_TOPOLOGY_CACHE_TTL));
    fresh
}

fn is_running_in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
}

fn parse_proc_net_route_default_gateways(raw: &str) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 || fields[1] != "00000000" {
            continue;
        }
        let Ok(flags) = u64::from_str_radix(fields[3], 16) else {
            continue;
        };
        if (flags & 0x3) != 0x3 {
            continue;
        }
        let Ok(gw_val) = u32::from_str_radix(fields[2], 16) else {
            continue;
        };
        if gw_val == 0 {
            continue;
        }
        let b = gw_val.to_ne_bytes();
        let addr = IpAddr::V4(Ipv4Addr::from(b));
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

/// Match Go `isDirectContainerBridgeHairpin` (`plugins/redir302_auth.go:223-253`):
/// - Scenario 1: Hexgate runs in a container bridge network (e.g., Docker default/compose bridge),
///   host Emby/Lux hits hostIP:2083 via hairpin NAT so peer IP becomes the container default gateway.
///   Guard: peer IP must be both a default gateway AND inside `topo.local_prefixes`, and `emby.url`
///   must resolve to a private non-loopback IP OUTSIDE `topo.local_prefixes` — strictly rejecting
///   `network_mode: host` and `macvlan` where a LAN router gateway shares `local_prefixes` with Emby!
/// - Scenario 2: Hexgate runs on host network while Emby/Lux runs in a same-host container bridge
///   (`docker*`, `br-*`, `podman*`, `cni*`, `nerdctl*`, `lxcbr*`).
///   Guard: peer IP MUST fall within a real local container bridge interface subnet (`container_bridges`),
///   and `emby.url` must point to loopback or a local interface IP (`local_addrs`) — NEVER trusting
///   arbitrary RFC1918/ULA LAN clients!
fn is_direct_container_bridge_hairpin(
    remote_ip: IpAddr,
    resolved_emby_ips: &[IpAddr],
    topo: &LocalNetworkTopology,
    allow_bridge_subnet_trust: bool,
) -> bool {
    let remote = remote_ip.to_canonical();
    if !is_private_non_loopback_ip(remote) || resolved_emby_ips.is_empty() {
        return false;
    }

    // Scenario 1: Container bridge gateway hairpin NAT (excludes network_mode: host & macvlan!)
    if topo.in_container
        && topo
            .default_gateways
            .iter()
            .any(|gw| gw.to_canonical() == remote)
        && topo.local_prefixes.iter().any(|pfx| pfx.contains(remote))
    {
        for srv in resolved_emby_ips {
            let srv_c = srv.to_canonical();
            if is_private_non_loopback_ip(srv_c)
                && !topo.local_prefixes.iter().any(|pfx| pfx.contains(srv_c))
            {
                return true;
            }
        }
    }

    // Scenario 2: Host-network Hexgate receiving traffic from a same-host container bridge subnet.
    // Disabled when embedded inside Lux (Lux security policy forbids blanket bridge subnet trust).
    if allow_bridge_subnet_trust
        && topo
            .container_bridges
            .iter()
            .any(|pfx| pfx.contains(remote))
    {
        for srv in resolved_emby_ips {
            let srv_c = srv.to_canonical();
            if srv_c.is_loopback() || topo.local_addrs.iter().any(|a| a.to_canonical() == srv_c) {
                return true;
            }
        }
    }

    false
}

fn is_direct_emby_server_ip_match_with_policy(
    peer_ip: IpAddr,
    resolved_emby_ips: &[IpAddr],
    topo: &LocalNetworkTopology,
    allow_bridge_subnet_trust: bool,
) -> bool {
    let canonical = peer_ip.to_canonical();
    if canonical.is_loopback() {
        return true;
    }
    if resolved_emby_ips
        .iter()
        .any(|srv| srv.to_canonical() == canonical)
    {
        return true;
    }
    is_direct_container_bridge_hairpin(
        canonical,
        resolved_emby_ips,
        topo,
        allow_bridge_subnet_trust,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn is_direct_emby_server_ip_match(
    peer_ip: IpAddr,
    resolved_emby_ips: &[IpAddr],
    topo: &LocalNetworkTopology,
) -> bool {
    is_direct_emby_server_ip_match_with_policy(peer_ip, resolved_emby_ips, topo, true)
}

/// Match Go `isDirectEmbyServerRequest` (P0 #3 / P1-01): returns `true` when the request has NO
/// `X-Forwarded-For` and NO `X-Real-Ip` headers AND the TCP peer IP is loopback, matches a
/// 60-second cached DNS resolution of a configured Emby server host, or matches verified Docker
/// container bridge hairpin topology (never blindly trusting LAN private IPs or host-mode routers).
pub async fn is_direct_emby_server_request(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> bool {
    if headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
        || headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().is_empty())
    {
        return false;
    }
    let Some(peer) = peer_addr else {
        return false;
    };
    let canonical = peer.ip().to_canonical();
    if canonical.is_loopback() {
        return true;
    }

    let urls: Vec<String> = {
        let cfg = state.config.read();
        let mut list = Vec::with_capacity(1 + cfg.emby.additional_servers.len());
        if !cfg.emby.url.trim().is_empty() {
            list.push(cfg.emby.url.trim().to_owned());
        }
        for srv in &cfg.emby.additional_servers {
            if srv.enabled && !srv.url.trim().is_empty() {
                list.push(srv.url.trim().to_owned());
            }
        }
        list
    };
    if urls.is_empty() {
        return false;
    }

    let mut resolved_ips: Vec<IpAddr> = Vec::new();
    let now = Instant::now();

    for raw_url in urls {
        let Ok(parsed) = Url::parse(&raw_url) else {
            continue;
        };
        let Some(host) = parsed.host_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let host_clean = host.trim_matches(['[', ']']);
        if let Ok(ip) = host_clean.parse::<IpAddr>() {
            let c = ip.to_canonical();
            if !resolved_ips.contains(&c) {
                resolved_ips.push(c);
            }
            continue;
        }
        if let Some(cached) = state.emby_host_dns_cache.get(host_clean)
            && now < cached.value().1
        {
            for &ip in &cached.value().0 {
                if !resolved_ips.contains(&ip) {
                    resolved_ips.push(ip);
                }
            }
            continue;
        }
        let lookup = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::lookup_host((host_clean, 80)),
        )
        .await;
        let (mut addrs, ttl) = match lookup {
            Ok(Ok(iter)) => {
                let mut list = Vec::new();
                for sa in iter {
                    let c = sa.ip().to_canonical();
                    if !list.contains(&c) {
                        list.push(c);
                    }
                }
                (list, EMBY_HOST_DNS_CACHE_TTL)
            }
            _ => (Vec::new(), EMBY_HOST_DNS_ERROR_TTL),
        };
        if addrs.is_empty() && host_clean.eq_ignore_ascii_case("localhost") {
            addrs.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
        if state.emby_host_dns_cache.len() >= 256 {
            state.emby_host_dns_cache.retain(|_, (_, exp)| now < *exp);
        }
        for &ip in &addrs {
            if !resolved_ips.contains(&ip) {
                resolved_ips.push(ip);
            }
        }
        state
            .emby_host_dns_cache
            .insert(host_clean.to_owned(), (addrs, now + ttl));
    }

    let topo = get_local_network_topology();
    is_direct_emby_server_ip_match_with_policy(
        canonical,
        &resolved_ips,
        &topo,
        !state.is_embedded_in_lux(),
    )
}

fn is_playback_auth_compat_open(cfg: &HexgateConfig) -> bool {
    if let Ok(env_val) = std::env::var("HEXGATE_PLAYBACK_AUTH") {
        let low = env_val.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "off" | "false" | "0" | "open" | "disabled") {
            return true;
        }
    }
    for map in [&cfg.server.extra, &cfg.system.extra] {
        if let Some(val) = map.get("playback_auth_mode").and_then(|v| v.as_str())
            && matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "off" | "open" | "compat" | "disabled"
            )
        {
            return true;
        }
        if let Some(false) = map.get("playback_auth_enabled").and_then(|v| v.as_bool()) {
            return true;
        }
    }
    false
}

/// Authenticate a 302 playback / resolve / HLS request and enforce local Emby user expiry & ban checks.
///
/// Accepted credentials (when strict playback auth is enabled — the default):
/// 1. Valid HMAC-SHA256 `sig` + `exp` query parameters (`sign_playback_url`)
/// 2. Direct Emby server request (`is_direct_emby_server_request`: loopback / Emby host DNS / Docker hairpin, no XFF/X-Real-Ip)
/// 3. Valid Admin or Emby User Portal JWT (`Authorization: Bearer ...` or `?token=...`)
/// 4. Valid Emby `api_key` / `X-Emby-Token` / `X-MediaBrowser-Token` (matching configured Emby API key
///    or verified against upstream Emby), or configured `system.webhook_api_key`
pub async fn verify_playback_auth(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    peer_addr: Option<SocketAddr>,
    storage: &str,
    pick_code: &str,
    path: &str,
) -> Result<PlaybackAuthIdentity, PlaybackAuthRejection> {
    let query = uri.query();
    let claimed_uid = extract_emby_user_id(headers, query).unwrap_or_default();
    let hmac_uid = extract_query_param_ci(query, &["uid"]).unwrap_or_default();
    let device_id = extract_emby_device_id(headers, query);

    let mut authed_method: Option<&'static str> = None;
    let mut verified_uid = String::new();
    let mut normalized_path: Option<String> = None;
    let mut is_admin_bypass = false;
    let mut hmac_failed = false;

    // 1. HMAC `sig` + `exp` (P1-01: verify strictly against pure query `uid` matching signer,
    //    and on mismatch/expiry do NOT short-circuit 403 — fall through to Direct Emby / JWT / Emby Token!)
    let sig_param = extract_query_param_ci(query, &["sig"]);
    let exp_param = extract_query_param_ci(query, &["exp"]);
    if let (Some(sig), Some(exp_raw)) = (sig_param.as_deref(), exp_param.as_deref()) {
        if let Some(norm) = verify_playback_hmac(
            &state.strm_sign_secret_bytes(),
            storage,
            pick_code,
            path,
            &hmac_uid,
            exp_raw,
            sig,
        ) {
            authed_method = Some("hmac");
            verified_uid = hmac_uid;
            normalized_path = Some(norm);
        } else {
            hmac_failed = true;
        }
    }

    // 2. Direct Emby server request (P0 #3: allows Emby ffprobe/media-info probing on `.strm` URLs)
    if authed_method.is_none() && is_direct_emby_server_request(state, headers, peer_addr).await {
        authed_method = Some("direct_emby_server");
        verified_uid.clear();
    }

    // 3. Bearer JWT (Admin or Emby User Portal)
    if authed_method.is_none() {
        let jwt_candidate =
            extract_bearer_header(headers).or_else(|| extract_query_param_ci(query, &["token"]));
        if let Some(tok) = jwt_candidate
            && let Ok(claims) = decode_token(&state.jwt_secret(), &tok)
        {
            if claims.role == "admin" {
                authed_method = Some("admin_jwt");
                verified_uid = claimed_uid.clone();
                is_admin_bypass = claimed_uid.is_empty();
            } else if claims.role == "user" && !claims.emby_user_id.trim().is_empty() {
                authed_method = Some("user_jwt");
                verified_uid = claims.emby_user_id.clone();
            }
        }
    }

    // 4. Emby API key / Token or unified Lux admin API token (standalone falls back to webhook_api_key)
    if authed_method.is_none()
        && let Some(tok) = extract_emby_token(headers, query)
    {
        if let Some(host_tokens) = state.host_api_tokens()
            && host_tokens
                .verify_token(Some(&tok), hexgate_core::HostApiTokenScope::Admin)
                .await
                == hexgate_core::HostApiTokenCheck::Authorized
        {
            authed_method = Some("lux_admin_api_key");
            verified_uid = claimed_uid.clone();
        }

        if authed_method.is_none() {
            let (primary_url, primary_key, additional, webhook_key) = {
                let cfg = state.config.read();
                let add: Vec<(String, String)> = cfg
                    .emby
                    .additional_servers
                    .iter()
                    .filter(|s| s.enabled)
                    .map(|s| (s.url.clone(), s.api_key.clone()))
                    .collect();
                (
                    cfg.emby.url.clone(),
                    cfg.emby.api_key.clone(),
                    add,
                    cfg.system.webhook_api_key.clone(),
                )
            };

            let matches_emby_api_key = (!primary_key.trim().is_empty()
                && constant_time_eq(tok.as_bytes(), primary_key.trim().as_bytes()))
                || additional.iter().any(|(_, k)| {
                    !k.trim().is_empty() && constant_time_eq(tok.as_bytes(), k.trim().as_bytes())
                });

            if matches_emby_api_key {
                authed_method = Some("emby_api_key");
                verified_uid = claimed_uid.clone();
            } else if state.host_api_tokens().is_none()
                && !webhook_key.trim().is_empty()
                && constant_time_eq(tok.as_bytes(), webhook_key.trim().as_bytes())
            {
                authed_method = Some("webhook_api_key");
                verified_uid = claimed_uid.clone();
            } else if !primary_url.trim().is_empty()
                && let Some(uid) = verify_emby_token_for_upstream(
                    state,
                    &primary_url,
                    &primary_key,
                    &tok,
                    (!claimed_uid.is_empty()).then_some(claimed_uid.as_str()),
                    device_id.as_deref(),
                )
                .await
            {
                // P0 #7: NEVER fall back to unverified `claimed_uid` when upstream returned empty uid!
                authed_method = Some("emby_token");
                verified_uid = uid;
            } else {
                for (extra_url, extra_key) in &additional {
                    if !extra_url.trim().is_empty()
                        && let Some(uid) = verify_emby_token_for_upstream(
                            state,
                            extra_url,
                            extra_key,
                            &tok,
                            (!claimed_uid.is_empty()).then_some(claimed_uid.as_str()),
                            device_id.as_deref(),
                        )
                        .await
                    {
                        authed_method = Some("emby_token");
                        verified_uid = uid;
                        break;
                    }
                }
            }
        }
    }

    // 5. Optional explicit compatibility open mode (default: strict auth enforced!)
    if authed_method.is_none() {
        let compat_open = {
            let cfg = state.config.read();
            is_playback_auth_compat_open(&cfg)
        };
        if compat_open {
            authed_method = Some("compat_open");
            verified_uid = claimed_uid.clone();
        } else if hmac_failed {
            return Err(PlaybackAuthRejection::Forbidden(
                "invalid or expired playback signature".into(),
            ));
        } else {
            return Err(PlaybackAuthRejection::Unauthorized(
                "playback authentication required (valid HMAC sig+exp, Emby token/api_key, or JWT)"
                    .into(),
            ));
        }
    }

    let method = authed_method.unwrap_or("unknown").to_owned();
    if is_admin_bypass || verified_uid.trim().is_empty() {
        return Ok(PlaybackAuthIdentity {
            method,
            emby_user_id: String::new(),
            emby_user_name: String::new(),
            emby_group_id: String::new(),
            normalized_path,
        });
    }

    // 6. Enforce local Emby user expiry & ban checks and enrich real user_name / group_id
    match check_emby_user_playback_access(state, &verified_uid).await {
        EmbyUserAccessStatus::Allowed {
            user_id,
            user_name,
            group_id,
        } => Ok(PlaybackAuthIdentity {
            method,
            emby_user_id: user_id,
            emby_user_name: user_name,
            emby_group_id: group_id,
            normalized_path,
        }),
        EmbyUserAccessStatus::Expired {
            user_id,
            user_name,
            reason,
        } => Err(PlaybackAuthRejection::Expired {
            user_id,
            user_name,
            reason,
        }),
        EmbyUserAccessStatus::Banned {
            user_id,
            user_name,
            reason,
        } => Err(PlaybackAuthRejection::Banned {
            user_id,
            user_name,
            reason,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn go_jwt_without_sub_or_iat_decodes_cleanly() {
        let secret = "test-go-compat-secret";
        let exp = (Utc::now() + ChronoDuration::hours(24)).timestamp() as usize;
        // Exact Go `sessionClaims` JSON structure (no `sub`, no `iat`)
        let go_claims = json!({
            "user": "admin",
            "role": "admin",
            "exp": exp
        });
        let tok = encode(
            &Header::default(),
            &go_claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();

        let decoded = decode_token(secret, &tok).unwrap();
        assert_eq!(decoded.role, "admin");
        assert_eq!(decoded.user, "admin");
        assert_eq!(decoded.sub, "admin");
        assert_eq!(decoded.iat, 0);

        // User portal Go JWT
        let go_user = json!({
            "user": "alice",
            "role": "user",
            "emby_user_id": "emby-u-77",
            "exp": exp
        });
        let utok = encode(
            &Header::default(),
            &go_user,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap();
        let udecoded = decode_token(secret, &utok).unwrap();
        assert_eq!(udecoded.role, "user");
        assert_eq!(udecoded.emby_user_id, "emby-u-77");
        assert_eq!(udecoded.sub, "emby-u-77");
        assert_eq!(udecoded.user, "alice");
    }

    #[test]
    fn playback_hmac_sign_and_verify_supports_double_encoded_path_and_expiry() {
        let secret = b"super-secret-strm-key-32-bytes!!";
        let signed = sign_playback_url(
            secret,
            "http://example.com:2083/strm/api/302?storage=115&path=%2FMovies%2FDune.mkv",
            "emby-42",
            3600,
        );
        let parsed = Url::parse(&signed).unwrap();
        let params: std::collections::HashMap<String, String> =
            parsed.query_pairs().into_owned().collect();

        assert_eq!(params.get("uid").map(String::as_str), Some("emby-42"));
        let verified = verify_playback_hmac(
            secret,
            params.get("storage").map(String::as_str).unwrap_or(""),
            params.get("pickcode").map(String::as_str).unwrap_or(""),
            params.get("path").map(String::as_str).unwrap_or(""),
            params.get("uid").map(String::as_str).unwrap_or(""),
            params.get("exp").map(String::as_str).unwrap_or(""),
            params.get("sig").map(String::as_str).unwrap_or(""),
        );
        assert_eq!(verified.as_deref(), Some("/Movies/Dune.mkv"));

        // Tampered path must fail
        let bad = verify_playback_hmac(
            secret,
            "115",
            "",
            "/Movies/Other.mkv",
            "emby-42",
            params.get("exp").unwrap(),
            params.get("sig").unwrap(),
        );
        assert!(bad.is_none());

        // Expired timestamp must fail
        let past_exp = Utc::now().timestamp() - 10;
        let past_sig = compute_playback_hmac(secret, "115", "pc1", "", "u1", past_exp);
        assert!(
            verify_playback_hmac(
                secret,
                "115",
                "pc1",
                "",
                "u1",
                &past_exp.to_string(),
                &past_sig
            )
            .is_none()
        );
    }

    #[test]
    fn public_rate_limiter_enforces_window() {
        let limiter = PublicRateLimiter::new();
        assert!(limiter.allow("login", "1.2.3.4", 2, Duration::from_secs(60)));
        assert!(limiter.allow("login", "1.2.3.4", 2, Duration::from_secs(60)));
        assert!(!limiter.allow("login", "1.2.3.4", 2, Duration::from_secs(60)));
        // Different IP is unaffected
        assert!(limiter.allow("login", "5.6.7.8", 2, Duration::from_secs(60)));
    }

    #[test]
    fn direct_emby_server_ip_matching_handles_loopback_dns_bridge_and_host_hairpin() {
        let empty_topo = LocalNetworkTopology::default();

        // 1. Loopback IPv4, IPv6, and IPv4-mapped IPv6 always match
        assert!(is_direct_emby_server_ip_match(
            "127.0.0.1".parse().unwrap(),
            &[],
            &empty_topo
        ));
        assert!(is_direct_emby_server_ip_match(
            "::1".parse().unwrap(),
            &[],
            &empty_topo
        ));
        assert!(is_direct_emby_server_ip_match(
            "::ffff:127.0.0.1".parse().unwrap(),
            &[],
            &empty_topo
        ));

        // 2. Matches exact resolved Emby server IP; rejects unrelated LAN private IPs
        let emby_ip: IpAddr = "192.168.10.50".parse().unwrap();
        assert!(is_direct_emby_server_ip_match(
            emby_ip,
            &[emby_ip],
            &empty_topo
        ));
        assert!(!is_direct_emby_server_ip_match(
            "192.168.10.99".parse().unwrap(),
            &[emby_ip],
            &empty_topo
        ));

        // 3. P1-01: LAN private RFC1918 & ULA IPs MUST be rejected even when Emby is 127.0.0.1
        let host_with_docker0 = LocalNetworkTopology {
            in_container: false,
            local_addrs: vec![
                "192.168.1.10".parse().unwrap(),
                "172.17.0.1".parse().unwrap(),
            ],
            local_prefixes: vec![
                IpPrefix::parse("192.168.1.0/24").unwrap(),
                IpPrefix::parse("172.17.0.0/16").unwrap(),
            ],
            container_bridges: vec![IpPrefix::parse("172.17.0.0/16").unwrap()],
            default_gateways: vec!["192.168.1.1".parse().unwrap()],
        };
        assert!(
            !is_direct_emby_server_ip_match(
                "192.168.1.99".parse().unwrap(),
                &["127.0.0.1".parse().unwrap()],
                &host_with_docker0
            ),
            "LAN private IP must NOT bypass playback auth when Emby is loopback"
        );
        assert!(
            !is_direct_emby_server_ip_match(
                "10.0.0.55".parse().unwrap(),
                &["127.0.0.1".parse().unwrap()],
                &host_with_docker0
            ),
            "unrelated RFC1918 10/8 IP must NOT bypass playback auth"
        );
        assert!(
            !is_direct_emby_server_ip_match(
                "fd00::1234".parse().unwrap(),
                &["127.0.0.1".parse().unwrap()],
                &host_with_docker0
            ),
            "ULA IPv6 client must NOT bypass playback auth"
        );
        // Same-host container on real docker0 bridge subnet IS accepted when Emby is loopback or local host IP
        assert!(is_direct_emby_server_ip_match(
            "172.17.0.3".parse().unwrap(),
            &["127.0.0.1".parse().unwrap()],
            &host_with_docker0
        ));
        assert!(is_direct_emby_server_ip_match(
            "172.17.0.3".parse().unwrap(),
            &["192.168.1.10".parse().unwrap()],
            &host_with_docker0
        ));

        // 4. Docker bridge container hairpin NAT via default gateway when Emby is outside container subnet
        let docker_bridge_topo = LocalNetworkTopology {
            in_container: true,
            local_addrs: vec!["172.17.0.8".parse().unwrap()],
            local_prefixes: vec![IpPrefix::parse("172.17.0.0/16").unwrap()],
            container_bridges: vec![],
            default_gateways: vec!["172.17.0.1".parse().unwrap()],
        };
        assert!(is_direct_emby_server_ip_match(
            "172.17.0.1".parse().unwrap(),
            &[emby_ip],
            &docker_bridge_topo
        ));
        // Public Emby IP must NOT enable container gateway hairpin
        assert!(!is_direct_emby_server_ip_match(
            "172.17.0.1".parse().unwrap(),
            &["203.0.113.50".parse().unwrap()],
            &docker_bridge_topo
        ));

        // 5. P1-01: `network_mode: host` hairpin protection — LAN router gateway MUST be rejected!
        let host_network_container_topo = LocalNetworkTopology {
            in_container: true,
            local_addrs: vec![
                "192.168.10.50".parse().unwrap(),
                "172.31.0.1".parse().unwrap(),
            ],
            local_prefixes: vec![
                IpPrefix::parse("192.168.10.0/24").unwrap(),
                IpPrefix::parse("172.31.0.0/16").unwrap(),
            ],
            container_bridges: vec![IpPrefix::parse("172.31.0.0/16").unwrap()],
            default_gateways: vec!["192.168.10.1".parse().unwrap()],
        };
        assert!(
            !is_direct_emby_server_ip_match(
                "192.168.10.1".parse().unwrap(),
                &[emby_ip],
                &host_network_container_topo
            ),
            "network_mode: host MUST reject LAN router gateway 192.168.10.1"
        );
        assert!(
            !is_direct_emby_server_ip_match(
                "192.168.10.100".parse().unwrap(),
                &[emby_ip],
                &host_network_container_topo
            ),
            "network_mode: host MUST reject LAN client 192.168.10.100"
        );
        assert!(
            is_direct_emby_server_ip_match(
                "172.31.0.3".parse().unwrap(),
                &[emby_ip],
                &host_network_container_topo
            ),
            "network_mode: host should allow same-host container on local br-* bridge 172.31.0.0/16"
        );

        // 6. macvlan container MUST also reject LAN router gateway
        let macvlan_topo = LocalNetworkTopology {
            in_container: true,
            local_addrs: vec!["192.168.10.55".parse().unwrap()],
            local_prefixes: vec![IpPrefix::parse("192.168.10.0/24").unwrap()],
            container_bridges: vec![],
            default_gateways: vec!["192.168.10.1".parse().unwrap()],
        };
        assert!(!is_direct_emby_server_ip_match(
            "192.168.10.1".parse().unwrap(),
            &[emby_ip],
            &macvlan_topo
        ));
        assert!(is_direct_emby_server_ip_match(
            emby_ip,
            &[emby_ip],
            &macvlan_topo
        ));

        // 7. Container bridge interface naming & host probe sanity
        assert!(is_container_bridge_interface_name("docker0"));
        assert!(is_container_bridge_interface_name("br-a1b2c3d4"));
        assert!(is_container_bridge_interface_name("podman0"));
        assert!(is_container_bridge_interface_name("cni0"));
        assert!(!is_container_bridge_interface_name("eth0"));
        assert!(!is_container_bridge_interface_name("en0"));
        let probed = probe_local_network_topology();
        assert!(
            probed.local_addrs.iter().any(|ip| ip.is_loopback()),
            "probe_local_network_topology should detect at least loopback address"
        );
    }

    #[test]
    fn extract_emby_user_id_supports_lux_playback_user_id_with_go_precedence() {
        let empty = HeaderMap::new();
        assert_eq!(
            extract_emby_user_id(
                &empty,
                Some("MediaSourceId=pc1&luxPlaybackUserId=lux-u-9&api_key=luxpb_tok")
            )
            .as_deref(),
            Some("lux-u-9")
        );
        // Explicit UserId takes precedence over luxPlaybackUserId (matches Go firstNonEmptyString)
        assert_eq!(
            extract_emby_user_id(&empty, Some("UserId=emby-u-1&luxPlaybackUserId=lux-u-9"))
                .as_deref(),
            Some("emby-u-1")
        );
        // Authorization header UserId also takes precedence over luxPlaybackUserId
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-emby-authorization",
            HeaderValue::from_static("MediaBrowser Client=\"Lux\", UserId=\"hdr-u-2\""),
        );
        assert_eq!(
            extract_emby_user_id(&hdrs, Some("luxPlaybackUserId=lux-u-9")).as_deref(),
            Some("hdr-u-2")
        );
        // Optional x-lux-playback-user-id header fallback
        let mut lux_hdrs = HeaderMap::new();
        lux_hdrs.insert(
            "x-lux-playback-user-id",
            HeaderValue::from_static("lux-hdr-3"),
        );
        assert_eq!(
            extract_emby_user_id(&lux_hdrs, Some("api_key=luxpb_tok")).as_deref(),
            Some("lux-hdr-3")
        );
    }

    #[tokio::test]
    async fn p1_01_verify_playback_auth_uses_pure_query_uid_and_falls_back_on_expired_hmac() {
        use axum::routing::get;
        use hexgate_db::Database;
        use tokio::net::TcpListener;

        let mock_emby = axum::Router::new().route(
            "/emby/Users/u-live",
            get(|headers: HeaderMap| async move {
                let tok = headers
                    .get("x-emby-token")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if tok == "valid-user-token" {
                    (
                        StatusCode::OK,
                        Json(json!({ "Id": "u-live", "Name": "Live" })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": "bad token" })),
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{addr}");
            cfg.emby.api_key = "admin-emby-key".into();
        }
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name) VALUES ('u-live', 'Live')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();

        // 1. Signed with empty uid="": extra Authorization UserId or ?UserId must NOT break HMAC verification!
        let signed_no_uid = sign_playback_url(
            &state.strm_sign_secret_bytes(),
            "/strm/api/302?storage=115&pickcode=pc100",
            "",
            3600,
        );
        let uri_with_extra_userid: Uri = format!("{signed_no_uid}&UserId=header-or-query-noise")
            .parse()
            .unwrap();
        let mut noisy_headers = HeaderMap::new();
        noisy_headers.insert(
            "x-emby-authorization",
            HeaderValue::from_static("MediaBrowser Client=\"Infuse\", UserId=\"spoof-hdr-uid\""),
        );
        let ok_hmac = verify_playback_auth(
            &state,
            &noisy_headers,
            &uri_with_extra_userid,
            Some(SocketAddr::new("203.0.113.10".parse().unwrap(), 12345)),
            "115",
            "pc100",
            "",
        )
        .await
        .expect("HMAC signed with pure query uid=\"\" must succeed despite header/UserId noise");
        assert_eq!(ok_hmac.method, "hmac");
        assert_eq!(ok_hmac.emby_user_id, "");

        // 2. Expired HMAC + valid Emby Token MUST fall back to Emby Token auth instead of short-circuit 403!
        let past_exp = Utc::now().timestamp() - 60;
        let expired_sig = compute_playback_hmac(
            &state.strm_sign_secret_bytes(),
            "115",
            "pc100",
            "",
            "u-live",
            past_exp,
        );
        let expired_uri: Uri = format!(
            "/strm/api/302?storage=115&pickcode=pc100&uid=u-live&exp={past_exp}&sig={expired_sig}"
        )
        .parse()
        .unwrap();
        let mut token_headers = HeaderMap::new();
        token_headers.insert("x-emby-token", HeaderValue::from_static("valid-user-token"));
        let fallback_ok = verify_playback_auth(
            &state,
            &token_headers,
            &expired_uri,
            Some(SocketAddr::new("203.0.113.10".parse().unwrap(), 12345)),
            "115",
            "pc100",
            "",
        )
        .await
        .expect("expired HMAC with valid X-Emby-Token must fall back and succeed");
        assert_eq!(fallback_ok.method, "emby_token");
        assert_eq!(fallback_ok.emby_user_id, "u-live");

        // 3. Expired HMAC + valid Direct Emby loopback peer MUST also fall back cleanly
        let direct_ok = verify_playback_auth(
            &state,
            &HeaderMap::new(),
            &expired_uri,
            Some(SocketAddr::new("127.0.0.1".parse().unwrap(), 54321)),
            "115",
            "pc100",
            "",
        )
        .await
        .expect("expired HMAC from loopback direct Emby peer must fall back and succeed");
        assert_eq!(direct_ok.method, "direct_emby_server");

        // 4. Expired/forged HMAC with NO valid fallback credentials returns 403 Forbidden
        let err = verify_playback_auth(
            &state,
            &HeaderMap::new(),
            &expired_uri,
            Some(SocketAddr::new("203.0.113.10".parse().unwrap(), 12345)),
            "115",
            "pc100",
            "",
        )
        .await
        .expect_err("expired HMAC with no fallback must fail");
        assert!(matches!(err, PlaybackAuthRejection::Forbidden(_)));
    }

    #[tokio::test]
    async fn p1_04_probe_emby_token_upstream_jellyfin_fallback_without_emby_prefix() {
        use axum::routing::get;
        use tokio::net::TcpListener;

        // Jellyfin 10.9+ upstream: ALL `/emby/*` paths return 404; root paths serve real responses.
        let mock_jf = axum::Router::new()
            .route("/emby/Users/{id}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/emby/Sessions", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/emby/System/Endpoint",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route("/emby/Users/Me", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/Users/jf-u1",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok()) == Some("tok-user")
                    {
                        (StatusCode::OK, Json(json!({ "Id": "jf-u1" })))
                    } else {
                        (StatusCode::FORBIDDEN, Json(json!({})))
                    }
                }),
            )
            .route(
                "/Sessions",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok()) == Some("tok-sess")
                    {
                        (
                            StatusCode::OK,
                            Json(json!([
                                { "DeviceId": "dev-a", "UserId": "jf-u2" },
                                { "DeviceId": "dev-b", "UserId": "jf-u3" }
                            ])),
                        )
                    } else {
                        (StatusCode::FORBIDDEN, Json(json!([])))
                    }
                }),
            )
            .route(
                "/System/Endpoint",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok()) == Some("tok-ep") {
                        (
                            StatusCode::OK,
                            Json(json!({ "IsLocal": true, "IsInNetwork": true })),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({})))
                    }
                }),
            )
            .route(
                "/Users/Me",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok()) == Some("tok-me") {
                        (StatusCode::OK, Json(json!({ "Id": "jf-me-9" })))
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_jf).await;
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // 1. /emby/Users/jf-u1 (404) -> /Users/jf-u1 (200)
        assert_eq!(
            probe_emby_token_upstream(&http, &base, "tok-user", Some("jf-u1"), None).await,
            (true, "jf-u1".to_owned(), true)
        );
        // 2. /emby/Sessions (404) -> /Sessions (200) with DeviceId match
        assert_eq!(
            probe_emby_token_upstream(&http, &base, "tok-sess", None, Some("dev-a")).await,
            (true, "jf-u2".to_owned(), true)
        );
        // 3. /emby/System/Endpoint (404) -> /System/Endpoint (200)
        assert_eq!(
            probe_emby_token_upstream(&http, &base, "tok-ep", None, None).await,
            (true, String::new(), true)
        );
        // 4. /emby/Users/Me (404) -> /Users/Me (200)
        assert_eq!(
            probe_emby_token_upstream(&http, &base, "tok-me", None, None).await,
            (true, "jf-me-9".to_owned(), true)
        );
    }

    #[tokio::test]
    async fn d1_p1_1_expired_emby_token_cache_preserves_previous_uid_on_reprobe() {
        use axum::routing::get;
        use hexgate_db::Database;
        use tokio::net::TcpListener;

        // Upstream only succeeds on `/emby/Users/u-prev`; `/Sessions` and `/Users/Me` fail,
        // proving re-probe only succeeds with `u-prev` if `previous_uid` was preserved!
        let mock_emby = axum::Router::new()
            .route(
                "/emby/Users/u-prev",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok()) == Some("tok-live")
                    {
                        (StatusCode::OK, Json(json!({ "Id": "u-prev" })))
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            )
            .fallback(|| async { StatusCode::FORBIDDEN });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let base = format!("http://{addr}");

        let cache_key = {
            let mut h = Sha256::new();
            h.update(base.as_bytes());
            h.update([0u8]);
            h.update(b"tok-live");
            hex::encode(h.finalize())
        };
        // Seed an EXPIRED valid entry with `user_id = "u-prev"`
        state.emby_token_cache.insert(
            cache_key.clone(),
            EmbyTokenCacheEntry {
                valid: true,
                user_id: "u-prev".into(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );

        let resolved = verify_emby_token_for_upstream(&state, &base, "", "tok-live", None, None)
            .await
            .expect("re-probe should succeed using preserved previous_uid");
        assert_eq!(resolved, "u-prev");

        let refreshed = state.emby_token_cache.get(&cache_key).unwrap();
        assert!(refreshed.valid);
        assert_eq!(refreshed.user_id, "u-prev");
        assert!(refreshed.expires_at > Instant::now());
    }

    #[tokio::test]
    async fn d6_p0_3_get_emby_endpoint_with_jellyfin_fallback_non_ascii_url_no_panic() {
        use axum::routing::get;
        use tokio::net::TcpListener;

        let mock = axum::Router::new()
            .route(
                "/%E5%BD%B1%E9%9F%B3/emby/Users/u1",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/%E5%BD%B1%E9%9F%B3/Users/u1",
                get(|| async { (StatusCode::OK, Json(json!({ "Id": "u1" }))) }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        // Ending with "影音" (6 UTF-8 bytes) places `base.len() - 5` inside a multi-byte char;
        // byte-slicing `base.as_bytes()` must NOT panic and must cleanly fall back.
        let url_with_cjk = format!("http://{addr}/影音");
        let resp = get_emby_endpoint_with_jellyfin_fallback(&http, &url_with_cjk, "/Users/u1", "t")
            .await
            .expect("non-ASCII emby_url must not panic and should fall back cleanly");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn d6_p1_1_verify_emby_token_does_not_hold_dashmap_lock_across_await() {
        use axum::routing::get;
        use hexgate_db::Database;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));

        let entered_srv = entered.clone();
        let release_srv = release.clone();
        let hits_srv = hits.clone();
        let mock_emby = axum::Router::new().route(
            "/emby/Users/u-concurrent",
            get(move |headers: HeaderMap| {
                let entered = entered_srv.clone();
                let release = release_srv.clone();
                let hits = hits_srv.clone();
                async move {
                    if headers.get("x-emby-token").and_then(|v| v.to_str().ok())
                        != Some("tok-shard-race")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        entered.notify_one();
                        release.notified().await;
                    }
                    (StatusCode::OK, Json(json!({ "Id": "u-concurrent" })))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let base = format!("http://{addr}");

        let cache_key = {
            let mut h = Sha256::new();
            h.update(base.as_bytes());
            h.update([0u8]);
            h.update(b"tok-shard-race");
            hex::encode(h.finalize())
        };

        // Seed a valid cached entry WITHOUT user_id so verify_emby_token_for_upstream takes the
        // candidate UID upstream verification branch.
        state.emby_token_cache.insert(
            cache_key.clone(),
            EmbyTokenCacheEntry {
                valid: true,
                user_id: String::new(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );

        let st_a = state.clone();
        let base_a = base.clone();
        let task_a = tokio::spawn(async move {
            verify_emby_token_for_upstream(
                &st_a,
                &base_a,
                "",
                "tok-shard-race",
                Some("u-concurrent"),
                None,
            )
            .await
        });

        // Wait until task_a is actively suspended across its upstream HTTP `.await`.
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("task_a should reach upstream /Users/u-concurrent");

        // Perform an exclusive write on the EXACT same DashMap key/shard while task_a is awaiting.
        // If task_a still held the DashMap `Ref` read lock across `.await`, this would deadlock!
        let st_write = state.clone();
        let key_write = cache_key.clone();
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                st_write.emby_token_cache.insert(
                    key_write,
                    EmbyTokenCacheEntry {
                        valid: true,
                        user_id: String::new(),
                        expires_at: Instant::now() + Duration::from_secs(60),
                    },
                );
            }),
        )
        .await
        .expect("same-shard DashMap write must not deadlock while verify_emby_token_for_upstream awaits")
        .unwrap();

        // Concurrently invoke a second verification for the same key/shard.
        let st_b = state.clone();
        let base_b = base.clone();
        let task_b = tokio::spawn(async move {
            verify_emby_token_for_upstream(
                &st_b,
                &base_b,
                "",
                "tok-shard-race",
                Some("u-concurrent"),
                None,
            )
            .await
        });

        let res_b = tokio::time::timeout(Duration::from_secs(2), task_b)
            .await
            .expect("concurrent verification on same shard must not deadlock")
            .unwrap();
        assert_eq!(res_b.as_deref(), Some("u-concurrent"));

        // Release task_a and confirm it also resolves and backfills user_id cleanly.
        release.notify_waiters();
        let res_a = tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("task_a must finish cleanly after release")
            .unwrap();
        assert_eq!(res_a.as_deref(), Some("u-concurrent"));

        let final_entry = state.emby_token_cache.get(&cache_key).unwrap();
        assert!(final_entry.valid);
        assert_eq!(final_entry.user_id, "u-concurrent");
    }

    #[tokio::test]
    async fn wave21_emby_token_cache_enforces_hard_cap_evicting_earliest_unexpired() {
        use axum::routing::get;
        use axum::{Json, Router};
        use hexgate_db::Database;
        use tokio::net::TcpListener;

        // 1. Unit check on `insert_emby_token_cache_with_limits` with all-unexpired entries.
        let cache: dashmap::DashMap<String, EmbyTokenCacheEntry> = dashmap::DashMap::new();
        let now = Instant::now();
        for (k, secs) in [
            ("k-30s", 30u64),
            ("k-10s", 10u64),
            ("k-40s", 40u64),
            ("k-20s", 20u64),
        ] {
            insert_emby_token_cache_with_limits(
                &cache,
                k.into(),
                EmbyTokenCacheEntry {
                    valid: true,
                    user_id: k.into(),
                    expires_at: now + Duration::from_secs(secs),
                },
                now,
                4,
            );
        }
        assert_eq!(cache.len(), 4);

        // Inserting a 5th unexpired key must evict the earliest-expiring entry (`k-10s`).
        insert_emby_token_cache_with_limits(
            &cache,
            "k-new".into(),
            EmbyTokenCacheEntry {
                valid: false,
                user_id: String::new(),
                expires_at: now + Duration::from_secs(15),
            },
            now,
            4,
        );
        assert_eq!(cache.len(), 4);
        assert!(
            !cache.contains_key("k-10s"),
            "earliest-expiring unexpired entry must be evicted at hard cap"
        );
        assert!(cache.contains_key("k-new"));
        assert!(cache.contains_key("k-20s"));
        assert!(cache.contains_key("k-30s"));
        assert!(cache.contains_key("k-40s"));

        // Updating an existing key at capacity must NOT evict unrelated entries.
        insert_emby_token_cache_with_limits(
            &cache,
            "k-20s".into(),
            EmbyTokenCacheEntry {
                valid: true,
                user_id: "u-updated".into(),
                expires_at: now + Duration::from_secs(50),
            },
            now,
            4,
        );
        assert_eq!(cache.len(), 4);
        assert!(cache.contains_key("k-new"));
        assert!(cache.contains_key("k-30s"));
        assert!(cache.contains_key("k-40s"));

        // Burst of 64 distinct unexpired invalid tokens must never exceed cap.
        for i in 0..64u64 {
            insert_emby_token_cache_with_limits(
                &cache,
                format!("burst-{i}"),
                EmbyTokenCacheEntry {
                    valid: false,
                    user_id: String::new(),
                    expires_at: now + Duration::from_secs(15 + i),
                },
                now,
                4,
            );
            assert!(
                cache.len() <= 4,
                "cache length {} exceeded hard cap 4 during burst",
                cache.len()
            );
        }

        // 2. End-to-end check via `verify_emby_token_for_upstream` at `MAX_EMBY_TOKEN_CACHE_ENTRIES`.
        let mock_emby = Router::new().route(
            "/emby/Users/{uid}",
            get(|| async { (StatusCode::OK, Json(json!({ "Id": "u-cap-test" }))) }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let base = format!("http://{addr}");

        let base_now = Instant::now();
        state.emby_token_cache.insert(
            "earliest-sentinel".into(),
            EmbyTokenCacheEntry {
                valid: false,
                user_id: String::new(),
                expires_at: base_now + Duration::from_secs(5),
            },
        );
        for i in 1..MAX_EMBY_TOKEN_CACHE_ENTRIES {
            state.emby_token_cache.insert(
                format!("fill-{i}"),
                EmbyTokenCacheEntry {
                    valid: true,
                    user_id: format!("u-{i}"),
                    expires_at: base_now + Duration::from_secs(60 + i as u64),
                },
            );
        }
        assert_eq!(state.emby_token_cache.len(), MAX_EMBY_TOKEN_CACHE_ENTRIES);

        let uid = verify_emby_token_for_upstream(
            &state,
            &base,
            "",
            "brand-new-token",
            Some("u-cap-test"),
            None,
        )
        .await;
        assert_eq!(uid.as_deref(), Some("u-cap-test"));
        assert_eq!(
            state.emby_token_cache.len(),
            MAX_EMBY_TOKEN_CACHE_ENTRIES,
            "emby_token_cache must stay strictly bounded at MAX_EMBY_TOKEN_CACHE_ENTRIES"
        );
        assert!(
            !state.emby_token_cache.contains_key("earliest-sentinel"),
            "earliest-expiring entry must have been evicted to make room for new token"
        );
    }

    #[tokio::test]
    async fn wave25_d1_emby_account_expiry_matches_local_calendar_date() {
        use chrono::{Local, TimeZone};

        // Pick a local midday timestamp so "earlier today" and "yesterday" are unambiguous.
        let today = Local::now().date_naive();
        let midday_naive = today.and_hms_opt(12, 0, 0).unwrap();
        let now_local = Local
            .from_local_datetime(&midday_naive)
            .single()
            .unwrap_or_else(Local::now);
        let earlier_today_rfc3339 = Local
            .from_local_datetime(&today.and_hms_opt(0, 5, 0).unwrap())
            .single()
            .unwrap_or(now_local)
            .to_rfc3339();
        let today_date_str = today.format("%Y-%m-%d").to_string();
        let yesterday = today.pred_opt().unwrap();
        let yesterday_date_str = yesterday.format("%Y-%m-%d").to_string();
        let yesterday_rfc3339 = Local
            .from_local_datetime(&yesterday.and_hms_opt(23, 55, 0).unwrap())
            .single()
            .unwrap_or_else(|| now_local - ChronoDuration::days(1))
            .to_rfc3339();

        // Same local calendar date remains valid all day (even if timestamp hour is earlier today)
        assert!(
            !is_emby_account_expired(Some(&earlier_today_rfc3339), false, now_local),
            "earlier-today RFC3339 timestamp must NOT be considered expired on the same local day"
        );
        assert!(
            !is_emby_account_expired(Some(&today_date_str), false, now_local),
            "today bare YYYY-MM-DD must NOT be considered expired"
        );
        // Yesterday is expired unless never_expires is set
        assert!(
            is_emby_account_expired(Some(&yesterday_date_str), false, now_local),
            "yesterday bare YYYY-MM-DD must be expired"
        );
        assert!(
            is_emby_account_expired(Some(&yesterday_rfc3339), false, now_local),
            "yesterday RFC3339 timestamp must be expired"
        );
        assert!(
            !is_emby_account_expired(Some(&yesterday_date_str), true, now_local),
            "never_expires=true must override expired date"
        );

        // End-to-end DB check via check_emby_user_playback_access
        let base_tmp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = hexgate_db::Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let now_iso = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, enabled, never_expires, expires_at, created_at, updated_at)
               VALUES (?, ?, ?, 1, 0, ?, ?, ?)"#,
        )
        .bind("u-today")
        .bind("TodayUser")
        .bind("TodayUser")
        .bind(&today_date_str)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        sqlx::query(
            r#"INSERT INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, enabled, never_expires, expires_at, created_at, updated_at)
               VALUES (?, ?, ?, 1, 0, ?, ?, ?)"#,
        )
        .bind("u-yesterday")
        .bind("YesterdayUser")
        .bind("YesterdayUser")
        .bind(&yesterday_date_str)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        let status_today = check_emby_user_playback_access(&state, "u-today").await;
        assert!(
            matches!(status_today, EmbyUserAccessStatus::Allowed { .. }),
            "user expiring today must be Allowed for 302 playback, got: {status_today:?}"
        );
        let status_yesterday = check_emby_user_playback_access(&state, "u-yesterday").await;
        assert!(
            matches!(status_yesterday, EmbyUserAccessStatus::Expired { .. }),
            "user expired yesterday must be Expired for 302 playback, got: {status_yesterday:?}"
        );
    }
}
