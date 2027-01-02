//! Real Dian115 / MADREEL (`https://m.dian115.com`) protocol client, multi-account pool,
//! entitlements sync, Turnstile external solver adapter, points budget guardrails, two-phase
//! lazy unlock with persistent cache, big packages, public collections, and 11 standard actions
//! (aligned with Go `sources/dian115/`).
//!
//! Preserves backwards-compatible `Dian115Source::new(id, base_url, app_id, api_key)` signature
//! (automatically falling back to legacy Nullbr mode only when `app_id` is explicitly provided
//! alongside a Nullbr endpoint).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone as _, Utc};
use hexgate_core::{HexError, PluginInstanceConfig, Result};
use hexgate_subscription::CandidateInput;
use p256::ecdsa::{Signature, SigningKey, signature::Signer as _};
use rand::RngCore as _;
use rand::rngs::OsRng;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::bencode::extract_magnet_info_hash;
use crate::{
    DiagnoseCheck, ResourceSource, SearchQuery, SourceActionResponse, SourceDiagnoseResult,
    SourceItem, SourceItemsResponse, SourcePayload, configure_http_client, make_fingerprint,
};

pub const DEFAULT_DIAN115_BASE_URL: &str = "https://m.dian115.com";
/// Default daily auto-signin cron expression (`08:05` every day, matching Go `sources/dian115`).
pub const DIAN115_DAILY_SIGNIN_CRON: &str = "5 8 * * *";

/// Declarative scheduled action specification for Dian115 (e.g. `daily_signin` at `08:05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dian115ScheduledActionSpec {
    pub id: String,
    pub action_id: String,
    pub name: String,
    pub description: String,
    pub cron: String,
    pub enable_extra_key: String,
    pub mode_extra_key: String,
    pub catchup_after_hour: u8,
    pub enabled_by_default: bool,
}

/// Return the standard scheduled actions for Dian115 (`daily_signin` at `08:05` cron `"5 8 * * *"`).
pub fn dian115_scheduled_actions() -> Vec<Dian115ScheduledActionSpec> {
    vec![Dian115ScheduledActionSpec {
        id: "daily_signin".into(),
        action_id: "checkin".into(),
        name: "每日自动签到".into(),
        description: "每日 08:05 自动为颠影账号池执行签到领积分（重启漏签时自动补签）".into(),
        cron: DIAN115_DAILY_SIGNIN_CRON.into(),
        enable_extra_key: "auto_signin".into(),
        mode_extra_key: "signin_mode".into(),
        catchup_after_hour: 8,
        enabled_by_default: false,
    }]
}
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const RESOURCE_KEY_MASK: [u8; 4] = [55, 161, 92, 233];
const DEFAULT_MAX_UNLOCKS_PER_MIN: usize = 4;
const HARD_MAX_UNLOCKS_PER_MIN: usize = 6;
const DEFAULT_MIN_INTERVAL_SEC: f64 = 2.5;
const MIN_INTERVAL_FLOOR_SEC: f64 = 1.0;
const DEFAULT_RISK_COOLDOWN_SECS: u64 = 60;
const DEFAULT_DETAIL_CACHE_TTL_SECS: u64 = 30;
const DEFAULT_ENTITLEMENTS_TTL_SECS: u64 = 60;
const DEFAULT_TURNSTILE_TIMEOUT_SECS: u64 = 60;

// ============================================================================
// 1. Crypto: XOR Resource Key + Ephemeral ECDSA P-256 + IEEE P1363 Signature
// ============================================================================

/// Obfuscate `"1|<source>|<mediaType>|<id>|<season>"` using XOR mask `[55, 161, 92, 233]`
/// followed by unpadded URL-safe Base64, matching `m.dian115.com`'s `/r/<key>` & `/s/<key>` protocol.
pub fn encode_resource_key(source: &str, media_type: &str, id: i64, season: i32) -> String {
    let raw = format!("1|{source}|{media_type}|{id}|{season}");
    let out: Vec<u8> = raw
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ RESOURCE_KEY_MASK[i % RESOURCE_KEY_MASK.len()])
        .collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
}

/// Decode an XOR-obfuscated resource key back into `"1|<source>|<mediaType>|<id>|<season>"`.
pub fn decode_resource_key(encoded: &str) -> Result<String> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .map_err(|e| HexError::Crypto(format!("invalid base64url resource key: {e}")))?;
    let plain: Vec<u8> = bytes
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ RESOURCE_KEY_MASK[i % RESOURCE_KEY_MASK.len()])
        .collect();
    String::from_utf8(plain).map_err(|e| HexError::Crypto(format!("non-utf8 resource key: {e}")))
}

pub fn normalize_media_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tv" | "show" | "series" | "anime" => "tv",
        _ => "movie",
    }
}

pub fn resource_page_path(media_type: &str, tmdb_id: i64, season: i32) -> String {
    let mt = normalize_media_type(media_type);
    let s = if mt != "tv" {
        0
    } else if season <= 0 {
        1
    } else {
        season
    };
    format!("/r/{}", encode_resource_key("tmdb", mt, tmdb_id, s))
}

pub fn share_page_path(share_id: i64) -> String {
    format!("/s/{}", encode_resource_key("share", "other", share_id, 0))
}

pub fn resource_by_id_key(resource_id: i64) -> String {
    encode_resource_key("resource", "other", resource_id, 0)
}

pub fn resource_by_id_page_path(resource_id: i64) -> String {
    format!("/r/{}", resource_by_id_key(resource_id))
}

/// Public ECDSA P-256 JWK sent to `/api/portal/auth/browser-session`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcPublicJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
}

/// Generate an ephemeral ECDSA P-256 keypair and its public JWK (`x`/`y` 32-byte base64url).
pub fn generate_browser_keypair() -> (SigningKey, EcPublicJwk) {
    let sk = SigningKey::random(&mut OsRng);
    let vk = sk.verifying_key();
    let pt = vk.to_encoded_point(false);
    let x: &[u8] = pt.x().map(AsRef::as_ref).unwrap_or(&[]);
    let y: &[u8] = pt.y().map(AsRef::as_ref).unwrap_or(&[]);
    let jwk = EcPublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x),
        y: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(y),
    };
    (sk, jwk)
}

pub fn random_nonce_b64url(len: usize) -> String {
    let n = if len == 0 { 24 } else { len };
    let mut buf = vec![0u8; n];
    OsRng.fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&buf)
}

/// Compute the IEEE P1363 64-byte (`r || s`) ECDSA-P256-SHA256 signature encoded as unpadded
/// base64url for `X-Portal-Browser-Sig`.
pub fn sign_portal_request(
    sk: &SigningKey,
    method: &str,
    api_path: &str,
    ts_ms: i64,
    nonce: &str,
    include_query: bool,
) -> String {
    let path_part = if !include_query {
        api_path.split('?').next().unwrap_or(api_path)
    } else {
        api_path
    };
    let payload = format!(
        "portal-browser-request/v1\n{}\n{}\n{}\n{}",
        method.trim().to_ascii_uppercase(),
        path_part,
        ts_ms,
        nonce
    );
    // `p256::ecdsa::SigningKey::sign` hashes payload with SHA-256 internally and returns
    // a fixed-size 64-byte IEEE P1363 signature (`r || s`, big-endian 32+32 bytes)!
    let sig: Signature = sk.sign(payload.as_bytes());
    let bytes = sig.to_bytes(); // 64 bytes r||s
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

// ============================================================================
// 2. Flexible JSON Deserializers (aligned with Go `flexjson.go`)
// ============================================================================

fn de_flex_i64<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(match val {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    })
}

fn de_flex_i32<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<i32, D::Error> {
    Ok(de_flex_i64(d)? as i32)
}

fn de_flex_bool<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(match val {
        Value::Bool(b) => b,
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::String(s) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    })
}

fn de_flex_string<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(match val {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        Value::Bool(true) => "true".into(),
        _ => String::new(),
    })
}

fn de_null_default<'de, D, T>(d: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn de_flex_string_vec<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(match val {
        Value::Array(arr) => arr
            .into_iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

fn de_flex_i32_vec<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<i32>, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(parse_flex_int_vec(&val))
}

fn parse_flex_int_vec(val: &Value) -> Vec<i32> {
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::Number(n) => n.as_i64().map(|x| x as i32),
                Value::String(s) => s.trim().parse::<i32>().ok(),
                _ => None,
            })
            .collect(),
        Value::Number(n) => n.as_i64().map(|x| vec![x as i32]).unwrap_or_default(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('[')
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return parse_flex_int_vec(&parsed);
            }
            trimmed
                .split([',', ';', ' ', '/'])
                .filter_map(|p| p.trim().parse::<i32>().ok())
                .collect()
        }
        _ => Vec::new(),
    }
}

fn de_flex_file_list<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(parse_flex_file_list(&val))
}

fn parse_flex_file_list(val: &Value) -> Vec<String> {
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|elem| match elem {
                Value::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                Value::Object(obj) => {
                    for k in ["name", "file_name", "filename", "path", "title"] {
                        if let Some(Value::String(s)) = obj.get(k) {
                            let t = s.trim();
                            if !t.is_empty() {
                                return Some(t.to_owned());
                            }
                        }
                    }
                    None
                }
                _ => None,
            })
            .collect(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            if trimmed.starts_with('[')
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return parse_flex_file_list(&parsed);
            }
            trimmed
                .lines()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty())
                .collect()
        }
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PortalTagDecoded {
    pub resolution: String,
    pub source: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub hdr: String,
    pub frame_rate: String,
    pub chn_sub: String,
}

impl<'de> Deserialize<'de> for PortalTagDecoded {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let val = Value::deserialize(d)?;
        Ok(parse_portal_tag_decoded(&val))
    }
}

fn parse_portal_tag_decoded(val: &Value) -> PortalTagDecoded {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{')
                && let Ok(inner) = serde_json::from_str::<Value>(t)
            {
                return parse_portal_tag_decoded(&inner);
            }
            PortalTagDecoded::default()
        }
        Value::Object(map) => {
            let get_s = |k: &str| -> String {
                match map.get(k) {
                    Some(Value::String(s)) => s.trim().to_owned(),
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Bool(true)) => "true".into(),
                    _ => String::new(),
                }
            };
            PortalTagDecoded {
                resolution: get_s("resolution"),
                source: get_s("source"),
                video_codec: get_s("video_codec"),
                audio_codec: get_s("audio_codec"),
                hdr: get_s("hdr"),
                frame_rate: get_s("frame_rate"),
                chn_sub: get_s("chn_sub"),
            }
        }
        _ => PortalTagDecoded::default(),
    }
}

// ============================================================================
// 3. Portal API Models
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalPolicy {
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub turnstile_enabled: bool,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub turnstile_site_key: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalUser {
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub username: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub nickname: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub email: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub points: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub role: String,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub vip: bool,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub vip_until: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub consecutive_signin: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalMeResponse {
    #[serde(default, deserialize_with = "de_flex_string")]
    pub code: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub msg: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub user: PortalUser,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlock_count: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalEntitlementsGrowth {
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub signin_days: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub contribution_xp: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub share_count: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub bounty_count: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub contribution_days: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub age_days: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub xp: i32,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub elder: bool,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub level: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalEntitlementsQuota {
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub api_daily: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub api_minute: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlock_daily: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub big_package_daily: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalEntitlementsUsage {
    #[serde(default, deserialize_with = "de_flex_string")]
    pub date: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub api_calls: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlocks: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub big_package_unlocks: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalEntitlements {
    #[serde(default, deserialize_with = "de_null_default")]
    pub growth: PortalEntitlementsGrowth,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub membership: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub benefits: PortalEntitlementsQuota,
    #[serde(default, deserialize_with = "de_null_default")]
    pub usage: PortalEntitlementsUsage,
    #[serde(default, deserialize_with = "de_null_default")]
    pub remaining: PortalEntitlementsQuota,
    #[serde(default, deserialize_with = "de_flex_string_vec")]
    pub permissions: Vec<String>,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub resets_at: String,
}

impl PortalEntitlements {
    /// Convert to Go-aligned flat entitlements JSON map (`sources/dian115/entitlements.go:toMap`).
    pub fn to_flat_json(&self) -> Value {
        let membership_label = match self.membership.trim().to_ascii_lowercase().as_str() {
            "permanent" => "永久会员",
            "member" => "限期会员",
            _ => "成长等级",
        };
        json!({
            "membership": self.membership,
            "membership_label": membership_label,
            "level": self.growth.level,
            "level_name": self.growth.name,
            "xp": self.growth.xp,
            "elder": self.growth.elder,
            "signin_days": self.growth.signin_days,
            "age_days": self.growth.age_days,
            "date": self.usage.date,
            "resets_at": self.resets_at,
            "unlock_daily_limit": self.benefits.unlock_daily,
            "unlock_daily_used": self.usage.unlocks,
            "unlock_daily_remaining": self.remaining.unlock_daily,
            "big_package_daily_limit": self.benefits.big_package_daily,
            "big_package_daily_used": self.usage.big_package_unlocks,
            "big_package_daily_remaining": self.remaining.big_package_daily,
            "api_daily_limit": self.benefits.api_daily,
            "api_daily_used": self.usage.api_calls,
            "api_daily_remaining": self.remaining.api_daily,
            "api_minute_limit": self.benefits.api_minute,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalSharer {
    #[serde(default, deserialize_with = "de_flex_string")]
    pub nickname: String,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub is_official: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalShare {
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub resource_id: i64,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub source: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub status: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub share_kind: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub offline_type: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlock_cost: i32,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub is_unlocked: bool,
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub total_size_bytes: i64,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub total_size_human: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub title_override: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub offline_title: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub file_name: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub resource_title: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub season: i32,
    #[serde(default, deserialize_with = "de_flex_i32_vec")]
    pub seasons: Vec<i32>,
    #[serde(default, deserialize_with = "de_flex_i32_vec")]
    pub episodes: Vec<i32>,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub episode_count: i32,
    #[serde(default, deserialize_with = "de_flex_file_list")]
    pub file_list: Vec<String>,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub file_extension: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub subtitle_label: String,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub has_chinese_subtitle: bool,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub created_at: String,
    #[serde(default)]
    pub tag_decoded: PortalTagDecoded,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub url_115: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub url: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub share_code: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub receive_code: String,
    #[serde(default)]
    pub sharer: Option<PortalSharer>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalResource {
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub id: i64,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub season: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub title: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub original_title: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub media_type: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub tmdb_id: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub imdb_id: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub year: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub description: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub poster_url: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub backdrop_url: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub default_unlock_cost: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlock_cost: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub unlock_count: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub view_count: i32,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub is_unlocked: bool,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub created_at: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalResourceDetailData {
    #[serde(default, deserialize_with = "de_null_default")]
    pub resource: PortalResource,
    #[serde(default, deserialize_with = "de_null_default")]
    pub shares: Vec<PortalShare>,
    #[serde(default, deserialize_with = "de_flex_i32_vec")]
    pub available_seasons: Vec<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalResourceDetailResponse {
    #[serde(default, deserialize_with = "de_flex_string")]
    pub code: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub msg: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub resource: PortalResource,
    #[serde(default, deserialize_with = "de_null_default")]
    pub shares: Vec<PortalShare>,
    #[serde(default, deserialize_with = "de_flex_i32_vec")]
    pub available_seasons: Vec<i32>,
    #[serde(default)]
    pub data: Option<PortalResourceDetailData>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalUnlockResult {
    #[serde(default, deserialize_with = "de_flex_string")]
    pub url: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub receive_code: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub share_kind: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub offline_type: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub cost_points: i32,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub already: bool,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub owner: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalSigninResult {
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub already_signed: bool,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub points_delta: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub points_balance: i32,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub consecutive_signin: i32,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub message: String,
}

// ============================================================================
// 4. Turnstile External Solver Gateway Client
// ============================================================================

/// External Turnstile solver gateway client supporting both sync `POST /solve` (`X-API-Key`)
/// and task-based `POST /createTask` + polling `POST /getTaskResult` (YesCaptcha / CapSolver).
#[derive(Clone)]
pub struct TurnstileSolverClient {
    endpoint: String,
    api_key: String,
    poll_interval: Duration,
    http: reqwest::Client,
}

impl TurnstileSolverClient {
    pub fn new(endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        let ep = endpoint.into().trim().trim_end_matches('/').to_owned();
        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(60));
        if is_local_or_lan_endpoint(&ep) {
            builder = builder.no_proxy();
        }
        Self {
            endpoint: ep,
            api_key: api_key.into().trim().to_owned(),
            poll_interval: Duration::from_secs(3),
            http: builder.build().unwrap_or_default(),
        }
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn is_configured(&self) -> bool {
        !self.endpoint.is_empty()
    }

    /// Delegate to user's configured external Turnstile gateway (`/solve` then `/createTask` + `/getTaskResult`).
    pub async fn solve(
        &self,
        page_url: &str,
        site_key: &str,
        action: &str,
        timeout: Duration,
    ) -> Result<String> {
        if !self.is_configured() {
            return Err(HexError::Auth("未配置 Turnstile 求解服务".into()));
        }
        let budget = timeout.clamp(Duration::from_secs(15), Duration::from_secs(120));
        let deadline = Instant::now() + budget;

        let sync_err = match self.solve_sync(page_url, site_key, action, budget).await {
            Ok(tok) if !tok.is_empty() => return Ok(tok),
            Ok(_) => Some("sync /solve returned empty token".to_owned()),
            Err(e) => Some(e.to_string()),
        };

        match self.solve_task(page_url, site_key, action, deadline).await {
            Ok(tok) if !tok.is_empty() => Ok(tok),
            Ok(_) => Err(HexError::Auth("求解服务未返回 Turnstile token".into())),
            Err(task_err) => Err(HexError::Auth(format!(
                "/solve: {}; /createTask: {task_err}",
                sync_err.unwrap_or_default()
            ))),
        }
    }

    async fn solve_sync(
        &self,
        page_url: &str,
        site_key: &str,
        action: &str,
        timeout: Duration,
    ) -> Result<String> {
        let mut payload = json!({
            "url": page_url,
            "sitekey": site_key,
            "timeout": timeout.as_secs(),
        });
        if !action.trim().is_empty() {
            payload["action"] = json!(action.trim());
        }
        let obj = self.post_json("/solve", &payload, true).await?;
        if let Some(tok) = extract_turnstile_token(&obj) {
            return Ok(tok);
        }
        Err(HexError::upstream("/solve 未返回 token"))
    }

    async fn solve_task(
        &self,
        page_url: &str,
        site_key: &str,
        action: &str,
        deadline: Instant,
    ) -> Result<String> {
        let mut task = json!({
            "type": "TurnstileTaskProxyless",
            "websiteURL": page_url,
            "websiteKey": site_key,
        });
        if !action.trim().is_empty() {
            task["action"] = json!(action.trim());
        }
        let created = self
            .post_json(
                "/createTask",
                &json!({ "clientKey": self.api_key, "task": task }),
                false,
            )
            .await?;
        let task_id = created
            .get("taskId")
            .or_else(|| created.get("task_id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        if task_id.is_empty() {
            return Err(HexError::upstream("/createTask 未返回 taskId"));
        }

        while Instant::now() < deadline {
            tokio::time::sleep(self.poll_interval).await;
            let Ok(res) = self
                .post_json(
                    "/getTaskResult",
                    &json!({ "clientKey": self.api_key, "taskId": task_id }),
                    false,
                )
                .await
            else {
                continue;
            };
            let status = res
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if status == "ready" {
                return extract_turnstile_token(&res)
                    .ok_or_else(|| HexError::upstream("求解任务完成但未返回 token"));
            }
            let err_id = res.get("errorId").and_then(Value::as_i64).unwrap_or(0);
            if err_id != 0 || status == "error" || status == "failed" {
                let msg = res
                    .get("errorDescription")
                    .or_else(|| res.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                return Err(HexError::upstream(format!("Turnstile 求解任务失败: {msg}")));
            }
        }
        Err(HexError::upstream("等待 Turnstile 求解超时"))
    }

    async fn post_json(&self, path: &str, payload: &Value, api_key_header: bool) -> Result<Value> {
        let mut req = self
            .http
            .post(format!("{}{path}", self.endpoint))
            .header("Accept", "application/json")
            .json(payload);
        if api_key_header && !self.api_key.is_empty() {
            req = req.header("X-API-Key", &self.api_key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .map_err(|e| HexError::Parse(format!("turnstile solver json: {e}")))?;
        if !status.is_success() {
            let msg = val
                .get("message")
                .or_else(|| val.get("errorDescription"))
                .and_then(Value::as_str)
                .unwrap_or("solver HTTP error");
            return Err(HexError::upstream(format!("HTTP {status}: {msg}")));
        }
        Ok(val)
    }
}

fn extract_turnstile_token(obj: &Value) -> Option<String> {
    if let Some(sol) = obj.get("solution") {
        if let Some(s) = sol.as_str()
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_owned());
        }
        if let Some(tok) = sol
            .get("token")
            .or_else(|| sol.get("gRecaptchaResponse"))
            .and_then(Value::as_str)
            && !tok.trim().is_empty()
        {
            return Some(tok.trim().to_owned());
        }
    }
    if let Some(tok) = obj
        .get("token")
        .or_else(|| obj.get("gRecaptchaResponse"))
        .and_then(Value::as_str)
        && !tok.trim().is_empty()
    {
        return Some(tok.trim().to_owned());
    }
    obj.get("data").and_then(extract_turnstile_token)
}

// ============================================================================
// 5. Persistent Local Unlock Cache & Budget Store (Asia/Shanghai day boundaries)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnlockedShareRecord {
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub share_id: i64,
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub resource_id: i64,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub account: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub share_kind: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub offline_type: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub url: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    pub receive_code: String,
    #[serde(default, deserialize_with = "de_flex_i32")]
    pub cost_points: i32,
    #[serde(default, deserialize_with = "de_flex_bool")]
    pub already_unlocked: bool,
    #[serde(default, deserialize_with = "de_flex_i64")]
    pub unlocked_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AccountCheckinState {
    #[serde(default, deserialize_with = "de_flex_string")]
    date: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    result: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default, deserialize_with = "de_null_default")]
    unlocked: BTreeMap<String, UnlockedShareRecord>,
    #[serde(default, deserialize_with = "de_null_default")]
    daily_spent: BTreeMap<String, i32>,
    #[serde(default, deserialize_with = "de_null_default")]
    account_daily_unlocks: BTreeMap<String, BTreeMap<String, i32>>,
    #[serde(default, deserialize_with = "de_null_default")]
    account_checkins: BTreeMap<String, AccountCheckinState>,
    #[serde(default, deserialize_with = "de_flex_string")]
    last_checkin_date: String,
    #[serde(default, deserialize_with = "de_flex_string")]
    last_checkin_result: String,
    #[serde(
        default,
        deserialize_with = "de_flex_string",
        skip_serializing_if = "String::is_empty"
    )]
    auth_email: String,
    #[serde(
        default,
        deserialize_with = "de_flex_string",
        skip_serializing_if = "String::is_empty"
    )]
    auth_token: String,
    #[serde(default, deserialize_with = "de_null_default")]
    auth_tokens: BTreeMap<String, String>,
}

fn fold_legacy_auth_fields(st: &mut PersistedState) {
    let legacy_email = st.auth_email.trim().to_ascii_lowercase();
    let legacy_tok = st.auth_token.trim().to_owned();
    if !legacy_email.is_empty() && !legacy_tok.is_empty() {
        st.auth_tokens.entry(legacy_email).or_insert(legacy_tok);
    }
    // Backfill share_id from map key if legacy JSON omitted share_id.
    for (k, rec) in &mut st.unlocked {
        if rec.share_id <= 0
            && let Ok(parsed) = k.trim().parse::<i64>()
        {
            rec.share_id = parsed;
        }
    }
}

/// Non-destructively merge a legacy Go plugin state (`<state_dir>/dian115/dian115/<id>.json`)
/// into the canonical Rust state (`<state_dir>/dian115/<id>.json`).
/// Returns `true` if any fields were imported or updated.
fn merge_legacy_persisted_state(dst: &mut PersistedState, mut legacy: PersistedState) -> bool {
    fold_legacy_auth_fields(&mut legacy);
    let mut changed = false;

    for (k, rec) in legacy.unlocked {
        if rec.url.trim().is_empty() {
            continue;
        }
        let key = if rec.share_id > 0 {
            rec.share_id.to_string()
        } else {
            k
        };
        let should_insert = match dst.unlocked.get(&key) {
            None => true,
            Some(existing) => {
                existing.url.trim().is_empty()
                    || (rec.unlocked_at > 0 && rec.unlocked_at > existing.unlocked_at)
            }
        };
        if should_insert {
            dst.unlocked.insert(key, rec);
            changed = true;
        }
    }

    for (date, spent) in legacy.daily_spent {
        let entry = dst.daily_spent.entry(date).or_insert(0);
        if spent > *entry {
            *entry = spent;
            changed = true;
        }
    }

    for (acct, by_date) in legacy.account_daily_unlocks {
        let acct_key = acct.trim().to_ascii_lowercase();
        if acct_key.is_empty() {
            continue;
        }
        let dst_map = dst.account_daily_unlocks.entry(acct_key).or_default();
        for (date, count) in by_date {
            let entry = dst_map.entry(date).or_insert(0);
            if count > *entry {
                *entry = count;
                changed = true;
            }
        }
    }

    for (acct, c) in legacy.account_checkins {
        let acct_key = acct.trim().to_ascii_lowercase();
        if acct_key.is_empty() || c.date.trim().is_empty() {
            continue;
        }
        let should_replace = match dst.account_checkins.get(&acct_key) {
            None => true,
            Some(cur) => {
                c.date > cur.date
                    || (c.date == cur.date
                        && cur.result.trim().is_empty()
                        && !c.result.trim().is_empty())
            }
        };
        if should_replace {
            dst.account_checkins.insert(acct_key, c);
            changed = true;
        }
    }

    if !legacy.last_checkin_date.trim().is_empty()
        && (legacy.last_checkin_date > dst.last_checkin_date
            || (legacy.last_checkin_date == dst.last_checkin_date
                && dst.last_checkin_result.trim().is_empty()
                && !legacy.last_checkin_result.trim().is_empty()))
    {
        dst.last_checkin_date = legacy.last_checkin_date;
        dst.last_checkin_result = legacy.last_checkin_result;
        changed = true;
    }

    for (email, tok) in legacy.auth_tokens {
        let norm = email.trim().to_ascii_lowercase();
        let trimmed_tok = tok.trim();
        if norm.is_empty() || trimmed_tok.is_empty() {
            continue;
        }
        let missing = dst
            .auth_tokens
            .get(&norm)
            .is_none_or(|existing| existing.trim().is_empty());
        if missing {
            dst.auth_tokens.insert(norm, trimmed_tok.to_owned());
            changed = true;
        }
    }

    changed
}

fn shanghai_date_key() -> String {
    let tz = FixedOffset::east_opt(8 * 3600).unwrap();
    Utc::now().with_timezone(&tz).format("%Y-%m-%d").to_string()
}

pub struct Dian115StateStore {
    path: Option<PathBuf>,
    state: Mutex<PersistedState>,
}

impl Dian115StateStore {
    pub fn open(state_dir: Option<&Path>, instance_id: &str) -> Self {
        let (path, legacy_path) = match state_dir.filter(|p| !p.as_os_str().is_empty()) {
            Some(dir) => {
                let safe: String = instance_id
                    .trim()
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let name = if safe.is_empty() {
                    "default".into()
                } else {
                    safe
                };
                let filename = format!("{name}.json");
                let canonical = dir.join("dian115").join(&filename);
                // Legacy Go external-plugin path: pluginhost passed `-state-dir <state_dir>/dian115`
                // and Go `sources/dian115/store.go` joined `dian115/<id>.json`.
                let legacy = dir.join("dian115").join("dian115").join(&filename);
                (Some(canonical), Some(legacy))
            }
            None => (None, None),
        };
        let mut loaded = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<PersistedState>(&raw).ok())
            .unwrap_or_default();
        fold_legacy_auth_fields(&mut loaded);

        let mut migrated_from_legacy = false;
        if let Some(ref lp) = legacy_path
            && Some(lp) != path.as_ref()
            && let Ok(raw) = std::fs::read_to_string(lp)
            && let Ok(legacy_state) = serde_json::from_str::<PersistedState>(&raw)
            && merge_legacy_persisted_state(&mut loaded, legacy_state)
        {
            migrated_from_legacy = true;
        }

        let store = Self {
            path,
            state: Mutex::new(loaded),
        };
        if migrated_from_legacy && let Ok(st) = store.state.lock() {
            store.save_locked(&st);
        }
        store
    }

    fn save_locked(&self, st: &PersistedState) {
        let Some(ref path) = self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_vec(st) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, raw).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub fn get_unlocked(&self, share_id: i64) -> Option<UnlockedShareRecord> {
        if share_id <= 0 {
            return None;
        }
        let st = self.state.lock().ok()?;
        let rec = st.unlocked.get(&share_id.to_string())?.clone();
        (!rec.url.trim().is_empty()).then_some(rec)
    }

    pub fn save_unlocked(&self, mut rec: UnlockedShareRecord) {
        if rec.share_id <= 0 || rec.url.trim().is_empty() {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if rec.unlocked_at == 0 {
            rec.unlocked_at = Utc::now().timestamp();
        }
        let today = shanghai_date_key();
        if rec.cost_points > 0 {
            *st.daily_spent.entry(today.clone()).or_insert(0) += rec.cost_points;
        }
        let acct_key = rec.account.trim().to_ascii_lowercase();
        if !acct_key.is_empty() && !rec.already_unlocked {
            *st.account_daily_unlocks
                .entry(acct_key)
                .or_default()
                .entry(today)
                .or_insert(0) += 1;
        }
        st.unlocked.insert(rec.share_id.to_string(), rec);
        self.save_locked(&st);
    }

    pub fn today_spent(&self) -> i32 {
        let today = shanghai_date_key();
        self.state
            .lock()
            .ok()
            .and_then(|st| st.daily_spent.get(&today).copied())
            .unwrap_or(0)
    }

    pub fn account_today_unlocks(&self, account_key: &str) -> i32 {
        let key = account_key.trim().to_ascii_lowercase();
        let today = shanghai_date_key();
        self.state
            .lock()
            .ok()
            .and_then(|st| st.account_daily_unlocks.get(&key)?.get(&today).copied())
            .unwrap_or(0)
    }

    pub fn unlocked_count(&self) -> usize {
        self.state.lock().map(|st| st.unlocked.len()).unwrap_or(0)
    }

    pub fn clear_unlocked(&self) -> usize {
        let Ok(mut st) = self.state.lock() else {
            return 0;
        };
        let n = st.unlocked.len();
        st.unlocked.clear();
        self.save_locked(&st);
        n
    }

    pub fn get_saved_auth_token(&self, email: &str) -> String {
        let norm = email.trim().to_ascii_lowercase();
        self.state
            .lock()
            .ok()
            .and_then(|st| st.auth_tokens.get(&norm).cloned())
            .unwrap_or_default()
    }

    pub fn save_auth_token(&self, email: &str, token: &str) {
        let tok = token.trim();
        if tok.is_empty() {
            return;
        }
        let norm = email.trim().to_ascii_lowercase();
        if let Ok(mut st) = self.state.lock() {
            st.auth_tokens.insert(norm, tok.to_owned());
            self.save_locked(&st);
        }
    }

    pub fn clear_auth_token(&self, email: &str) {
        let norm = email.trim().to_ascii_lowercase();
        if let Ok(mut st) = self.state.lock() {
            st.auth_tokens.remove(&norm);
            self.save_locked(&st);
        }
    }

    pub fn get_checkin_state(&self, account_key: &str) -> (String, String) {
        let key = account_key.trim().to_ascii_lowercase();
        self.state
            .lock()
            .ok()
            .and_then(|st| st.account_checkins.get(&key).cloned())
            .map(|c| (c.date, c.result))
            .unwrap_or_default()
    }

    pub fn save_checkin_result(&self, account_key: &str, date: &str, result: &str) {
        let key = account_key.trim().to_ascii_lowercase();
        if let Ok(mut st) = self.state.lock() {
            st.account_checkins.insert(
                key,
                AccountCheckinState {
                    date: date.to_owned(),
                    result: result.to_owned(),
                },
            );
            st.last_checkin_date = date.to_owned();
            st.last_checkin_result = result.to_owned();
            self.save_locked(&st);
        }
    }
}

// ============================================================================
// 6. Dian115 Portal Client (per account)
// ============================================================================

struct BrowserSessionState {
    portal_token: String,
    browser_proof: String,
    browser_cookie: String,
    signing_key: Option<SigningKey>,
    server_offset_ms: i64,
    session_expires_at: Option<Instant>,
    sign_with_query: bool,
    last_known_points: Option<i32>,
}

struct RateState {
    unlock_timestamps: Vec<Instant>,
    risk_cooldown_until: Option<Instant>,
    risk_cooldown_msg: String,
}

struct EntitlementsState {
    cached: Option<PortalEntitlements>,
    cached_at: Option<Instant>,
    daily_exhausted_date: String,
    big_pkg_exhausted_date: String,
}

/// Rejection metadata from `/api/portal/unlock` that did NOT charge points (safe to fail over).
#[derive(Debug)]
pub struct UnlockRejection {
    pub code: String,
    pub message: String,
    pub failover_safe: bool,
    pub source_err: Option<HexError>,
}

impl UnlockRejection {
    pub fn into_hex_error(self) -> HexError {
        if let Some(err) = self.source_err {
            return err;
        }
        match self.code.as_str() {
            "local_rate_limit" | "unlock_cooldown" => HexError::RateLimited(self.message),
            "bad_request" => HexError::InvalidInput(self.message),
            "parse_error" | "empty_url" => HexError::upstream(self.message),
            _ => HexError::RiskBlocked(self.message),
        }
    }
}

fn is_local_or_lan_endpoint(endpoint: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let low = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if low == "localhost"
        || low == "::1"
        || low == "host.docker.internal"
        || low.ends_with(".local")
        || low.ends_with(".localhost")
    {
        return true;
    }
    if let Ok(ip) = low.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    false
}

pub struct Dian115Client {
    base_url: String,
    email: String,
    password: String,
    http: reqwest::Client,
    store: Arc<Dian115StateStore>,
    solver: Option<TurnstileSolverClient>,
    turnstile_timeout: Duration,
    min_interval: Duration,
    max_unlocks_per_min: usize,
    auth: Mutex<BrowserSessionState>,
    handshake_lock: AsyncMutex<()>,
    login_lock: AsyncMutex<()>,
    request_pacer: AsyncMutex<Option<Instant>>,
    rate: Mutex<RateState>,
    entitlements: Mutex<EntitlementsState>,
    detail_cache: Mutex<HashMap<String, (PortalResourceDetailResponse, Instant)>>,
    policy_cache: Mutex<Option<(PortalPolicy, Instant)>>,
}

impl Dian115Client {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base_url: String,
        raw_token: String,
        email: String,
        password: String,
        http: reqwest::Client,
        store: Arc<Dian115StateStore>,
        solver: Option<TurnstileSolverClient>,
        turnstile_timeout: Duration,
        min_interval: Duration,
        max_unlocks_per_min: usize,
    ) -> Self {
        let mut tok = extract_portal_token(&raw_token);
        if tok.is_empty() && !email.trim().is_empty() {
            tok = store.get_saved_auth_token(&email);
        }
        Self {
            base_url: base_url.trim().trim_end_matches('/').to_owned(),
            email: email.trim().to_owned(),
            password: password.trim().to_owned(),
            http,
            store,
            solver,
            turnstile_timeout,
            min_interval,
            max_unlocks_per_min: max_unlocks_per_min.clamp(1, HARD_MAX_UNLOCKS_PER_MIN),
            auth: Mutex::new(BrowserSessionState {
                portal_token: tok,
                browser_proof: String::new(),
                browser_cookie: String::new(),
                signing_key: None,
                server_offset_ms: 0,
                session_expires_at: None,
                sign_with_query: false,
                last_known_points: None,
            }),
            handshake_lock: AsyncMutex::new(()),
            login_lock: AsyncMutex::new(()),
            request_pacer: AsyncMutex::new(None),
            rate: Mutex::new(RateState {
                unlock_timestamps: Vec::new(),
                risk_cooldown_until: None,
                risk_cooldown_msg: String::new(),
            }),
            entitlements: Mutex::new(EntitlementsState {
                cached: None,
                cached_at: None,
                daily_exhausted_date: String::new(),
                big_pkg_exhausted_date: String::new(),
            }),
            detail_cache: Mutex::new(HashMap::new()),
            policy_cache: Mutex::new(None),
        }
    }

    pub fn min_interval(&self) -> Duration {
        self.min_interval
    }

    async fn wait_request_slot(&self) -> Result<()> {
        if self.in_risk_cooldown() {
            return Err(HexError::RateLimited("颠影处于风控冷却期".into()));
        }
        if self.min_interval.is_zero() {
            return Ok(());
        }
        let mut last_slot = self.request_pacer.lock().await;
        let now = Instant::now();
        if let Some(prev) = *last_slot {
            let jitter_max_ms = (self.min_interval.as_millis() as u64) / 5;
            let jitter = if jitter_max_ms > 0 {
                Duration::from_millis(OsRng.next_u64() % (jitter_max_ms + 1))
            } else {
                Duration::ZERO
            };
            let target = prev + self.min_interval + jitter;
            if target > now {
                tokio::time::sleep(target - now).await;
            }
        }
        if self.in_risk_cooldown() {
            return Err(HexError::RateLimited("颠影处于风控冷却期".into()));
        }
        *last_slot = Some(Instant::now());
        Ok(())
    }

    pub fn has_auth_material(&self) -> bool {
        let has_tok = self
            .auth
            .lock()
            .map(|a| !a.portal_token.is_empty())
            .unwrap_or(false);
        has_tok || (!self.email.is_empty() && !self.password.is_empty())
    }

    pub fn auth_mode_label(&self) -> &'static str {
        let has_tok = self
            .auth
            .lock()
            .map(|a| !a.portal_token.is_empty())
            .unwrap_or(false);
        let has_pwd = !self.email.is_empty() && !self.password.is_empty();
        match (has_pwd, has_tok) {
            (true, true) => "email+token",
            (true, false) => "email",
            (false, true) => "token",
            (false, false) => "none",
        }
    }

    pub fn cached_entitlements(&self) -> Option<PortalEntitlements> {
        let today = shanghai_date_key();
        let es = self.entitlements.lock().ok()?;
        let ent = es.cached.as_ref()?;
        if !ent.usage.date.is_empty() && ent.usage.date != today {
            return None;
        }
        Some(ent.clone())
    }

    pub fn in_risk_cooldown(&self) -> bool {
        self.rate
            .lock()
            .ok()
            .and_then(|r| r.risk_cooldown_until)
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn unlock_ready(&self) -> bool {
        let Ok(r) = self.rate.lock() else {
            return false;
        };
        let now = Instant::now();
        if r.risk_cooldown_until.is_some_and(|u| now < u) {
            return false;
        }
        let cutoff = now.checked_sub(Duration::from_secs(60));
        let count = r
            .unlock_timestamps
            .iter()
            .filter(|&&ts| cutoff.is_none_or(|c| ts > c))
            .count();
        count < self.max_unlocks_per_min
    }

    fn reserve_unlock_slot(&self) -> Result<()> {
        let mut r = self.rate.lock().unwrap();
        let now = Instant::now();
        if let Some(until) = r.risk_cooldown_until
            && now < until
        {
            return Err(HexError::RateLimited(format!(
                "颠影风控冷却中：{}",
                r.risk_cooldown_msg
            )));
        }
        if let Some(cutoff) = now.checked_sub(Duration::from_secs(60)) {
            r.unlock_timestamps.retain(|&ts| ts > cutoff);
        }
        if r.unlock_timestamps.len() >= self.max_unlocks_per_min {
            return Err(HexError::RateLimited(format!(
                "颠影每分钟解锁频控触发（上限 {} 次/分）",
                self.max_unlocks_per_min
            )));
        }
        r.unlock_timestamps.push(now);
        Ok(())
    }

    fn trigger_cooldown(&self, dur: Duration, reason: &str) {
        if let Ok(mut r) = self.rate.lock() {
            r.risk_cooldown_until = Some(Instant::now() + dur);
            r.risk_cooldown_msg = reason.to_owned();
        }
    }

    pub fn last_known_points(&self) -> Option<i32> {
        self.auth.lock().ok().and_then(|a| a.last_known_points)
    }

    fn set_last_known_points(&self, pts: i32) {
        if let Ok(mut a) = self.auth.lock() {
            a.last_known_points = Some(pts);
        }
    }

    fn adjust_last_known_points(&self, delta: i32) {
        if let Ok(mut a) = self.auth.lock()
            && let Some(cur) = a.last_known_points
        {
            a.last_known_points = Some((cur + delta).max(0));
        }
    }

    fn invalidate_browser_session(&self) {
        if let Ok(mut a) = self.auth.lock() {
            a.browser_proof.clear();
            a.browser_cookie.clear();
            a.session_expires_at = None;
        }
    }

    fn apply_common_headers(
        &self,
        req: reqwest::RequestBuilder,
        method: &str,
        referer_path: &str,
    ) -> reqwest::RequestBuilder {
        let rpath = if referer_path.is_empty() {
            "/"
        } else {
            referer_path
        };
        let mut req = req
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header("Accept", "application/json, text/plain, */*")
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Sec-Fetch-Dest", "empty")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Site", "same-origin")
            .header("Referer", format!("{}{rpath}", self.base_url));
        if matches!(method, "POST" | "PUT" | "PATCH") {
            req = req.header("Origin", &self.base_url);
        }
        req
    }

    fn check_risk_http_status(&self, status: u16, body: &[u8]) -> Result<()> {
        if status == 429 && !is_business_unlock_limit_429(body) {
            self.trigger_cooldown(
                Duration::from_secs(DEFAULT_RISK_COOLDOWN_SECS),
                "HTTP 429 请求过于频繁",
            );
            return Err(HexError::RateLimited(
                "颠影返回 HTTP 429，已进入风控冷却".into(),
            ));
        }
        if status == 403 {
            let low = String::from_utf8_lossy(body).to_ascii_lowercase();
            if low.contains("cloudflare")
                || low.contains("just a moment")
                || low.contains("cf-mitigated")
                || serde_json::from_slice::<Value>(body).is_err()
            {
                self.trigger_cooldown(
                    Duration::from_secs(DEFAULT_RISK_COOLDOWN_SECS),
                    "HTTP 403 Cloudflare/地区拦截",
                );
                return Err(HexError::RiskBlocked(
                    "颠影返回 HTTP 403（可能触发 Cloudflare 地区拦截，请确认已配置海外代理节点）"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Two-step browser handshake:
    /// 1. `GET /api/portal/auth/browser-challenge` -> proof
    /// 2. `POST /api/portal/auth/browser-session` with ephemeral ECDSA P-256 JWK -> `__Host-portal_browser` cookie & `server_time_ms` offset
    pub async fn ensure_browser_session(&self) -> Result<()> {
        let valid = self
            .auth
            .lock()
            .map(|a| {
                !a.browser_proof.is_empty()
                    && !a.browser_cookie.is_empty()
                    && a.signing_key.is_some()
                    && a.session_expires_at.is_some_and(|e| Instant::now() < e)
            })
            .unwrap_or(false);
        if valid {
            return Ok(());
        }

        let _guard = self.handshake_lock.lock().await;
        let valid2 = self
            .auth
            .lock()
            .map(|a| {
                !a.browser_proof.is_empty()
                    && !a.browser_cookie.is_empty()
                    && a.signing_key.is_some()
                    && a.session_expires_at.is_some_and(|e| Instant::now() < e)
            })
            .unwrap_or(false);
        if valid2 {
            return Ok(());
        }

        // Step 1: browser-challenge
        let chal_resp = self
            .apply_common_headers(
                self.http.get(format!(
                    "{}/api/portal/auth/browser-challenge",
                    self.base_url
                )),
                "GET",
                "/me",
            )
            .send()
            .await
            .map_err(|e| HexError::Network(format!("browser-challenge failed: {e}")))?;
        let chal_status = chal_resp.status();
        let chal_body = chal_resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("browser-challenge read failed: {e}")))?;
        self.check_risk_http_status(chal_status.as_u16(), &chal_body)?;
        if !chal_status.is_success() {
            return Err(HexError::upstream(format!(
                "browser-challenge HTTP {chal_status}"
            )));
        }
        let chal: Value =
            serde_json::from_slice(&chal_body).map_err(|e| HexError::Parse(e.to_string()))?;
        let proof = chal
            .get("proof")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let chal_ttl = chal.get("ttl").and_then(Value::as_u64).unwrap_or(300);
        if proof.is_empty() {
            return Err(HexError::upstream("browser-challenge 未返回 proof"));
        }

        // Step 2: browser-session
        let (sk, jwk) = generate_browser_keypair();
        let sess_resp = self
            .apply_common_headers(
                self.http
                    .post(format!("{}/api/portal/auth/browser-session", self.base_url))
                    .header("X-Portal-Browser-Proof", &proof)
                    .json(&json!({ "public_jwk": jwk })),
                "POST",
                "/me",
            )
            .send()
            .await
            .map_err(|e| HexError::Network(format!("browser-session failed: {e}")))?;
        let sess_status = sess_resp.status();
        let sess_headers = sess_resp.headers().clone();
        let sess_body = sess_resp
            .bytes()
            .await
            .map_err(|e| HexError::Network(format!("browser-session read failed: {e}")))?;
        self.check_risk_http_status(sess_status.as_u16(), &sess_body)?;
        if !sess_status.is_success() {
            return Err(HexError::upstream(format!(
                "browser-session HTTP {sess_status}"
            )));
        }
        let browser_cookie = extract_cookie_from_headers(&sess_headers, "__Host-portal_browser");
        let sess: Value =
            serde_json::from_slice(&sess_body).map_err(|e| HexError::Parse(e.to_string()))?;
        if browser_cookie.is_empty() {
            return Err(HexError::upstream(
                "browser-session 未返回 __Host-portal_browser Cookie",
            ));
        }

        let server_ms = sess
            .get("server_time_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let offset_ms = if server_ms > 0 {
            server_ms - Utc::now().timestamp_millis()
        } else {
            0
        };
        let sess_ttl = sess.get("ttl").and_then(Value::as_u64).unwrap_or(chal_ttl);
        let ttl_secs = chal_ttl.min(sess_ttl).saturating_sub(60).max(60);

        if let Ok(mut a) = self.auth.lock() {
            a.browser_proof = proof;
            a.browser_cookie = browser_cookie;
            a.signing_key = Some(sk);
            a.server_offset_ms = offset_ms;
            a.session_expires_at = Some(Instant::now() + Duration::from_secs(ttl_secs));
        }
        Ok(())
    }

    pub async fn get_policy(&self) -> Result<PortalPolicy> {
        if let Ok(cache) = self.policy_cache.lock()
            && let Some((ref pol, until)) = *cache
            && Instant::now() < until
        {
            return Ok(pol.clone());
        }
        let (status, body, _) = self
            .signed_request_raw("GET", "/api/portal/auth/policy", "/login", None, false)
            .await?;
        if !(200..300).contains(&status) {
            return Err(HexError::upstream(format!("get_policy HTTP {status}")));
        }
        let pol: PortalPolicy =
            serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))?;
        if let Ok(mut cache) = self.policy_cache.lock() {
            *cache = Some((pol.clone(), Instant::now() + Duration::from_secs(300)));
        }
        Ok(pol)
    }

    pub fn invalidate_policy_cache(&self) {
        if let Ok(mut cache) = self.policy_cache.lock() {
            *cache = None;
        }
    }

    async fn acquire_turnstile_token(&self, action: &str) -> Result<String> {
        let pol = self.get_policy().await?;
        if !pol.turnstile_enabled {
            return Ok(String::new());
        }
        let site_key = pol.turnstile_site_key.trim();
        if site_key.is_empty() {
            return Err(HexError::Auth("颠影 Turnstile 策略缺少 site_key".into()));
        }
        let Some(ref solver) = self.solver else {
            return Err(HexError::Auth(
                "颠影开启了 Turnstile，请配置 turnstile_solver_url 或提供 portal_token Cookie"
                    .into(),
            ));
        };
        let page_url = format!("{}/login", self.base_url);
        solver
            .solve(&page_url, site_key, action, self.turnstile_timeout)
            .await
    }

    /// Login with email + password to `/api/portal/auth/login` and persist the 30-day `portal_token`.
    pub async fn login_with_credentials(&self) -> Result<()> {
        if self.email.is_empty() || self.password.is_empty() {
            return Err(HexError::Auth("未配置登录邮箱与密码或 portal_token".into()));
        }
        let mut status = 0u16;
        let mut body = Vec::new();
        let mut headers = reqwest::header::HeaderMap::new();
        for attempt in 0..2 {
            let turnstile_token = self.acquire_turnstile_token("portal_login").await?;
            let mut payload = json!({
                "email": self.email,
                "password": self.password,
            });
            if !turnstile_token.is_empty() {
                payload["turnstile_token"] = json!(turnstile_token);
            }
            let (st, bd, hdr) = self
                .signed_request_raw(
                    "POST",
                    "/api/portal/auth/login",
                    "/login",
                    Some(&payload),
                    false,
                )
                .await?;
            status = st;
            body = bd;
            headers = hdr;
            let probe: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let code_lower = probe
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if (code_lower == "turnstile_failed" || code_lower == "turnstile_required")
                && attempt == 0
            {
                self.invalidate_policy_cache();
                continue;
            }
            break;
        }
        let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let code = val.get("code").and_then(Value::as_str).unwrap_or("");
        if !(200..300).contains(&status) || (!code.is_empty() && code != "ok") {
            let msg = val.get("msg").and_then(Value::as_str).unwrap_or(code);
            return Err(HexError::Auth(format!(
                "颠影邮箱登录失败 (HTTP {status}): {msg}"
            )));
        }

        let mut tok = extract_cookie_from_headers(&headers, "__Host-portal_token");
        if tok.is_empty() {
            tok = extract_cookie_from_headers(&headers, "portal_token");
        }
        if tok.is_empty() {
            tok = val
                .get("token")
                .or_else(|| val.get("portal_token"))
                .or_else(|| val.pointer("/data/token"))
                .or_else(|| val.pointer("/data/portal_token"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
        }
        if tok.is_empty() {
            return Err(HexError::Auth("颠影登录成功但未提取到 portal_token".into()));
        }
        if let Ok(mut a) = self.auth.lock() {
            a.portal_token = tok.clone();
        }
        self.store.save_auth_token(&self.email, &tok);
        Ok(())
    }

    pub async fn relogin(&self) -> Result<()> {
        if self.email.is_empty() || self.password.is_empty() {
            return Err(HexError::InvalidInput("未配置邮箱密码，无法重登".into()));
        }
        if let Ok(mut a) = self.auth.lock() {
            a.portal_token.clear();
        }
        if let Ok(mut dc) = self.detail_cache.lock() {
            dc.clear();
        }
        self.store.clear_auth_token(&self.email);
        self.login_with_credentials().await
    }

    async fn ensure_auth_token(&self) -> Result<()> {
        let has_tok = self
            .auth
            .lock()
            .map(|a| !a.portal_token.is_empty())
            .unwrap_or(false);
        if has_tok {
            return Ok(());
        }
        let _guard = self.login_lock.lock().await;
        let has_tok2 = self
            .auth
            .lock()
            .map(|a| !a.portal_token.is_empty())
            .unwrap_or(false);
        if has_tok2 {
            return Ok(());
        }
        self.login_with_credentials().await
    }

    /// Execute a signed portal API request with automatic browser-proof recovery,
    /// query-sig fallback, and 401 re-login retry.
    pub async fn signed_request_raw(
        &self,
        method: &str,
        path_with_query: &str,
        referer_path: &str,
        payload: Option<&Value>,
        require_auth: bool,
    ) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap)> {
        if self.in_risk_cooldown() {
            return Err(HexError::RateLimited("颠影处于风控冷却期".into()));
        }
        if require_auth {
            Box::pin(self.ensure_auth_token()).await?;
        }

        let mut retried_proof = false;
        let mut retried_query_sig = false;
        let mut retried_auth = false;
        let has_query = path_with_query.contains('?');

        loop {
            self.ensure_browser_session().await?;
            self.wait_request_slot().await?;
            let (tok, proof, browser_cookie, sk, offset_ms, include_query) = {
                let a = self.auth.lock().unwrap();
                (
                    a.portal_token.clone(),
                    a.browser_proof.clone(),
                    a.browser_cookie.clone(),
                    a.signing_key.clone(),
                    a.server_offset_ms,
                    a.sign_with_query,
                )
            };
            let sk = sk.ok_or_else(|| HexError::Crypto("browser signing key missing".into()))?;
            let ts_ms = Utc::now().timestamp_millis() + offset_ms;
            let nonce = random_nonce_b64url(24);
            let sig =
                sign_portal_request(&sk, method, path_with_query, ts_ms, &nonce, include_query);

            let req_method =
                reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
            let mut req = self
                .http
                .request(req_method, format!("{}{path_with_query}", self.base_url));
            req = self.apply_common_headers(req, method, referer_path);
            if let Some(p) = payload {
                req = req.json(p);
            }
            let cookie_hdr = build_cookie_header(&tok, &browser_cookie);
            if !cookie_hdr.is_empty() {
                req = req.header("Cookie", cookie_hdr);
            }
            req = req
                .header("X-Portal-Browser-Proof", &proof)
                .header("X-Portal-Browser-Ts", ts_ms.to_string())
                .header("X-Portal-Browser-Nonce", &nonce)
                .header("X-Portal-Browser-Sig", &sig);

            let resp = req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("请求颠影失败: {e}")))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            let body = resp
                .bytes()
                .await
                .map_err(|e| HexError::Network(format!("读取响应失败: {e}")))?
                .to_vec();

            self.check_risk_http_status(status, &body)?;

            let env_code = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("code")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                })
                .unwrap_or_default();

            if has_query
                && matches!(
                    env_code.as_str(),
                    "browser_sig_invalid" | "browser_proof_invalid"
                )
                && !retried_query_sig
            {
                retried_query_sig = true;
                if let Ok(mut a) = self.auth.lock() {
                    a.sign_with_query = !include_query;
                }
                continue;
            }
            if is_browser_proof_error(&env_code) && !retried_proof {
                retried_proof = true;
                self.invalidate_browser_session();
                continue;
            }
            if require_auth && (status == 401 || is_auth_token_error(&env_code)) {
                if !retried_auth && !self.email.is_empty() && !self.password.is_empty() {
                    retried_auth = true;
                    let _guard = self.login_lock.lock().await;
                    let already_refreshed = self
                        .auth
                        .lock()
                        .map(|a| !a.portal_token.is_empty() && a.portal_token != tok)
                        .unwrap_or(false);
                    if !already_refreshed {
                        if let Ok(mut a) = self.auth.lock() {
                            a.portal_token.clear();
                        }
                        self.store.clear_auth_token(&self.email);
                        Box::pin(self.login_with_credentials()).await?;
                    }
                    continue;
                }
                return Err(HexError::Auth(format!(
                    "颠影登录态已失效 (HTTP {status} / {env_code})"
                )));
            }
            return Ok((status, body, headers));
        }
    }

    pub async fn get_me(&self) -> Result<PortalMeResponse> {
        let (status, body, _) = self
            .signed_request_raw("GET", "/api/portal/me", "/me", None, true)
            .await?;
        let out: PortalMeResponse =
            serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))?;
        if !(200..300).contains(&status) || (!out.code.is_empty() && out.code != "ok") {
            return Err(HexError::upstream(format!(
                "获取颠影账号信息失败 (HTTP {status}): {}",
                out.msg
            )));
        }
        self.set_last_known_points(out.user.points);
        Ok(out)
    }

    pub async fn get_entitlements(&self, force: bool) -> Result<PortalEntitlements> {
        let today = shanghai_date_key();
        if !force
            && let Ok(es) = self.entitlements.lock()
            && let (Some(ent), Some(at)) = (&es.cached, es.cached_at)
            && at.elapsed() < Duration::from_secs(DEFAULT_ENTITLEMENTS_TTL_SECS)
            && (ent.usage.date.is_empty() || ent.usage.date == today)
        {
            return Ok(ent.clone());
        }
        let (status, body, _) = self
            .signed_request_raw("GET", "/api/portal/me/entitlements", "/me", None, true)
            .await?;
        if status == 404 || status == 405 {
            return Err(HexError::Unsupported(
                "entitlements endpoint unsupported".into(),
            ));
        }
        let val: Value =
            serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))?;
        let code = val.get("code").and_then(Value::as_str).unwrap_or("");
        if !(200..300).contains(&status) || (!code.is_empty() && code != "ok") {
            return Err(HexError::upstream(format!("entitlements HTTP {status}")));
        }
        let mut ent: PortalEntitlements =
            serde_json::from_value(val.get("entitlements").cloned().unwrap_or(Value::Null))
                .map_err(|e| HexError::Parse(e.to_string()))?;
        if ent.usage.date.is_empty() {
            ent.usage.date = today.clone();
        }
        if let Ok(mut es) = self.entitlements.lock() {
            if ent.usage.date.is_empty() || ent.usage.date == today {
                if ent.benefits.unlock_daily >= 0 && ent.remaining.unlock_daily <= 0 {
                    es.daily_exhausted_date = today.clone();
                } else if es.daily_exhausted_date == today
                    && (ent.benefits.unlock_daily < 0
                        || ent.remaining.unlock_daily > 0
                        || ent.remaining.unlock_daily < 0)
                {
                    es.daily_exhausted_date = String::new();
                }
                if ent.benefits.big_package_daily >= 0 && ent.remaining.big_package_daily <= 0 {
                    es.big_pkg_exhausted_date = today;
                } else if es.big_pkg_exhausted_date == today
                    && (ent.benefits.big_package_daily < 0
                        || ent.remaining.big_package_daily > 0
                        || ent.remaining.big_package_daily < 0)
                {
                    es.big_pkg_exhausted_date = String::new();
                }
            }
            es.cached = Some(ent.clone());
            es.cached_at = Some(Instant::now());
        }
        Ok(ent)
    }

    pub fn check_daily_unlock_quota(
        &self,
        is_big_package: bool,
        reserve: i32,
        enforce_reserve: bool,
    ) -> std::result::Result<(i32, i32, bool), String> {
        let today = shanghai_date_key();
        let Ok(es) = self.entitlements.lock() else {
            return Ok((0, 0, false));
        };
        if es.daily_exhausted_date == today {
            return Err("今日解锁次数已达上限".into());
        }
        if is_big_package && es.big_pkg_exhausted_date == today {
            return Err("今日大包解锁次数已达上限".into());
        }
        let Some(ref ent) = es.cached else {
            return Ok((0, 0, false));
        };
        if !ent.usage.date.is_empty() && ent.usage.date != today {
            return Ok((0, 0, false));
        }
        let u_lim = ent.benefits.unlock_daily;
        let u_rem = ent.remaining.unlock_daily;
        if u_lim >= 0 && u_rem <= 0 {
            return Err(format!("今日解锁已达上限（{}/{u_lim}）", ent.usage.unlocks));
        }
        if enforce_reserve && reserve > 0 && u_lim >= 0 && u_rem <= reserve {
            return Err(format!(
                "今日剩余解锁 {u_rem} 次，触发每日预留保护（保留 {reserve} 次）"
            ));
        }
        if is_big_package {
            let bp_lim = ent.benefits.big_package_daily;
            let bp_rem = ent.remaining.big_package_daily;
            if bp_lim >= 0 && bp_rem <= 0 {
                return Err(format!(
                    "今日大包额度已耗尽（{}/{bp_lim}）",
                    ent.usage.big_package_unlocks
                ));
            }
            let eff = if bp_lim < 0 || (u_lim >= 0 && u_rem < bp_rem) {
                u_rem
            } else {
                bp_rem
            };
            return Ok((eff, ent.usage.big_package_unlocks, true));
        }
        let eff = if u_lim < 0 { -1 } else { u_rem };
        Ok((eff, ent.usage.unlocks, true))
    }

    fn record_unlock_usage(&self, is_big_package: bool, already: bool) {
        if already {
            return;
        }
        let today = shanghai_date_key();
        if let Ok(mut es) = self.entitlements.lock() {
            let mut mark_daily = false;
            let mut mark_big = false;
            if let Some(ref mut ent) = es.cached
                && (ent.usage.date.is_empty() || ent.usage.date == today)
            {
                ent.usage.unlocks += 1;
                if ent.benefits.unlock_daily >= 0 && ent.remaining.unlock_daily > 0 {
                    ent.remaining.unlock_daily -= 1;
                    if ent.remaining.unlock_daily == 0 {
                        mark_daily = true;
                    }
                }
                if is_big_package {
                    ent.usage.big_package_unlocks += 1;
                    if ent.benefits.big_package_daily >= 0 && ent.remaining.big_package_daily > 0 {
                        ent.remaining.big_package_daily -= 1;
                        if ent.remaining.big_package_daily == 0 {
                            mark_big = true;
                        }
                    }
                }
            }
            if mark_daily {
                es.daily_exhausted_date = today.clone();
            }
            if mark_big {
                es.big_pkg_exhausted_date = today;
            }
        }
    }

    pub async fn get_resource_detail(
        &self,
        media_type: &str,
        tmdb_id: i64,
        season: i32,
    ) -> Result<PortalResourceDetailResponse> {
        let mt = normalize_media_type(media_type);
        let s = if mt != "tv" {
            0
        } else if season <= 0 {
            1
        } else {
            season
        };
        let key = encode_resource_key("tmdb", mt, tmdb_id, s);
        self.get_resource_detail_by_key(&key).await
    }

    pub async fn get_resource_detail_by_id(
        &self,
        resource_id: i64,
    ) -> Result<PortalResourceDetailResponse> {
        if resource_id <= 0 {
            return Err(HexError::InvalidInput("无效的颠影资源 ID".into()));
        }
        self.get_resource_detail_by_key(&resource_by_id_key(resource_id))
            .await
    }

    pub async fn get_resource_detail_by_key(
        &self,
        key: &str,
    ) -> Result<PortalResourceDetailResponse> {
        if let Ok(cache) = self.detail_cache.lock()
            && let Some((resp, expires)) = cache.get(key)
            && Instant::now() < *expires
        {
            return Ok(resp.clone());
        }
        let path = format!(
            "/api/portal/resource-detail?key={}",
            urlencoding::encode(key)
        );
        let referer = format!("/r/{key}");
        let (status, body, _) = self
            .signed_request_raw("GET", &path, &referer, None, true)
            .await?;
        if status == 404 {
            return Ok(PortalResourceDetailResponse {
                code: "ok".into(),
                ..Default::default()
            });
        }
        let mut out: PortalResourceDetailResponse =
            serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))?;
        if let Some(ref data) = out.data {
            if out.shares.is_empty() && !data.shares.is_empty() {
                out.shares = data.shares.clone();
            }
            if out.resource.id == 0 && data.resource.id != 0 {
                out.resource = data.resource.clone();
            }
            if out.available_seasons.is_empty() && !data.available_seasons.is_empty() {
                out.available_seasons = data.available_seasons.clone();
            }
        }
        if out.code.eq_ignore_ascii_case("not_found") {
            return Ok(PortalResourceDetailResponse {
                code: "ok".into(),
                ..Default::default()
            });
        }
        if !(200..300).contains(&status)
            || (!out.code.is_empty() && !out.code.eq_ignore_ascii_case("ok"))
        {
            return Err(HexError::upstream(format!(
                "查询颠影资源失败 (HTTP {status}): {}",
                out.msg
            )));
        }
        if let Ok(mut cache) = self.detail_cache.lock() {
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(
                key.to_owned(),
                (
                    out.clone(),
                    Instant::now() + Duration::from_secs(DEFAULT_DETAIL_CACHE_TTL_SECS),
                ),
            );
        }
        Ok(out)
    }

    pub async fn unlock_share(
        &self,
        share_id: i64,
        resource_id: i64,
    ) -> std::result::Result<PortalUnlockResult, UnlockRejection> {
        if share_id <= 0 {
            return Err(UnlockRejection {
                code: "bad_request".into(),
                message: "无效的 share_id".into(),
                failover_safe: false,
                source_err: None,
            });
        }
        if let Err(e) = self.reserve_unlock_slot() {
            return Err(UnlockRejection {
                code: "local_rate_limit".into(),
                message: e.to_string(),
                failover_safe: true,
                source_err: Some(e),
            });
        }
        let mut status = 0u16;
        let mut body = Vec::new();
        for attempt in 0..2 {
            let turnstile_tok = self
                .acquire_turnstile_token("portal_unlock")
                .await
                .map_err(|e| UnlockRejection {
                    code: "turnstile_failed".into(),
                    message: e.to_string(),
                    failover_safe: false,
                    source_err: Some(e),
                })?;
            let mut req_body = json!({ "share_id": share_id });
            if resource_id > 0 {
                req_body["resource_id"] = json!(resource_id);
            }
            if !turnstile_tok.is_empty() {
                req_body["turnstile_token"] = json!(turnstile_tok);
            }

            let (st, bd, _) = self
                .signed_request_raw(
                    "POST",
                    "/api/portal/unlock",
                    &share_page_path(share_id),
                    Some(&req_body),
                    true,
                )
                .await
                .map_err(|e| UnlockRejection {
                    code: "request_error".into(),
                    message: e.to_string(),
                    failover_safe: false,
                    source_err: Some(e),
                })?;
            status = st;
            body = bd;
            let probe: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let code_lower = probe
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if (code_lower == "turnstile_failed" || code_lower == "turnstile_required")
                && attempt == 0
            {
                self.invalidate_policy_cache();
                continue;
            }
            break;
        }

        let raw: Value = serde_json::from_slice(&body).map_err(|e| UnlockRejection {
            code: "parse_error".into(),
            message: e.to_string(),
            failover_safe: false,
            source_err: None,
        })?;
        let code = raw
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let msg = raw
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();

        if !(200..300).contains(&status) || (!code.is_empty() && code != "ok") {
            let today = shanghai_date_key();
            let is_bp_limit = (code.contains("big_package")
                && (code.contains("limit") || code.contains("quota")))
                || (msg.contains("大包") && (msg.contains("上限") || msg.contains("耗尽")));
            let is_daily = is_bp_limit
                || code == "unlock_daily_limit"
                || code.contains("daily_limit")
                || msg.contains("今日解锁次数已达上限");
            if is_daily {
                if let Ok(mut es) = self.entitlements.lock() {
                    if is_bp_limit {
                        es.big_pkg_exhausted_date = today;
                    } else {
                        es.daily_exhausted_date = today;
                    }
                }
                return Err(UnlockRejection {
                    code,
                    message: if msg.is_empty() {
                        "今日解锁已达上限".into()
                    } else {
                        msg
                    },
                    failover_safe: true,
                    source_err: None,
                });
            }
            if code == "points_insufficient" || msg.contains("积分不足") {
                return Err(UnlockRejection {
                    code,
                    message: if msg.is_empty() {
                        "积分不足".into()
                    } else {
                        msg
                    },
                    failover_safe: true,
                    source_err: None,
                });
            }
            if code == "unlock_cooldown" || msg.contains("解锁冷却") {
                self.trigger_cooldown(Duration::from_secs(15), "解锁冷却中");
                return Err(UnlockRejection {
                    code,
                    message: if msg.is_empty() {
                        "解锁冷却中".into()
                    } else {
                        msg
                    },
                    failover_safe: true,
                    source_err: None,
                });
            }
            return Err(UnlockRejection {
                code,
                message: if msg.is_empty() {
                    format!("颠影解锁失败 HTTP {status}")
                } else {
                    msg
                },
                failover_safe: false,
                source_err: None,
            });
        }

        let payload = raw.get("payload").unwrap_or(&Value::Null);
        let unlock = raw.get("unlock").unwrap_or(&Value::Null);
        let raw_url = first_non_empty(&[
            payload.get("url_115").and_then(Value::as_str).unwrap_or(""),
            payload.get("url").and_then(Value::as_str).unwrap_or(""),
            payload.get("magnet").and_then(Value::as_str).unwrap_or(""),
            payload.get("ed2k").and_then(Value::as_str).unwrap_or(""),
            raw.get("url_115").and_then(Value::as_str).unwrap_or(""),
            raw.get("url").and_then(Value::as_str).unwrap_or(""),
        ]);
        let share_code = first_non_empty(&[
            payload
                .get("share_code")
                .and_then(Value::as_str)
                .unwrap_or(""),
            raw.get("share_code").and_then(Value::as_str).unwrap_or(""),
        ]);
        let rc_raw = first_non_empty(&[
            payload
                .get("receive_code")
                .and_then(Value::as_str)
                .unwrap_or(""),
            raw.get("receive_code")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ]);
        let (resolved_url, receive_code) = normalize_unlocked_link(&raw_url, &share_code, &rc_raw);
        if resolved_url.is_empty() {
            return Err(UnlockRejection {
                code: "empty_url".into(),
                message: "颠影解锁成功但未返回有效链接".into(),
                failover_safe: false,
                source_err: None,
            });
        }

        let already = raw.get("already").and_then(Value::as_bool).unwrap_or(false)
            || raw.get("owner").and_then(Value::as_bool).unwrap_or(false)
            || unlock
                .get("already")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || unlock
                .get("owner")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || unlock
                .get("is_unlocked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let cost = unlock
            .get("cost_points")
            .or_else(|| raw.get("cost_points"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        if cost > 0 {
            self.adjust_last_known_points(-cost);
        }

        Ok(PortalUnlockResult {
            url: resolved_url,
            receive_code,
            share_kind: payload
                .get("share_kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase(),
            offline_type: payload
                .get("offline_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase(),
            cost_points: cost.max(0),
            already,
            owner: raw.get("owner").and_then(Value::as_bool).unwrap_or(false)
                || unlock
                    .get("owner")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
        })
    }

    pub async fn signin(&self, mode: &str) -> Result<PortalSigninResult> {
        let mode_norm = if mode.trim().eq_ignore_ascii_case("lucky") {
            "lucky"
        } else {
            "normal"
        };
        let (status, body, _) = self
            .signed_request_raw(
                "POST",
                "/api/portal/signin",
                "/me/signin",
                Some(&json!({ "mode": mode_norm })),
                true,
            )
            .await?;
        let val: Value =
            serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))?;
        let code = val
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let msg = val.get("msg").and_then(Value::as_str).unwrap_or("").trim();
        if code == "already_signed" || msg.contains("已签到") {
            let balance = val
                .get("points_balance")
                .or_else(|| val.get("balance"))
                .or_else(|| val.pointer("/user/points"))
                .and_then(Value::as_i64)
                .map(|n| n as i32)
                .filter(|&n| n > 0)
                .or_else(|| self.last_known_points())
                .unwrap_or(0);
            let streak = val
                .get("consecutive_signin")
                .or_else(|| val.get("streak"))
                .or_else(|| val.pointer("/user/consecutive_signin"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            if balance > 0 {
                self.set_last_known_points(balance);
            }
            return Ok(PortalSigninResult {
                already_signed: true,
                points_delta: 0,
                points_balance: balance,
                consecutive_signin: streak,
                message: if msg.is_empty() {
                    "今日已签到".into()
                } else {
                    msg.to_owned()
                },
            });
        }
        if !(200..300).contains(&status) || (!code.is_empty() && code != "ok") {
            return Err(HexError::upstream(format!(
                "颠影签到失败 (HTTP {status}): {msg}"
            )));
        }
        let delta = val
            .get("points_delta")
            .or_else(|| val.get("reward"))
            .or_else(|| val.get("points"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let balance = val
            .get("points_balance")
            .or_else(|| val.get("balance"))
            .or_else(|| val.pointer("/user/points"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        let streak = val
            .get("consecutive_signin")
            .or_else(|| val.get("streak"))
            .or_else(|| val.pointer("/user/consecutive_signin"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32;
        if balance > 0 {
            self.set_last_known_points(balance);
        } else if delta > 0 {
            self.adjust_last_known_points(delta);
        }
        let message = if delta > 0 {
            format!("签到成功（+{delta} 积分）")
        } else if !msg.is_empty() {
            msg.to_owned()
        } else {
            "签到成功".into()
        };
        Ok(PortalSigninResult {
            already_signed: false,
            points_delta: delta,
            points_balance: balance,
            consecutive_signin: streak,
            message,
        })
    }

    pub async fn list_big_packages(&self, params: &Value) -> Result<Value> {
        let mut qp = vec!["kind=big_package".to_owned()];
        for (k, def) in [("sort", "new"), ("page", "1"), ("size", "16")] {
            let v = params
                .get(k)
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| def.to_owned());
            qp.push(format!("{k}={}", urlencoding::encode(&v)));
        }
        for k in [
            "q",
            "unlock_state",
            "min_cost",
            "max_cost",
            "min_size_gb",
            "max_size_gb",
            "published_days",
        ] {
            if let Some(v) = params.get(k) {
                let s = match v {
                    Value::String(s) => s.trim().to_owned(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                if !s.is_empty() {
                    qp.push(format!("{k}={}", urlencoding::encode(&s)));
                }
            }
        }
        let path = format!("/api/portal/resources?{}", qp.join("&"));
        let (status, body, _) = self
            .signed_request_raw("GET", &path, "/big-packages", None, true)
            .await?;
        if !(200..300).contains(&status) {
            return Err(HexError::upstream(format!("big_packages HTTP {status}")));
        }
        serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))
    }

    pub async fn list_collections(&self, params: &Value) -> Result<Value> {
        let mut qp = Vec::new();
        for (k, def) in [("sort", "updated"), ("page", "1"), ("size", "30")] {
            let v = params
                .get(k)
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| def.to_owned());
            qp.push(format!("{k}={}", urlencoding::encode(&v)));
        }
        for k in ["q", "min_items", "max_items", "updated_days"] {
            if let Some(v) = params.get(k) {
                let s = match v {
                    Value::String(s) => s.trim().to_owned(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                if !s.is_empty() {
                    qp.push(format!("{k}={}", urlencoding::encode(&s)));
                }
            }
        }
        let path = format!("/api/portal/collections?{}", qp.join("&"));
        let (status, body, _) = self
            .signed_request_raw("GET", &path, "/collections", None, true)
            .await?;
        if !(200..300).contains(&status) {
            return Err(HexError::upstream(format!("collections HTTP {status}")));
        }
        serde_json::from_slice(&body).map_err(|e| HexError::Parse(e.to_string()))
    }

    pub async fn get_collection_detail(&self, collection_id: i64) -> Result<(Value, Value)> {
        if collection_id <= 0 {
            return Err(HexError::InvalidInput("无效的片单 ID".into()));
        }
        let referer = format!("/collections/{collection_id}");
        let (s1, b1, _) = self
            .signed_request_raw(
                "GET",
                &format!("/api/portal/collections/{collection_id}"),
                &referer,
                None,
                true,
            )
            .await?;
        if !(200..300).contains(&s1) {
            return Err(HexError::upstream(format!("collection detail HTTP {s1}")));
        }
        let (s2, b2, _) = self
            .signed_request_raw(
                "GET",
                &format!("/api/portal/collections/{collection_id}/items"),
                &referer,
                None,
                true,
            )
            .await?;
        if !(200..300).contains(&s2) {
            return Err(HexError::upstream(format!("collection items HTTP {s2}")));
        }
        let col: Value = serde_json::from_slice(&b1).map_err(|e| HexError::Parse(e.to_string()))?;
        let items: Value =
            serde_json::from_slice(&b2).map_err(|e| HexError::Parse(e.to_string()))?;
        Ok((col, items))
    }
}

// ============================================================================
// 7. Multi-Account Pool & Full Dian115Source
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Dian115AccountSpec {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: String,
}

/// Full configuration for authentic Dian115 (MADREEL) `Dian115Source`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dian115Config {
    pub id: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: String,
    /// Multi-account specs or newline-delimited `email|password|token` text.
    #[serde(default)]
    pub accounts: Vec<Dian115AccountSpec>,
    #[serde(default)]
    pub accounts_text: String,
    #[serde(default)]
    pub turnstile_solver_url: String,
    #[serde(default)]
    pub turnstile_solver_key: String,
    #[serde(default = "default_turnstile_timeout")]
    pub turnstile_timeout_sec: u64,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub auto_unlock_paid: bool,
    #[serde(default = "default_max_cost")]
    pub max_unlock_cost_per_item: i32,
    #[serde(default = "default_daily_budget")]
    pub daily_point_budget: i32,
    #[serde(default = "default_min_reserve")]
    pub min_points_reserve: i32,
    #[serde(default)]
    pub daily_unlock_reserve: i32,
    #[serde(default = "default_true")]
    pub include_offline: bool,
    #[serde(default = "default_signin_mode")]
    pub signin_mode: String,
    #[serde(default = "default_min_interval_sec")]
    pub min_interval_sec: f64,
    #[serde(default = "default_max_unlocks_min")]
    pub max_unlocks_per_min: usize,
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
}

fn default_base_url() -> String {
    DEFAULT_DIAN115_BASE_URL.into()
}
fn default_turnstile_timeout() -> u64 {
    DEFAULT_TURNSTILE_TIMEOUT_SECS
}
fn default_max_cost() -> i32 {
    10
}
fn default_daily_budget() -> i32 {
    30
}
fn default_min_reserve() -> i32 {
    50
}
fn default_true() -> bool {
    true
}
fn default_signin_mode() -> String {
    "normal".into()
}
fn default_min_interval_sec() -> f64 {
    DEFAULT_MIN_INTERVAL_SEC
}
fn default_max_unlocks_min() -> usize {
    DEFAULT_MAX_UNLOCKS_PER_MIN
}

impl Default for Dian115Config {
    fn default() -> Self {
        Self {
            id: "dian115".into(),
            base_url: default_base_url(),
            email: String::new(),
            password: String::new(),
            token: String::new(),
            accounts: Vec::new(),
            accounts_text: String::new(),
            turnstile_solver_url: String::new(),
            turnstile_solver_key: String::new(),
            turnstile_timeout_sec: default_turnstile_timeout(),
            proxy_url: String::new(),
            insecure_tls: false,
            auto_unlock_paid: false,
            max_unlock_cost_per_item: default_max_cost(),
            daily_point_budget: default_daily_budget(),
            min_points_reserve: default_min_reserve(),
            daily_unlock_reserve: 0,
            include_offline: true,
            signin_mode: default_signin_mode(),
            min_interval_sec: default_min_interval_sec(),
            max_unlocks_per_min: default_max_unlocks_min(),
            state_dir: None,
        }
    }
}

impl Dian115Config {
    /// Build a `Dian115Config` from a `PluginInstanceConfig`, reading BOTH Go-canonical
    /// `extra["accounts"]` (string lines OR YAML array of strings/objects) AND legacy
    /// `extra["accounts_text"]` so multi-account pools are never dropped.
    pub fn from_plugin_instance(
        inst: &PluginInstanceConfig,
        system_proxy: Option<&str>,
        state_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let yaml_str = |key: &str| -> String {
            match inst.extra.get(key) {
                Some(serde_yaml_ng::Value::String(s)) => s.trim().to_owned(),
                Some(serde_yaml_ng::Value::Number(n)) => n.to_string(),
                Some(serde_yaml_ng::Value::Bool(b)) => b.to_string(),
                _ => String::new(),
            }
        };
        let yaml_bool = |key: &str, default: bool| -> bool {
            match inst.extra.get(key) {
                Some(serde_yaml_ng::Value::Bool(b)) => *b,
                Some(serde_yaml_ng::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
                Some(serde_yaml_ng::Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        default
                    } else {
                        t.eq_ignore_ascii_case("true") || t == "1"
                    }
                }
                _ => default,
            }
        };
        let yaml_i64 = |key: &str, default: i64| -> i64 {
            match inst.extra.get(key) {
                Some(serde_yaml_ng::Value::Number(n)) => n.as_i64().unwrap_or(default),
                Some(serde_yaml_ng::Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
                _ => default,
            }
        };
        let yaml_f64 = |key: &str, default: f64| -> f64 {
            match inst.extra.get(key) {
                Some(serde_yaml_ng::Value::Number(n)) => n.as_f64().unwrap_or(default),
                Some(serde_yaml_ng::Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
                _ => default,
            }
        };

        let mut accounts = Vec::new();
        let mut seen = HashSet::new();
        for key in ["accounts", "accounts_text"] {
            if let Some(val) = inst.extra.get(key) {
                for spec in parse_yaml_account_value(val)? {
                    let dk = account_dedup_key(&spec.email, &spec.token);
                    if seen.insert(dk) {
                        accounts.push(spec);
                    }
                }
            }
        }

        let proxy_url = {
            let p1 = yaml_str("proxy_url");
            if !p1.is_empty() {
                p1
            } else {
                let p2 = yaml_str("proxy");
                if !p2.is_empty() {
                    p2
                } else if inst.wants_system_proxy() {
                    system_proxy.unwrap_or("").trim().to_owned()
                } else {
                    String::new()
                }
            }
        };

        let token = if !inst.token.trim().is_empty() {
            inst.token.trim().to_owned()
        } else {
            let t = yaml_str("token");
            if !t.is_empty() {
                t
            } else {
                yaml_str("api_key")
            }
        };
        let email = if !inst.username.trim().is_empty() {
            inst.username.trim().to_owned()
        } else {
            yaml_str("email")
        };
        let password = if !inst.password.trim().is_empty() {
            inst.password.clone()
        } else {
            yaml_str("password")
        };
        let base_url = if !inst.base_url.trim().is_empty() {
            inst.base_url.trim().to_owned()
        } else {
            let bu = yaml_str("base_url");
            if bu.is_empty() {
                default_base_url()
            } else {
                bu
            }
        };

        Ok(Self {
            id: if inst.id.trim().is_empty() {
                "dian115".into()
            } else {
                inst.id.trim().to_owned()
            },
            base_url,
            email,
            password,
            token,
            accounts,
            accounts_text: String::new(),
            turnstile_solver_url: yaml_str("turnstile_solver_url"),
            turnstile_solver_key: yaml_str("turnstile_solver_key"),
            turnstile_timeout_sec: yaml_i64(
                "turnstile_timeout_sec",
                default_turnstile_timeout() as i64,
            )
            .max(15) as u64,
            proxy_url,
            insecure_tls: inst.insecure_tls || yaml_bool("insecure_tls", false),
            auto_unlock_paid: yaml_bool("auto_unlock_paid", false),
            max_unlock_cost_per_item: yaml_i64(
                "max_unlock_cost_per_item",
                default_max_cost() as i64,
            ) as i32,
            daily_point_budget: yaml_i64("daily_point_budget", default_daily_budget() as i64)
                as i32,
            min_points_reserve: yaml_i64("min_points_reserve", default_min_reserve() as i64) as i32,
            daily_unlock_reserve: yaml_i64("daily_unlock_reserve", 0) as i32,
            include_offline: yaml_bool("include_offline", true),
            signin_mode: {
                let m = yaml_str("signin_mode");
                if m.is_empty() {
                    default_signin_mode()
                } else {
                    m
                }
            },
            min_interval_sec: {
                let raw = yaml_f64("min_interval_sec", DEFAULT_MIN_INTERVAL_SEC);
                if raw.is_finite() {
                    raw.max(MIN_INTERVAL_FLOOR_SEC)
                } else {
                    DEFAULT_MIN_INTERVAL_SEC
                }
            },
            max_unlocks_per_min: yaml_i64("max_unlocks_per_min", default_max_unlocks_min() as i64)
                .clamp(1, HARD_MAX_UNLOCKS_PER_MIN as i64)
                as usize,
            state_dir,
        })
    }
}

fn parse_yaml_account_value(val: &serde_yaml_ng::Value) -> Result<Vec<Dian115AccountSpec>> {
    match val {
        serde_yaml_ng::Value::Null => Ok(Vec::new()),
        serde_yaml_ng::Value::String(s) => {
            if s.trim().is_empty() {
                Ok(Vec::new())
            } else {
                parse_extra_account_lines(s)
            }
        }
        serde_yaml_ng::Value::Sequence(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    serde_yaml_ng::Value::String(line) => {
                        if !line.trim().is_empty() {
                            out.extend(parse_extra_account_lines(line)?);
                        }
                    }
                    serde_yaml_ng::Value::Mapping(map) => {
                        let get_s = |k: &str| -> String {
                            map.get(serde_yaml_ng::Value::String(k.to_owned()))
                                .and_then(serde_yaml_ng::Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_owned()
                        };
                        let email = get_s("email");
                        let password = get_s("password");
                        let token = {
                            let t = get_s("token");
                            if !t.is_empty() { t } else { get_s("cookie") }
                        };
                        if !email.is_empty() || !token.is_empty() {
                            out.push(Dian115AccountSpec {
                                email,
                                password,
                                token,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

pub struct Dian115Account {
    pub key: String,
    pub label: String,
    pub email: String,
    pub is_primary: bool,
    pub client: Arc<Dian115Client>,
}

#[derive(Debug, Clone)]
struct KnownShareMeta {
    resource_id: i64,
    share_kind: String,
    offline_type: String,
    unlock_cost: i32,
    is_unlocked: bool,
    is_big_package: bool,
}

/// Parse multi-account textarea lines (`email|password` or `email|password|portal_token`).
pub fn parse_extra_account_lines(raw: &str) -> Result<Vec<Dian115AccountSpec>> {
    let norm = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('｜', "|");
    let mut out = Vec::new();
    for (idx, line) in norm.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = if trimmed.contains('|') {
            trimmed.split('|').collect()
        } else if trimmed.contains('\t') {
            trimmed.split('\t').collect()
        } else {
            vec![trimmed]
        };
        if parts.len() < 2 {
            return Err(HexError::InvalidInput(format!(
                "第 {} 行格式无效（应为 邮箱|密码 或 邮箱|密码|Cookie）",
                idx + 1
            )));
        }
        let email = parts[0].trim().to_owned();
        let password = parts[1].trim().to_owned();
        let token = if parts.len() >= 3 {
            parts[2..].join("|").trim().to_owned()
        } else {
            String::new()
        };
        if email.is_empty() && token.is_empty() {
            return Err(HexError::InvalidInput(format!("第 {} 行缺少邮箱", idx + 1)));
        }
        if password.is_empty() && token.is_empty() {
            return Err(HexError::InvalidInput(format!(
                "第 {} 行缺少密码或 Cookie",
                idx + 1
            )));
        }
        out.push(Dian115AccountSpec {
            email,
            password,
            token,
        });
    }
    Ok(out)
}

/// Dian115 (MADREEL `https://m.dian115.com`) 115 share & offline index source
/// with optional legacy Nullbr compatibility fallback.
pub struct Dian115Source {
    id: String,
    base_url: String,
    /// Legacy Nullbr fallback credentials (only used when `app_id` is explicitly set with a non-dian115 URL).
    nullbr_app_id: String,
    nullbr_api_key: String,
    http: reqwest::Client,
    accounts: Vec<Dian115Account>,
    store: Arc<Dian115StateStore>,
    auto_unlock_paid: bool,
    max_unlock_cost_per_item: i32,
    daily_point_budget: i32,
    min_points_reserve: i32,
    daily_unlock_reserve: i32,
    include_offline: bool,
    signin_mode: String,
    known_shares: Mutex<HashMap<i64, KnownShareMeta>>,
}

impl Dian115Source {
    /// Backwards-compatible constructor.
    /// Defaults to authentic Dian115 MADREEL protocol (`https://m.dian115.com`, treating `api_key`
    /// as `portal_token` Cookie). Only falls back to legacy Nullbr mode if `app_id` is non-empty
    /// and `base_url` points to a Nullbr endpoint (not `dian115`).
    pub fn new(
        id: impl Into<String>,
        base_url: impl Into<String>,
        app_id: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        let id_str = id.into();
        let raw_base = base_url.into();
        let base = if raw_base.trim().is_empty() {
            DEFAULT_DIAN115_BASE_URL.to_owned()
        } else {
            raw_base.trim().trim_end_matches('/').to_owned()
        };
        let app_id_str = app_id.into().trim().to_owned();
        let api_key_str = api_key.into().trim().to_owned();
        let http = configure_http_client(20, None, false, Some(DEFAULT_USER_AGENT), false)
            .unwrap_or_default();
        let store = Arc::new(Dian115StateStore::open(None, &id_str));

        let use_nullbr = !app_id_str.is_empty() && !base.to_ascii_lowercase().contains("dian115");
        let accounts = if !use_nullbr {
            let client = Arc::new(Dian115Client::new(
                base.clone(),
                api_key_str.clone(),
                String::new(),
                String::new(),
                http.clone(),
                store.clone(),
                None,
                Duration::from_secs(DEFAULT_TURNSTILE_TIMEOUT_SECS),
                Duration::from_secs_f64(DEFAULT_MIN_INTERVAL_SEC),
                DEFAULT_MAX_UNLOCKS_PER_MIN,
            ));
            vec![Dian115Account {
                key: "primary".into(),
                label: "主账号".into(),
                email: String::new(),
                is_primary: true,
                client,
            }]
        } else {
            Vec::new()
        };

        Self {
            id: id_str,
            base_url: base,
            nullbr_app_id: if use_nullbr {
                app_id_str
            } else {
                String::new()
            },
            nullbr_api_key: if use_nullbr {
                api_key_str
            } else {
                String::new()
            },
            http,
            accounts,
            store,
            auto_unlock_paid: false,
            max_unlock_cost_per_item: 10,
            daily_point_budget: 30,
            min_points_reserve: 50,
            daily_unlock_reserve: 0,
            include_offline: true,
            signin_mode: "normal".into(),
            known_shares: Mutex::new(HashMap::new()),
        }
    }

    /// Construct a full-featured authentic Dian115 MADREEL source from `Dian115Config`.
    pub fn from_config(cfg: Dian115Config) -> Result<Self> {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_DIAN115_BASE_URL.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        reqwest::Url::parse(&base_url)
            .map_err(|e| HexError::InvalidInput(format!("颠影站点地址无效: {e}")))?;

        let proxy = (!cfg.proxy_url.trim().is_empty()).then_some(cfg.proxy_url.as_str());
        let http =
            configure_http_client(20, proxy, cfg.insecure_tls, Some(DEFAULT_USER_AGENT), false)?;
        let store = Arc::new(Dian115StateStore::open(cfg.state_dir.as_deref(), &cfg.id));
        let solver = (!cfg.turnstile_solver_url.trim().is_empty()).then(|| {
            TurnstileSolverClient::new(&cfg.turnstile_solver_url, &cfg.turnstile_solver_key)
        });
        let turnstile_timeout = Duration::from_secs(cfg.turnstile_timeout_sec.clamp(15, 120));
        let min_interval = if cfg.min_interval_sec.is_finite() && cfg.min_interval_sec > 0.0 {
            Duration::from_secs_f64(cfg.min_interval_sec)
        } else {
            Duration::ZERO
        };

        let mut specs = Vec::new();
        let mut seen = HashSet::new();
        if !cfg.token.trim().is_empty()
            || (!cfg.email.trim().is_empty() && !cfg.password.trim().is_empty())
        {
            let dedup = account_dedup_key(&cfg.email, &cfg.token);
            seen.insert(dedup);
            specs.push(Dian115AccountSpec {
                email: cfg.email.clone(),
                password: cfg.password.clone(),
                token: cfg.token.clone(),
            });
        }
        for s in cfg.accounts {
            let dedup = account_dedup_key(&s.email, &s.token);
            if seen.insert(dedup) {
                specs.push(s);
            }
        }
        if !cfg.accounts_text.trim().is_empty() {
            for s in parse_extra_account_lines(&cfg.accounts_text)? {
                let dedup = account_dedup_key(&s.email, &s.token);
                if seen.insert(dedup) {
                    specs.push(s);
                }
            }
        }
        if specs.is_empty() {
            return Err(HexError::InvalidInput(
                "请填写颠影登录邮箱与密码（或 portal_token Cookie / 多账号列表）".into(),
            ));
        }

        let mut accounts = Vec::with_capacity(specs.len());
        for (idx, sp) in specs.into_iter().enumerate() {
            let is_primary = idx == 0;
            let key = if !sp.email.trim().is_empty() {
                sp.email.trim().to_ascii_lowercase()
            } else if is_primary {
                "primary".into()
            } else {
                format!("account-{}", idx + 1)
            };
            let label = if !sp.email.trim().is_empty() {
                sp.email.trim().to_owned()
            } else if is_primary {
                "主账号".into()
            } else {
                format!("账号 {}", idx + 1)
            };
            let cli = Arc::new(Dian115Client::new(
                base_url.clone(),
                sp.token,
                sp.email.clone(),
                sp.password,
                http.clone(),
                store.clone(),
                solver.clone(),
                turnstile_timeout,
                min_interval,
                cfg.max_unlocks_per_min,
            ));
            accounts.push(Dian115Account {
                key,
                label,
                email: sp.email.trim().to_ascii_lowercase(),
                is_primary,
                client: cli,
            });
        }

        Ok(Self {
            id: if cfg.id.trim().is_empty() {
                "dian115".into()
            } else {
                cfg.id.trim().to_owned()
            },
            base_url,
            nullbr_app_id: String::new(),
            nullbr_api_key: String::new(),
            http,
            accounts,
            store,
            auto_unlock_paid: cfg.auto_unlock_paid,
            max_unlock_cost_per_item: cfg.max_unlock_cost_per_item,
            daily_point_budget: cfg.daily_point_budget,
            min_points_reserve: cfg.min_points_reserve,
            daily_unlock_reserve: cfg.daily_unlock_reserve,
            include_offline: cfg.include_offline,
            signin_mode: if cfg.signin_mode.trim().eq_ignore_ascii_case("lucky") {
                "lucky".into()
            } else {
                "normal".into()
            },
            known_shares: Mutex::new(HashMap::new()),
        })
    }

    /// Construct a `Dian115Source` directly from a `PluginInstanceConfig`, reading BOTH
    /// Go-canonical `extra["accounts"]` and legacy `extra["accounts_text"]`.
    pub fn from_plugin_instance(
        inst: &PluginInstanceConfig,
        system_proxy: Option<&str>,
        state_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let cfg = Dian115Config::from_plugin_instance(inst, system_proxy, state_dir)?;
        Self::from_config(cfg)
    }

    /// Return declarative scheduled action specs (e.g. `daily_signin` at `08:05` cron `"5 8 * * *"`).
    pub fn scheduled_actions() -> Vec<Dian115ScheduledActionSpec> {
        dian115_scheduled_actions()
    }

    pub fn is_nullbr_fallback(&self) -> bool {
        !self.nullbr_app_id.is_empty()
    }

    pub fn account_count(&self) -> usize {
        self.accounts.len()
    }

    fn read_clients(&self) -> Vec<&Dian115Account> {
        let mut healthy: Vec<&Dian115Account> = self
            .accounts
            .iter()
            .filter(|a| !a.client.in_risk_cooldown())
            .collect();
        let cooling: Vec<&Dian115Account> = self
            .accounts
            .iter()
            .filter(|a| a.client.in_risk_cooldown())
            .collect();
        healthy.extend(cooling);
        healthy
    }

    fn select_accounts(&self, params: &Value) -> Result<Vec<&Dian115Account>> {
        if self.accounts.is_empty() {
            return Err(HexError::Config("未配置颠影账号".into()));
        }
        let filter = params
            .get("account")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if filter.is_empty() || filter.eq_ignore_ascii_case("all") {
            return Ok(self.accounts.iter().collect());
        }
        if let Some((_, acc)) = self.accounts.iter().enumerate().find(|(idx, a)| {
            a.key.eq_ignore_ascii_case(filter)
                || (!a.email.is_empty() && a.email.eq_ignore_ascii_case(filter))
                || (!a.label.is_empty() && a.label.eq_ignore_ascii_case(filter))
                || (idx + 1).to_string() == filter
        }) {
            return Ok(vec![acc]);
        }
        let avail: Vec<String> = self
            .accounts
            .iter()
            .map(|a| first_non_empty(&[&a.email, &a.label, &a.key]))
            .collect();
        Err(HexError::InvalidInput(format!(
            "未找到指定账号 {filter:?}（可用账号：{}）",
            avail.join(", ")
        )))
    }

    fn remember_shares(&self, shares: &[PortalShare], fallback_res_id: i64, default_bp: bool) {
        let Ok(mut map) = self.known_shares.lock() else {
            return;
        };
        if map.len() + shares.len() > 4096 {
            map.clear();
        }
        for sh in shares {
            if sh.id <= 0 || is_inactive_share_status(&sh.status) {
                continue;
            }
            let rid = if sh.resource_id > 0 {
                sh.resource_id
            } else {
                fallback_res_id
            };
            map.insert(
                sh.id,
                KnownShareMeta {
                    resource_id: rid,
                    share_kind: sh.share_kind.trim().to_ascii_lowercase(),
                    offline_type: sh.offline_type.trim().to_ascii_lowercase(),
                    unlock_cost: sh.unlock_cost.max(0),
                    is_unlocked: sh.is_unlocked,
                    is_big_package: default_bp || sh.source.eq_ignore_ascii_case("big_package"),
                },
            );
        }
    }

    /// Select least-used eligible account respecting auth, cooldown, per-minute limit,
    /// daily entitlements quota, daily unlock reserve, and min points reserve.
    fn select_account_for_unlock<'a>(
        &'a self,
        cost: i32,
        enforce_reserve: bool,
        is_big_package: bool,
        enforce_daily_reserve: bool,
        excluded: &HashSet<String>,
        preferred: Option<&str>,
    ) -> std::result::Result<&'a Dian115Account, Vec<String>> {
        let mut candidates: Vec<(&Dian115Account, i32, i32, bool)> = Vec::new();
        let mut reasons = Vec::new();
        let pref_want = preferred.map(str::trim).filter(|s| !s.is_empty());
        let mut matched_pref = false;

        for (idx, acc) in self.accounts.iter().enumerate() {
            if let Some(want) = pref_want {
                let is_match = acc.key.eq_ignore_ascii_case(want)
                    || (!acc.email.is_empty() && acc.email.eq_ignore_ascii_case(want))
                    || (!acc.label.is_empty() && acc.label.eq_ignore_ascii_case(want))
                    || (idx + 1).to_string() == want;
                if !is_match {
                    continue;
                }
                matched_pref = true;
            }
            if excluded.contains(&acc.key) {
                continue;
            }
            if !acc.client.has_auth_material() {
                reasons.push(format!("{} 未配置认证信息", acc.label));
                continue;
            }
            if acc.client.in_risk_cooldown() {
                reasons.push(format!("{} 处于风控冷却中", acc.label));
                continue;
            }
            if !acc.client.unlock_ready() {
                reasons.push(format!("{} 已达每分钟解锁频控上限", acc.label));
                continue;
            }
            let (eff_rem, quota_used, has_quota) = match acc.client.check_daily_unlock_quota(
                is_big_package,
                self.daily_unlock_reserve,
                enforce_daily_reserve,
            ) {
                Ok(v) => v,
                Err(r) => {
                    reasons.push(format!("{} {r}", acc.label));
                    continue;
                }
            };
            let pts = acc.client.last_known_points();
            if enforce_reserve
                && cost > 0
                && let Some(p) = pts
            {
                if self.min_points_reserve > 0 && p - cost < self.min_points_reserve {
                    reasons.push(format!(
                        "{} 剩余约 {p} 积分，解锁 {cost} 积分后低于保底保留 {}",
                        acc.label, self.min_points_reserve
                    ));
                    continue;
                }
                if self.min_points_reserve <= 0 && p < cost {
                    reasons.push(format!("{} 剩余 {p} 积分不足以支付 {cost} 积分", acc.label));
                    continue;
                }
            }
            let store_used = self.store.account_today_unlocks(&acc.key);
            let used = if has_quota {
                if is_big_package {
                    quota_used
                } else {
                    store_used.max(quota_used)
                }
            } else {
                store_used
            };
            let solvent = pts.is_none_or(|p| cost <= 0 || p >= cost);
            candidates.push((acc, used, eff_rem, solvent));
        }

        if let Some(want) = pref_want
            && !matched_pref
        {
            reasons.push(format!("未找到指定账号 {want:?}"));
        }

        if candidates.is_empty() {
            return Err(reasons);
        }
        candidates.sort_by(|a, b| {
            b.3.cmp(&a.3).then_with(|| a.1.cmp(&b.1)).then_with(|| {
                // Higher remaining quota preferred (-1 = unlimited ranks first)
                match (a.2 < 0, b.2 < 0) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => b.2.cmp(&a.2),
                }
            })
        });
        Ok(candidates[0].0)
    }

    /// Two-phase lazy unlock with points budget guardrails, entitlements sync, and multi-account failover.
    pub async fn unlock_share_with_pool(
        &self,
        share_id: i64,
        mut resource_id: i64,
        allow_paid_unlock: bool,
        is_big_package_req: bool,
        preferred_account: Option<&str>,
    ) -> Result<(PortalUnlockResult, String, String)> {
        if share_id <= 0 {
            return Err(HexError::InvalidInput("无效的颠影 share_id".into()));
        }

        // 1. Local cache hit -> 0 API calls, 0 points spent!
        if let Some(cached) = self.store.get_unlocked(share_id) {
            let acc_label = self
                .accounts
                .iter()
                .find(|a| a.key.eq_ignore_ascii_case(&cached.account))
                .map(|a| a.label.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cached.account.clone());
            return Ok((
                PortalUnlockResult {
                    url: cached.url,
                    receive_code: cached.receive_code,
                    share_kind: cached.share_kind,
                    offline_type: cached.offline_type,
                    cost_points: 0,
                    already: true,
                    owner: false,
                },
                cached.account,
                acc_label,
            ));
        }

        // 2. Budget & big-package guardrails for automatic subscription unlocks
        let known = self
            .known_shares
            .lock()
            .ok()
            .and_then(|m| m.get(&share_id).cloned());
        if resource_id <= 0
            && let Some(ref k) = known
        {
            resource_id = k.resource_id;
        }
        let is_big_package = is_big_package_req || known.as_ref().is_some_and(|k| k.is_big_package);
        let cost = known.as_ref().map(|k| k.unlock_cost).unwrap_or(0);
        let already_known = known.as_ref().is_some_and(|k| k.is_unlocked);

        if !allow_paid_unlock {
            if is_big_package {
                return Err(HexError::RiskBlocked(
                    "该资源属于颠影大包专区，自动订阅不会自动解锁大包".into(),
                ));
            }
            if !already_known && cost > 0 {
                if !self.auto_unlock_paid {
                    return Err(HexError::RiskBlocked(format!(
                        "该颠影资源需消耗 {cost} 积分，自动积分解锁已关闭"
                    )));
                }
                if self.max_unlock_cost_per_item > 0 && cost > self.max_unlock_cost_per_item {
                    return Err(HexError::RiskBlocked(format!(
                        "该颠影资源需消耗 {cost} 积分，超出单次上限 {}",
                        self.max_unlock_cost_per_item
                    )));
                }
                let spent = self.store.today_spent();
                if self.daily_point_budget > 0 && spent + cost > self.daily_point_budget {
                    return Err(HexError::RiskBlocked(format!(
                        "今日已消耗 {spent} 积分，本次需 {cost} 积分，超出每日预算 {}",
                        self.daily_point_budget
                    )));
                }
                if self.accounts.len() <= 1
                    && self.min_points_reserve > 0
                    && let Some(pts) = self
                        .accounts
                        .first()
                        .and_then(|a| a.client.last_known_points())
                    && pts - cost < self.min_points_reserve
                {
                    return Err(HexError::RiskBlocked(format!(
                        "颠影当前剩余约 {pts} 积分，解锁将低于保底保留积分 {}",
                        self.min_points_reserve
                    )));
                }
            } else if known.is_none() && !self.auto_unlock_paid {
                return Err(HexError::RiskBlocked(
                    "颠影自动积分解锁已关闭且未知该资源积分消耗".into(),
                ));
            }
        }

        // 3. Lazy entitlements refresh
        for acc in &self.accounts {
            if acc.client.has_auth_material() && !acc.client.in_risk_cooldown() {
                let _ = acc.client.get_entitlements(false).await;
            }
        }

        // 4. Select account and failover on safe rejections
        let enforce_reserve = !allow_paid_unlock && cost > 0 && !already_known;
        let enforce_daily_reserve = !allow_paid_unlock && !already_known;
        let mut excluded = HashSet::new();
        let max_attempts = self.accounts.len().max(1);
        let mut last_err = String::new();

        for _ in 0..max_attempts {
            let selected = match self.select_account_for_unlock(
                cost,
                enforce_reserve,
                is_big_package,
                enforce_daily_reserve,
                &excluded,
                preferred_account,
            ) {
                Ok(a) => a,
                Err(reasons) => {
                    return Err(HexError::RiskBlocked(format!(
                        "没有可用的颠影账号执行解锁：{}",
                        if reasons.is_empty() {
                            last_err
                        } else {
                            reasons.join("；")
                        }
                    )));
                }
            };

            match selected.client.unlock_share(share_id, resource_id).await {
                Ok(res) => {
                    let already = res.already || res.owner;
                    selected.client.record_unlock_usage(is_big_package, already);
                    self.store.save_unlocked(UnlockedShareRecord {
                        share_id,
                        resource_id,
                        account: selected.key.clone(),
                        share_kind: if !res.share_kind.is_empty() {
                            res.share_kind.clone()
                        } else {
                            known
                                .as_ref()
                                .map(|k| k.share_kind.clone())
                                .unwrap_or_default()
                        },
                        offline_type: if !res.offline_type.is_empty() {
                            res.offline_type.clone()
                        } else {
                            known
                                .as_ref()
                                .map(|k| k.offline_type.clone())
                                .unwrap_or_default()
                        },
                        url: res.url.clone(),
                        receive_code: res.receive_code.clone(),
                        cost_points: res.cost_points,
                        already_unlocked: already,
                        unlocked_at: Utc::now().timestamp(),
                    });
                    return Ok((res, selected.key.clone(), selected.label.clone()));
                }
                Err(rej) => {
                    if rej.failover_safe && preferred_account.is_none() && self.accounts.len() > 1 {
                        excluded.insert(selected.key.clone());
                        last_err = rej.message;
                        continue;
                    }
                    return Err(rej.into_hex_error());
                }
            }
        }
        Err(HexError::RiskBlocked(format!(
            "所有颠影账号解锁均失败: {last_err}"
        )))
    }

    /// Lazily unlock/resolve a Dian115 resource identifier or URL (accepts `dian115:<share_id>:<resource_id>`,
    /// share URL `/s/<share_id>`, resource URL `/r/<encoded_key>` or `/resource/<id>`, bare numeric ID,
    /// or an already-direct 115/magnet/ed2k link) in automatic mode (`allow_paid_unlock = false`),
    /// enforcing `self.auto_unlock_paid` and all 5 automatic unlock guardrails inside `unlock_share_with_pool`.
    pub async fn unlock_resource(&self, resource_id_or_url: &str) -> Result<SourcePayload> {
        self.resolve_share_link(resource_id_or_url, false).await
    }

    /// Lazily resolve/unlock a Dian115 share or resource reference into a playable/transferable
    /// `SourcePayload` (115 cloud share link, magnet URI, or ed2k link), usable during both
    /// subscription dispatch and active search detail resolution.
    pub async fn resolve_share_link(
        &self,
        resource_id_or_url: &str,
        allow_paid_unlock: bool,
    ) -> Result<SourcePayload> {
        let raw = resource_id_or_url.trim();
        if raw.is_empty() {
            return Err(HexError::InvalidInput("resource_id_or_url 不能为空".into()));
        }

        // 1. Direct already-unlocked links pass straight through with zero point cost.
        let low = raw.to_ascii_lowercase();
        if low.starts_with("magnet:?") {
            return Ok(SourcePayload {
                kind: "magnet".into(),
                magnet: raw.to_owned(),
                url: raw.to_owned(),
                info_hash: extract_magnet_info_hash(raw).unwrap_or_default(),
                already_unlocked: true,
                ..Default::default()
            });
        }
        if low.starts_with("ed2k://") || is_direct_115_cloud_url(raw) {
            return Ok(SourcePayload {
                kind: "link".into(),
                url: raw.to_owned(),
                already_unlocked: true,
                ..Default::default()
            });
        }

        // 2. Canonical `dian115:<share_id>:<resource_id>` external ID.
        if raw.starts_with("dian115:")
            && let Some((sid, rid)) = parse_external_id(raw)
        {
            return self.unlock_share_payload(sid, rid, allow_paid_unlock).await;
        }

        // 3. Explicit `share:<id>` or share URL (`https://m.dian115.com/s/<share_id>`).
        if let Some(rest) = raw.strip_prefix("share:")
            && let Ok(sid) = rest.trim().parse::<i64>()
            && sid > 0
        {
            return self.unlock_share_payload(sid, 0, allow_paid_unlock).await;
        }
        if let Some(sid) = extract_dian115_share_id_from_url(raw) {
            return self.unlock_share_payload(sid, 0, allow_paid_unlock).await;
        }

        // 4. Resource URL (`/r/<encoded_key>` or `/resource/<id>`), `resource:<id>`, or legacy `dian115-res:<id>`.
        if let Some(rest) = low
            .strip_prefix("resource:")
            .or_else(|| low.strip_prefix("dian115-res:"))
            && let Ok(rid) = rest.trim().parse::<i64>()
            && rid > 0
        {
            return self
                .resolve_resource_detail_and_unlock(None, Some(rid), allow_paid_unlock)
                .await;
        }
        if let Some(key) = extract_dian115_resource_key_from_url(raw) {
            return self
                .resolve_resource_detail_and_unlock(Some(&key), None, allow_paid_unlock)
                .await;
        }
        if let Some(rid) = extract_dian115_resource_id_from_url(raw) {
            return self
                .resolve_resource_detail_and_unlock(None, Some(rid), allow_paid_unlock)
                .await;
        }

        // 5. Bare positive numeric ID: prefer known/unlocked share_id, else treat as share_id (or resource_id fallback).
        if let Ok(num_id) = raw.parse::<i64>()
            && num_id > 0
        {
            let known_share = self.store.get_unlocked(num_id).is_some()
                || self
                    .known_shares
                    .lock()
                    .map(|m| m.contains_key(&num_id))
                    .unwrap_or(false);
            if known_share {
                return self
                    .unlock_share_payload(num_id, 0, allow_paid_unlock)
                    .await;
            }
            match self
                .resolve_resource_detail_and_unlock(None, Some(num_id), allow_paid_unlock)
                .await
            {
                Ok(payload) => return Ok(payload),
                Err(HexError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            return self
                .unlock_share_payload(num_id, 0, allow_paid_unlock)
                .await;
        }

        Err(HexError::InvalidInput(format!(
            "无法识别的颠影资源标识或链接: {raw}"
        )))
    }

    async fn unlock_share_payload(
        &self,
        share_id: i64,
        resource_id: i64,
        allow_paid_unlock: bool,
    ) -> Result<SourcePayload> {
        self.unlock_share_payload_with_kind(share_id, resource_id, allow_paid_unlock, false)
            .await
    }

    async fn unlock_share_payload_with_kind(
        &self,
        share_id: i64,
        resource_id: i64,
        allow_paid_unlock: bool,
        is_big_package: bool,
    ) -> Result<SourcePayload> {
        let (res, _, _) = self
            .unlock_share_with_pool(
                share_id,
                resource_id,
                allow_paid_unlock,
                is_big_package,
                None,
            )
            .await?;
        let is_magnet = res.url.to_ascii_lowercase().starts_with("magnet:?");
        Ok(SourcePayload {
            kind: if is_magnet { "magnet" } else { "link" }.into(),
            magnet: if is_magnet {
                res.url.clone()
            } else {
                String::new()
            },
            url: res.url.clone(),
            receive_code: res.receive_code,
            info_hash: if is_magnet {
                extract_magnet_info_hash(&res.url).unwrap_or_default()
            } else {
                String::new()
            },
            cost_points: res.cost_points,
            already_unlocked: res.already,
            ..Default::default()
        })
    }

    async fn resolve_resource_detail_and_unlock(
        &self,
        resource_key: Option<&str>,
        resource_id: Option<i64>,
        allow_paid_unlock: bool,
    ) -> Result<SourcePayload> {
        let clients = self.read_clients();
        let cli = &clients
            .first()
            .ok_or_else(|| HexError::Config("未配置颠影账号".into()))?
            .client;
        let detail = if let Some(key) = resource_key {
            cli.get_resource_detail_by_key(key).await?
        } else if let Some(rid) = resource_id {
            cli.get_resource_detail_by_id(rid).await?
        } else {
            return Err(HexError::InvalidInput("缺少颠影资源标识".into()));
        };
        let rid = detail.resource.id;
        let is_bp = detail.resource.kind.eq_ignore_ascii_case("big_package");
        self.remember_shares(&detail.shares, rid, is_bp);

        // Pick best active share: already-cached/unlocked (or direct URL) first, then free/lowest cost.
        let mut candidates: Vec<&PortalShare> = detail
            .shares
            .iter()
            .filter(|s| {
                if s.id <= 0 || is_inactive_share_status(&s.status) {
                    return false;
                }
                let is_offline = s.share_kind.eq_ignore_ascii_case("offline")
                    || !s.offline_type.trim().is_empty();
                self.include_offline || !is_offline
            })
            .collect();
        if candidates.is_empty() {
            return Err(HexError::NotFound(format!(
                "颠影资源 #{rid} 暂无可解锁的分享链接"
            )));
        }
        candidates.sort_by_key(|s| {
            let inline_raw = first_non_empty(&[&s.url_115, &s.url]);
            let (inline_url, _) =
                normalize_unlocked_link(&inline_raw, &s.share_code, &s.receive_code);
            let direct_or_unlocked =
                s.is_unlocked || self.store.get_unlocked(s.id).is_some() || !inline_url.is_empty();
            (!direct_or_unlocked, s.unlock_cost.max(0), s.id)
        });
        let chosen = candidates[0];
        let chosen_is_bp = is_bp || chosen.source.eq_ignore_ascii_case("big_package");
        let inline_raw = first_non_empty(&[&chosen.url_115, &chosen.url]);
        let (direct_url, receive_code) =
            normalize_unlocked_link(&inline_raw, &chosen.share_code, &chosen.receive_code);
        if !direct_url.is_empty() {
            let is_magnet = direct_url.to_ascii_lowercase().starts_with("magnet:?");
            return Ok(SourcePayload {
                kind: if is_magnet { "magnet" } else { "link" }.into(),
                magnet: if is_magnet {
                    direct_url.clone()
                } else {
                    String::new()
                },
                url: direct_url.clone(),
                receive_code,
                info_hash: if is_magnet {
                    extract_magnet_info_hash(&direct_url).unwrap_or_default()
                } else {
                    String::new()
                },
                cost_points: 0,
                already_unlocked: true,
                ..Default::default()
            });
        }
        self.unlock_share_payload_with_kind(chosen.id, rid, allow_paid_unlock, chosen_is_bp)
            .await
    }

    /// Resolve a `dian115:<share_id>:<resource_id>` external ID into a real 115/magnet/ed2k payload.
    pub async fn fetch_payload(
        &self,
        external_id: &str,
        allow_paid_unlock: bool,
    ) -> Result<SourcePayload> {
        let (share_id, resource_id) = parse_external_id(external_id).ok_or_else(|| {
            HexError::InvalidInput(format!("无效的颠影资源标识: {external_id:?}"))
        })?;
        self.unlock_share_payload(share_id, resource_id, allow_paid_unlock)
            .await
    }

    /// Dispatch all 11 standard Dian115 plugin actions:
    /// `checkin`/`signin`/`daily_signin`, `account_info`, `entitlements`, `list_big_packages`,
    /// `big_package_detail`, `list_collections`, `collection_detail`, `unlock_share`, `relogin`,
    /// `test_turnstile`, `clear_unlock_cache`.
    pub async fn execute_action(
        &self,
        action_id: &str,
        params: &Value,
    ) -> Result<SourceActionResponse> {
        let act = action_id.trim().to_ascii_lowercase();
        match act.as_str() {
            "checkin" | "signin" | "daily_signin" => {
                let accounts = self.select_accounts(params)?;
                let mode = params
                    .get("mode")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&self.signin_mode);
                let skip_if_done_today = json_flex_bool(params.get("skip_if_done_today"));
                let today = shanghai_date_key();
                let mut results = Vec::with_capacity(accounts.len());
                let mut total_delta = 0;
                let mut any_ok = false;
                for acc in &accounts {
                    if skip_if_done_today {
                        let (last_date, last_msg) = self.store.get_checkin_state(&acc.key);
                        if last_date == today {
                            any_ok = true;
                            results.push(json!({
                                "account_key": acc.key,
                                "ok": true,
                                "skipped": true,
                                "already_signed": true,
                                "points_delta": 0,
                                "message": if last_msg.is_empty() {
                                    "今日已签到（已跳过）".to_owned()
                                } else {
                                    last_msg
                                },
                            }));
                            continue;
                        }
                    }
                    match acc.client.signin(mode).await {
                        Ok(r) => {
                            any_ok = true;
                            total_delta += r.points_delta;
                            self.store.save_checkin_result(&acc.key, &today, &r.message);
                            results.push(json!({
                                "account_key": acc.key,
                                "ok": true,
                                "already_signed": r.already_signed,
                                "points_delta": r.points_delta,
                                "points_balance": r.points_balance,
                                "consecutive_signin": r.consecutive_signin,
                                "message": r.message,
                            }));
                        }
                        Err(e) => {
                            results.push(json!({
                                "account_key": acc.key,
                                "ok": false,
                                "error": e.to_string(),
                            }));
                        }
                    }
                }
                Ok(SourceActionResponse {
                    ok: any_ok,
                    message: if any_ok {
                        format!("颠影签到完成（累计 +{total_delta} 积分）")
                    } else {
                        "颠影签到失败".to_owned()
                    },
                    data: json!({ "date": today, "mode": mode, "points_delta": total_delta, "accounts": results }),
                })
            }
            "account_info" | "account_status" => {
                let accounts = self.select_accounts(params)?;
                let mut raw_results: Vec<(&Dian115Account, Result<PortalMeResponse>)> =
                    Vec::with_capacity(accounts.len());
                for acc in &accounts {
                    let res = acc.client.get_me().await;
                    raw_results.push((acc, res));
                }

                let ok_count = raw_results.iter().filter(|(_, r)| r.is_ok()).count();
                if ok_count == 0 {
                    if raw_results.len() == 1 {
                        return Err(raw_results.into_iter().next().unwrap().1.unwrap_err());
                    }
                    let first_err = raw_results
                        .into_iter()
                        .find_map(|(_, r)| r.err())
                        .map(|e| e.to_string())
                        .unwrap_or_default();
                    return Err(HexError::upstream(format!(
                        "所有颠影账号查询失败: {first_err}"
                    )));
                }

                let mut total_points = 0i32;
                let mut total_unlocks = 0i32;
                let mut total_unlock_rem = 0i32;
                let mut total_unlock_limit = 0i32;
                let mut has_unlimited_unlock = false;
                let mut total_bp_rem = 0i32;
                let mut total_bp_limit = 0i32;
                let mut has_unlimited_bp = false;
                let mut has_any_entitlements = false;
                let mut first_ok: Option<(&Dian115Account, PortalMeResponse)> = None;
                let mut entries = Vec::with_capacity(raw_results.len());

                for (acc, res) in raw_results {
                    let mut item = json!({
                        "account_key": acc.key,
                        "account_label": acc.label,
                        "email": acc.email,
                        "is_primary": acc.is_primary,
                        "auth_mode": acc.client.auth_mode_label(),
                        "today_unlocks": self.store.account_today_unlocks(&acc.key),
                    });
                    match res {
                        Ok(me) => {
                            total_points += me.user.points;
                            total_unlocks += me.unlock_count;
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("ok".into(), json!(true));
                                obj.insert("user_id".into(), json!(me.user.id));
                                obj.insert("username".into(), json!(me.user.username));
                                obj.insert("nickname".into(), json!(me.user.nickname));
                                obj.insert("points".into(), json!(me.user.points));
                                obj.insert("vip".into(), json!(me.user.vip));
                                obj.insert("vip_until".into(), json!(me.user.vip_until));
                                obj.insert(
                                    "consecutive_signin".into(),
                                    json!(me.user.consecutive_signin),
                                );
                                obj.insert("unlock_count".into(), json!(me.unlock_count));
                                obj.insert("user".into(), json!(&me.user));
                            }
                            if let Ok(ent) = acc.client.get_entitlements(false).await {
                                has_any_entitlements = true;
                                if let Some(obj) = item.as_object_mut() {
                                    obj.insert("entitlements".into(), ent.to_flat_json());
                                }
                                if ent.benefits.unlock_daily < 0 {
                                    has_unlimited_unlock = true;
                                } else {
                                    total_unlock_limit += ent.benefits.unlock_daily;
                                    if ent.remaining.unlock_daily > 0 {
                                        total_unlock_rem += ent.remaining.unlock_daily;
                                    }
                                }
                                if ent.benefits.big_package_daily < 0 {
                                    has_unlimited_bp = true;
                                } else {
                                    total_bp_limit += ent.benefits.big_package_daily;
                                    if ent.remaining.big_package_daily > 0 {
                                        total_bp_rem += ent.remaining.big_package_daily;
                                    }
                                }
                            }
                            if first_ok.is_none() {
                                first_ok = Some((acc, me));
                            }
                        }
                        Err(e) => {
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("ok".into(), json!(false));
                                obj.insert("error".into(), json!(e.to_string()));
                            }
                        }
                    }
                    entries.push(item);
                }

                let (first_acc, first_me) = first_ok.unwrap();
                let (last_checkin_date, last_checkin_result) =
                    self.store.get_checkin_state(&first_acc.key);
                let quota_msg = if has_any_entitlements {
                    let u_text = if has_unlimited_unlock {
                        "不限".to_owned()
                    } else {
                        format!("{total_unlock_rem}/{total_unlock_limit}")
                    };
                    let bp_text = if has_unlimited_bp {
                        "不限".to_owned()
                    } else {
                        format!("{total_bp_rem}/{total_bp_limit}")
                    };
                    format!(" · 今日解锁余 {u_text} · 大包余 {bp_text}")
                } else {
                    String::new()
                };
                let message = if accounts.len() > 1 {
                    format!(
                        "{ok_count}/{} 个账号可用，总积分 {total_points}{quota_msg}",
                        accounts.len()
                    )
                } else {
                    format!(
                        "当前积分 {}（连续签到 {} 天）{quota_msg}",
                        first_me.user.points, first_me.user.consecutive_signin
                    )
                };
                let mut data = json!({
                    "user_id": first_me.user.id,
                    "username": first_me.user.username,
                    "nickname": first_me.user.nickname,
                    "points": total_points,
                    "vip": first_me.user.vip,
                    "vip_until": first_me.user.vip_until,
                    "consecutive_signin": first_me.user.consecutive_signin,
                    "unlock_count": total_unlocks,
                    "cached_unlocked_count": self.store.unlocked_count(),
                    "today_spent_points": self.store.today_spent(),
                    "daily_point_budget": self.daily_point_budget,
                    "daily_unlock_reserve": self.daily_unlock_reserve,
                    "auto_unlock_paid": self.auto_unlock_paid,
                    "last_checkin_date": last_checkin_date,
                    "last_checkin_result": last_checkin_result,
                    "account_count": accounts.len(),
                    "accounts": entries,
                });
                if has_any_entitlements && let Some(obj) = data.as_object_mut() {
                    obj.insert("total_unlock_remaining".into(), json!(total_unlock_rem));
                    obj.insert("total_unlock_limit".into(), json!(total_unlock_limit));
                    obj.insert("has_unlimited_unlock".into(), json!(has_unlimited_unlock));
                    obj.insert("total_big_package_remaining".into(), json!(total_bp_rem));
                    obj.insert("total_big_package_limit".into(), json!(total_bp_limit));
                    obj.insert("has_unlimited_big_package".into(), json!(has_unlimited_bp));
                }
                Ok(SourceActionResponse {
                    ok: true,
                    message,
                    data,
                })
            }
            "entitlements" => {
                let accounts = self.select_accounts(params)?;
                let force = params
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut total_points = 0i64;
                let mut total_unlock_rem = 0i64;
                let mut total_unlock_limit = 0i64;
                let mut total_unlock_used = 0i64;
                let mut has_unlimited_unlock = false;
                let mut total_bp_rem = 0i64;
                let mut total_bp_limit = 0i64;
                let mut total_bp_used = 0i64;
                let mut has_unlimited_bp = false;
                let mut ok_count = 0usize;
                let mut entries = Vec::with_capacity(accounts.len());

                for acc in &accounts {
                    let in_cooldown = acc.client.in_risk_cooldown();
                    let today_unlocks = self.store.account_today_unlocks(&acc.key);
                    let mut item = json!({
                        "account_key": acc.key,
                        "account_label": acc.label,
                        "email": acc.email,
                        "is_primary": acc.is_primary,
                        "auth_mode": acc.client.auth_mode_label(),
                        "in_risk_cooldown": in_cooldown,
                        "today_unlocks": today_unlocks,
                    });
                    if let Some(pts) = acc.client.last_known_points()
                        && let Some(obj) = item.as_object_mut()
                    {
                        obj.insert("points".into(), json!(pts));
                    }
                    let me_ok = match acc.client.get_me().await {
                        Ok(me) => {
                            total_points += i64::from(me.user.points);
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("points".into(), json!(me.user.points));
                                obj.insert("vip".into(), json!(me.user.vip));
                                obj.insert(
                                    "nickname".into(),
                                    json!(first_non_empty(&[&me.user.nickname, &me.user.username])),
                                );
                            }
                            true
                        }
                        Err(_) => {
                            if let Some(pts) = acc.client.last_known_points() {
                                total_points += i64::from(pts);
                            }
                            false
                        }
                    };
                    match acc.client.get_entitlements(force).await {
                        Ok(ent) => {
                            ok_count += 1;
                            if ent.benefits.unlock_daily < 0 {
                                has_unlimited_unlock = true;
                            } else {
                                total_unlock_limit += i64::from(ent.benefits.unlock_daily);
                                if ent.remaining.unlock_daily > 0 {
                                    total_unlock_rem += i64::from(ent.remaining.unlock_daily);
                                }
                            }
                            total_unlock_used += i64::from(ent.usage.unlocks);

                            if ent.benefits.big_package_daily < 0 {
                                has_unlimited_bp = true;
                            } else {
                                total_bp_limit += i64::from(ent.benefits.big_package_daily);
                                if ent.remaining.big_package_daily > 0 {
                                    total_bp_rem += i64::from(ent.remaining.big_package_daily);
                                }
                            }
                            total_bp_used += i64::from(ent.usage.big_package_unlocks);

                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("ok".into(), json!(true));
                                obj.insert("entitlements".into(), ent.to_flat_json());
                            }
                        }
                        Err(e) => {
                            let err_s = e.to_string();
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("entitlements_error".into(), json!(err_s));
                                if me_ok {
                                    ok_count += 1;
                                    obj.insert("ok".into(), json!(true));
                                } else {
                                    obj.insert("ok".into(), json!(false));
                                    obj.insert("error".into(), json!(err_s));
                                }
                            }
                        }
                    }
                    entries.push(item);
                }
                let unlock_summary = if has_unlimited_unlock {
                    "不限".to_owned()
                } else {
                    format!("{total_unlock_rem}/{total_unlock_limit}")
                };
                let bp_summary = if has_unlimited_bp {
                    "不限".to_owned()
                } else {
                    format!("{total_bp_rem}/{total_bp_limit}")
                };
                Ok(SourceActionResponse {
                    ok: ok_count > 0,
                    message: format!(
                        "{ok_count}/{} 个账号可用 · 普通解锁剩余 {unlock_summary} · 大包剩余 {bp_summary}",
                        entries.len()
                    ),
                    data: json!({
                        "account_count": entries.len(),
                        "available_account_count": ok_count,
                        "total_points": total_points,
                        "total_unlock_remaining": total_unlock_rem,
                        "total_unlock_limit": total_unlock_limit,
                        "total_unlock_used": total_unlock_used,
                        "has_unlimited_unlock": has_unlimited_unlock,
                        "total_big_package_remaining": total_bp_rem,
                        "total_big_package_limit": total_bp_limit,
                        "total_big_package_used": total_bp_used,
                        "has_unlimited_big_package": has_unlimited_bp,
                        "daily_unlock_reserve": self.daily_unlock_reserve,
                        "today_spent_points": self.store.today_spent(),
                        "daily_point_budget": self.daily_point_budget,
                        "cached_unlocked_count": self.store.unlocked_count(),
                        "accounts": entries,
                    }),
                })
            }
            "list_big_packages" => {
                let cli = &self
                    .read_clients()
                    .first()
                    .ok_or_else(|| HexError::Config("未配置颠影账号".into()))?
                    .client;
                let data = cli.list_big_packages(params).await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: "获取颠影大包列表成功".into(),
                    data,
                })
            }
            "big_package_detail" => {
                let rid = json_flex_i64(params.get("resource_id").or_else(|| params.get("id")));
                let key = json_flex_str(params.get("key"));
                if rid <= 0 && key.is_empty() {
                    return Err(HexError::InvalidInput("请提供 resource_id 或 key".into()));
                }
                let mut detail_opt = None;
                let mut last_err = None;
                for acc in self.read_clients() {
                    let res = if !key.is_empty() {
                        acc.client.get_resource_detail_by_key(&key).await
                    } else {
                        acc.client.get_resource_detail_by_id(rid).await
                    };
                    match res {
                        Ok(d) => {
                            detail_opt = Some(d);
                            last_err = None;
                            break;
                        }
                        Err(e) => {
                            if last_err.is_none() {
                                last_err = Some(e);
                            }
                        }
                    }
                }
                if let Some(e) = last_err {
                    return Err(e);
                }
                let detail = detail_opt.ok_or_else(|| HexError::Config("未配置颠影账号".into()))?;
                let res_id = if detail.resource.id > 0 {
                    detail.resource.id
                } else {
                    rid
                };
                self.remember_shares(&detail.shares, res_id, true);

                let mut shares = Vec::with_capacity(detail.shares.len());
                for sh in &detail.shares {
                    if sh.id <= 0 || is_inactive_share_status(&sh.status) {
                        continue;
                    }
                    let (source_kind, provider) = classify_portal_share(sh);
                    let sh_res_id = if sh.resource_id > 0 {
                        sh.resource_id
                    } else {
                        res_id
                    };
                    let (title, subtitle) =
                        build_share_title_and_subtitle(&detail.resource, sh, "other", 0);

                    let mut cached_url = String::new();
                    let mut cached_rc = String::new();
                    let mut cached_unlocked = false;
                    let mut unlocked = sh.is_unlocked;
                    let mut cost = sh.unlock_cost.max(0);
                    if let Some(cached) = self.store.get_unlocked(sh.id) {
                        cached_url = cached.url;
                        cached_rc = cached.receive_code;
                        cached_unlocked = true;
                        unlocked = true;
                        cost = 0;
                    } else {
                        let inline_raw = first_non_empty(&[&sh.url_115, &sh.url]);
                        let (u, rc) =
                            normalize_unlocked_link(&inline_raw, &sh.share_code, &sh.receive_code);
                        if !u.is_empty() {
                            cached_url = u;
                            cached_rc = rc;
                            cached_unlocked = true;
                            unlocked = true;
                            cost = 0;
                        } else if unlocked {
                            cost = 0;
                        }
                    }

                    let (sharer_nickname, sharer_official) = sh
                        .sharer
                        .as_ref()
                        .map(|s| (s.nickname.trim().to_owned(), s.is_official))
                        .unwrap_or_default();
                    let files: Vec<String> = sh.file_list.iter().take(50).cloned().collect();
                    shares.push(json!({
                        "id": sh.id,
                        "share_id": sh.id,
                        "resource_id": sh_res_id,
                        "external_id": format_external_id(sh.id, sh_res_id),
                        "source_kind": source_kind,
                        "provider": provider,
                        "share_kind": sh.share_kind.trim().to_ascii_lowercase(),
                        "offline_type": sh.offline_type.trim().to_ascii_lowercase(),
                        "title": title,
                        "subtitle": subtitle,
                        "unlock_cost": cost,
                        "is_unlocked": unlocked,
                        "cached_unlocked": cached_unlocked,
                        "cached_url": cached_url,
                        "cached_receive_code": cached_rc,
                        "total_size_bytes": sh.total_size_bytes,
                        "total_size_human": sh.total_size_human.trim(),
                        "episode_count": sh.episode_count,
                        "file_extension": sh.file_extension.trim(),
                        "file_list": files,
                        "subtitle_label": sh.subtitle_label.trim(),
                        "has_chinese_subtitle": sh.has_chinese_subtitle,
                        "tag_decoded": sh.tag_decoded,
                        "sharer_nickname": sharer_nickname,
                        "sharer_official": sharer_official,
                        "created_at": sh.created_at.trim(),
                        "detail_url": format!("{}{}", self.base_url, share_page_path(sh.id)),
                        "is_big_package": true,
                    }));
                }

                let default_cost = if detail.resource.default_unlock_cost > 0 {
                    detail.resource.default_unlock_cost
                } else {
                    detail.resource.unlock_cost
                };
                let res_map = json!({
                    "id": res_id,
                    "resource_id": res_id,
                    "resource_key": if res_id > 0 { resource_by_id_key(res_id) } else { String::new() },
                    "kind": first_non_empty(&[&detail.resource.kind, "big_package"]),
                    "title": detail.resource.title.trim(),
                    "description": detail.resource.description.trim(),
                    "poster_url": detail.resource.poster_url.trim(),
                    "backdrop_url": detail.resource.backdrop_url.trim(),
                    "default_unlock_cost": default_cost,
                    "is_unlocked": detail.resource.is_unlocked,
                    "unlock_count": detail.resource.unlock_count,
                    "view_count": detail.resource.view_count,
                    "created_at": detail.resource.created_at.trim(),
                    "detail_url": if res_id > 0 {
                        format!("{}{}", self.base_url, resource_by_id_page_path(res_id))
                    } else {
                        String::new()
                    },
                });
                let title_disp = first_non_empty(&[&detail.resource.title, &format!("#{res_id}")]);
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("大包详情：{title_disp}（{} 个版本）", shares.len()),
                    data: json!({
                        "resource": res_map,
                        "shares": shares,
                    }),
                })
            }
            "list_collections" => {
                let cli = &self
                    .read_clients()
                    .first()
                    .ok_or_else(|| HexError::Config("未配置颠影账号".into()))?
                    .client;
                let data = cli.list_collections(params).await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: "获取颠影片单列表成功".into(),
                    data,
                })
            }
            "collection_detail" => {
                let cid = json_flex_i64(params.get("collection_id").or_else(|| params.get("id")));
                let mut col_pair = None;
                let mut last_err = None;
                for acc in self.read_clients() {
                    match acc.client.get_collection_detail(cid).await {
                        Ok(pair) => {
                            col_pair = Some(pair);
                            last_err = None;
                            break;
                        }
                        Err(e) => {
                            if last_err.is_none() {
                                last_err = Some(e);
                            }
                        }
                    }
                }
                if let Some(e) = last_err {
                    return Err(e);
                }
                let (col_raw, items_raw) =
                    col_pair.ok_or_else(|| HexError::Config("未配置颠影账号".into()))?;
                let col_obj = col_raw
                    .get("collection")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or(col_raw);
                let raw_items: Vec<Value> = items_raw
                    .as_array()
                    .or_else(|| items_raw.get("items").and_then(Value::as_array))
                    .cloned()
                    .unwrap_or_default();

                let mut enriched_items = Vec::with_capacity(raw_items.len());
                let mut to_remember = Vec::with_capacity(raw_items.len());
                for mut item in raw_items {
                    if let Some(obj) = item.as_object_mut() {
                        let status = json_flex_str(obj.get("status")).to_ascii_lowercase();
                        if is_inactive_share_status(&status) {
                            continue;
                        }
                        let share_id = json_flex_i64(obj.get("share_id"));
                        let res_id = json_flex_i64(obj.get("resource_id"));
                        let share_kind = json_flex_str(obj.get("share_kind"));
                        let offline_type = json_flex_str(obj.get("offline_type"));
                        let mut cached_url = String::new();
                        let mut cached_rc = String::new();
                        let mut cached_unlocked = false;
                        let mut unlocked = json_flex_bool(obj.get("is_unlocked"));
                        let mut cost = json_flex_i64(obj.get("unlock_cost")).max(0);

                        if share_id > 0 {
                            if let Some(cached) = self.store.get_unlocked(share_id) {
                                cached_url = cached.url;
                                cached_rc = cached.receive_code;
                                cached_unlocked = true;
                                unlocked = true;
                                cost = 0;
                            } else {
                                let url_115 = json_flex_str(obj.get("url_115"));
                                let url_plain = json_flex_str(obj.get("url"));
                                let inline_raw = first_non_empty(&[&url_115, &url_plain]);
                                let sc = json_flex_str(obj.get("share_code"));
                                let rc_raw = json_flex_str(obj.get("receive_code"));
                                let (u, rc) = normalize_unlocked_link(&inline_raw, &sc, &rc_raw);
                                if !u.is_empty() {
                                    self.store.save_unlocked(UnlockedShareRecord {
                                        share_id,
                                        resource_id: res_id,
                                        account: String::new(),
                                        share_kind: share_kind.clone(),
                                        offline_type: offline_type.clone(),
                                        url: u.clone(),
                                        receive_code: rc.clone(),
                                        cost_points: 0,
                                        already_unlocked: true,
                                        unlocked_at: Utc::now().timestamp(),
                                    });
                                    cached_url = u;
                                    cached_rc = rc;
                                    cached_unlocked = true;
                                    unlocked = true;
                                    cost = 0;
                                } else if unlocked {
                                    cost = 0;
                                }
                            }
                            to_remember.push(PortalShare {
                                id: share_id,
                                resource_id: res_id,
                                status: status.clone(),
                                share_kind,
                                offline_type,
                                unlock_cost: cost as i32,
                                is_unlocked: unlocked,
                                ..Default::default()
                            });
                            if json_flex_str(obj.get("external_id")).is_empty() {
                                obj.insert(
                                    "external_id".into(),
                                    json!(format_external_id(share_id, res_id)),
                                );
                            }
                            if json_flex_str(obj.get("detail_url")).is_empty() {
                                obj.insert(
                                    "detail_url".into(),
                                    json!(format!(
                                        "{}{}",
                                        self.base_url,
                                        share_page_path(share_id)
                                    )),
                                );
                            }
                        }

                        obj.insert("cached_unlocked".into(), json!(cached_unlocked));
                        obj.insert("cached_url".into(), json!(cached_url));
                        obj.insert("cached_receive_code".into(), json!(cached_rc));
                        obj.insert("is_unlocked".into(), json!(unlocked));
                        obj.insert("unlock_cost".into(), json!(cost));
                    }
                    enriched_items.push(item);
                }
                if !to_remember.is_empty() {
                    self.remember_shares(&to_remember, 0, false);
                }

                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("获取片单 #{cid} 详情成功"),
                    data: json!({ "collection": col_obj, "items": enriched_items }),
                })
            }
            "unlock_share" => {
                let mut sid = json_flex_i64(params.get("share_id"));
                let mut rid = json_flex_i64(params.get("resource_id"));
                if let Some(ext) = params.get("external_id").and_then(Value::as_str)
                    && let Some((s, r)) = parse_external_id(ext)
                {
                    if sid <= 0 {
                        sid = s;
                    }
                    if rid <= 0 {
                        rid = r;
                    }
                }
                if sid <= 0 {
                    return Err(HexError::InvalidInput(
                        "请提供有效的 share_id 或 external_id".into(),
                    ));
                }
                let is_bp = json_flex_bool(params.get("is_big_package"));
                let pref = params.get("account").and_then(Value::as_str);
                let (res, acc_key, acc_label) = self
                    .unlock_share_with_pool(sid, rid, true, is_bp, pref)
                    .await?;
                let ent_val = self
                    .accounts
                    .iter()
                    .find(|a| a.key.eq_ignore_ascii_case(&acc_key))
                    .and_then(|a| a.client.cached_entitlements())
                    .map(|ent| ent.to_flat_json());

                let mut msg = if res.already || res.owner {
                    "已解锁（0 积分，直接返回链接）".to_owned()
                } else if res.cost_points > 0 {
                    format!("解锁成功（消耗 {} 积分）", res.cost_points)
                } else {
                    "免费解锁成功".to_owned()
                };
                if !acc_label.is_empty() {
                    msg = format!("{msg} · 使用账号：{acc_label}");
                }

                let mut data = json!({
                    "share_id": sid,
                    "resource_id": rid,
                    "external_id": format_external_id(sid, rid),
                    "url": res.url,
                    "receive_code": res.receive_code,
                    "share_kind": res.share_kind,
                    "offline_type": res.offline_type,
                    "cost_points": res.cost_points,
                    "already": res.already,
                    "owner": res.owner,
                    "account_key": acc_key,
                    "account_label": acc_label,
                    "is_big_package": is_bp,
                });
                if let Some(ent) = ent_val
                    && let Some(obj) = data.as_object_mut()
                {
                    obj.insert("entitlements".into(), ent);
                }

                Ok(SourceActionResponse {
                    ok: true,
                    message: msg,
                    data,
                })
            }
            "relogin" => {
                let accounts = self.select_accounts(params)?;
                let mut results: Vec<(&Dian115Account, Result<PortalMeResponse>)> =
                    Vec::with_capacity(accounts.len());
                for acc in &accounts {
                    let res = match acc.client.relogin().await {
                        Ok(()) => acc.client.get_me().await,
                        Err(e) => Err(e),
                    };
                    results.push((acc, res));
                }

                let ok_count = results.iter().filter(|(_, r)| r.is_ok()).count();
                if ok_count == 0 {
                    if results.len() == 1 {
                        return Err(results.into_iter().next().unwrap().1.unwrap_err());
                    }
                    let first_err = results
                        .into_iter()
                        .find_map(|(_, r)| r.err())
                        .map(|e| e.to_string())
                        .unwrap_or_default();
                    return Err(HexError::upstream(format!(
                        "所有颠影账号重新登录失败: {first_err}"
                    )));
                }

                let mut total_points = 0i32;
                let mut first_ok: Option<(&Dian115Account, PortalMeResponse)> = None;
                let mut account_data = Vec::with_capacity(results.len());
                for (acc, res) in results {
                    match res {
                        Ok(me) => {
                            total_points += me.user.points;
                            account_data.push(json!({
                                "account_key": acc.key,
                                "account_label": acc.label,
                                "email": acc.email,
                                "ok": true,
                                "user_id": me.user.id,
                                "username": me.user.username,
                                "nickname": me.user.nickname,
                                "points": me.user.points,
                                "auth_mode": acc.client.auth_mode_label(),
                            }));
                            if first_ok.is_none() {
                                first_ok = Some((acc, me));
                            }
                        }
                        Err(e) => {
                            account_data.push(json!({
                                "account_key": acc.key,
                                "account_label": acc.label,
                                "email": acc.email,
                                "ok": false,
                                "error": e.to_string(),
                            }));
                        }
                    }
                }

                let (first_acc, first_me) = first_ok.unwrap();
                let uid_fallback = format!("UID {}", first_me.user.id);
                let user_label = first_non_empty(&[
                    &first_me.user.nickname,
                    &first_me.user.username,
                    &uid_fallback,
                ]);
                let failed = accounts.len().saturating_sub(ok_count);
                let message = if accounts.len() == 1 {
                    format!(
                        "已重新登录颠影：{user_label}（当前积分 {}）",
                        first_me.user.points
                    )
                } else if failed > 0 {
                    format!(
                        "已重新登录 {ok_count}/{} 个颠影账号（失败 {failed} 个）：{} 等（总积分 {total_points}）",
                        accounts.len(),
                        first_non_empty(&[&first_acc.label, &user_label])
                    )
                } else {
                    format!(
                        "已重新登录 {ok_count}/{} 个颠影账号：{} 等（总积分 {total_points}）",
                        accounts.len(),
                        first_non_empty(&[&first_acc.label, &user_label])
                    )
                };

                Ok(SourceActionResponse {
                    ok: true,
                    message,
                    data: json!({
                        "user_id": first_me.user.id,
                        "username": first_me.user.username,
                        "nickname": first_me.user.nickname,
                        "points": total_points,
                        "auth_mode": first_acc.client.auth_mode_label(),
                        "relogged": ok_count,
                        "account_count": accounts.len(),
                        "accounts": account_data,
                    }),
                })
            }
            "test_turnstile" => {
                let cli = &self
                    .read_clients()
                    .first()
                    .ok_or_else(|| HexError::Config("未配置颠影账号".into()))?
                    .client;
                let pol = cli.get_policy().await?;
                if !pol.turnstile_enabled {
                    return Ok(SourceActionResponse {
                        ok: true,
                        message: "当前站点未开启 Turnstile".into(),
                        data: json!({ "turnstile_enabled": false }),
                    });
                }
                let tok = cli.acquire_turnstile_token("portal_login").await?;
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("Turnstile 求解成功（token 长度 {}）", tok.len()),
                    data: json!({ "turnstile_enabled": true, "token_length": tok.len() }),
                })
            }
            "clear_unlock_cache" => {
                let cleared = self.store.clear_unlocked();
                Ok(SourceActionResponse {
                    ok: true,
                    message: format!("已清理 {cleared} 条本地解锁缓存"),
                    data: json!({ "cleared": cleared }),
                })
            }
            _ => Err(HexError::Unsupported(format!(
                "不支持的颠影动作: {action_id}"
            ))),
        }
    }

    async fn search_nullbr_fallback(&self, query: &SearchQuery) -> Result<Vec<SourceItem>> {
        let url = if let Some(tmdb_id) = query.tmdb_id {
            let kind = if query.media_type == "tv" {
                "tv"
            } else {
                "movie"
            };
            format!("{}/{kind}/{tmdb_id}/115", self.base_url)
        } else {
            format!(
                "{}/search?query={}",
                self.base_url,
                urlencoding::encode(&query.keyword)
            )
        };
        let mut req = self.http.get(&url);
        if !self.nullbr_app_id.is_empty() {
            req = req.header("X-APP-ID", &self.nullbr_app_id);
        }
        if !self.nullbr_api_key.is_empty() {
            req = req.header("X-API-KEY", &self.nullbr_api_key);
        }
        let val: Value = req
            .send()
            .await
            .map_err(|e| HexError::Network(e.to_string()))?
            .error_for_status()
            .map_err(|e| HexError::upstream(e.to_string()))?
            .json()
            .await
            .map_err(|e| HexError::Parse(e.to_string()))?;

        let arr = val
            .get("115")
            .or_else(|| val.get("items"))
            .or_else(|| val.pointer("/data/items"))
            .or_else(|| val.pointer("/data/list"))
            .or_else(|| val.get("data"))
            .and_then(Value::as_array);
        let mut out = Vec::new();
        if let Some(items) = arr {
            for item in items {
                let link = item
                    .get("share_link")
                    .or_else(|| item.get("url"))
                    .or_else(|| item.get("link"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if link.is_empty() {
                    continue;
                }
                let title = item
                    .get("title")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(&query.keyword)
                    .to_owned();
                let size = item.get("size").and_then(Value::as_i64).unwrap_or(0);
                let rc = item
                    .get("receive_code")
                    .or_else(|| item.get("access_code"))
                    .or_else(|| item.get("password"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                out.push(SourceItem {
                    external_id: make_fingerprint("dian115", link),
                    source_kind: "cloud_share".into(),
                    provider: "115".into(),
                    title,
                    download_url: link.to_owned(),
                    receive_code: rc,
                    size_bytes: size,
                    unlocked: true,
                    ..Default::default()
                });
            }
        }
        Ok(out)
    }

    async fn search_portal(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        let Some(tmdb_id) = query.tmdb_id.filter(|&id| id > 0) else {
            // If no TMDB ID, allow keyword lookup via big_package resources when keyword is given
            if !query.keyword.trim().is_empty()
                && let Some(acc) = self.read_clients().first()
                && let Ok(val) = acc
                    .client
                    .list_big_packages(&json!({ "q": query.keyword.trim(), "page": 1, "size": 20 }))
                    .await
            {
                let mut items = Vec::new();
                if let Some(arr) = val.get("items").and_then(Value::as_array) {
                    for entry in arr {
                        let res = entry.get("resource").unwrap_or(&Value::Null);
                        let rid = res.get("id").and_then(Value::as_i64).unwrap_or(0);
                        let title = res
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if rid > 0 && !title.is_empty() {
                            items.push(SourceItem {
                                external_id: format!("resource:{rid}"),
                                source_kind: "cloud_share".into(),
                                provider: "115".into(),
                                title: title.to_owned(),
                                detail_url: format!(
                                    "{}{}",
                                    self.base_url,
                                    resource_by_id_page_path(rid)
                                ),
                                size_bytes: entry
                                    .get("max_size_bytes")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0),
                                requires_unlock: !entry
                                    .get("is_unlocked")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                unlock_cost: entry
                                    .get("min_unlock_cost")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0)
                                    as i32,
                                ..Default::default()
                            });
                        }
                    }
                }
                return Ok(SourceItemsResponse {
                    items,
                    warnings: Vec::new(),
                });
            }
            return Ok(SourceItemsResponse {
                items: Vec::new(),
                warnings: vec![
                    "颠影按 TMDB ID 精确检索，请从发现/订阅或带 TMDB ID 的搜索发起".into(),
                ],
            });
        };

        let media_type = normalize_media_type(&query.media_type);
        let season = if media_type == "tv" {
            query.season.unwrap_or(1).max(1)
        } else {
            0
        };

        let mut detail = None;
        let mut last_err = None;
        for acc in self.read_clients() {
            match acc
                .client
                .get_resource_detail(media_type, tmdb_id, season)
                .await
            {
                Ok(d) => {
                    detail = Some(d);
                    last_err = None;
                    break;
                }
                Err(e) => {
                    if last_err.is_none() {
                        last_err = Some(e);
                    }
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e);
        }
        let Some(detail) = detail else {
            return Ok(SourceItemsResponse::default());
        };
        if detail.shares.is_empty() {
            return Ok(SourceItemsResponse::default());
        }

        let is_bp = detail.resource.kind.eq_ignore_ascii_case("big_package");
        self.remember_shares(&detail.shares, detail.resource.id, is_bp);

        let mut items = Vec::with_capacity(detail.shares.len());
        for sh in &detail.shares {
            if sh.id <= 0 || is_inactive_share_status(&sh.status) {
                continue;
            }
            let (source_kind, provider) = classify_portal_share(sh);
            if source_kind.is_empty() {
                continue;
            }
            if source_kind != "cloud_share" && !self.include_offline {
                continue;
            }

            let res_id = if sh.resource_id > 0 {
                sh.resource_id
            } else {
                detail.resource.id
            };
            let ext_id = format_external_id(sh.id, res_id);

            let mut download_url = String::new();
            let mut receive_code = String::new();
            let mut unlocked = sh.is_unlocked;
            let mut requires_unlock = true;
            let mut unlock_cost = if unlocked { 0 } else { sh.unlock_cost.max(0) };

            if let Some(cached) = self.store.get_unlocked(sh.id) {
                download_url = cached.url;
                receive_code = cached.receive_code;
                unlocked = true;
                requires_unlock = false;
                unlock_cost = 0;
            } else {
                let inline_raw = first_non_empty(&[&sh.url_115, &sh.url]);
                let (u, rc) =
                    normalize_unlocked_link(&inline_raw, &sh.share_code, &sh.receive_code);
                if !u.is_empty() {
                    download_url = u;
                    receive_code = rc;
                    unlocked = true;
                    requires_unlock = false;
                    unlock_cost = 0;
                }
            }

            let ed2k = if source_kind == "ed2k"
                && download_url.to_ascii_lowercase().starts_with("ed2k://")
            {
                download_url.clone()
            } else {
                String::new()
            };

            let (title, subtitle) =
                build_share_title_and_subtitle(&detail.resource, sh, media_type, season);
            let item_season = if media_type == "tv" {
                if sh.season > 0 {
                    sh.season
                } else if sh.seasons.len() == 1 && sh.seasons[0] > 0 {
                    sh.seasons[0]
                } else {
                    season
                }
            } else {
                0
            };
            let item_episode = if sh.episodes.len() == 1 && sh.episodes[0] > 0 {
                sh.episodes[0]
            } else {
                0
            };

            items.push(SourceItem {
                external_id: ext_id,
                source_kind: source_kind.into(),
                provider: provider.into(),
                category: media_type.into(),
                title,
                subtitle,
                detail_url: format!("{}{}", self.base_url, share_page_path(sh.id)),
                download_url,
                receive_code,
                ed2k,
                imdb_id: detail.resource.imdb_id.trim().to_owned(),
                tmdb_id,
                season: item_season,
                episode: item_episode,
                size_bytes: sh.total_size_bytes,
                published_at: parse_portal_timestamp(&sh.created_at),
                files_hint: sh.file_list.iter().take(50).cloned().collect(),
                requires_unlock,
                unlock_cost,
                unlocked,
                ..Default::default()
            });
        }

        Ok(SourceItemsResponse {
            items,
            warnings: Vec::new(),
        })
    }
}

#[async_trait]
impl ResourceSource for Dian115Source {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "dian115"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<CandidateInput>> {
        let resp = self.search_rich(query).await?;
        Ok(resp
            .items
            .into_iter()
            .map(|it| it.into_candidate_input_for(&self.id, "dian115"))
            .collect())
    }

    async fn search_rich(&self, query: &SearchQuery) -> Result<SourceItemsResponse> {
        if self.is_nullbr_fallback() {
            let items = self.search_nullbr_fallback(query).await?;
            return Ok(SourceItemsResponse {
                items,
                warnings: Vec::new(),
            });
        }
        self.search_portal(query).await
    }

    async fn diagnose(&self) -> Result<SourceDiagnoseResult> {
        let start = Instant::now();
        if self.is_nullbr_fallback() {
            return Ok(SourceDiagnoseResult {
                ok: true,
                latency_ms: 0,
                message: "Nullbr 兼容回退模式".into(),
                sample_count: 0,
                checks: vec![DiagnoseCheck {
                    name: "mode".into(),
                    ok: true,
                    message: "legacy nullbr fallback".into(),
                }],
            });
        }
        let mut checks = Vec::new();
        let Some(first) = self.read_clients().into_iter().next() else {
            return Ok(SourceDiagnoseResult {
                ok: false,
                latency_ms: 0,
                message: "未配置可用颠影账号".into(),
                sample_count: 0,
                checks,
            });
        };
        match first.client.get_policy().await {
            Ok(pol) => checks.push(DiagnoseCheck {
                name: "policy".into(),
                ok: true,
                message: format!(
                    "站点可达，Turnstile {}",
                    if pol.turnstile_enabled {
                        "开启"
                    } else {
                        "关闭"
                    }
                ),
            }),
            Err(e) => {
                checks.push(DiagnoseCheck {
                    name: "policy".into(),
                    ok: false,
                    message: e.to_string(),
                });
                return Ok(SourceDiagnoseResult {
                    ok: false,
                    latency_ms: start.elapsed().as_millis() as i64,
                    message: format!("颠影连通失败: {e}"),
                    sample_count: 0,
                    checks,
                });
            }
        }
        let mut ok_accounts = 0usize;
        let mut total_points = 0i32;
        for acc in &self.accounts {
            match acc.client.get_me().await {
                Ok(me) => {
                    ok_accounts += 1;
                    total_points += me.user.points;
                    checks.push(DiagnoseCheck {
                        name: acc.key.clone(),
                        ok: true,
                        message: format!("{} · 积分 {}", acc.label, me.user.points),
                    });
                }
                Err(e) => checks.push(DiagnoseCheck {
                    name: acc.key.clone(),
                    ok: false,
                    message: e.to_string(),
                }),
            }
        }
        Ok(SourceDiagnoseResult {
            ok: ok_accounts > 0,
            latency_ms: start.elapsed().as_millis() as i64,
            message: format!(
                "{ok_accounts}/{} 个颠影账号可用，总积分 {total_points}",
                self.accounts.len()
            ),
            sample_count: ok_accounts,
            checks,
        })
    }
}

// ============================================================================
// Internal Helpers
// ============================================================================

pub fn format_external_id(share_id: i64, resource_id: i64) -> String {
    if resource_id > 0 {
        format!("dian115:{share_id}:{resource_id}")
    } else {
        format!("dian115:{share_id}")
    }
}

pub fn parse_external_id(raw: &str) -> Option<(i64, i64)> {
    let trimmed = raw.trim();
    let s = trimmed
        .strip_prefix("dian115:")
        .or_else(|| trimmed.strip_prefix("DIAN115:"))
        .unwrap_or(trimmed);
    let parts: Vec<&str> = s.split(':').map(str::trim).collect();
    if parts.len() >= 2 && parts[0].eq_ignore_ascii_case("share") {
        let sid = parts[1].parse::<i64>().ok().filter(|&v| v > 0)?;
        let rid = if parts.len() >= 4 && parts[2].eq_ignore_ascii_case("res") {
            parts[3].parse::<i64>().ok().filter(|&v| v > 0).unwrap_or(0)
        } else if parts.len() >= 3 {
            parts[2].parse::<i64>().ok().filter(|&v| v > 0).unwrap_or(0)
        } else {
            0
        };
        return Some((sid, rid));
    }
    let sid = parts.first()?.parse::<i64>().ok().filter(|&v| v > 0)?;
    let rid = parts
        .get(1)
        .and_then(|p| p.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(0);
    Some((sid, rid))
}

fn is_direct_115_cloud_url(raw: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = u.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    let is_115_host = host == "115.com"
        || host.ends_with(".115.com")
        || host == "115cdn.com"
        || host.ends_with(".115cdn.com")
        || host == "anxia.com"
        || host.ends_with(".anxia.com");
    is_115_host && u.path().starts_with("/s/")
}

fn extract_dian115_share_id_from_url(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let path = if let Ok(u) = reqwest::Url::parse(raw) {
        u.path().to_owned()
    } else if raw.starts_with('/') {
        raw.split('?').next().unwrap_or(raw).to_owned()
    } else {
        return None;
    };
    let rest = path.strip_prefix("/s/")?;
    let seg = rest.split('/').next()?.trim();
    if seg.is_empty() {
        return None;
    }
    if let Ok(id) = seg.parse::<i64>()
        && id > 0
    {
        return Some(id);
    }
    let decoded = decode_resource_key(seg).ok()?;
    let parts: Vec<&str> = decoded.split('|').collect();
    if parts.len() >= 4 && parts[0] == "1" && parts[1].eq_ignore_ascii_case("share") {
        parts[3].trim().parse::<i64>().ok().filter(|&v| v > 0)
    } else {
        None
    }
}

fn extract_dian115_resource_key_from_url(raw: &str) -> Option<String> {
    let path = if let Ok(u) = reqwest::Url::parse(raw) {
        u.path().to_owned()
    } else if raw.starts_with('/') {
        raw.split('?').next().unwrap_or(raw).to_owned()
    } else {
        return None;
    };
    let rest = path.strip_prefix("/r/")?;
    let seg = rest.split('/').next()?.trim();
    if seg.is_empty() {
        None
    } else {
        Some(seg.to_owned())
    }
}

fn extract_dian115_resource_id_from_url(raw: &str) -> Option<i64> {
    let path = if let Ok(u) = reqwest::Url::parse(raw) {
        u.path().to_owned()
    } else if raw.starts_with('/') {
        raw.split('?').next().unwrap_or(raw).to_owned()
    } else {
        return None;
    };
    let rest = path
        .strip_prefix("/resource/")
        .or_else(|| path.strip_prefix("/resources/"))?;
    rest.split('/')
        .next()?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|&v| v > 0)
}

pub fn extract_portal_token(raw: &str) -> String {
    let mut s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"cookie:"))
    {
        s = s[7..].trim();
    }
    if !s.contains('=') {
        return s.to_owned();
    }
    let mut fallback = String::new();
    for part in s.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches(['"', '\'']);
            if v.is_empty() {
                continue;
            }
            if k == "__Host-portal_token" {
                return v.to_owned();
            }
            if k == "portal_token" {
                fallback = v.to_owned();
            }
        }
    }
    fallback
}

fn extract_cookie_from_headers(headers: &reqwest::header::HeaderMap, target: &str) -> String {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(sc) = val.to_str() {
            let first = sc.split(';').next().unwrap_or(sc);
            if let Some((k, v)) = first.split_once('=')
                && k.trim() == target
            {
                return v.trim().to_owned();
            }
        }
    }
    String::new()
}

fn build_cookie_header(portal_tok: &str, browser_cookie: &str) -> String {
    let mut parts = Vec::new();
    if !portal_tok.is_empty() {
        parts.push(format!("portal_token={portal_tok}"));
        parts.push(format!("__Host-portal_token={portal_tok}"));
    }
    if !browser_cookie.is_empty() {
        parts.push(format!("__Host-portal_browser={browser_cookie}"));
    }
    parts.join("; ")
}

fn is_browser_proof_error(code: &str) -> bool {
    matches!(
        code,
        "browser_proof_required"
            | "browser_proof_invalid"
            | "browser_session_required"
            | "browser_session_invalid"
            | "browser_sig_invalid"
    )
}

fn is_auth_token_error(code: &str) -> bool {
    matches!(
        code,
        "no_token" | "unauthorized" | "invalid_token" | "token_revoked" | "token_expired"
    )
}

fn is_business_unlock_limit_429(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let code = val
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let msg = val.get("msg").and_then(Value::as_str).unwrap_or("");
    code == "unlock_daily_limit"
        || code == "unlock_cooldown"
        || code.contains("daily_limit")
        || (code.contains("big_package") && (code.contains("limit") || code.contains("quota")))
        || msg.contains("今日解锁次数已达上限")
        || (msg.contains("大包") && (msg.contains("上限") || msg.contains("耗尽")))
}

fn is_inactive_share_status(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "expired"
            | "deleted"
            | "disabled"
            | "rejected"
            | "invalid"
            | "removed"
            | "banned"
            | "hidden"
            | "inactive"
    )
}

fn classify_portal_share(sh: &PortalShare) -> (&'static str, &'static str) {
    match sh.share_kind.trim().to_ascii_lowercase().as_str() {
        "" | "115" => ("cloud_share", "115"),
        "offline" => {
            if sh.offline_type.trim().eq_ignore_ascii_case("ed2k") {
                ("ed2k", "ed2k")
            } else {
                ("magnet", "magnet")
            }
        }
        _ => ("", ""),
    }
}

fn normalize_unlocked_link(
    raw_url: &str,
    share_code: &str,
    receive_code: &str,
) -> (String, String) {
    let mut u = raw_url.trim().to_owned();
    let mut rc = receive_code.trim().to_owned();
    let sc = share_code.trim();

    if u.is_empty() && !sc.is_empty() {
        u = format!("https://115cdn.com/s/{sc}");
        if !rc.is_empty() {
            u.push_str(&format!("?password={}", urlencoding::encode(&rc)));
        }
        return (u, rc);
    }
    if !u.is_empty()
        && rc.is_empty()
        && let Ok(parsed) = reqwest::Url::parse(&u)
    {
        for (k, v) in parsed.query_pairs() {
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "password" | "pwd" | "receive_code"
            ) && !v.trim().is_empty()
            {
                rc = v.trim().to_owned();
                break;
            }
        }
    }
    if !u.is_empty()
        && !rc.is_empty()
        && (u.contains("115.com/s/") || u.contains("115cdn.com/s/") || u.contains("anxia.com/s/"))
        && !u.to_ascii_lowercase().contains("password=")
    {
        let sep = if u.contains('?') { '&' } else { '?' };
        u.push_str(&format!("{sep}password={}", urlencoding::encode(&rc)));
    }
    (u, rc)
}

fn first_non_empty(vals: &[&str]) -> String {
    vals.iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn json_flex_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn json_flex_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn json_flex_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => false,
    }
}

fn account_dedup_key(email: &str, token: &str) -> String {
    let ne = email.trim().to_ascii_lowercase();
    if !ne.is_empty() {
        return format!("email:{ne}");
    }
    let nt = token.trim();
    if !nt.is_empty() {
        let sum = Sha256::digest(nt.as_bytes());
        return format!("token:{}", hex::encode(&sum[..8]));
    }
    "empty".into()
}

fn resolve_share_season(sh: &PortalShare, media_type: &str, fallback_season: i32) -> i32 {
    if media_type != "tv" {
        return 0;
    }
    if sh.season > 0 {
        return sh.season;
    }
    if sh.seasons.len() == 1 && sh.seasons[0] > 0 {
        return sh.seasons[0];
    }
    fallback_season
}

fn resolve_share_episode_range(sh: &PortalShare, base_title: &str) -> (i32, i32) {
    if !sh.episodes.is_empty() {
        let mut min_ep = 0i32;
        let mut max_ep = 0i32;
        for &ep in &sh.episodes {
            if ep <= 0 {
                continue;
            }
            if min_ep == 0 || ep < min_ep {
                min_ep = ep;
            }
            if ep > max_ep {
                max_ep = ep;
            }
        }
        if min_ep > 0 && max_ep > min_ep {
            return (min_ep, max_ep);
        }
    }
    if sh.episode_count > 1 {
        let lower = base_title.to_ascii_lowercase();
        if lower.contains("e01") || base_title.contains("第01集") || base_title.contains("第1集")
        {
            return (1, sh.episode_count);
        }
    }
    (0, 0)
}

fn is_literal_bool_str(s: &str) -> bool {
    let t = s.trim();
    t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false")
}

fn build_share_title_and_subtitle(
    res: &PortalResource,
    sh: &PortalShare,
    media_type: &str,
    query_season: i32,
) -> (String, String) {
    let mut base_title = first_non_empty(&[
        &sh.title_override,
        &sh.offline_title,
        &sh.file_name,
        &sh.resource_title,
        &res.title,
    ]);
    if base_title.is_empty() {
        base_title = format!("颠影资源 #{}", sh.id);
    }
    let base_low = base_title.to_ascii_lowercase();
    let mut specs = Vec::new();
    if media_type == "tv" {
        let s_num = resolve_share_season(sh, media_type, query_season);
        let (min_ep, max_ep) = resolve_share_episode_range(sh, &base_title);
        if s_num > 0 && max_ep > min_ep {
            let range_tag = format!("S{s_num:02}E{min_ep:02}-E{max_ep:02}");
            if !base_low.contains(&range_tag.to_ascii_lowercase()) {
                specs.push(range_tag);
            }
        } else if s_num > 0 {
            let s_tag = format!("S{s_num:02}");
            if !base_low.contains(&s_tag.to_ascii_lowercase())
                && !base_title.contains(&format!("第{s_num}季"))
            {
                specs.push(s_tag);
            }
        }
    }
    let mut add_spec = |val: &str| {
        let v = val.trim();
        if v.is_empty() || is_literal_bool_str(v) {
            return;
        }
        if !base_low.contains(&v.to_ascii_lowercase()) {
            specs.push(v.to_owned());
        }
    };
    add_spec(&sh.tag_decoded.resolution);
    add_spec(&sh.tag_decoded.source);
    add_spec(&sh.tag_decoded.hdr);
    add_spec(&sh.tag_decoded.video_codec);
    add_spec(&sh.tag_decoded.audio_codec);
    add_spec(&sh.tag_decoded.frame_rate);

    let subtitle_label = sh.subtitle_label.trim();
    let chn_sub_raw = sh.tag_decoded.chn_sub.trim();
    let chn_sub_bool = chn_sub_raw.eq_ignore_ascii_case("true") || chn_sub_raw == "1";
    let chn_sub_non_false =
        !chn_sub_raw.is_empty() && !chn_sub_raw.eq_ignore_ascii_case("false") && chn_sub_raw != "0";
    if sh.has_chinese_subtitle || chn_sub_bool || chn_sub_non_false || subtitle_label.contains('中')
    {
        let sub_tag = if !chn_sub_raw.is_empty()
            && !is_literal_bool_str(chn_sub_raw)
            && chn_sub_raw != "1"
            && chn_sub_raw != "0"
        {
            chn_sub_raw
        } else if subtitle_label.contains('中') {
            subtitle_label
        } else {
            "中字"
        };
        if !base_low.contains("中字")
            && !base_low.contains("中英")
            && !base_low.contains(&sub_tag.to_ascii_lowercase())
        {
            specs.push(sub_tag.to_owned());
        }
    }
    let title = if specs.is_empty() {
        base_title
    } else {
        format!("{base_title} [{}]", specs.join(" "))
    };
    let mut sub_parts = Vec::new();
    if !sh.total_size_human.trim().is_empty() {
        sub_parts.push(sh.total_size_human.trim().to_owned());
    }
    if sh.episode_count > 0 {
        sub_parts.push(format!("{} 集", sh.episode_count));
    }
    if !sh.subtitle_label.trim().is_empty() {
        sub_parts.push(sh.subtitle_label.trim().to_owned());
    }
    (title, sub_parts.join(" · "))
}

fn parse_portal_timestamp(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp();
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Utc.from_utc_datetime(&ndt).timestamp();
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(ndt) = d.and_hms_opt(0, 0, 0)
    {
        return Utc.from_utc_datetime(&ndt).timestamp();
    }
    if let Ok(n) = s.parse::<i64>()
        && n > 0
    {
        return if n > 1_000_000_000_000 { n / 1000 } else { n };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier as _;

    #[test]
    fn encodes_and_decodes_xor_resource_key_matching_go_protocol() {
        let key = encode_resource_key("tmdb", "movie", 693134, 0);
        // Must match XOR mask [55, 161, 92, 233] + Base64 RawURL
        let raw = b"1|tmdb|movie|693134|0";
        let expected_bytes: Vec<u8> = raw
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ RESOURCE_KEY_MASK[i % 4])
            .collect();
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(expected_bytes);
        assert_eq!(key, expected);
        assert_eq!(decode_resource_key(&key).unwrap(), "1|tmdb|movie|693134|0");
        assert_eq!(
            resource_page_path("tv", 1399, 0),
            format!("/r/{}", encode_resource_key("tmdb", "tv", 1399, 1))
        );
    }

    #[test]
    fn generates_p256_jwk_and_verifiable_ieee_p1363_64byte_signature() {
        let (sk, jwk) = generate_browser_keypair();
        assert_eq!(jwk.kty, "EC");
        assert_eq!(jwk.crv, "P-256");
        let x_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&jwk.x)
            .unwrap();
        let y_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&jwk.y)
            .unwrap();
        assert_eq!(x_bytes.len(), 32);
        assert_eq!(y_bytes.len(), 32);

        let ts_ms = 1_740_000_000_123_i64;
        let nonce = "test-nonce-xyz";
        let sig_b64 = sign_portal_request(
            &sk,
            "GET",
            "/api/portal/resource-detail?key=abc",
            ts_ms,
            nonce,
            false,
        );
        let sig_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&sig_b64)
            .unwrap();
        assert_eq!(sig_bytes.len(), 64);

        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let expected_payload = format!(
            "portal-browser-request/v1\nGET\n/api/portal/resource-detail\n{ts_ms}\n{nonce}"
        );
        sk.verifying_key()
            .verify(expected_payload.as_bytes(), &sig)
            .expect("IEEE P1363 P-256 signature must verify");
    }

    #[test]
    fn parses_flexible_json_and_multi_account_lines() {
        let raw = r#"{
            "code": "ok",
            "resource": { "id": "42", "title": "三体", "tmdb_id": "197067", "is_unlocked": 1 },
            "shares": [{
                "id": "9001",
                "unlock_cost": "5",
                "is_unlocked": "false",
                "total_size_bytes": "21474836480",
                "seasons": "1,2",
                "file_list": [{"name":"ep01.mkv"},{"file_name":"ep02.mkv"}],
                "tag_decoded": "{\"resolution\":\"2160p\",\"hdr\":\"DV\",\"chn_sub\":true}"
            }]
        }"#;
        let parsed: PortalResourceDetailResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.resource.id, 42);
        assert_eq!(parsed.resource.tmdb_id, 197067);
        assert!(parsed.resource.is_unlocked);
        assert_eq!(parsed.shares.len(), 1);
        assert_eq!(parsed.shares[0].id, 9001);
        assert_eq!(parsed.shares[0].seasons, vec![1, 2]);
        assert_eq!(parsed.shares[0].file_list, vec!["ep01.mkv", "ep02.mkv"]);
        assert_eq!(parsed.shares[0].tag_decoded.resolution, "2160p");
        assert_eq!(parsed.shares[0].tag_decoded.chn_sub, "true");

        let specs = parse_extra_account_lines(
            "# comment\nuser1@test.com|pass1\nuser2@test.com|pass2|portal_token=eyJabc\n",
        )
        .unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(extract_portal_token(&specs[1].token), "eyJabc");
    }

    #[test]
    fn parses_portal_responses_with_explicit_null_fields() {
        // Real `/api/portal/me` response shape from m.dian115.com where non-VIP accounts
        // return `"vip_until": null` (and optional fields may be null).
        let me_raw = r#"{"code":"ok","unlock_count":75,"unread_msg":18,"user":{"avatar_updated_at":null,"avatar_url":"","consecutive_signin":13,"email":"u@example.com","id":5046,"nickname":"demo","nickname_updated_at":null,"points":802,"role":"user","username":"u_586396cb","vip":false,"vip_source":"","vip_until":null}}"#;
        let me: PortalMeResponse = serde_json::from_str(me_raw).unwrap();
        assert_eq!(me.code, "ok");
        assert_eq!(me.unlock_count, 75);
        assert_eq!(me.user.id, 5046);
        assert_eq!(me.user.points, 802);
        assert_eq!(me.user.consecutive_signin, 13);
        assert!(!me.user.vip);
        assert_eq!(me.user.vip_until, "");

        let me_null_user: PortalMeResponse =
            serde_json::from_str(r#"{"code":"error","msg":null,"user":null,"unlock_count":null}"#)
                .unwrap();
        assert_eq!(me_null_user.code, "error");
        assert_eq!(me_null_user.user.id, 0);

        let ent: PortalEntitlements = serde_json::from_str(
            r#"{"growth":null,"membership":null,"benefits":null,"usage":null,"remaining":null,"permissions":null,"resets_at":null}"#,
        )
        .unwrap();
        assert!(ent.permissions.is_empty());
        assert_eq!(ent.resets_at, "");

        let pol: PortalPolicy =
            serde_json::from_str(r#"{"turnstile_enabled":null,"turnstile_site_key":null}"#)
                .unwrap();
        assert!(!pol.turnstile_enabled);
        assert_eq!(pol.turnstile_site_key, "");

        let detail: PortalResourceDetailResponse = serde_json::from_str(
            r#"{"code":"ok","msg":null,"resource":null,"shares":null,"available_seasons":null}"#,
        )
        .unwrap();
        assert_eq!(detail.code, "ok");
        assert!(detail.shares.is_empty());
    }

    #[test]
    fn enforces_budget_guardrail_when_auto_unlock_disabled() {
        let src = Dian115Source::from_config(Dian115Config {
            id: "d1".into(),
            token: "fake-token".into(),
            auto_unlock_paid: false,
            ..Default::default()
        })
        .unwrap();
        src.remember_shares(
            &[PortalShare {
                id: 777,
                resource_id: 88,
                unlock_cost: 5,
                is_unlocked: false,
                ..Default::default()
            }],
            88,
            false,
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(src.unlock_share_with_pool(777, 88, false, false, None))
            .unwrap_err();
        assert!(matches!(err, HexError::RiskBlocked(_)));
    }

    #[tokio::test]
    async fn browser_challenge_session_and_signed_requests_work_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sig_header_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sig_c = sig_header_seen.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut cl: Option<usize> = None;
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
                        for line in String::from_utf8_lossy(&data[..pos]).lines() {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                cl = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                    if let Some(hend) = header_end {
                        if let Some(c) = cl {
                            if data.len() >= hend + c {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&data).to_string();
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let low = raw.to_ascii_lowercase();
                if low.contains("x-portal-browser-sig:")
                    && low.contains("x-portal-browser-proof: proof-ok")
                {
                    sig_c.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let (ct, body, extra) = if path == "/api/portal/auth/browser-challenge" {
                    (
                        "application/json",
                        json!({
                            "code": "ok",
                            "proof": "proof-ok",
                            "ttl": 300
                        })
                        .to_string(),
                        "",
                    )
                } else if path == "/api/portal/auth/browser-session" {
                    (
                        "application/json",
                        json!({
                            "code": "ok",
                            "server_time_ms": Utc::now().timestamp_millis(),
                            "ttl": 600
                        })
                        .to_string(),
                        "Set-Cookie: __Host-portal_browser=bsid-1; Path=/\r\n",
                    )
                } else if path == "/api/portal/me" {
                    (
                        "application/json",
                        json!({
                            "code": "ok",
                            "user": {
                                "id": 101,
                                "email": "u@example.com",
                                "username": "alice",
                                "points": 88,
                                "vip_level": 2
                            },
                            "signed_in_today": false
                        })
                        .to_string(),
                        "",
                    )
                } else {
                    ("application/json", json!({"code": "ok"}).to_string(), "")
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "d-e2e".into(),
            base_url: format!("http://{addr}"),
            token: "tok-123".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        let resp = src
            .execute_action("account_info", &json!({}))
            .await
            .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data.get("points").and_then(Value::as_i64), Some(88));
        assert!(sig_header_seen.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn from_plugin_instance_reads_both_go_accounts_and_legacy_accounts_text_and_exposes_schedule() {
        // 1. Go canonical string `extra["accounts"]` + legacy `extra["accounts_text"]`
        let inst: PluginInstanceConfig = serde_yaml_ng::from_str(
            r#"
id: dian-multi
type: dian115
name: Dian115 Multi
username: primary@example.com
password: pw0
extra:
  accounts: |
    a1@example.com|pw1
    a2@example.com|pw2|tok2
  accounts_text: |
    a2@example.com|pw2|tok2
    a3@example.com|pw3
"#,
        )
        .unwrap();
        let src = Dian115Source::from_plugin_instance(&inst, None, None).unwrap();
        // primary + a1 + a2 + a3 = 4 deduplicated accounts!
        assert_eq!(src.account_count(), 4);

        // 2. YAML array form of `extra["accounts"]` (both mapping and string elements)
        let inst_arr: PluginInstanceConfig = serde_yaml_ng::from_str(
            r#"
id: dian-arr
type: dian115
extra:
  accounts:
    - email: arr1@example.com
      password: pw1
    - "arr2@example.com|pw2|tok2"
"#,
        )
        .unwrap();
        let src_arr = Dian115Source::from_plugin_instance(&inst_arr, None, None).unwrap();
        assert_eq!(src_arr.account_count(), 2);

        // 3. Scheduled action spec helper exposes daily_signin at 08:05 ("5 8 * * *"), disabled by default
        let scheds = Dian115Source::scheduled_actions();
        assert_eq!(scheds.len(), 1);
        assert_eq!(scheds[0].id, "daily_signin");
        assert_eq!(scheds[0].action_id, "checkin");
        assert_eq!(scheds[0].cron, "5 8 * * *");
        assert!(
            !scheds[0].enabled_by_default,
            "daily_signin must default to disabled (aligned with Go manifest)"
        );
    }

    #[tokio::test]
    async fn unlock_resource_and_resolve_share_link_handle_direct_links_and_cached_shares() {
        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-unlock-test".into(),
            token: "tok-primary".into(),
            ..Default::default()
        })
        .unwrap();

        // Direct 115 share link passes through without spending points
        let direct = src
            .unlock_resource("https://115cdn.com/s/sw3direct")
            .await
            .unwrap();
        assert_eq!(direct.kind, "link");
        assert_eq!(direct.url, "https://115cdn.com/s/sw3direct");
        assert!(direct.already_unlocked);
        assert_eq!(direct.cost_points, 0);

        // Direct magnet passes through with extracted info_hash
        let mag = src
            .resolve_share_link(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                false,
            )
            .await
            .unwrap();
        assert_eq!(mag.kind, "magnet");
        assert_eq!(mag.info_hash, "0123456789abcdef0123456789abcdef01234567");

        // Pre-cached unlocked share resolves from local cache for both external_id and /s/<id> URL!
        src.store.save_unlocked(UnlockedShareRecord {
            share_id: 5566,
            resource_id: 7788,
            url: "https://115cdn.com/s/sw3cached".into(),
            receive_code: "abcd".into(),
            cost_points: 0,
            unlocked_at: 1_740_000_000,
            ..Default::default()
        });
        let from_ext = src.unlock_resource("dian115:5566:7788").await.unwrap();
        assert_eq!(from_ext.url, "https://115cdn.com/s/sw3cached");
        assert_eq!(from_ext.receive_code, "abcd");
        assert!(from_ext.already_unlocked);

        let from_url = src
            .resolve_share_link("https://m.dian115.com/s/5566", false)
            .await
            .unwrap();
        assert_eq!(from_url.url, "https://115cdn.com/s/sw3cached");
        assert_eq!(from_url.receive_code, "abcd");
    }

    #[tokio::test]
    async fn big_package_and_collection_detail_backfill_local_unlock_cache_and_actions_align_with_go()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut cl: Option<usize> = None;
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
                        for line in String::from_utf8_lossy(&data[..pos]).lines() {
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                cl = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                    if let Some(hend) = header_end {
                        if let Some(c) = cl {
                            if data.len() >= hend + c {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&data).to_string();
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let (body, extra) = if path == "/api/portal/auth/browser-challenge" {
                    (
                        json!({ "code": "ok", "proof": "proof-ok", "ttl": 300 }).to_string(),
                        "",
                    )
                } else if path == "/api/portal/auth/browser-session" {
                    (
                        json!({
                            "code": "ok",
                            "server_time_ms": Utc::now().timestamp_millis(),
                            "ttl": 600
                        })
                        .to_string(),
                        "Set-Cookie: __Host-portal_browser=bsid-2; Path=/\r\n",
                    )
                } else if path.starts_with("/api/portal/resource-detail") {
                    (
                        json!({
                            "code": "ok",
                            "resource": {
                                "id": 500,
                                "kind": "big_package",
                                "title": "4K 典藏大包",
                                "default_unlock_cost": 50,
                                "is_unlocked": false
                            },
                            "shares": [
                                {
                                    "id": 901,
                                    "resource_id": 500,
                                    "share_kind": "115",
                                    "unlock_cost": 50,
                                    "is_unlocked": false,
                                    "title_override": "大包版本A"
                                },
                                {
                                    "id": 902,
                                    "resource_id": 500,
                                    "share_kind": "115",
                                    "unlock_cost": 80,
                                    "is_unlocked": false,
                                    "title_override": "大包版本B"
                                }
                            ]
                        })
                        .to_string(),
                        "",
                    )
                } else if path == "/api/portal/collections/77" {
                    (
                        json!({
                            "code": "ok",
                            "collection": {
                                "id": 77,
                                "title": "高分科幻片单",
                                "item_count": 2
                            }
                        })
                        .to_string(),
                        "",
                    )
                } else if path == "/api/portal/collections/77/items" {
                    (
                        json!({
                            "code": "ok",
                            "items": [
                                {
                                    "item_id": 1,
                                    "resource_id": 500,
                                    "share_id": 901,
                                    "resource_title": "片单条目1",
                                    "unlock_cost": 50,
                                    "is_unlocked": false
                                },
                                {
                                    "item_id": 2,
                                    "resource_id": 501,
                                    "share_id": 903,
                                    "resource_title": "片单条目2",
                                    "unlock_cost": 20,
                                    "is_unlocked": false
                                }
                            ]
                        })
                        .to_string(),
                        "",
                    )
                } else if path == "/api/portal/me/entitlements" {
                    (
                        json!({
                            "code": "ok",
                            "entitlements": {
                                "membership": "member",
                                "growth": { "level": 3, "name": "Lv3" },
                                "benefits": { "unlock_daily": 20, "big_package_daily": 5, "api_daily": 1000, "api_minute": 60 },
                                "usage": { "unlocks": 2, "big_package_unlocks": 1, "api_calls": 10 },
                                "remaining": { "unlock_daily": 18, "big_package_daily": 4, "api_daily": 990 }
                            }
                        })
                        .to_string(),
                        "",
                    )
                } else if path == "/api/portal/unlock" {
                    (
                        json!({
                            "code": "ok",
                            "owner": true,
                            "already": false,
                            "unlock": { "cost_points": 0, "owner": true },
                            "payload": {
                                "url_115": "https://115cdn.com/s/sw902fresh",
                                "receive_code": "wxyz",
                                "share_kind": "115",
                                "offline_type": ""
                            }
                        })
                        .to_string(),
                        "",
                    )
                } else {
                    (json!({ "code": "ok" }).to_string(), "")
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "d-parity-test".into(),
            base_url: format!("http://{addr}"),
            email: "a1@example.com".into(),
            token: "tok-a1".into(),
            accounts: vec![Dian115AccountSpec {
                email: "a2@example.com".into(),
                password: String::new(),
                token: "tok-a2".into(),
            }],
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // Put account #2 into risk cooldown and pre-cache unlocked share 901 locally.
        src.accounts[1]
            .client
            .trigger_cooldown(Duration::from_secs(120), "风控测试冷却");
        src.store.save_unlocked(UnlockedShareRecord {
            share_id: 901,
            resource_id: 500,
            account: "a1@example.com".into(),
            share_kind: "115".into(),
            offline_type: String::new(),
            url: "https://115cdn.com/s/sw901cached?password=abcd".into(),
            receive_code: "abcd".into(),
            cost_points: 50,
            unlocked_at: 1_740_000_000,
            ..Default::default()
        });

        // 1. P1-29: big_package_detail backfills local unlock cache for share 901 while leaving 902 locked.
        let bp_resp = src
            .execute_action("big_package_detail", &json!({ "resource_id": 500 }))
            .await
            .unwrap();
        let bp_shares = bp_resp.data["shares"].as_array().unwrap();
        assert_eq!(bp_shares.len(), 2);
        let s901 = bp_shares.iter().find(|s| s["share_id"] == 901).unwrap();
        assert_eq!(s901["cached_unlocked"], json!(true));
        assert_eq!(
            s901["cached_url"],
            json!("https://115cdn.com/s/sw901cached?password=abcd")
        );
        assert_eq!(s901["cached_receive_code"], json!("abcd"));
        assert_eq!(s901["is_unlocked"], json!(true));
        assert_eq!(s901["unlock_cost"], json!(0));
        let s902 = bp_shares.iter().find(|s| s["share_id"] == 902).unwrap();
        assert_eq!(s902["cached_unlocked"], json!(false));
        assert_eq!(s902["is_unlocked"], json!(false));
        assert_eq!(s902["unlock_cost"], json!(80));

        // 2. P1-29: collection_detail backfills local unlock cache for share 901 while leaving 903 locked.
        let col_resp = src
            .execute_action("collection_detail", &json!({ "collection_id": 77 }))
            .await
            .unwrap();
        let col_items = col_resp.data["items"].as_array().unwrap();
        assert_eq!(col_items.len(), 2);
        let c901 = col_items.iter().find(|s| s["share_id"] == 901).unwrap();
        assert_eq!(c901["cached_unlocked"], json!(true));
        assert_eq!(
            c901["cached_url"],
            json!("https://115cdn.com/s/sw901cached?password=abcd")
        );
        assert_eq!(c901["cached_receive_code"], json!("abcd"));
        assert_eq!(c901["is_unlocked"], json!(true));
        assert_eq!(c901["unlock_cost"], json!(0));
        let c903 = col_items.iter().find(|s| s["share_id"] == 903).unwrap();
        assert_eq!(c903["cached_unlocked"], json!(false));
        assert_eq!(c903["is_unlocked"], json!(false));
        assert_eq!(c903["unlock_cost"], json!(20));

        // 3. P2: entitlements exposes `in_risk_cooldown` and supports `account` filter.
        let ent_all = src
            .execute_action("entitlements", &json!({ "force": true }))
            .await
            .unwrap();
        let ent_accounts = ent_all.data["accounts"].as_array().unwrap();
        assert_eq!(ent_accounts.len(), 2);
        let a1 = ent_accounts
            .iter()
            .find(|a| a["account_key"] == "a1@example.com")
            .unwrap();
        assert_eq!(a1["ok"], json!(true));
        assert_eq!(a1["in_risk_cooldown"], json!(false));
        assert_eq!(a1["entitlements"]["unlock_daily_remaining"], json!(18));
        let a2 = ent_accounts
            .iter()
            .find(|a| a["account_key"] == "a2@example.com")
            .unwrap();
        assert_eq!(a2["ok"], json!(false));
        assert_eq!(a2["in_risk_cooldown"], json!(true));

        let ent_filtered = src
            .execute_action("entitlements", &json!({ "account": "a2@example.com" }))
            .await
            .unwrap();
        let filt_accounts = ent_filtered.data["accounts"].as_array().unwrap();
        assert_eq!(filt_accounts.len(), 1);
        assert_eq!(filt_accounts[0]["account_key"], json!("a2@example.com"));
        assert_eq!(filt_accounts[0]["in_risk_cooldown"], json!(true));

        assert!(
            src.execute_action("entitlements", &json!({ "account": "missing@example.com" }))
                .await
                .is_err()
        );

        // 4. P2: unlock_share aligns all Go fields (`account_label`, `external_id`, `share_kind`, `offline_type`, `owner`, `entitlements`).
        let unlock_resp = src
            .execute_action(
                "unlock_share",
                &json!({ "share_id": 902, "resource_id": 500, "is_big_package": true }),
            )
            .await
            .unwrap();
        assert!(unlock_resp.ok);
        assert_eq!(unlock_resp.data["share_id"], json!(902));
        assert_eq!(unlock_resp.data["resource_id"], json!(500));
        assert_eq!(unlock_resp.data["external_id"], json!("dian115:902:500"));
        assert_eq!(unlock_resp.data["account_key"], json!("a1@example.com"));
        assert_eq!(unlock_resp.data["account_label"], json!("a1@example.com"));
        assert_eq!(unlock_resp.data["share_kind"], json!("115"));
        assert_eq!(unlock_resp.data["offline_type"], json!(""));
        assert_eq!(unlock_resp.data["owner"], json!(true));
        assert_eq!(unlock_resp.data["is_big_package"], json!(true));
        assert_eq!(
            unlock_resp.data["entitlements"]["unlock_daily_remaining"],
            json!(18)
        );
    }

    #[tokio::test]
    async fn dian115_parity_external_id_title_specs_checkin_entitlements_and_collection_backfill() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. parse_external_id supports canonical and legacy `share:<id>:res:<id>` formats
        assert_eq!(parse_external_id("dian115:12345:678"), Some((12345, 678)));
        assert_eq!(parse_external_id("dian115:12345"), Some((12345, 0)));
        assert_eq!(
            parse_external_id("dian115:share:12345:res:678"),
            Some((12345, 678))
        );
        assert_eq!(parse_external_id("dian115:share:12345"), Some((12345, 0)));
        assert_eq!(parse_external_id("dian115:0:678"), None);

        // 2. build_share_title_and_subtitle: string chn_sub, subtitle_label "中", frame_rate, single-season fallback & S01E01-E12 range
        let res = PortalResource {
            title: "Severance".into(),
            ..Default::default()
        };
        let sh = PortalShare {
            id: 777,
            seasons: vec![2],
            episodes: vec![1, 2, 3, 12],
            episode_count: 12,
            subtitle_label: "内封简繁中字".into(),
            tag_decoded: PortalTagDecoded {
                resolution: "2160p".into(),
                source: "WEB-DL".into(),
                frame_rate: "60fps".into(),
                chn_sub: "中英双字".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (title, sub) = build_share_title_and_subtitle(&res, &sh, "tv", 1);
        assert!(title.contains("S02E01-E12"), "title={title}");
        assert!(title.contains("60fps"), "title={title}");
        assert!(title.contains("中英双字"), "title={title}");
        assert!(sub.contains("12 集"), "sub={sub}");

        let sh_label_only = PortalShare {
            id: 778,
            seasons: vec![1],
            subtitle_label: "官方中字".into(),
            ..Default::default()
        };
        let (title2, _) = build_share_title_and_subtitle(&res, &sh_label_only, "tv", 0);
        assert!(title2.contains("S01"), "title2={title2}");
        assert!(title2.contains("官方中字"), "title2={title2}");

        // 3. Mock portal server:
        //    - `/api/portal/me` succeeds with points=320, vip=true, nickname="Tester"
        //    - `/api/portal/me/entitlements` returns HTTP 500 (testing get_me fallback ok: true!)
        //    - `/api/portal/signin` succeeds for acc1 and fails (HTTP 500) for acc2
        //    - `/api/portal/collections/88` returns inline unlocked url_115
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signin_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let signin_hits_srv = signin_hits.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let signin_hits_req = signin_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .split('?')
                        .next()
                        .unwrap_or("");
                    let is_acc2 = req.contains("tok-b2");

                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "proof-ok", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 600
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=bsid-w18; Path=/\r\n",
                        )
                    } else if path == "/api/portal/me" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "user": {
                                    "id": 1,
                                    "username": "u1",
                                    "nickname": "Tester",
                                    "points": 320,
                                    "vip": true
                                },
                                "unlock_count": 5
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        (
                            "HTTP/1.1 500 Internal Server Error",
                            json!({ "code": "err", "msg": "entitlements temporarily unavailable" })
                                .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/signin" {
                        signin_hits_req.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if is_acc2 {
                            (
                                "HTTP/1.1 500 Internal Server Error",
                                json!({ "code": "err", "msg": "signin failed" }).to_string(),
                                "",
                            )
                        } else {
                            (
                                "HTTP/1.1 200 OK",
                                json!({
                                    "code": "ok",
                                    "msg": "签到成功",
                                    "points_delta": 15,
                                    "points_balance": 335,
                                    "consecutive_signin": 4
                                })
                                .to_string(),
                                "",
                            )
                        }
                    } else if path == "/api/portal/collections/88" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "collection": { "id": 88, "title": "精选片单", "item_count": 1 }
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/collections/88/items" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "items": [{
                                    "share_id": 9901,
                                    "resource_id": 5501,
                                    "status": "active",
                                    "share_kind": "115",
                                    "url_115": "https://115cdn.com/s/sw_inline_88?password=qwer",
                                    "receive_code": "qwer",
                                    "unlock_cost": 30,
                                    "is_unlocked": true
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        ("HTTP/1.1 200 OK", json!({ "code": "ok" }).to_string(), "")
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "d-wave18-test".into(),
            base_url: format!("http://{addr}"),
            email: "b1@example.com".into(),
            token: "tok-b1".into(),
            accounts: vec![Dian115AccountSpec {
                email: "b2@example.com".into(),
                password: String::new(),
                token: "tok-b2".into(),
            }],
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // entitlements calls get_me() -> populates points/vip/nickname/total_points & ok=true even if entitlements fails
        let ent = src
            .execute_action("entitlements", &json!({ "account": "b1@example.com" }))
            .await
            .unwrap();
        assert!(
            ent.ok,
            "account ok when get_me succeeds despite entitlements error"
        );
        assert_eq!(ent.data["total_points"], json!(320));
        let ent_acc = &ent.data["accounts"][0];
        assert_eq!(ent_acc["ok"], json!(true));
        assert_eq!(ent_acc["points"], json!(320));
        assert_eq!(ent_acc["vip"], json!(true));
        assert_eq!(ent_acc["nickname"], json!("Tester"));

        // checkin honors account filter, ok: any_ok (false when targeted account fails), and skip_if_done_today
        let ck_fail = src
            .execute_action("checkin", &json!({ "account": "b2@example.com" }))
            .await
            .unwrap();
        assert!(
            !ck_fail.ok,
            "checkin must return ok: false when all targeted accounts fail"
        );

        let ck_ok = src
            .execute_action("checkin", &json!({ "account": "b1@example.com" }))
            .await
            .unwrap();
        assert!(ck_ok.ok);
        let hits_after_first = signin_hits.load(std::sync::atomic::Ordering::SeqCst);

        let ck_skip = src
            .execute_action(
                "checkin",
                &json!({ "account": "b1@example.com", "skip_if_done_today": true }),
            )
            .await
            .unwrap();
        assert!(ck_skip.ok);
        assert_eq!(ck_skip.data["accounts"][0]["skipped"], json!(true));
        assert_eq!(
            signin_hits.load(std::sync::atomic::Ordering::SeqCst),
            hits_after_first,
            "skip_if_done_today must skip network signin call"
        );

        // collection_detail backfills remember_shares AND local unlock cache for inline share links
        let col = src
            .execute_action("collection_detail", &json!({ "collection_id": 88 }))
            .await
            .unwrap();
        assert!(col.ok);
        let cached = src
            .store
            .get_unlocked(9901)
            .expect("inline collection link must be backfilled into local unlock cache");
        assert!(cached.url.contains("sw_inline_88"));
        assert!(
            src.known_shares.lock().unwrap().contains_key(&9901),
            "collection_detail must backfill remember_shares"
        );

        srv.abort();
    }

    #[test]
    fn extract_dian115_share_id_roundtrips_xor_share_page_path() {
        let path = share_page_path(123456);
        assert_eq!(extract_dian115_share_id_from_url(&path), Some(123456));
        assert_eq!(
            extract_dian115_share_id_from_url(&format!("https://m.dian115.com{path}?from=search")),
            Some(123456)
        );
        assert_eq!(
            extract_dian115_share_id_from_url("https://m.dian115.com/s/5566"),
            Some(5566)
        );
        // Non-share resource key under /s/ must not parse as share ID
        let tmdb_key = encode_resource_key("tmdb", "movie", 999, 0);
        assert_eq!(
            extract_dian115_share_id_from_url(&format!("/s/{tmdb_key}")),
            None
        );
    }

    #[test]
    fn min_interval_sec_config_defaults_and_clamps_and_select_account_for_unlock_rules() {
        // 1. Default min_interval_sec = 2.5, floor clamp = 1.0, custom preserved
        let inst_default: PluginInstanceConfig = serde_yaml_ng::from_str(
            r#"
id: d-int-default
type: dian115
name: Default
token: tok1
"#,
        )
        .unwrap();
        let cfg_def = Dian115Config::from_plugin_instance(&inst_default, None, None).unwrap();
        assert!((cfg_def.min_interval_sec - 2.5).abs() < 1e-6);

        let inst_low: PluginInstanceConfig = serde_yaml_ng::from_str(
            r#"
id: d-int-low
type: dian115
name: Low
token: tok1
extra:
  min_interval_sec: 0.2
"#,
        )
        .unwrap();
        let cfg_low = Dian115Config::from_plugin_instance(&inst_low, None, None).unwrap();
        assert!((cfg_low.min_interval_sec - 1.0).abs() < 1e-6);

        let inst_custom: PluginInstanceConfig = serde_yaml_ng::from_str(
            r#"
id: d-int-custom
type: dian115
name: Custom
token: tok1
extra:
  min_interval_sec: 3.5
"#,
        )
        .unwrap();
        let cfg_custom = Dian115Config::from_plugin_instance(&inst_custom, None, None).unwrap();
        assert!((cfg_custom.min_interval_sec - 3.5).abs() < 1e-6);

        // 2. select_account_for_unlock: big_package uses quota_used directly (not store_used.max(quota_used)),
        //    and preferred matches label & 1-based index.
        let src = Dian115Source::from_config(Dian115Config {
            id: "d-sel-test".into(),
            token: "tok-1".into(),
            accounts: vec![Dian115AccountSpec {
                email: "second@example.com".into(),
                password: String::new(),
                token: "tok-2".into(),
            }],
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        let today = shanghai_date_key();
        // Account 0: 10 regular unlocks in local store, 0 big_package unlocks used
        for sid in 1..=10_i64 {
            src.store.save_unlocked(UnlockedShareRecord {
                share_id: sid,
                account: src.accounts[0].key.clone(),
                url: format!("https://115cdn.com/s/sw3test{sid}"),
                ..Default::default()
            });
        }
        assert_eq!(src.store.account_today_unlocks(&src.accounts[0].key), 10);
        assert_eq!(src.accounts[0].client.min_interval(), Duration::ZERO);
        {
            let mut es = src.accounts[0].client.entitlements.lock().unwrap();
            es.cached = Some(PortalEntitlements {
                benefits: PortalEntitlementsQuota {
                    unlock_daily: 20,
                    big_package_daily: 5,
                    api_daily: 1000,
                    api_minute: 60,
                },
                usage: PortalEntitlementsUsage {
                    date: today.clone(),
                    unlocks: 10,
                    big_package_unlocks: 0,
                    api_calls: 0,
                },
                remaining: PortalEntitlementsQuota {
                    unlock_daily: 10,
                    big_package_daily: 5,
                    api_daily: 1000,
                    api_minute: 60,
                },
                ..Default::default()
            });
            es.cached_at = Some(Instant::now());
        }
        // Account 1: 0 regular unlocks in local store, 2 big_package unlocks used
        {
            let mut es = src.accounts[1].client.entitlements.lock().unwrap();
            es.cached = Some(PortalEntitlements {
                benefits: PortalEntitlementsQuota {
                    unlock_daily: 20,
                    big_package_daily: 5,
                    api_daily: 1000,
                    api_minute: 60,
                },
                usage: PortalEntitlementsUsage {
                    date: today,
                    unlocks: 0,
                    big_package_unlocks: 2,
                    api_calls: 0,
                },
                remaining: PortalEntitlementsQuota {
                    unlock_daily: 20,
                    big_package_daily: 3,
                    api_daily: 1000,
                    api_minute: 60,
                },
                ..Default::default()
            });
            es.cached_at = Some(Instant::now());
        }

        // For big_package unlock: account 0 (0 bp used) MUST beat account 1 (2 bp used) despite store_used=10!
        let picked_bp = src
            .select_account_for_unlock(0, false, true, false, &HashSet::new(), None)
            .unwrap();
        assert_eq!(picked_bp.key, src.accounts[0].key);

        // Preferred matching by label ("主账号") and 1-based index ("2")
        let picked_label = src
            .select_account_for_unlock(0, false, false, false, &HashSet::new(), Some("主账号"))
            .unwrap();
        assert_eq!(picked_label.key, "primary");

        let picked_idx = src
            .select_account_for_unlock(0, false, false, false, &HashSet::new(), Some("2"))
            .unwrap();
        assert_eq!(picked_idx.key, "second@example.com");

        let missing =
            src.select_account_for_unlock(0, false, false, false, &HashSet::new(), Some("99"));
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn dian115_search_relogin_account_info_and_request_pacing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut cl: Option<usize> = None;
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
                            for line in String::from_utf8_lossy(&data[..pos]).lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    cl = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        if let Some(hend) = header_end {
                            if let Some(c) = cl {
                                if data.len() >= hend + c {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&data);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let is_acc2 = req.contains("tok-p2") || req.contains("p2@example.com");

                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "proof-w19", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 600
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=bsid-w19; Path=/\r\n",
                        )
                    } else if path == "/api/portal/auth/policy" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "turnstile_enabled": false }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/login" {
                        if is_acc2 {
                            (
                                "HTTP/1.1 401 Unauthorized",
                                json!({ "code": "invalid_credentials", "msg": "bad password" })
                                    .to_string(),
                                "",
                            )
                        } else {
                            (
                                "HTTP/1.1 200 OK",
                                json!({ "code": "ok", "token": "tok-p1-fresh" }).to_string(),
                                "Set-Cookie: __Host-portal_token=tok-p1-fresh; Path=/\r\n",
                            )
                        }
                    } else if path == "/api/portal/me" {
                        let pts = if is_acc2 { 200 } else { 150 };
                        let uid = if is_acc2 { 22 } else { 11 };
                        let uname = if is_acc2 { "user2" } else { "user1" };
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "user": {
                                    "id": uid,
                                    "username": uname,
                                    "nickname": format!("Nick-{uname}"),
                                    "points": pts,
                                    "vip": true,
                                    "consecutive_signin": 5
                                },
                                "unlock_count": 3
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "entitlements": {
                                    "membership": "member",
                                    "growth": { "level": 2, "name": "Lv2" },
                                    "benefits": { "unlock_daily": 20, "big_package_daily": 4, "api_daily": 1000, "api_minute": 60 },
                                    "usage": { "unlocks": 5, "big_package_unlocks": 1, "api_calls": 10 },
                                    "remaining": { "unlock_daily": 15, "big_package_daily": 3, "api_daily": 990 }
                                }
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/search" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "items": [{
                                    "id": 700,
                                    "media_type": "movie",
                                    "tmdb_id": 438631,
                                    "title": "Dune Part Two",
                                    "year": 2024
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": {
                                    "id": 700,
                                    "media_type": "movie",
                                    "tmdb_id": 438631,
                                    "title": "Dune Part Two"
                                },
                                "shares": [
                                    {
                                        "id": 7001,
                                        "resource_id": 700,
                                        "status": "active",
                                        "share_kind": "115",
                                        "unlock_cost": 15,
                                        "is_unlocked": false,
                                        "created_at": "2025-04-01T12:00:00Z"
                                    },
                                    {
                                        "id": 7002,
                                        "resource_id": 700,
                                        "status": "active",
                                        "share_kind": "offline",
                                        "offline_type": "magnet",
                                        "unlock_cost": 0,
                                        "is_unlocked": true,
                                        "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                                        "created_at": "2025-04-02T12:00:00Z"
                                    }
                                ]
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        ("HTTP/1.1 200 OK", json!({ "code": "ok" }).to_string(), "")
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-w19".into(),
            base_url: format!("http://{addr}"),
            email: "p1@example.com".into(),
            password: "pw1".into(),
            token: "tok-p1".into(),
            accounts: vec![Dian115AccountSpec {
                email: "p2@example.com".into(),
                password: "pw2".into(),
                token: "tok-p2".into(),
            }],
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // 1. Dian115Source::search preserves source_kind, requires_unlock, unlock_cost, unlocked, external_id, published_at
        let cands = src
            .search(&SearchQuery {
                keyword: "Dune".into(),
                tmdb_id: Some(438631),
                media_type: "movie".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cands.len(), 2);
        let c1 = cands
            .iter()
            .find(|c| c.external_id == "dian115:7001:700")
            .unwrap();
        assert_eq!(c1.source_instance_id, "dian-w19");
        assert_eq!(c1.source_kind, "cloud_share");
        assert!(c1.requires_unlock);
        assert_eq!(c1.unlock_cost, 15);
        assert!(!c1.unlocked);
        assert!(!c1.published_at.is_empty());

        let c2 = cands
            .iter()
            .find(|c| c.external_id == "dian115:7002:700")
            .unwrap();
        assert_eq!(c2.source_kind, "magnet");
        assert!(!c2.requires_unlock);
        assert_eq!(c2.unlock_cost, 0);
        assert!(c2.unlocked);
        assert!(!c2.published_at.is_empty());

        // 2. account_info honors account filter, flattens fields, uses to_flat_json(), and computes pool totals
        let ai_all = src
            .execute_action("account_info", &json!({}))
            .await
            .unwrap();
        assert!(ai_all.ok);
        assert_eq!(ai_all.data["points"], json!(350));
        assert_eq!(ai_all.data["user_id"], json!(11));
        assert_eq!(ai_all.data["username"], json!("user1"));
        assert_eq!(ai_all.data["nickname"], json!("Nick-user1"));
        assert_eq!(ai_all.data["vip"], json!(true));
        assert_eq!(ai_all.data["total_unlock_remaining"], json!(30));
        assert_eq!(ai_all.data["total_big_package_remaining"], json!(6));
        assert_eq!(
            ai_all.data["accounts"][0]["entitlements"]["unlock_daily_remaining"],
            json!(15)
        );

        let ai_one = src
            .execute_action("account_info", &json!({ "account": "2" }))
            .await
            .unwrap();
        assert_eq!(ai_one.data["account_count"], json!(1));
        assert_eq!(ai_one.data["points"], json!(200));
        assert_eq!(ai_one.data["username"], json!("user2"));

        // 3. relogin honors account filter, verifies get_me, returns per-account errors, and fails when all fail
        let rl_fail = src
            .execute_action("relogin", &json!({ "account": "p2@example.com" }))
            .await;
        assert!(
            rl_fail.is_err(),
            "relogin must propagate error for failing target account"
        );

        let rl_all = src.execute_action("relogin", &json!({})).await.unwrap();
        assert!(rl_all.ok);
        assert_eq!(rl_all.data["relogged"], json!(1));
        assert_eq!(rl_all.data["account_count"], json!(2));
        let rl_accs = rl_all.data["accounts"].as_array().unwrap();
        assert_eq!(rl_accs[0]["ok"], json!(true));
        assert_eq!(rl_accs[0]["points"], json!(150));
        assert_eq!(rl_accs[1]["ok"], json!(false));
        assert!(rl_accs[1]["error"].as_str().is_some_and(|s| !s.is_empty()));

        // 4. Real per-account request pacing enforces min_interval between consecutive signed requests
        let paced_src = Dian115Source::from_config(Dian115Config {
            id: "dian-paced".into(),
            base_url: format!("http://{addr}"),
            email: "p1@example.com".into(),
            token: "tok-p1".into(),
            min_interval_sec: 0.08,
            ..Default::default()
        })
        .unwrap();
        let t0 = Instant::now();
        paced_src.accounts[0].client.get_me().await.unwrap();
        paced_src.accounts[0].client.get_me().await.unwrap();
        paced_src.accounts[0].client.get_me().await.unwrap();
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150),
            "expected >=150ms pacing across 3 requests with 80ms interval, got {elapsed:?}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn keyword_fallback_emits_resource_id_and_resolve_share_link_accepts_legacy_dian115_res()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut cl: Option<usize> = None;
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
                            for line in String::from_utf8_lossy(&data[..pos]).lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    cl = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        if let Some(hend) = header_end {
                            if let Some(c) = cl {
                                if data.len() >= hend + c {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    let raw = String::from_utf8_lossy(&data).to_string();
                    let full_path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = full_path.split('?').next().unwrap_or("/");
                    let expected_key = resource_by_id_key(500);
                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "pf-res", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 300
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=br-res; Path=/; HttpOnly\r\n",
                        )
                    } else if path == "/api/portal/auth/policy" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "turnstile_enabled": false, "turnstile_site_key": "" })
                                .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resources" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "items": [{
                                    "resource": { "id": 500, "title": "Severance Complete" },
                                    "max_size_bytes": 50_000_000_000_i64,
                                    "is_unlocked": false,
                                    "min_unlock_cost": 10
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail"
                        && full_path.contains(&expected_key)
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 500, "media_type": "tv", "tmdb_id": 95396, "title": "Severance" },
                                "shares": [{
                                    "id": 5001,
                                    "resource_id": 500,
                                    "status": "active",
                                    "share_kind": "115",
                                    "unlock_cost": 0,
                                    "is_unlocked": false
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/unlock" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "payload": {
                                    "url_115": "https://115cdn.com/s/sw500unlocked?password=z999",
                                    "receive_code": "z999"
                                },
                                "unlock": { "cost_points": 0, "already": false }
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        (
                            "HTTP/1.1 404 Not Found",
                            json!({ "code": "not_found" }).to_string(),
                            "",
                        )
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-res-test".into(),
            base_url: format!("http://{addr}"),
            token: "tok-res".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // 1. No-TMDB keyword fallback emits canonical `resource:<rid>`
        let cands = src
            .search(&SearchQuery {
                keyword: "Severance".into(),
                tmdb_id: None,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].external_id, "resource:500");

        // 2. Both canonical `resource:500` and legacy `dian115-res:500` resolve & unlock
        let p_legacy = src
            .resolve_share_link("dian115-res:500", false)
            .await
            .unwrap();
        assert_eq!(p_legacy.kind, "link");
        assert_eq!(
            p_legacy.url,
            "https://115cdn.com/s/sw500unlocked?password=z999"
        );
        assert_eq!(p_legacy.receive_code, "z999");

        let p_canonical = src
            .resolve_share_link(&cands[0].external_id, false)
            .await
            .unwrap();
        assert_eq!(
            p_canonical.url,
            "https://115cdn.com/s/sw500unlocked?password=z999"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn get_entitlements_clears_daily_and_big_pkg_exhausted_markers_on_quota_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let phase = Arc::new(AtomicUsize::new(0));
        let phase_srv = phase.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let phase_ref = phase_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "pf-ent", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 300
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=br-ent; Path=/; HttpOnly\r\n",
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        let p = phase_ref.load(Ordering::SeqCst);
                        let (u_lim, u_rem, bp_lim, bp_rem) = match p {
                            0 | 2 => (10, 0, 2, 0),
                            1 => (10, 4, 2, 1),
                            _ => (-1, -1, -1, -1),
                        };
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "entitlements": {
                                    "membership": "member",
                                    "benefits": { "unlock_daily": u_lim, "big_package_daily": bp_lim },
                                    "usage": { "unlocks": 0, "big_package_unlocks": 0 },
                                    "remaining": { "unlock_daily": u_rem, "big_package_daily": bp_rem }
                                }
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        ("HTTP/1.1 200 OK", json!({ "code": "ok" }).to_string(), "")
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-ent-clear".into(),
            base_url: format!("http://{addr}"),
            token: "tok-ent".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        let cli = &src.accounts[0].client;

        // Phase 0: exhausted
        cli.get_entitlements(true).await.unwrap();
        assert!(cli.check_daily_unlock_quota(false, 0, false).is_err());
        assert!(cli.check_daily_unlock_quota(true, 0, false).is_err());

        // Phase 1: quota recovered (> 0) -> exhausted markers cleared
        phase.store(1, Ordering::SeqCst);
        cli.get_entitlements(true).await.unwrap();
        let (eff_daily, _, _) = cli.check_daily_unlock_quota(false, 0, false).unwrap();
        assert_eq!(eff_daily, 4);
        let (eff_bp, _, _) = cli.check_daily_unlock_quota(true, 0, false).unwrap();
        assert_eq!(eff_bp, 1);

        // Phase 2: exhausted again
        phase.store(2, Ordering::SeqCst);
        cli.get_entitlements(true).await.unwrap();
        assert!(cli.check_daily_unlock_quota(false, 0, false).is_err());
        assert!(cli.check_daily_unlock_quota(true, 0, false).is_err());

        // Phase 3: upgraded to unlimited (-1) -> exhausted markers cleared
        phase.store(3, Ordering::SeqCst);
        cli.get_entitlements(true).await.unwrap();
        let (eff_unlim, _, _) = cli.check_daily_unlock_quota(false, 0, false).unwrap();
        assert_eq!(eff_unlim, -1);
        assert!(cli.check_daily_unlock_quota(true, 0, false).is_ok());

        srv.abort();
    }

    #[tokio::test]
    async fn turnstile_dynamic_enable_invalidates_policy_cache_and_retries_login_and_unlock() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let policy_enabled = Arc::new(AtomicBool::new(false));
        let policy_calls = Arc::new(AtomicUsize::new(0));
        let login_calls = Arc::new(AtomicUsize::new(0));
        let unlock_calls = Arc::new(AtomicUsize::new(0));
        let solve_calls = Arc::new(AtomicUsize::new(0));

        let pe = policy_enabled.clone();
        let pc = policy_calls.clone();
        let lc = login_calls.clone();
        let uc = unlock_calls.clone();
        let sc = solve_calls.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let pe = pe.clone();
                let pc = pc.clone();
                let lc = lc.clone();
                let uc = uc.clone();
                let sc = sc.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut cl: Option<usize> = None;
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
                            for line in String::from_utf8_lossy(&data[..pos]).lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    cl = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        if let Some(hend) = header_end {
                            if let Some(c) = cl {
                                if data.len() >= hend + c {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    let raw = String::from_utf8_lossy(&data).to_string();
                    let path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let body_str = header_end
                        .map(|h| String::from_utf8_lossy(&data[h..]).to_string())
                        .unwrap_or_default();
                    let body_json: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);

                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "pf-ts", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 300
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=br-ts; Path=/; HttpOnly\r\n",
                        )
                    } else if path == "/api/portal/auth/policy" {
                        pc.fetch_add(1, Ordering::SeqCst);
                        let enabled = pe.load(Ordering::SeqCst);
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "turnstile_enabled": enabled,
                                "turnstile_site_key": if enabled { "site-key-123" } else { "" }
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/solve" {
                        sc.fetch_add(1, Ordering::SeqCst);
                        let action = body_json
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "token": format!("solved-{action}") }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/login" {
                        lc.fetch_add(1, Ordering::SeqCst);
                        let ts_tok = body_json
                            .get("turnstile_token")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if ts_tok != "solved-portal_login" {
                            // Server dynamically turned on Turnstile after client cached disabled policy
                            pe.store(true, Ordering::SeqCst);
                            (
                                "HTTP/1.1 403 Forbidden",
                                json!({ "code": "turnstile_required", "msg": "需要 Turnstile 验证" })
                                    .to_string(),
                                "",
                            )
                        } else {
                            (
                                "HTTP/1.1 200 OK",
                                json!({ "code": "ok" }).to_string(),
                                "Set-Cookie: __Host-portal_token=tok-ts-ok; Path=/; HttpOnly\r\n",
                            )
                        }
                    } else if path == "/api/portal/unlock" {
                        uc.fetch_add(1, Ordering::SeqCst);
                        let ts_tok = body_json
                            .get("turnstile_token")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if ts_tok != "solved-portal_unlock" {
                            pe.store(true, Ordering::SeqCst);
                            (
                                "HTTP/1.1 403 Forbidden",
                                json!({ "code": "turnstile_required", "msg": "需要 Turnstile 验证" })
                                    .to_string(),
                                "",
                            )
                        } else {
                            (
                                "HTTP/1.1 200 OK",
                                json!({
                                    "code": "ok",
                                    "payload": {
                                        "url_115": "https://115cdn.com/s/swtsretry?password=ok11",
                                        "receive_code": "ok11"
                                    },
                                    "unlock": { "cost_points": 0, "already": false }
                                })
                                .to_string(),
                                "",
                            )
                        }
                    } else {
                        ("HTTP/1.1 200 OK", json!({ "code": "ok" }).to_string(), "")
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-ts-retry".into(),
            base_url: format!("http://{addr}"),
            email: "ts@example.com".into(),
            password: "secret".into(),
            turnstile_solver_url: format!("http://{addr}"),
            turnstile_solver_key: "key-1".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        let cli = &src.accounts[0].client;

        // 1. Login: cached policy initially disabled -> turnstile_required -> invalidate + re-fetch policy + solve -> retry succeeds
        cli.login_with_credentials().await.unwrap();
        assert_eq!(policy_calls.load(Ordering::SeqCst), 2);
        assert_eq!(login_calls.load(Ordering::SeqCst), 2);
        assert_eq!(solve_calls.load(Ordering::SeqCst), 1);

        // 2. Unlock: reset policy to disabled and prime cache, then server dynamically requires turnstile
        policy_enabled.store(false, Ordering::SeqCst);
        cli.invalidate_policy_cache();
        let primed = cli.get_policy().await.unwrap();
        assert!(!primed.turnstile_enabled);
        let policy_before_unlock = policy_calls.load(Ordering::SeqCst);

        let unlocked = cli.unlock_share(888, 500).await.unwrap();
        assert_eq!(unlocked.url, "https://115cdn.com/s/swtsretry?password=ok11");
        assert_eq!(
            policy_calls.load(Ordering::SeqCst),
            policy_before_unlock + 1
        );
        assert_eq!(unlock_calls.load(Ordering::SeqCst), 2);
        assert_eq!(solve_calls.load(Ordering::SeqCst), 2);

        srv.abort();
    }

    #[tokio::test]
    async fn unlock_resource_enforces_all_five_guardrails_when_auto_unlock_paid_is_true() {
        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-guardrail-5".into(),
            token: "tok-guard".into(),
            auto_unlock_paid: true,
            max_unlock_cost_per_item: 20,
            daily_point_budget: 50,
            min_points_reserve: 100,
            daily_unlock_reserve: 3,
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        src.remember_shares(
            &[
                PortalShare {
                    id: 9001,
                    resource_id: 91,
                    status: "active".into(),
                    share_kind: "115".into(),
                    unlock_cost: 5,
                    is_unlocked: false,
                    source: "big_package".into(),
                    ..Default::default()
                },
                PortalShare {
                    id: 9002,
                    resource_id: 92,
                    status: "active".into(),
                    share_kind: "115".into(),
                    unlock_cost: 25, // exceeds max_unlock_cost_per_item (20)
                    is_unlocked: false,
                    ..Default::default()
                },
                PortalShare {
                    id: 9003,
                    resource_id: 93,
                    status: "active".into(),
                    share_kind: "115".into(),
                    unlock_cost: 15, // within per-item, used for daily_point_budget / min_points_reserve / daily_unlock_reserve
                    is_unlocked: false,
                    ..Default::default()
                },
            ],
            0,
            false,
        );

        // 1. Big package guardrail MUST block even with auto_unlock_paid=true
        let err_bp = src.unlock_resource("dian115:9001:91").await.unwrap_err();
        assert!(
            matches!(err_bp, HexError::RiskBlocked(ref m) if m.contains("大包")),
            "expected big_package RiskBlocked, got {err_bp:?}"
        );

        // 2. max_unlock_cost_per_item guardrail MUST block
        let err_max = src.unlock_resource("dian115:9002:92").await.unwrap_err();
        assert!(
            matches!(err_max, HexError::RiskBlocked(ref m) if m.contains("单次上限")),
            "expected max_unlock_cost_per_item RiskBlocked, got {err_max:?}"
        );

        // 3. daily_point_budget guardrail MUST block (already spent 40 + cost 15 > 50)
        src.store.save_unlocked(UnlockedShareRecord {
            share_id: 8999,
            resource_id: 89,
            account: "acc1".into(),
            cost_points: 40,
            already_unlocked: false,
            unlocked_at: Utc::now().timestamp(),
            url: "https://115cdn.com/s/swspent".into(),
            ..Default::default()
        });
        let err_budget = src.unlock_resource("dian115:9003:93").await.unwrap_err();
        assert!(
            matches!(err_budget, HexError::RiskBlocked(ref m) if m.contains("每日预算")),
            "expected daily_point_budget RiskBlocked, got {err_budget:?}"
        );

        // 4. min_points_reserve guardrail MUST block (points 110 - cost 15 = 95 < reserve 100)
        let src_res = Dian115Source::from_config(Dian115Config {
            id: "dian-guardrail-reserve".into(),
            token: "tok-guard".into(),
            auto_unlock_paid: true,
            max_unlock_cost_per_item: 20,
            daily_point_budget: 100,
            min_points_reserve: 100,
            daily_unlock_reserve: 3,
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        src_res.remember_shares(
            &[PortalShare {
                id: 9004,
                resource_id: 94,
                status: "active".into(),
                share_kind: "115".into(),
                unlock_cost: 15,
                is_unlocked: false,
                ..Default::default()
            }],
            94,
            false,
        );
        src_res.accounts[0].client.set_last_known_points(110);
        let err_pts = src_res
            .unlock_resource("dian115:9004:94")
            .await
            .unwrap_err();
        assert!(
            matches!(err_pts, HexError::RiskBlocked(ref m) if m.contains("保底保留")),
            "expected min_points_reserve RiskBlocked, got {err_pts:?}"
        );

        // 5. daily_unlock_reserve guardrail MUST block (remaining 3 <= reserve 3)
        src_res.accounts[0].client.set_last_known_points(500);
        {
            let mut es = src_res.accounts[0].client.entitlements.lock().unwrap();
            es.cached = Some(PortalEntitlements {
                benefits: PortalEntitlementsQuota {
                    unlock_daily: 10,
                    big_package_daily: 2,
                    ..Default::default()
                },
                usage: PortalEntitlementsUsage {
                    date: shanghai_date_key(),
                    unlocks: 7,
                    big_package_unlocks: 0,
                    ..Default::default()
                },
                remaining: PortalEntitlementsQuota {
                    unlock_daily: 3,
                    big_package_daily: 2,
                    ..Default::default()
                },
                ..Default::default()
            });
            es.cached_at = Some(Instant::now());
        }
        let err_daily_res = src_res
            .unlock_resource("dian115:9004:94")
            .await
            .unwrap_err();
        assert!(
            matches!(err_daily_res, HexError::RiskBlocked(ref m) if m.contains("每日预留保护")),
            "expected daily_unlock_reserve RiskBlocked, got {err_daily_res:?}"
        );
    }

    #[tokio::test]
    async fn resolve_resource_detail_propagates_big_package_filters_inactive_and_normalizes_inline_link()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        data.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&data[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(hend) = header_end
                            && data.len() >= hend + content_len
                        {
                            break;
                        }
                    }
                    let raw = String::from_utf8_lossy(&data).to_string();
                    let full_path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = full_path.split('?').next().unwrap_or("/");
                    let key_bp = resource_by_id_key(601);
                    let key_inactive_and_inline = resource_by_id_key(602);
                    let key_all_inactive = resource_by_id_key(603);

                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "pf-bp", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 300
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=br-bp; Path=/; HttpOnly\r\n",
                        )
                    } else if path == "/api/portal/auth/policy" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "turnstile_enabled": false, "turnstile_site_key": "" })
                                .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "entitlements": {
                                    "benefits": { "unlock_daily": 20, "big_package_daily": 5 },
                                    "usage": { "date": shanghai_date_key(), "unlocks": 0, "big_package_unlocks": 0 },
                                    "remaining": { "unlock_daily": 20, "big_package_daily": 5 }
                                }
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail" && full_path.contains(&key_bp) {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 601, "kind": "big_package", "media_type": "tv", "title": "BigPack Show" },
                                "shares": [{
                                    "id": 6011,
                                    "resource_id": 601,
                                    "status": "active",
                                    "share_kind": "115",
                                    "unlock_cost": 10,
                                    "is_unlocked": false
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail"
                        && full_path.contains(&key_inactive_and_inline)
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 602, "kind": "normal", "media_type": "tv", "title": "Active Inline Show" },
                                "shares": [
                                    {
                                        "id": 6020,
                                        "resource_id": 602,
                                        "status": "expired",
                                        "share_kind": "115",
                                        "unlock_cost": 0,
                                        "is_unlocked": true,
                                        "url_115": "https://115cdn.com/s/swexpired"
                                    },
                                    {
                                        "id": 6021,
                                        "resource_id": 602,
                                        "status": "active",
                                        "share_kind": "115",
                                        "unlock_cost": 0,
                                        "is_unlocked": true,
                                        "url_115": "https://115cdn.com/s/swgood602?password=ab12",
                                        "share_code": "swgood602",
                                        "receive_code": ""
                                    }
                                ]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail"
                        && full_path.contains(&key_all_inactive)
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 603, "kind": "normal", "media_type": "tv", "title": "Dead Show" },
                                "shares": [
                                    { "id": 6031, "resource_id": 603, "status": "deleted", "share_kind": "115" },
                                    { "id": 6032, "resource_id": 603, "status": "banned", "share_kind": "115" }
                                ]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/unlock" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "payload": {
                                    "url_115": "https://115cdn.com/s/swbpmanual?password=bp99",
                                    "receive_code": "bp99"
                                },
                                "unlock": { "cost_points": 10, "already": false }
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        (
                            "HTTP/1.1 404 Not Found",
                            json!({ "code": "not_found" }).to_string(),
                            "",
                        )
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-detail-bp".into(),
            base_url: format!("http://{addr}"),
            token: "tok-bp".into(),
            auto_unlock_paid: true,
            max_unlock_cost_per_item: 50,
            daily_point_budget: 200,
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // 1. big_package resource MUST be blocked in auto `unlock_resource` even when auto_unlock_paid=true
        let err_bp = src.unlock_resource("resource:601").await.unwrap_err();
        assert!(
            matches!(err_bp, HexError::RiskBlocked(ref m) if m.contains("大包")),
            "auto unlock_resource must block big_package resource detail, got {err_bp:?}"
        );
        // And `remember_shares` must have recorded `is_big_package = true`
        assert!(
            src.known_shares
                .lock()
                .unwrap()
                .get(&6011)
                .is_some_and(|m| m.is_big_package),
            "remember_shares must mark share 6011 as is_big_package=true"
        );
        // Manual `resolve_share_link(..., true)` MUST still succeed!
        let manual_bp = src.resolve_share_link("resource:601", true).await.unwrap();
        assert_eq!(
            manual_bp.url,
            "https://115cdn.com/s/swbpmanual?password=bp99"
        );
        assert_eq!(manual_bp.receive_code, "bp99");

        // 2. Inactive share (`expired`) is skipped; active inline share is normalized (extracts `ab12`, NOT `share_code` `swgood602`)
        let inline_ok = src.unlock_resource("resource:602").await.unwrap();
        assert_eq!(
            inline_ok.url,
            "https://115cdn.com/s/swgood602?password=ab12"
        );
        assert_eq!(inline_ok.receive_code, "ab12");
        assert!(inline_ok.already_unlocked);

        // 3. All-inactive shares return NotFound
        let err_dead = src.unlock_resource("resource:603").await.unwrap_err();
        assert!(
            matches!(err_dead, HexError::NotFound(_)),
            "expected NotFound when all shares are inactive, got {err_dead:?}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn wave22_a2_bare_numeric_id_propagates_risk_blocked_and_falls_back_only_on_not_found() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unlock_calls = Arc::new(AtomicUsize::new(0));
        let unlock_calls_srv = Arc::clone(&unlock_calls);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let unlock_calls_c = Arc::clone(&unlock_calls_srv);
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        data.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&data[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(hend) = header_end
                            && data.len() >= hend + content_len
                        {
                            break;
                        }
                    }
                    let raw = String::from_utf8_lossy(&data).to_string();
                    let full_path = raw
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let path = full_path.split('?').next().unwrap_or("/");
                    let key_bp = resource_by_id_key(701);
                    let key_over_cost = resource_by_id_key(702);
                    let key_not_found = resource_by_id_key(703);

                    let (status_line, body, extra) = if path == "/api/portal/auth/browser-challenge"
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "code": "ok", "proof": "pf-w22", "ttl": 300 }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/auth/browser-session" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "server_time_ms": Utc::now().timestamp_millis(),
                                "ttl": 300
                            })
                            .to_string(),
                            "Set-Cookie: __Host-portal_browser=br-w22; Path=/; HttpOnly\r\n",
                        )
                    } else if path == "/api/portal/auth/policy" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "turnstile_enabled": false, "turnstile_site_key": "" })
                                .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/me/entitlements" {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "entitlements": {
                                    "benefits": { "unlock_daily": 20, "big_package_daily": 5 },
                                    "usage": { "date": shanghai_date_key(), "unlocks": 0, "big_package_unlocks": 0 },
                                    "remaining": { "unlock_daily": 20, "big_package_daily": 5 }
                                }
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail" && full_path.contains(&key_bp) {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 701, "kind": "big_package", "media_type": "tv", "title": "BigPack 701" },
                                "shares": [{
                                    "id": 7011,
                                    "resource_id": 701,
                                    "status": "active",
                                    "share_kind": "115",
                                    "unlock_cost": 5,
                                    "is_unlocked": false
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail"
                        && full_path.contains(&key_over_cost)
                    {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "resource": { "id": 702, "kind": "normal", "media_type": "movie", "title": "Expensive 702" },
                                "shares": [{
                                    "id": 7021,
                                    "resource_id": 702,
                                    "status": "active",
                                    "share_kind": "115",
                                    "unlock_cost": 50,
                                    "is_unlocked": false
                                }]
                            })
                            .to_string(),
                            "",
                        )
                    } else if path == "/api/portal/resource-detail"
                        && full_path.contains(&key_not_found)
                    {
                        (
                            "HTTP/1.1 404 Not Found",
                            json!({ "code": "not_found" }).to_string(),
                            "",
                        )
                    } else if path == "/api/portal/unlock" {
                        unlock_calls_c.fetch_add(1, Ordering::SeqCst);
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "ok",
                                "payload": {
                                    "url_115": "https://115cdn.com/s/sw703fallback?password=ok73",
                                    "receive_code": "ok73"
                                },
                                "unlock": { "cost_points": 0, "already": false }
                            })
                            .to_string(),
                            "",
                        )
                    } else {
                        (
                            "HTTP/1.1 404 Not Found",
                            json!({ "code": "not_found" }).to_string(),
                            "",
                        )
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let src = Dian115Source::from_config(Dian115Config {
            id: "dian-w22-numeric".into(),
            base_url: format!("http://{addr}"),
            token: "tok-w22".into(),
            auto_unlock_paid: true,
            max_unlock_cost_per_item: 20,
            daily_point_budget: 200,
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();

        // 1. Bare numeric ID resolving to a big_package resource MUST return RiskBlocked and NEVER call /api/portal/unlock
        let err_bp = src.unlock_resource("701").await.unwrap_err();
        assert!(
            matches!(err_bp, HexError::RiskBlocked(ref m) if m.contains("大包")),
            "expected big_package RiskBlocked for bare numeric resource ID 701, got {err_bp:?}"
        );
        assert_eq!(
            unlock_calls.load(Ordering::SeqCst),
            0,
            "/api/portal/unlock must NOT be called when big_package guardrail blocks"
        );

        // 2. Bare numeric ID resolving to a share exceeding max_unlock_cost_per_item MUST return RiskBlocked and NEVER call /api/portal/unlock
        let err_cost = src.unlock_resource("702").await.unwrap_err();
        assert!(
            matches!(err_cost, HexError::RiskBlocked(ref m) if m.contains("单次上限")),
            "expected max_unlock_cost_per_item RiskBlocked for bare numeric resource ID 702, got {err_cost:?}"
        );
        assert_eq!(
            unlock_calls.load(Ordering::SeqCst),
            0,
            "/api/portal/unlock must NOT be called when cost guardrail blocks"
        );

        // 3. Bare numeric ID that returns 404 NotFound from resource-detail MUST fall back to share_id unlock
        let fallback_ok = src.unlock_resource("703").await.unwrap();
        assert_eq!(
            fallback_ok.url,
            "https://115cdn.com/s/sw703fallback?password=ok73"
        );
        assert_eq!(fallback_ok.receive_code, "ok73");
        assert_eq!(
            unlock_calls.load(Ordering::SeqCst),
            1,
            "expected exactly one fallback /api/portal/unlock call for 404 NotFound bare share_id"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn dian115_migrates_legacy_go_state_headers_cloudflare_403_and_already_signed_balance() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Legacy Go double-nested state (<state_dir>/dian115/dian115/<id>.json) auto-merges into canonical path
        let dir = tempfile::tempdir().unwrap();
        let legacy_dir = dir.path().join("dian115").join("dian115");
        let canonical_dir = dir.path().join("dian115");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_file = legacy_dir.join("dian115-madreel-115.json");
        let canonical_file = canonical_dir.join("dian115-madreel-115.json");

        std::fs::write(
            &legacy_file,
            serde_json::to_vec(&json!({
                "unlocked": {
                    "1001": {
                        "share_id": 1001,
                        "url": "https://115cdn.com/s/swlegacy1001?password=abcd",
                        "receive_code": "abcd",
                        "unlocked_at": 1700000100
                    },
                    "1002": {
                        "share_id": 1002,
                        "url": "https://115cdn.com/s/swlegacy1002?password=efgh",
                        "receive_code": "efgh",
                        "unlocked_at": 1700000200
                    }
                },
                "daily_spent": { "2026-12-26": 15, "2026-12-27": 8 },
                "account_daily_unlocks": { "a@example.com": { "2026-12-27": 3 } },
                "account_checkins": { "a@example.com": { "date": "2026-12-27", "result": "签到成功" } },
                "last_checkin_date": "2026-12-27",
                "last_checkin_result": "签到成功",
                "auth_email": "legacy@example.com",
                "auth_token": "tok-legacy-single",
                "auth_tokens": { "a@example.com": "tok-a-legacy" }
            }))
            .unwrap(),
        )
        .unwrap();

        std::fs::write(
            &canonical_file,
            serde_json::to_vec(&json!({
                "unlocked": {
                    "1002": {
                        "share_id": 1002,
                        "url": "https://115cdn.com/s/swnewer1002?password=new2",
                        "receive_code": "new2",
                        "unlocked_at": 1700000999
                    },
                    "1003": {
                        "share_id": 1003,
                        "url": "https://115cdn.com/s/swrust1003?password=rst3",
                        "receive_code": "rst3",
                        "unlocked_at": 1700000300
                    }
                },
                "daily_spent": { "2026-12-27": 12 }
            }))
            .unwrap(),
        )
        .unwrap();

        let store = Dian115StateStore::open(Some(dir.path()), "dian115-madreel-115");
        assert_eq!(store.unlocked_count(), 3);
        assert_eq!(
            store.get_unlocked(1001).unwrap().url,
            "https://115cdn.com/s/swlegacy1001?password=abcd"
        );
        // Newer canonical record wins over older legacy record for same share_id
        assert_eq!(
            store.get_unlocked(1002).unwrap().url,
            "https://115cdn.com/s/swnewer1002?password=new2"
        );
        assert_eq!(
            store.get_unlocked(1003).unwrap().url,
            "https://115cdn.com/s/swrust1003?password=rst3"
        );
        assert_eq!(
            store.get_saved_auth_token("legacy@example.com"),
            "tok-legacy-single"
        );
        assert_eq!(store.get_saved_auth_token("a@example.com"), "tok-a-legacy");
        assert_eq!(
            store.get_checkin_state("a@example.com"),
            ("2026-12-27".to_owned(), "签到成功".to_owned())
        );
        // Verify merged state was persisted back to canonical path
        let persisted: Value =
            serde_json::from_str(&std::fs::read_to_string(&canonical_file).unwrap()).unwrap();
        assert_eq!(persisted["daily_spent"]["2026-12-26"], json!(15));
        assert_eq!(persisted["daily_spent"]["2026-12-27"], json!(12));
        assert!(persisted["unlocked"]["1001"].is_object());

        // 2. browser-challenge sends Sec-Fetch-* headers & classifies Cloudflare HTML 403 as RiskBlocked + cooldown
        let cf_headers = Arc::new(Mutex::new(String::new()));
        let cf_headers_srv = cf_headers.clone();
        let cf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cf_addr = cf_listener.local_addr().unwrap();
        let cf_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = cf_listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *cf_headers_srv.lock().unwrap() =
                    String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let body = "<html><title>Just a moment...</title><body>Cloudflare</body></html>";
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cf_src = Dian115Source::from_config(Dian115Config {
            id: "dian-cf-test".into(),
            base_url: format!("http://{cf_addr}"),
            token: "tok-cf".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        let cf_err = cf_src.accounts[0]
            .client
            .ensure_browser_session()
            .await
            .unwrap_err();
        assert!(
            matches!(cf_err, HexError::RiskBlocked(ref m) if m.contains("Cloudflare")),
            "expected Cloudflare RiskBlocked, got {cf_err:?}"
        );
        assert!(
            cf_src.accounts[0].client.in_risk_cooldown(),
            "Cloudflare 403 on browser-challenge must activate risk cooldown"
        );
        let captured = cf_headers.lock().unwrap().clone();
        assert!(
            captured.contains("sec-fetch-dest: empty"),
            "missing sec-fetch-dest: {captured}"
        );
        assert!(
            captured.contains("sec-fetch-mode: cors"),
            "missing sec-fetch-mode: {captured}"
        );
        assert!(
            captured.contains("sec-fetch-site: same-origin"),
            "missing sec-fetch-site: {captured}"
        );
        cf_srv.abort();

        // 3. signin() already_signed preserves last_known_points and parses streak
        let si_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let si_addr = si_listener.local_addr().unwrap();
        let si_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = si_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let (status, body, extra) = match path {
                        "/api/portal/auth/browser-challenge" => (
                            "HTTP/1.1 200 OK",
                            json!({ "proof": "p-si", "ttl": 300 }).to_string(),
                            "",
                        ),
                        "/api/portal/auth/browser-session" => (
                            "HTTP/1.1 200 OK",
                            json!({ "ttl": 300, "server_time_ms": Utc::now().timestamp_millis() })
                                .to_string(),
                            "Set-Cookie: __Host-portal_browser=b-si; Path=/; HttpOnly\r\n",
                        ),
                        "/api/portal/signin" => (
                            "HTTP/1.1 200 OK",
                            json!({
                                "code": "already_signed",
                                "msg": "今日已签到",
                                "consecutive_signin": 9
                            })
                            .to_string(),
                            "",
                        ),
                        _ => (
                            "HTTP/1.1 404 Not Found",
                            json!({"code":"not_found"}).to_string(),
                            "",
                        ),
                    };
                    let resp = format!(
                        "{status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let si_src = Dian115Source::from_config(Dian115Config {
            id: "dian-si-test".into(),
            base_url: format!("http://{si_addr}"),
            token: "tok-si".into(),
            min_interval_sec: 0.0,
            ..Default::default()
        })
        .unwrap();
        si_src.accounts[0].client.set_last_known_points(888);
        let si_res = si_src.accounts[0].client.signin("lucky").await.unwrap();
        assert!(si_res.already_signed);
        assert_eq!(si_res.points_balance, 888);
        assert_eq!(si_res.consecutive_signin, 9);
        si_srv.abort();
    }

    #[test]
    fn m25_extract_portal_token_is_utf8_safe_on_non_ascii() {
        assert_eq!(extract_portal_token("中文令牌测试"), "中文令牌测试");
        assert_eq!(extract_portal_token("c中文:portal_token=abc"), "");
        assert_eq!(
            extract_portal_token("Cookie: portal_token=tok123"),
            "tok123"
        );
    }
}
