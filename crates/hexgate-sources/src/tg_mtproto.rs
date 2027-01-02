//! Real Telegram MTProto client powered by `grammers-* 0.12`:
//! - Channel target parser (`public:<lower>`, `invite:<hash>`, `id:<bare>`)
//! - Serializable in-memory `grammers_session::Session` + Base64 codec (with legacy Go `gotd/td` migration)
//! - Proxy validation + SOCKS5/SOCKS5h normalization + local SOCKS5-to-HTTP-CONNECT bridge for HTTP proxies
//! - RPC retry policy (max 3 retries on Telegram 5xx & short FloodWait <= 5s)
//! - `TgQrAuthManager` implementing `qr_login` + DC migration + QR refresh + 2FA SRP password flow
//! - `MtprotoManager` for joined channel listing (folders 0+1 with 5xx fallback), target resolution,
//!   channel history/search pagination, `messages.searchGlobal`, and realtime update priming
//! - Pure 4-source MTProto message parser (`TextUrl`, `ReplyInlineMarkup`, `WebPage`, plain text)
//!
//! Aligned with Go `sources/tg/{mtproto,auth}.go`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{
    STANDARD as B64_STD, STANDARD_NO_PAD as B64_STD_NO_PAD, URL_SAFE as B64_URL,
    URL_SAFE_NO_PAD as B64_URL_NO_PAD,
};
use chrono::Utc;
use dashmap::DashMap;
use grammers_client::Client;
use grammers_crypto::two_factor_auth::{calculate_2fa, check_p_and_g};
use grammers_mtsender::{
    ConnectionParams, InvocationError, RetryContext, RetryPolicy, SenderPool, SenderPoolHandle,
};
use grammers_session::types::{
    ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::updates::UpdatesLike;
use grammers_session::{BoxFuture, Session, SessionData};
use grammers_tl_types as tl;
use hexgate_core::{HexError, Result};
use parking_lot::RwLock;
use rand::RngCore as _;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

use crate::SourceItem;
use crate::bencode::extract_magnet_info_hash;
use crate::tg::{
    classify_tg_link, extract_media_ids_from_text, extract_proximity_receive_code,
    extract_title_and_subtitle, find_plain_urls, normalize_provider, tg_hash_key,
};

const QR_LOGIN_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const QR_INITIAL_WAIT: Duration = Duration::from_secs(25);
const QR_COMPLETED_RETENTION: Duration = Duration::from_secs(5 * 60);

const MTPROTO_RETRY_MAX_ATTEMPTS: u32 = 3;
const MTPROTO_RETRY_BASE_DELAY_MS: u64 = 600;
const MTPROTO_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
const MTPROTO_MAX_SHORT_FLOOD_WAIT_SECS: u32 = 5;

const JOINED_CHANNELS_DEFAULT_LIMIT: i32 = 50;
const JOINED_CHANNELS_FALLBACK_LIMIT: i32 = 20;
const JOINED_CHANNELS_MAX_PAGES: usize = 10;
const DIALOGS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

// =============================================================================
// 1. Channel Target Parser
// =============================================================================

/// Telegram channel target kind matching Go `channelTargetKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TgChannelKind {
    Public,
    Invite,
    NumericId,
}

/// Parsed Telegram channel target (`public:<lower>`, `invite:<hash>`, or `id:<bare>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TgChannelTarget {
    pub raw: String,
    pub kind: TgChannelKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub invite_hash: String,
    /// Bare MTProto channel ID (without `-100` prefix).
    #[serde(default)]
    pub channel_id: i64,
    /// Human-readable display label (`username`, `+<hash>`, or `-100<id>`).
    pub display: String,
    /// Canonical deduplication / SQLite key (`public:<lower>`, `invite:<hash>`, `id:<id>`).
    pub canon_key: String,
}

impl TgChannelTarget {
    /// Returns `true` for private targets (`Invite` / `NumericId`) that require MTProto login.
    pub fn requires_login(&self) -> bool {
        self.kind != TgChannelKind::Public
    }
}

fn split_channel_tokens(raw: &str) -> Vec<&str> {
    raw.split([',', ';', '\n', '\r', '，', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_bare_channel_id(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("-100")
        && !rest.is_empty()
        && let Ok(id) = rest.parse::<i64>()
        && id > 0
    {
        return Some(id);
    }
    if let Some(rest) = s.strip_prefix('-')
        && !rest.is_empty()
        && let Ok(id) = rest.parse::<i64>()
        && id > 0
    {
        return Some(id);
    }
    // Bare numeric ID (>= 6 digits so short numeric usernames don't get misclassified).
    if s.len() >= 6
        && s.bytes().all(|b| b.is_ascii_digit())
        && let Ok(id) = s.parse::<i64>()
        && id > 0
    {
        return Some(id);
    }
    None
}

/// Parse a single Telegram channel reference into a structured `TgChannelTarget`.
pub fn parse_single_channel_target(raw: &str) -> Option<TgChannelTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut s = trimmed;
    let lower = s.to_ascii_lowercase();
    if let Some(idx) = lower.find("t.me/") {
        s = &s[idx + 5..];
    } else if let Some(idx) = lower.find("telegram.me/") {
        s = &s[idx + 12..];
    }
    if let Some((before_q, _)) = s.split_once('?') {
        s = before_q;
    }
    s = s.trim_matches(['/', ' ']);
    if s.is_empty() {
        return None;
    }
    let s_lower = s.to_ascii_lowercase();

    // Private channel message link: t.me/c/<channel_id>[/<msg_id>]
    if s_lower.starts_with("c/") {
        let seg = s[2..].split('/').next().unwrap_or("").trim();
        if let Ok(id) = seg.parse::<i64>()
            && id > 0
        {
            return Some(TgChannelTarget {
                raw: raw.to_owned(),
                kind: TgChannelKind::NumericId,
                username: String::new(),
                invite_hash: String::new(),
                channel_id: id,
                display: format!("-100{id}"),
                canon_key: format!("id:{id}"),
            });
        }
    }

    // Private invite link: +<hash>, joinchat/<hash>, invite:<hash>
    if let Some(rest) = s.strip_prefix('+') {
        let hash = rest.split('/').next().unwrap_or("").trim();
        if !hash.is_empty() {
            return Some(TgChannelTarget {
                raw: raw.to_owned(),
                kind: TgChannelKind::Invite,
                username: String::new(),
                invite_hash: hash.to_owned(),
                channel_id: 0,
                display: format!("+{hash}"),
                canon_key: format!("invite:{hash}"),
            });
        }
    }
    if s_lower.starts_with("joinchat/") {
        let hash = s[9..].split('/').next().unwrap_or("").trim();
        if !hash.is_empty() {
            return Some(TgChannelTarget {
                raw: raw.to_owned(),
                kind: TgChannelKind::Invite,
                username: String::new(),
                invite_hash: hash.to_owned(),
                channel_id: 0,
                display: format!("+{hash}"),
                canon_key: format!("invite:{hash}"),
            });
        }
    }
    if s_lower.starts_with("invite:") {
        let hash = s[7..]
            .trim()
            .trim_start_matches('+')
            .split('/')
            .next()
            .unwrap_or("")
            .trim();
        if !hash.is_empty() {
            return Some(TgChannelTarget {
                raw: raw.to_owned(),
                kind: TgChannelKind::Invite,
                username: String::new(),
                invite_hash: hash.to_owned(),
                channel_id: 0,
                display: format!("+{hash}"),
                canon_key: format!("invite:{hash}"),
            });
        }
    }

    // Numeric channel ID: id:1234567890, -1001234567890, or bare >=6 digits
    if s_lower.starts_with("id:")
        && let Some(id) = normalize_bare_channel_id(&s[3..])
    {
        return Some(TgChannelTarget {
            raw: raw.to_owned(),
            kind: TgChannelKind::NumericId,
            username: String::new(),
            invite_hash: String::new(),
            channel_id: id,
            display: format!("-100{id}"),
            canon_key: format!("id:{id}"),
        });
    }
    if let Some(id) = normalize_bare_channel_id(s) {
        return Some(TgChannelTarget {
            raw: raw.to_owned(),
            kind: TgChannelKind::NumericId,
            username: String::new(),
            invite_hash: String::new(),
            channel_id: id,
            display: format!("-100{id}"),
            canon_key: format!("id:{id}"),
        });
    }

    // Public channel username: public:name, @name, s/name, name/123
    let mut user = if s_lower.starts_with("public:") {
        s[7..].trim()
    } else {
        s
    };
    user = user.trim_start_matches('@');
    if user
        .as_bytes()
        .get(..2)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"s/"))
    {
        user = &user[2..];
    }
    let user = user
        .split('/')
        .next()
        .unwrap_or("")
        .trim_matches(['/', ' ', '@']);
    if user.is_empty() {
        return None;
    }
    Some(TgChannelTarget {
        raw: raw.to_owned(),
        kind: TgChannelKind::Public,
        username: user.to_owned(),
        invite_hash: String::new(),
        channel_id: 0,
        display: user.to_owned(),
        canon_key: format!("public:{}", user.to_ascii_lowercase()),
    })
}

/// Parse delimiter-separated Telegram channels and deduplicate by `canon_key`.
pub fn parse_channel_targets(raw: &str) -> Vec<TgChannelTarget> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in split_channel_tokens(raw) {
        if let Some(t) = parse_single_channel_target(tok)
            && seen.insert(t.canon_key.clone())
        {
            out.push(t);
        }
    }
    out
}

/// Parse a slice of raw channel entries (each of which may contain delimited items) and deduplicate.
pub fn parse_channel_target_list(entries: &[String]) -> Vec<TgChannelTarget> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        for tok in split_channel_tokens(entry) {
            if let Some(t) = parse_single_channel_target(tok)
                && seen.insert(t.canon_key.clone())
            {
                out.push(t);
            }
        }
    }
    out
}

// =============================================================================
// 2. Serializable Memory Session & Token Codec (with legacy gotd/td support)
// =============================================================================

#[derive(Debug)]
pub struct SerializableSessionError(String);

impl fmt::Display for SerializableSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SerializableSessionError {}

/// Thread-safe in-memory `grammers_session::Session` supporting lossless JSON+Base64 export/import
/// and proper `PeerId::self_user()` lookup for `UpdatesReceiver`.
#[derive(Clone)]
pub struct SerializableMemorySession {
    data: Arc<RwLock<SessionData>>,
}

impl Default for SerializableMemorySession {
    fn default() -> Self {
        Self::new()
    }
}

impl SerializableMemorySession {
    pub fn new() -> Self {
        Self {
            data: Arc::new(RwLock::new(SessionData::default())),
        }
    }

    pub fn from_session_data(data: SessionData) -> Self {
        Self {
            data: Arc::new(RwLock::new(data)),
        }
    }

    pub fn from_token(token: &str) -> Result<Self> {
        let data = decode_session_token(token)?;
        Ok(Self::from_session_data(data))
    }

    pub fn snapshot(&self) -> SessionData {
        let guard = self.data.read();
        SessionData {
            home_dc: guard.home_dc,
            dc_options: guard.dc_options.clone(),
            peer_infos: guard.peer_infos.clone(),
            updates_state: guard.updates_state.clone(),
        }
    }

    pub fn export_token(&self) -> Result<String> {
        encode_session_token(&self.snapshot())
    }

    pub fn has_self_user(&self) -> bool {
        let guard = self.data.read();
        guard.peer_infos.values().any(|p| {
            matches!(
                p,
                PeerInfo::User {
                    is_self: Some(true),
                    ..
                }
            )
        })
    }
}

impl Session for SerializableMemorySession {
    type Error = SerializableSessionError;

    fn home_dc_id(&self) -> std::result::Result<i32, Self::Error> {
        Ok(self.data.read().home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, std::result::Result<(), Self::Error>> {
        Box::pin(async move {
            self.data.write().home_dc = dc_id;
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> std::result::Result<Option<DcOption>, Self::Error> {
        Ok(self.data.read().dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(
        &self,
        dc_option: &DcOption,
    ) -> BoxFuture<'_, std::result::Result<(), Self::Error>> {
        let opt = dc_option.clone();
        Box::pin(async move {
            self.data.write().dc_options.insert(opt.id, opt);
            Ok(())
        })
    }

    fn peer(
        &self,
        peer: PeerId,
    ) -> BoxFuture<'_, std::result::Result<Option<PeerInfo>, Self::Error>> {
        Box::pin(async move {
            let guard = self.data.read();
            if peer.bot_api_dialog_id().is_none() {
                // `PeerId::self_user()` sentinel lookup (required by UpdatesReceiver)
                let found = guard
                    .peer_infos
                    .values()
                    .find(|p| {
                        matches!(
                            p,
                            PeerInfo::User {
                                is_self: Some(true),
                                ..
                            }
                        )
                    })
                    .cloned();
                Ok(found)
            } else {
                Ok(guard.peer_infos.get(&peer).cloned())
            }
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, std::result::Result<(), Self::Error>> {
        Box::pin(async move {
            let mut guard = self.data.write();
            guard
                .peer_infos
                .entry(peer.id())
                .or_insert_with(|| peer.clone())
                .extend_info(&peer);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, std::result::Result<UpdatesState, Self::Error>> {
        Box::pin(async move { Ok(self.data.read().updates_state.clone()) })
    }

    fn set_update_state(
        &self,
        update: UpdateState,
    ) -> BoxFuture<'_, std::result::Result<(), Self::Error>> {
        Box::pin(async move {
            let mut guard = self.data.write();
            match update {
                UpdateState::All(st) => {
                    guard.updates_state = st;
                }
                UpdateState::Primary { pts, date, seq } => {
                    guard.updates_state.pts = pts;
                    guard.updates_state.date = date;
                    guard.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => {
                    guard.updates_state.qts = qts;
                }
                UpdateState::Channel { id, pts } => {
                    guard.updates_state.channels.retain(|c| c.id != id);
                    guard.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            Ok(())
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedSessionEnvelope {
    #[serde(default)]
    format: String,
    #[serde(default)]
    version: u32,
    home_dc: i32,
    #[serde(default)]
    dc_options: Vec<DcOption>,
    #[serde(default)]
    peer_infos: Vec<PeerInfo>,
    #[serde(default)]
    updates_state: UpdatesState,
}

#[derive(Debug, Deserialize)]
struct LegacyGotdSessionEnvelope {
    #[serde(rename = "Version", default)]
    version: i32,
    #[serde(rename = "Data")]
    data: Option<LegacyGotdSessionData>,
}

#[derive(Debug, Deserialize)]
struct LegacyGotdSessionData {
    #[serde(rename = "DC", default)]
    dc: i32,
    #[serde(rename = "Addr", default)]
    addr: String,
    #[serde(rename = "AuthKey", default)]
    auth_key: String,
}

/// Encode `SessionData` to JSON + standard Base64 string suitable for `config.yaml` `token`.
pub fn encode_session_token(data: &SessionData) -> Result<String> {
    let mut dc_options: Vec<DcOption> = data.dc_options.values().cloned().collect();
    dc_options.sort_by_key(|d| d.id);
    let peer_infos: Vec<PeerInfo> = data.peer_infos.values().cloned().collect();
    let env = SerializedSessionEnvelope {
        format: "grammers-v1".into(),
        version: 2,
        home_dc: data.home_dc,
        dc_options,
        peer_infos,
        updates_state: data.updates_state.clone(),
    };
    let json_bytes = serde_json::to_vec(&env)
        .map_err(|e| HexError::Serialization(format!("encode tg session json: {e}")))?;
    Ok(B64_STD.encode(json_bytes))
}

fn decode_raw_token_bytes(token: &str) -> Result<Vec<u8>> {
    let s = token.trim();
    if s.is_empty() {
        return Err(HexError::InvalidInput("Telegram 会话 token 为空".into()));
    }
    if s.starts_with('{') {
        return Ok(s.as_bytes().to_vec());
    }
    let body = s.strip_prefix("tg1:").unwrap_or(s).trim();
    for dec in [
        B64_STD.decode(body),
        B64_STD_NO_PAD.decode(body),
        B64_URL.decode(body),
        B64_URL_NO_PAD.decode(body),
    ] {
        if let Ok(bytes) = dec
            && !bytes.is_empty()
        {
            return Ok(bytes);
        }
    }
    Err(HexError::InvalidInput(
        "Telegram 会话 token 编码无效，请重新扫码登录".into(),
    ))
}

/// Decode a Telegram session token (raw JSON, optional `tg1:` prefix, Std/RawStd/URL/RawURL Base64).
/// Also seamlessly migrates legacy Go `gotd/td` JSON sessions (`{"Version":1,"Data":{"DC":...,"AuthKey":...}}`).
pub fn decode_session_token(token: &str) -> Result<SessionData> {
    let raw_bytes = decode_raw_token_bytes(token)?;

    // 1. Native `grammers-v1` envelope
    if let Ok(env) = serde_json::from_slice::<SerializedSessionEnvelope>(&raw_bytes)
        && env.home_dc > 0
    {
        let mut data = SessionData {
            home_dc: env.home_dc,
            ..Default::default()
        };
        for opt in env.dc_options {
            data.dc_options.insert(opt.id, opt);
        }
        for peer in env.peer_infos {
            data.peer_infos.insert(peer.id(), peer);
        }
        data.updates_state = env.updates_state;
        return Ok(data);
    }

    // 2. Legacy Go `gotd/td` session JSON migration
    if let Ok(gotd) = serde_json::from_slice::<LegacyGotdSessionEnvelope>(&raw_bytes)
        && (gotd.version > 0 || gotd.data.is_some())
    {
        let Some(gd) = gotd.data else {
            return Err(HexError::InvalidInput(
                "检测到旧版 Go Telegram 会话但缺少密钥数据，请在插件设置中重新扫码登录".into(),
            ));
        };
        if gd.dc <= 0 || gd.auth_key.trim().is_empty() {
            return Err(HexError::InvalidInput(
                "检测到旧版 Go Telegram 会话但 DC 或 AuthKey 无效，请重新扫码登录".into(),
            ));
        }
        let key_bytes = B64_STD
            .decode(gd.auth_key.trim())
            .or_else(|_| B64_STD_NO_PAD.decode(gd.auth_key.trim()))
            .map_err(|_| {
                HexError::InvalidInput(
                    "旧版 Go Telegram 会话 AuthKey 解码失败，请重新扫码登录".into(),
                )
            })?;
        let key_arr: [u8; 256] = key_bytes.try_into().map_err(|_| {
            HexError::InvalidInput(
                "旧版 Go Telegram 会话 AuthKey 长度非 256 字节，请重新扫码登录".into(),
            )
        })?;

        let mut data = SessionData {
            home_dc: gd.dc,
            ..Default::default()
        };
        let entry = data.dc_options.entry(gd.dc).or_insert_with(|| DcOption {
            id: gd.dc,
            ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 443, 0, 0),
            auth_key: None,
        });
        if let Ok(sock) = gd.addr.trim().parse::<SocketAddr>() {
            match sock {
                SocketAddr::V4(v4) => {
                    entry.ipv4 = v4;
                    if entry.ipv6.ip().is_unspecified() {
                        entry.ipv6 = SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0);
                    }
                }
                SocketAddr::V6(v6) => {
                    entry.ipv6 = v6;
                }
            }
        }
        entry.auth_key = Some(key_arr);
        return Ok(data);
    }

    Err(HexError::InvalidInput(
        "无法解析 Telegram 会话 token，请重新扫码登录".into(),
    ))
}

// =============================================================================
// 3. Proxy Normalization & Local SOCKS5-to-HTTP-CONNECT Bridge
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedTgProxy {
    pub raw: String,
    pub direct_only: bool,
    pub scheme: String,
    pub url: Option<String>,
    pub source: String,
}

impl NormalizedTgProxy {
    pub fn summary(&self) -> String {
        if self.direct_only {
            return "强制直连".into();
        }
        if let Some(ref u) = self.url
            && let Ok(parsed) = Url::parse(u)
            && let Some(host) = parsed.host_str()
        {
            let masked = if let Some(port) = parsed.port() {
                format!("{}://{}:{}", parsed.scheme(), host, port)
            } else {
                format!("{}://{}", parsed.scheme(), host)
            };
            return match self.source.as_str() {
                "env" => format!("环境代理 {masked}"),
                "system" => format!("系统代理 {masked}"),
                _ => format!("独立代理 {masked}"),
            };
        }
        "直连（未配置系统或独立代理）".into()
    }
}

fn find_env_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Validate and normalize a Telegram proxy string matching Go `parseProxyConfig`.
/// Accepts `http://`, `https://`, `socks5://`, `socks5h://`, `direct`/`none`/`off`, or empty (inherits env proxy).
pub fn normalize_tg_proxy_url(raw: &str) -> Result<NormalizedTgProxy> {
    let p = raw.trim();
    if matches!(p.to_ascii_lowercase().as_str(), "direct" | "none" | "off") {
        return Ok(NormalizedTgProxy {
            raw: p.to_owned(),
            direct_only: true,
            scheme: String::new(),
            url: None,
            source: "direct".into(),
        });
    }
    let (candidate, source) = if p.is_empty() {
        match find_env_proxy() {
            Some(env_p) => (env_p, "env"),
            None => {
                return Ok(NormalizedTgProxy {
                    raw: String::new(),
                    direct_only: false,
                    scheme: String::new(),
                    url: None,
                    source: String::new(),
                });
            }
        }
    } else {
        (p.to_owned(), "instance")
    };

    let parsed = Url::parse(&candidate).map_err(|_| {
        HexError::InvalidInput(format!(
            "代理地址格式无效（{candidate:?}），请填写完整地址如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7891（留空默认跟随系统代理，填 direct 强制直连）"
        ))
    })?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err(HexError::InvalidInput(format!(
            "代理地址格式无效（{candidate:?}），缺少主机名"
        )));
    }
    match scheme.as_str() {
        "http" | "https" | "socks5" | "socks5h" => {}
        _ => {
            return Err(HexError::InvalidInput(format!(
                "不支持的代理协议 {scheme:?}（支持 http / https / socks5 / socks5h）"
            )));
        }
    }

    Ok(NormalizedTgProxy {
        raw: p.to_owned(),
        direct_only: false,
        scheme,
        url: Some(candidate),
        source: source.into(),
    })
}

/// Active proxy handle passed into `grammers-mtsender` `ConnectionParams`.
/// For `http://`/`https://` proxies, spawns an in-process loopback SOCKS5->HTTP CONNECT tunnel
/// so `grammers-mtsender` (which only accepts `socks5://`) seamlessly supports HTTP proxies too!
struct MtprotoProxyHandle {
    socks5_url: Option<String>,
    cancel: Option<CancellationToken>,
}

impl Drop for MtprotoProxyHandle {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl MtprotoProxyHandle {
    async fn start(proxy: &NormalizedTgProxy) -> Result<Self> {
        if proxy.direct_only {
            return Ok(Self {
                socks5_url: None,
                cancel: None,
            });
        }
        let Some(ref raw_url) = proxy.url else {
            return Ok(Self {
                socks5_url: None,
                cancel: None,
            });
        };
        let parsed = Url::parse(raw_url)
            .map_err(|e| HexError::InvalidInput(format!("代理地址格式无效（{raw_url:?}）: {e}")))?;
        match proxy.scheme.as_str() {
            "socks5" | "socks5h" => {
                // `grammers-mtsender` strictly checks scheme == "socks5" and requires an explicit port.
                let mut rewritten = parsed.clone();
                let _ = rewritten.set_scheme("socks5");
                if rewritten.port().is_none() {
                    let _ = rewritten.set_port(Some(1080));
                }
                Ok(Self {
                    socks5_url: Some(rewritten.to_string()),
                    cancel: None,
                })
            }
            "http" | "https" => {
                let host = parsed.host_str().unwrap_or("").to_owned();
                let port = parsed
                    .port()
                    .unwrap_or(if proxy.scheme == "https" { 443 } else { 80 });
                let upstream_addr = format!("{host}:{port}");
                let auth_header = if !parsed.username().is_empty() || parsed.password().is_some() {
                    let user = urlencoding::decode(parsed.username())
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| parsed.username().to_owned());
                    let pass = parsed
                        .password()
                        .map(|p| {
                            urlencoding::decode(p)
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| p.to_owned())
                        })
                        .unwrap_or_default();
                    Some(format!(
                        "Basic {}",
                        B64_STD.encode(format!("{user}:{pass}").as_bytes())
                    ))
                } else {
                    None
                };

                let (local_url, cancel) =
                    spawn_socks5_to_http_connect_bridge(upstream_addr, auth_header).await?;
                Ok(Self {
                    socks5_url: Some(local_url),
                    cancel: Some(cancel),
                })
            }
            other => Err(HexError::InvalidInput(format!(
                "不支持的代理协议 {other:?}"
            ))),
        }
    }
}

async fn spawn_socks5_to_http_connect_bridge(
    upstream_addr: String,
    auth_header: Option<String>,
) -> Result<(String, CancellationToken)> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| HexError::Network(format!("bind local socks5-http bridge: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| HexError::Network(format!("local socks5-http bridge addr: {e}")))?;
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_bg.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    let upstream = upstream_addr.clone();
                    let auth = auth_header.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_socks5_to_http_conn(stream, &upstream, auth.as_deref()).await {
                            debug!(error = %e, "socks5->http-connect bridge session ended");
                        }
                    });
                }
            }
        }
    });

    Ok((format!("socks5://127.0.0.1:{}", local_addr.port()), cancel))
}

async fn handle_socks5_to_http_conn(
    mut client: TcpStream,
    upstream_addr: &str,
    auth_header: Option<&str>,
) -> std::io::Result<()> {
    // 1. SOCKS5 Greeting: [VER=5, NMETHODS, METHODS...]
    let mut header = [0u8; 2];
    client.read_exact(&mut header).await?;
    if header[0] != 0x05 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not socks5",
        ));
    }
    let mut methods = vec![0u8; header[1] as usize];
    client.read_exact(&mut methods).await?;
    // Reply: NO AUTHENTICATION REQUIRED (0x00)
    client.write_all(&[0x05, 0x00]).await?;

    // 2. SOCKS5 Request: [VER=5, CMD=1(CONNECT), RSV=0, ATYP, DST.ADDR, DST.PORT]
    let mut req_head = [0u8; 4];
    client.read_exact(&mut req_head).await?;
    if req_head[0] != 0x05 || req_head[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "only socks5 CONNECT supported",
        ));
    }
    let target_host = match req_head[3] {
        0x01 => {
            let mut b = [0u8; 4];
            client.read_exact(&mut b).await?;
            IpAddr::V4(Ipv4Addr::from(b)).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut dom = vec![0u8; len[0] as usize];
            client.read_exact(&mut dom).await?;
            String::from_utf8_lossy(&dom).into_owned()
        }
        0x04 => {
            let mut b = [0u8; 16];
            client.read_exact(&mut b).await?;
            format!("[{}]", Ipv6Addr::from(b))
        }
        _ => {
            let _ = client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid socks5 atyp",
            ));
        }
    };
    let mut port_bytes = [0u8; 2];
    client.read_exact(&mut port_bytes).await?;
    let target_port = u16::from_be_bytes(port_bytes);
    let target_authority = format!("{target_host}:{target_port}");

    // 3. Dial upstream HTTP proxy and send HTTP CONNECT
    let upstream = match tokio::time::timeout(
        Duration::from_secs(15),
        TcpStream::connect(upstream_addr),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(e);
        }
        Err(_) => {
            let _ = client
                .write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "http proxy dial timeout",
            ));
        }
    };

    let mut upstream_buf = BufReader::new(upstream);
    let mut connect_req = format!(
        "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(auth) = auth_header {
        connect_req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    connect_req.push_str("\r\n");
    upstream_buf
        .get_mut()
        .write_all(connect_req.as_bytes())
        .await?;

    let mut status_line = String::new();
    upstream_buf.read_line(&mut status_line).await?;
    let status_ok = status_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "200");
    loop {
        let mut line = String::new();
        let n = upstream_buf.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    if !status_ok {
        let _ = client
            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("HTTP proxy CONNECT rejected: {}", status_line.trim()),
        ));
    }

    // 4. Reply SOCKS5 success and relay bidirectionally
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;

    // Drain any bytes already buffered in BufReader after the HTTP response headers before bidirectional copy.
    let leftover = upstream_buf.buffer().to_vec();
    let mut upstream_stream = upstream_buf.into_inner();
    if !leftover.is_empty() {
        client.write_all(&leftover).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream_stream).await;
    Ok(())
}

// =============================================================================
// 4. RPC Retry Policy & Helper (5xx exponential backoff + short FloodWait <= 5s)
// =============================================================================

/// Compute retry delay for an `InvocationError` at 1-indexed failure `attempt`.
/// Retries max 3 times ONLY on Telegram 5xx (`600ms -> 1.2s -> 2.4s`, cap `5s`) and
/// short `FLOOD_WAIT` (`0 < wait <= 5s`, sleeping exact wait). Never retries 400/401 or FloodWait > 5s.
pub fn retry_delay_for_invocation_error(err: &InvocationError, attempt: u32) -> Option<Duration> {
    if attempt == 0 || attempt > MTPROTO_RETRY_MAX_ATTEMPTS {
        return None;
    }
    match err {
        InvocationError::Rpc(rpc) if rpc.code >= 500 => {
            let mult = 1u64 << (attempt - 1).min(4);
            let ms = MTPROTO_RETRY_BASE_DELAY_MS.saturating_mul(mult);
            Some(Duration::from_millis(ms).min(MTPROTO_RETRY_MAX_DELAY))
        }
        InvocationError::Rpc(rpc)
            if rpc.code == 420
                && rpc.is("FLOOD_WAIT")
                && rpc
                    .value
                    .is_some_and(|w| w > 0 && w <= MTPROTO_MAX_SHORT_FLOOD_WAIT_SECS) =>
        {
            Some(Duration::from_secs(u64::from(rpc.value.unwrap_or(1))))
        }
        _ => None,
    }
}

pub fn is_mtproto_server_5xx(err: &InvocationError) -> bool {
    matches!(err, InvocationError::Rpc(rpc) if rpc.code >= 500)
}

/// Custom `grammers_mtsender::RetryPolicy` matching Go `newMTProtoRetryMiddleware`.
pub struct HexgateMtprotoRetryPolicy;

impl RetryPolicy for HexgateMtprotoRetryPolicy {
    fn should_retry(&self, ctx: &RetryContext) -> ControlFlow<(), Duration> {
        match retry_delay_for_invocation_error(&ctx.error, ctx.fail_count.get()) {
            Some(delay) => ControlFlow::Continue(delay),
            None => ControlFlow::Break(()),
        }
    }
}

/// Execute an async MTProto operation with bounded 5xx / short FloodWait retry.
pub async fn invoke_with_retry<T, F, Fut>(mut op: F) -> std::result::Result<T, InvocationError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, InvocationError>>,
{
    let mut attempt: u32 = 0;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                attempt += 1;
                if let Some(delay) = retry_delay_for_invocation_error(&e, attempt) {
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

fn build_connection_params(proxy_url: Option<String>) -> ConnectionParams {
    ConnectionParams {
        device_model: "Hexgate Server".into(),
        system_version: std::env::consts::OS.to_owned(),
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        proxy_url,
        retry_policy: Box::new(HexgateMtprotoRetryPolicy),
        ..ConnectionParams::default()
    }
}

// =============================================================================
// 5. QR Code + 2FA Login Manager (`TgQrAuthManager`)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgQrAuthStartParams {
    pub api_id: i32,
    pub api_hash: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub two_factor_password: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TgQrAuthResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub qrcode: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub need_password: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TgQrAuthResponse {
    pub session_id: String,
    /// `"pending"` | `"scanned"` | `"completed"` | `"expired"` | `"failed"`
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub qrcode_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default)]
    pub result: TgQrAuthResult,
}

struct QrAuthState {
    status: String,
    message: String,
    qrcode: String,
    need_password: bool,
    token: String,
    account: String,
    expires_at: Instant,
}

struct QrAuthSessionEntry {
    cancel: CancellationToken,
    password_tx: mpsc::Sender<String>,
    state: RwLock<QrAuthState>,
}

impl QrAuthSessionEntry {
    fn snapshot(&self, session_id: &str) -> TgQrAuthResponse {
        let g = self.state.read();
        let mut result = TgQrAuthResult::default();
        if !g.qrcode.is_empty() && g.status == "pending" {
            result.qrcode = g.qrcode.clone();
        }
        if g.need_password {
            result.need_password = true;
        }
        if g.status == "completed" {
            result.token = g.token.clone();
            result.account = g.account.clone();
        }
        TgQrAuthResponse {
            session_id: session_id.to_owned(),
            status: g.status.clone(),
            qrcode_url: if g.status == "pending" {
                g.qrcode.clone()
            } else {
                String::new()
            },
            message: g.message.clone(),
            result,
        }
    }
}

/// Manages active Telegram QR + 2FA login sessions with 3-minute TTL and 5-minute completed retention.
#[derive(Clone, Default)]
pub struct TgQrAuthManager {
    sessions: Arc<DashMap<String, Arc<QrAuthSessionEntry>>>,
}

impl TgQrAuthManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
        }
    }

    pub fn cleanup_expired(&self) {
        let now = Instant::now();
        let expired_ids: Vec<String> = self
            .sessions
            .iter()
            .filter_map(|entry| {
                let g = entry.value().state.read();
                let should_drop = (now > g.expires_at && g.status != "completed")
                    || now > g.expires_at + QR_COMPLETED_RETENTION;
                should_drop.then(|| entry.key().clone())
            })
            .collect();
        for id in expired_ids {
            if let Some((_, entry)) = self.sessions.remove(&id) {
                entry.cancel.cancel();
            }
        }
    }

    /// Start a Telegram QR code login session (`qr_login`) with automatic DC migration,
    /// QR refresh, and optional interactive 2FA password submission.
    pub async fn start_qr_login(&self, params: TgQrAuthStartParams) -> Result<TgQrAuthResponse> {
        let api_id = params.api_id;
        let api_hash = params.api_hash.trim().to_owned();
        if api_id <= 0 || api_hash.is_empty() {
            return Err(HexError::InvalidInput(
                "请先填写 Telegram API ID 和 API Hash（在 https://my.telegram.org/apps 申请）"
                    .into(),
            ));
        }
        let proxy = normalize_tg_proxy_url(&params.proxy_url)?;
        self.cleanup_expired();

        let session_id = random_hex(12);
        let cancel = CancellationToken::new();
        let (password_tx, password_rx) = mpsc::channel::<String>(1);
        let entry = Arc::new(QrAuthSessionEntry {
            cancel: cancel.clone(),
            password_tx,
            state: RwLock::new(QrAuthState {
                status: "pending".into(),
                message: "正在连接 Telegram 服务器生成登录二维码...".into(),
                qrcode: String::new(),
                need_password: false,
                token: String::new(),
                account: String::new(),
                expires_at: Instant::now() + QR_LOGIN_TIMEOUT,
            }),
        });
        self.sessions.insert(session_id.clone(), Arc::clone(&entry));

        let (first_qr_tx, first_qr_rx) = oneshot::channel::<std::result::Result<String, String>>();
        let entry_bg = Arc::clone(&entry);
        let initial_2fa = params.two_factor_password.trim().to_owned();

        tokio::spawn(async move {
            run_qr_login_task(
                api_id,
                api_hash,
                proxy,
                initial_2fa,
                entry_bg,
                password_rx,
                first_qr_tx,
            )
            .await;
        });

        match tokio::time::timeout(QR_INITIAL_WAIT, first_qr_rx).await {
            Ok(Ok(Ok(qr_url))) => Ok(TgQrAuthResponse {
                session_id,
                status: "pending".into(),
                qrcode_url: qr_url.clone(),
                message: "请打开手机 Telegram → 设置 → 设备 → 关联桌面设备 扫描二维码".into(),
                result: TgQrAuthResult {
                    qrcode: qr_url,
                    ..Default::default()
                },
            }),
            Ok(Ok(Err(err_msg))) => {
                entry.cancel.cancel();
                Err(HexError::upstream(format!(
                    "初始化 Telegram 登录失败: {err_msg}"
                )))
            }
            Ok(Err(_)) => {
                entry.cancel.cancel();
                Err(HexError::upstream("初始化 Telegram 登录任务意外终止"))
            }
            Err(_) => {
                entry.cancel.cancel();
                Err(HexError::Network(
                    "连接 Telegram 超时（25s），请检查 HTTP/SOCKS5 代理是否可用".into(),
                ))
            }
        }
    }

    /// Poll the current state of an active or recently completed QR login session.
    pub fn poll_qr_login(&self, session_id: &str) -> Result<TgQrAuthResponse> {
        let sid = session_id.trim();
        let Some(entry) = self.sessions.get(sid) else {
            return Ok(TgQrAuthResponse {
                session_id: sid.to_owned(),
                status: "expired".into(),
                qrcode_url: String::new(),
                message: "认证会话不存在或已过期，请重新扫码".into(),
                result: TgQrAuthResult::default(),
            });
        };
        Ok(entry.snapshot(sid))
    }

    /// Submit a Telegram 2FA cloud password for a scanned QR login session awaiting verification.
    pub async fn submit_2fa(&self, session_id: &str, password: &str) -> Result<String> {
        let sid = session_id.trim();
        let pwd = password.trim();
        if sid.is_empty() || pwd.is_empty() {
            return Err(HexError::InvalidInput(
                "session_id 与两步验证密码均不能为空".into(),
            ));
        }
        let Some(entry) = self.sessions.get(sid) else {
            return Err(HexError::NotFound("登录会话不存在或已过期".into()));
        };
        match entry.password_tx.try_send(pwd.to_owned()) {
            Ok(()) => Ok("已提交两步验证密码，等待确认".into()),
            Err(mpsc::error::TrySendError::Full(_)) => Ok("两步验证密码已提交".into()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(HexError::NotFound("登录会话已结束，请重新扫码".into()))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_mock_session_for_test(
        &self,
        session_id: &str,
        status: &str,
        need_password: bool,
        expires_at: Instant,
    ) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel(1);
        let entry = Arc::new(QrAuthSessionEntry {
            cancel: CancellationToken::new(),
            password_tx: tx,
            state: RwLock::new(QrAuthState {
                status: status.into(),
                message: "mock".into(),
                qrcode: "tg://login?token=mock".into(),
                need_password,
                token: String::new(),
                account: String::new(),
                expires_at,
            }),
        });
        self.sessions.insert(session_id.to_owned(), entry);
        rx
    }
}

fn updates_contains_login_token(u: &UpdatesLike) -> bool {
    let UpdatesLike::Updates(upds) = u else {
        return false;
    };
    match upds {
        tl::enums::Updates::UpdateShort(s) => matches!(s.update, tl::enums::Update::LoginToken),
        tl::enums::Updates::Updates(u) => u
            .updates
            .iter()
            .any(|item| matches!(item, tl::enums::Update::LoginToken)),
        tl::enums::Updates::Combined(u) => u
            .updates
            .iter()
            .any(|item| matches!(item, tl::enums::Update::LoginToken)),
        _ => false,
    }
}

enum QrStepOutcome {
    Done(Box<tl::types::auth::Authorization>),
    Failed(String, bool), // (message, is_expired)
}

type KdfParams<'a> = (&'a [u8], &'a [u8], &'a [u8], &'a i32);

async fn complete_2fa_password(
    client: &Client,
    entry: &QrAuthSessionEntry,
    initial_2fa: &str,
    password_rx: &mut mpsc::Receiver<String>,
    deadline: Instant,
) -> std::result::Result<tl::types::auth::Authorization, (String, bool)> {
    let password = if !initial_2fa.is_empty() {
        initial_2fa.to_owned()
    } else {
        {
            let mut st = entry.state.write();
            st.status = "scanned".into();
            st.need_password = true;
            st.message = "已扫码，该账号已开启两步验证（2FA），请输入云端密码".into();
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            _ = entry.cancel.cancelled() => {
                return Err(("登录已取消".into(), false));
            }
            _ = tokio::time::sleep(remaining) => {
                return Err(("二维码登录已超时，请点击重试".into(), true));
            }
            res = password_rx.recv() => {
                match res {
                    Some(pwd) => {
                        let mut st = entry.state.write();
                        st.need_password = false;
                        st.message = "正在验证两步验证密码...".into();
                        pwd
                    }
                    None => return Err(("登录会话已关闭".into(), false)),
                }
            }
        }
    };

    let mut pw_info: tl::types::account::Password = client
        .invoke(&tl::functions::account::GetPassword {})
        .await
        .map_err(|e| (format!("获取 2FA 参数失败: {e}"), false))?
        .into();

    fn extract_kdf(
        info: &tl::types::account::Password,
    ) -> std::result::Result<KdfParams<'_>, (String, bool)> {
        let Some(ref algo) = info.current_algo else {
            return Err(("Telegram 未返回 2FA KDF 算法参数".into(), false));
        };
        match algo {
            tl::enums::PasswordKdfAlgo::Sha256Sha256Pbkdf2Hmacsha512iter100000Sha256ModPow(a) => {
                Ok((&a.salt1, &a.salt2, &a.p, &a.g))
            }
            tl::enums::PasswordKdfAlgo::Unknown => {
                Err(("不支持的 Telegram 2FA KDF 算法".into(), false))
            }
        }
    }

    let (salt1, salt2, p, g) = {
        let params = extract_kdf(&pw_info)?;
        if !check_p_and_g(params.2, params.3) {
            pw_info = client
                .invoke(&tl::functions::account::GetPassword {})
                .await
                .map_err(|e| (format!("重新获取 2FA 参数失败: {e}"), false))?
                .into();
            let retry_params = extract_kdf(&pw_info)?;
            if !check_p_and_g(retry_params.2, retry_params.3) {
                return Err(("Telegram 返回的 2FA 安全参数校验失败".into(), false));
            }
        }
        let (s1, s2, p, g) = extract_kdf(&pw_info)?;
        (s1.to_vec(), s2.to_vec(), p.to_vec(), *g)
    };

    let Some(srp_b) = pw_info.srp_b.clone() else {
        return Err(("Telegram 未返回 2FA SRP 参数 B".into(), false));
    };
    let Some(srp_id) = pw_info.srp_id else {
        return Err(("Telegram 未返回 2FA SRP ID".into(), false));
    };
    let (m1, g_a) = calculate_2fa(
        &salt1,
        &salt2,
        &p,
        &g,
        srp_b,
        pw_info.secure_random.clone(),
        password.as_bytes(),
    );

    let check_req = tl::functions::auth::CheckPassword {
        password: tl::enums::InputCheckPasswordSrp::Srp(tl::types::InputCheckPasswordSrp {
            srp_id,
            a: g_a.to_vec(),
            m1: m1.to_vec(),
        }),
    };
    match client.invoke(&check_req).await {
        Ok(tl::enums::auth::Authorization::Authorization(auth)) => Ok(auth),
        Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
            Err(("该账号需先在官方 Telegram 客户端完成注册".into(), false))
        }
        Err(e) if e.is("PASSWORD_HASH_INVALID") => {
            Err(("两步验证（2FA）密码错误，请重试".into(), false))
        }
        Err(e) => Err((format!("验证两步验证密码失败: {e}"), false)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn migrate_and_import_login_token(
    client: &Client,
    session: &SerializableMemorySession,
    handle: &SenderPoolHandle,
    dc_id: i32,
    token: Vec<u8>,
    entry: &QrAuthSessionEntry,
    initial_2fa: &str,
    password_rx: &mut mpsc::Receiver<String>,
    deadline: Instant,
) -> QrStepOutcome {
    if let Ok(old_dc) = session.home_dc_id()
        && old_dc != dc_id
    {
        handle.disconnect_from_dc(old_dc);
        let _ = session.set_home_dc_id(dc_id).await;
    }
    match client
        .invoke(&tl::functions::auth::ImportLoginToken { token })
        .await
    {
        Ok(tl::enums::auth::LoginToken::Success(s)) => match s.authorization {
            tl::enums::auth::Authorization::Authorization(auth) => {
                QrStepOutcome::Done(Box::new(auth))
            }
            tl::enums::auth::Authorization::SignUpRequired(_) => {
                QrStepOutcome::Failed("该账号需先在官方 Telegram 客户端完成注册".into(), false)
            }
        },
        Ok(_) => QrStepOutcome::Failed("跨 DC 导入登录令牌返回非预期结果".into(), false),
        Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
            match complete_2fa_password(client, entry, initial_2fa, password_rx, deadline).await {
                Ok(auth) => QrStepOutcome::Done(Box::new(auth)),
                Err((msg, exp)) => QrStepOutcome::Failed(msg, exp),
            }
        }
        Err(e) => QrStepOutcome::Failed(format!("跨 DC 导入登录令牌失败: {e}"), false),
    }
}

async fn run_qr_login_task(
    api_id: i32,
    api_hash: String,
    proxy: NormalizedTgProxy,
    initial_2fa: String,
    entry: Arc<QrAuthSessionEntry>,
    mut password_rx: mpsc::Receiver<String>,
    first_qr_tx: oneshot::Sender<std::result::Result<String, String>>,
) {
    let mut first_qr_tx = Some(first_qr_tx);
    let mut first_qr_sent = false;

    let proxy_handle = match MtprotoProxyHandle::start(&proxy).await {
        Ok(h) => h,
        Err(e) => {
            let msg = e.to_string();
            if let Some(tx) = first_qr_tx.take() {
                let _ = tx.send(Err(msg.clone()));
            }
            let mut st = entry.state.write();
            st.status = "failed".into();
            st.message = format!("Telegram 登录失败: {msg}");
            return;
        }
    };

    let session = Arc::new(SerializableMemorySession::new());
    let conn_params = build_connection_params(proxy_handle.socks5_url.clone());
    let pool = SenderPool::with_configuration(Arc::clone(&session), api_id, conn_params);
    let SenderPool {
        runner,
        handle,
        mut updates,
    } = pool;
    let thin_handle = handle.thin.clone();
    let client = Client::new(handle);
    let runner_task = tokio::spawn(runner.run());

    let deadline = Instant::now() + QR_LOGIN_TIMEOUT;
    let export_req = tl::functions::auth::ExportLoginToken {
        api_id,
        api_hash,
        except_ids: Vec::new(),
    };

    let outcome = loop {
        if entry.cancel.is_cancelled() {
            break QrStepOutcome::Failed("登录已取消".into(), false);
        }
        if Instant::now() >= deadline {
            break QrStepOutcome::Failed("二维码登录已超时，请点击重试".into(), true);
        }

        match client.invoke(&export_req).await {
            Ok(tl::enums::auth::LoginToken::Token(tok)) => {
                let qr_url = format!("tg://login?token={}", B64_URL_NO_PAD.encode(&tok.token));
                {
                    let mut st = entry.state.write();
                    st.qrcode = qr_url.clone();
                    if !st.need_password {
                        st.status = "pending".into();
                        st.message =
                            "请打开手机 Telegram → 设置 → 设备 → 关联桌面设备 扫描二维码".into();
                    }
                }
                if let Some(tx) = first_qr_tx.take() {
                    let _ = tx.send(Ok(qr_url));
                    first_qr_sent = true;
                }

                let now_unix = Utc::now().timestamp();
                let secs_until_exp = (i64::from(tok.expires) - now_unix).clamp(1, 30) as u64;
                let wait_until =
                    (Instant::now() + Duration::from_secs(secs_until_exp)).min(deadline);

                loop {
                    let rem = wait_until.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    tokio::select! {
                        _ = entry.cancel.cancelled() => break,
                        _ = tokio::time::sleep(rem) => break,
                        upd = updates.recv() => {
                            match upd {
                                Some(u) if updates_contains_login_token(&u) => break,
                                Some(_) => continue,
                                None => break,
                            }
                        }
                    }
                }
            }
            Ok(tl::enums::auth::LoginToken::MigrateTo(mig)) => {
                break migrate_and_import_login_token(
                    &client,
                    &session,
                    &thin_handle,
                    mig.dc_id,
                    mig.token,
                    &entry,
                    &initial_2fa,
                    &mut password_rx,
                    deadline,
                )
                .await;
            }
            Ok(tl::enums::auth::LoginToken::Success(s)) => match s.authorization {
                tl::enums::auth::Authorization::Authorization(auth) => {
                    break QrStepOutcome::Done(Box::new(auth));
                }
                tl::enums::auth::Authorization::SignUpRequired(_) => {
                    break QrStepOutcome::Failed(
                        "该账号需先在官方 Telegram 客户端完成注册".into(),
                        false,
                    );
                }
            },
            Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
                match complete_2fa_password(
                    &client,
                    &entry,
                    &initial_2fa,
                    &mut password_rx,
                    deadline,
                )
                .await
                {
                    Ok(auth) => break QrStepOutcome::Done(Box::new(auth)),
                    Err((msg, exp)) => break QrStepOutcome::Failed(msg, exp),
                }
            }
            Err(e) => {
                if !first_qr_sent {
                    break QrStepOutcome::Failed(format!("{e}"), false);
                }
                // After initial QR was shown, retry transient errors on token refresh with short backoff
                if is_mtproto_server_5xx(&e) || matches!(e, InvocationError::Io(_)) {
                    tokio::select! {
                        _ = entry.cancel.cancelled() => {
                            break QrStepOutcome::Failed("登录已取消".into(), false);
                        }
                        _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                    }
                }
                break QrStepOutcome::Failed(format!("{e}"), false);
            }
        }
    };

    match outcome {
        QrStepOutcome::Done(auth) => {
            let account = cache_self_user_and_format(&client, &session, &auth.user).await;
            match session.export_token() {
                Ok(tok) => {
                    let mut st = entry.state.write();
                    st.status = "completed".into();
                    st.need_password = false;
                    st.token = tok;
                    st.account = account.clone();
                    st.message = if account.is_empty() {
                        "Telegram 登录成功".into()
                    } else {
                        format!("Telegram 登录成功（{account}）")
                    };
                    if let Some(tx) = first_qr_tx.take() {
                        let _ = tx.send(Ok(String::new()));
                    }
                }
                Err(e) => {
                    let msg = format!("导出 Telegram 会话失败: {e}");
                    if let Some(tx) = first_qr_tx.take() {
                        let _ = tx.send(Err(msg.clone()));
                    }
                    let mut st = entry.state.write();
                    st.status = "failed".into();
                    st.need_password = false;
                    st.message = msg;
                }
            }
        }
        QrStepOutcome::Failed(err_msg, is_expired) => {
            if let Some(tx) = first_qr_tx.take() {
                let _ = tx.send(Err(err_msg.clone()));
            }
            let mut st = entry.state.write();
            if st.status != "completed" {
                st.need_password = false;
                st.status = if is_expired {
                    "expired".into()
                } else {
                    "failed".into()
                };
                st.message = if is_expired || err_msg.contains("密码错误") {
                    err_msg
                } else {
                    format!("Telegram 登录失败: {err_msg}")
                };
            }
        }
    }

    thin_handle.quit();
    let _ = tokio::time::timeout(Duration::from_secs(2), runner_task).await;
    drop(proxy_handle);
}

async fn cache_self_user_and_format(
    client: &Client,
    session: &SerializableMemorySession,
    user: &tl::enums::User,
) -> String {
    let mut account = String::new();
    if let tl::enums::User::User(u) = user {
        let _ = session
            .cache_peer(PeerInfo::User {
                id: u.id,
                auth: u.access_hash.map(PeerAuth::from_hash),
                bot: Some(u.bot),
                is_self: Some(true),
            })
            .await;
        if let Some(ref uname) = u.username
            && !uname.trim().is_empty()
        {
            account = format!("@{}", uname.trim());
        } else {
            let full = format!(
                "{} {}",
                u.first_name.as_deref().unwrap_or(""),
                u.last_name.as_deref().unwrap_or("")
            );
            let trimmed = full.trim();
            account = if trimmed.is_empty() {
                format!("uid:{}", u.id)
            } else {
                trimmed.to_owned()
            };
        }
    }
    if let Ok(tl::enums::updates::State::State(st)) =
        client.invoke(&tl::functions::updates::GetState {}).await
    {
        let _ = session
            .set_update_state(UpdateState::All(UpdatesState {
                pts: st.pts,
                qts: st.qts,
                date: st.date,
                seq: st.seq,
                channels: Vec::new(),
            }))
            .await;
    }
    account
}

// =============================================================================
// 6. Joined Channels, Peer Resolution & MtprotoManager
// =============================================================================

/// Exact frontend wire contract for `JoinedTGChannel` (`id`, `title`, `username`, `target`, `private`, `broadcast`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JoinedTgChannel {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    pub target: String,
    pub private: bool,
    pub broadcast: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedTgPeer {
    pub input_peer: tl::enums::InputPeer,
    pub channel_id: i64,
    pub access_hash: i64,
    pub is_channel: bool,
    pub pts: i32,
    pub username: String,
    pub title: String,
}

#[derive(Debug, Clone, Default)]
pub struct TgMtprotoPageResult {
    pub items: Vec<SourceItem>,
    pub message_blocks: usize,
    pub min_msg_id: i64,
    pub max_msg_id: i64,
    pub next_before_id: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TgGlobalSearchHit {
    pub channel_key: String,
    pub channel_label: String,
    pub items: Vec<SourceItem>,
}

#[derive(Debug, Clone, Default)]
pub struct PrimedChannelsReport {
    /// Map of bare `channel_id` -> `is_joined` (`true` = joined dialog, `false` = unjoined public channel).
    pub tracked: HashMap<i64, bool>,
    pub resolved_peers: Vec<ResolvedTgPeer>,
}

struct LiveMtprotoConn {
    client: Client,
    handle: SenderPoolHandle,
    updates_rx: Option<mpsc::Receiver<UpdatesLike>>,
    runner_task: JoinHandle<()>,
    _proxy_guard: MtprotoProxyHandle,
    closed: Arc<Notify>,
}

#[derive(Default)]
struct MtprotoPeerCache {
    peer_by_key: HashMap<String, ResolvedTgPeer>,
    dialogs_by_id: HashMap<i64, ResolvedTgPeer>,
    dialogs_loaded_at: Option<Instant>,
}

/// Manages a long-lived Telegram MTProto connection (`grammers 0.12`) with dialog caching,
/// target resolution, paginated fetching, global search, and realtime update stream handoff.
pub struct MtprotoManager {
    api_id: i32,
    api_hash: String,
    session: Arc<SerializableMemorySession>,
    proxy: NormalizedTgProxy,
    timeout: Duration,
    connect_mu: tokio::sync::Mutex<()>,
    dialogs_mu: tokio::sync::Mutex<()>,
    live: RwLock<Option<LiveMtprotoConn>>,
    cache: RwLock<MtprotoPeerCache>,
}

impl MtprotoManager {
    pub fn new(
        api_id: i32,
        api_hash: &str,
        token: &str,
        proxy_url: &str,
        timeout: Duration,
    ) -> Result<Self> {
        if api_id <= 0 || api_hash.trim().is_empty() {
            return Err(HexError::InvalidInput(
                "MTProto 需要有效的 Telegram API ID 和 API Hash".into(),
            ));
        }
        let session = Arc::new(SerializableMemorySession::from_token(token)?);
        let proxy = normalize_tg_proxy_url(proxy_url)?;
        Ok(Self {
            api_id,
            api_hash: api_hash.trim().to_owned(),
            session,
            proxy,
            timeout: if timeout.is_zero() {
                Duration::from_secs(20)
            } else {
                timeout
            },
            connect_mu: tokio::sync::Mutex::new(()),
            dialogs_mu: tokio::sync::Mutex::new(()),
            live: RwLock::new(None),
            cache: RwLock::new(MtprotoPeerCache::default()),
        })
    }

    pub fn session(&self) -> &Arc<SerializableMemorySession> {
        &self.session
    }

    pub fn api_id(&self) -> i32 {
        self.api_id
    }

    pub fn api_hash(&self) -> &str {
        &self.api_hash
    }

    /// Ensure an active `SenderPool` + `Client` connection exists, returning a cloned `Client`.
    pub async fn ensure_connected(&self) -> Result<Client> {
        {
            let guard = self.live.read();
            if let Some(ref conn) = *guard
                && !conn.runner_task.is_finished()
            {
                return Ok(conn.client.clone());
            }
        }

        let _lock = self.connect_mu.lock().await;
        {
            let guard = self.live.read();
            if let Some(ref conn) = *guard
                && !conn.runner_task.is_finished()
            {
                return Ok(conn.client.clone());
            }
        }

        let proxy_guard = MtprotoProxyHandle::start(&self.proxy).await?;
        let conn_params = build_connection_params(proxy_guard.socks5_url.clone());
        let pool =
            SenderPool::with_configuration(Arc::clone(&self.session), self.api_id, conn_params);
        let SenderPool {
            runner,
            handle,
            updates,
        } = pool;
        let thin_handle = handle.thin.clone();
        let client = Client::new(handle);
        let closed = Arc::new(Notify::new());
        let closed_bg = Arc::clone(&closed);
        let runner_task = tokio::spawn(async move {
            runner.run().await;
            closed_bg.notify_waiters();
        });

        // Verify authorization & ensure `PeerId::self_user()` is cached (important for migrated gotd tokens)
        if !self.session.has_self_user() {
            match tokio::time::timeout(
                self.timeout,
                client.invoke(&tl::functions::users::GetUsers {
                    id: vec![tl::enums::InputUser::UserSelf],
                }),
            )
            .await
            {
                Ok(Ok(users)) => {
                    if let Some(u) = users.first() {
                        let _ = cache_self_user_and_format(&client, &self.session, u).await;
                    }
                }
                Ok(Err(e)) => {
                    thin_handle.quit();
                    let _ = tokio::time::timeout(Duration::from_secs(2), runner_task).await;
                    return Err(HexError::upstream(format!(
                        "Telegram 会话校验失败（请检查 token 或代理）: {e}"
                    )));
                }
                Err(_) => {
                    thin_handle.quit();
                    let _ = tokio::time::timeout(Duration::from_secs(2), runner_task).await;
                    return Err(HexError::Network(
                        "连接 Telegram MTProto 超时，请检查代理连通性".into(),
                    ));
                }
            }
        }

        *self.live.write() = Some(LiveMtprotoConn {
            client: client.clone(),
            handle: thin_handle,
            updates_rx: Some(updates),
            runner_task,
            _proxy_guard: proxy_guard,
            closed,
        });
        Ok(client)
    }

    /// Take the `SenderPool` updates receiver for the active connection (used by the realtime supervisor).
    pub fn take_updates_receiver(&self) -> Option<mpsc::Receiver<UpdatesLike>> {
        self.live.write().as_mut().and_then(|c| c.updates_rx.take())
    }

    /// Returns a `Notify` that fires when the underlying `SenderPoolRunner` exits.
    pub fn closed_notify(&self) -> Option<Arc<Notify>> {
        self.live.read().as_ref().map(|c| Arc::clone(&c.closed))
    }

    /// Cleanly disconnect MTProto and stop the background runner & proxy bridge.
    pub async fn disconnect(&self) {
        let prev = self.live.write().take();
        if let Some(conn) = prev {
            conn.handle.quit();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.runner_task).await;
            conn.closed.notify_waiters();
            drop(conn._proxy_guard);
        }
    }

    pub fn lookup_peer_by_id(&self, channel_id: i64) -> Option<ResolvedTgPeer> {
        let g = self.cache.read();
        if let Some(p) = g.dialogs_by_id.get(&channel_id) {
            return Some(p.clone());
        }
        g.peer_by_key
            .values()
            .find(|p| p.channel_id == channel_id)
            .cloned()
    }

    /// Fetch joined channels/megagroups across folder 0 (main) and folder 1 (archived)
    /// with 5xx limit/exclude_pinned fallback pagination.
    pub async fn list_joined_channels(&self) -> Result<Vec<JoinedTgChannel>> {
        let client = self.ensure_connected().await?;
        let timeout = self.timeout.max(Duration::from_secs(45));
        let (channels, by_id) =
            tokio::time::timeout(timeout, fetch_joined_channels(&client, &self.session))
                .await
                .map_err(|_| HexError::Network("拉取已加入频道超时".into()))??;
        {
            let mut g = self.cache.write();
            g.dialogs_by_id = by_id;
            g.dialogs_loaded_at = Some(Instant::now());
        }
        Ok(channels)
    }

    /// Standalone pre-save helper for `POST /api/plugins/tg/actions/list_channels`.
    pub async fn list_joined_channels_oneshot(
        api_id: i32,
        api_hash: &str,
        token: &str,
        proxy_url: &str,
    ) -> Result<Vec<JoinedTgChannel>> {
        let mgr = Self::new(api_id, api_hash, token, proxy_url, Duration::from_secs(30))?;
        let res = mgr.list_joined_channels().await;
        mgr.disconnect().await;
        res
    }

    /// Prime joined dialogs & explicitly configured targets into session peer/PTS caches
    /// before starting `UpdateStream` so gap recovery and channel tracking work cleanly.
    pub async fn prime_channels(
        &self,
        scope_all_joined: bool,
        targets: &[TgChannelTarget],
    ) -> Result<PrimedChannelsReport> {
        let client = self.ensure_connected().await?;
        let mut report = PrimedChannelsReport::default();

        // 1. Fetch joined channels (folder 0 + 1) and seed dialogs cache
        if let Ok(Ok((_, by_id))) = tokio::time::timeout(
            Duration::from_secs(35),
            fetch_joined_channels(&client, &self.session),
        )
        .await
        {
            if scope_all_joined {
                for rp in by_id.values() {
                    if rp.is_channel && rp.channel_id > 0 && rp.access_hash != 0 {
                        report.tracked.insert(rp.channel_id, true);
                        cache_resolved_peer_in_session(&self.session, rp).await;
                    }
                }
            }
            let mut g = self.cache.write();
            g.dialogs_by_id = by_id;
            g.dialogs_loaded_at = Some(Instant::now());
        }

        // 2. Always resolve explicitly configured targets so invite links & usernames map to IDs
        for target in targets {
            match tokio::time::timeout(Duration::from_secs(15), self.resolve_target(target)).await {
                Ok(Ok(mut rp)) => {
                    let is_joined = {
                        let g = self.cache.read();
                        if let Some(d) = g.dialogs_by_id.get(&rp.channel_id) {
                            if rp.pts <= 0 && d.pts > 0 {
                                rp.pts = d.pts;
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if rp.channel_id > 0 {
                        cache_resolved_peer_in_session(&self.session, &rp).await;
                        report
                            .tracked
                            .entry(rp.channel_id)
                            .and_modify(|j| {
                                if is_joined {
                                    *j = true;
                                }
                            })
                            .or_insert(is_joined);
                    }
                    report.resolved_peers.push(rp);
                }
                Ok(Err(e)) => {
                    warn!(target = %target.display, error = %e, "prime_channels resolve_target failed");
                }
                Err(_) => {
                    warn!(target = %target.display, "prime_channels resolve_target timed out");
                }
            }
        }
        Ok(report)
    }

    /// Resolve a `TgChannelTarget` (`Public`, `NumericId`, or `Invite`) into an MTProto `ResolvedTgPeer`.
    pub async fn resolve_target(&self, target: &TgChannelTarget) -> Result<ResolvedTgPeer> {
        if let Some(cached) = self
            .cache
            .read()
            .peer_by_key
            .get(&target.canon_key)
            .cloned()
        {
            return Ok(cached);
        }

        let client = self.ensure_connected().await?;
        let resolved = match target.kind {
            TgChannelKind::Public => {
                let res = client
                    .invoke(&tl::functions::contacts::ResolveUsername {
                        username: target.username.clone(),
                        referer: None,
                    })
                    .await
                    .map_err(|e| {
                        HexError::upstream(format!("解析频道 @{} 失败: {e}", target.username))
                    })?;
                let tl::enums::contacts::ResolvedPeer::Peer(rp) = res;
                find_peer_from_chats(&rp.chats, Some(&rp.peer)).ok_or_else(|| {
                    HexError::InvalidInput(format!("@{} 不是有效的频道或群组", target.username))
                })?
            }
            TgChannelKind::NumericId => {
                let (cached_opt, is_fresh) = {
                    let g = self.cache.read();
                    let fresh = g
                        .dialogs_loaded_at
                        .is_some_and(|t| t.elapsed() < DIALOGS_CACHE_TTL);
                    (g.dialogs_by_id.get(&target.channel_id).cloned(), fresh)
                };
                if let Some(found) = cached_opt {
                    found
                } else if !is_fresh {
                    let _dlock = self.dialogs_mu.lock().await;
                    let recheck = {
                        let g = self.cache.read();
                        let fresh = g
                            .dialogs_loaded_at
                            .is_some_and(|t| t.elapsed() < DIALOGS_CACHE_TTL);
                        (g.dialogs_by_id.get(&target.channel_id).cloned(), fresh)
                    };
                    if let Some(found) = recheck.0 {
                        found
                    } else if !recheck.1 {
                        let (_, by_id) = fetch_joined_channels(&client, &self.session).await?;
                        let found = by_id.get(&target.channel_id).cloned();
                        {
                            let mut g = self.cache.write();
                            g.dialogs_by_id = by_id;
                            g.dialogs_loaded_at = Some(Instant::now());
                        }
                        found.ok_or_else(|| {
                            HexError::NotFound(format!(
                                "未在已加入对话中找到频道 {}，请确认当前账号已加入",
                                target.display
                            ))
                        })?
                    } else {
                        return Err(HexError::NotFound(format!(
                            "未在已加入对话中找到频道 {}，请确认当前账号已加入",
                            target.display
                        )));
                    }
                } else {
                    return Err(HexError::NotFound(format!(
                        "未在已加入对话中找到频道 {}，请确认当前账号已加入",
                        target.display
                    )));
                }
            }
            TgChannelKind::Invite => {
                let inv = client
                    .invoke(&tl::functions::messages::CheckChatInvite {
                        hash: target.invite_hash.clone(),
                    })
                    .await
                    .map_err(|e| {
                        HexError::upstream(format!("校验邀请链接 {} 失败: {e}", target.display))
                    })?;
                match inv {
                    tl::enums::ChatInvite::Already(a) => {
                        peer_from_chat(&a.chat).ok_or_else(|| {
                            HexError::Unsupported(format!(
                                "邀请链接 {} 对应的对话不受支持",
                                target.display
                            ))
                        })?
                    }
                    tl::enums::ChatInvite::Peek(p) => peer_from_chat(&p.chat).ok_or_else(|| {
                        HexError::Unsupported(format!(
                            "邀请链接 {} 对应的对话不受支持",
                            target.display
                        ))
                    })?,
                    tl::enums::ChatInvite::Invite(ci) => {
                        if ci.request_needed {
                            return Err(HexError::InvalidInput(format!(
                                "邀请链接 {}（{}）需要管理员审批，请先在 Telegram 客户端申请加入",
                                target.display, ci.title
                            )));
                        }
                        match client
                            .invoke(&tl::functions::messages::ImportChatInvite {
                                hash: target.invite_hash.clone(),
                            })
                            .await
                        {
                            Ok(tl::enums::messages::ChatInviteJoinResult::Ok(join_ok)) => {
                                peer_from_updates(&join_ok.updates).ok_or_else(|| {
                                    HexError::upstream(format!(
                                        "已加入 {}，但未能提取频道句柄，请重试或改用数字 ID",
                                        ci.title
                                    ))
                                })?
                            }
                            Ok(_) => {
                                return Err(HexError::upstream(format!(
                                    "邀请链接 {} 返回了 WebView 确认流程，请在 Telegram 客户端加入后改用数字 ID",
                                    target.display
                                )));
                            }
                            Err(e) if e.is("USER_ALREADY_PARTICIPANT") => {
                                let recheck = client
                                    .invoke(&tl::functions::messages::CheckChatInvite {
                                        hash: target.invite_hash.clone(),
                                    })
                                    .await
                                    .map_err(|re| {
                                        HexError::upstream(format!(
                                            "重新校验邀请链接 {} 失败: {re}",
                                            target.display
                                        ))
                                    })?;
                                match recheck {
                                    tl::enums::ChatInvite::Already(a) => peer_from_chat(&a.chat)
                                        .ok_or_else(|| {
                                            HexError::Unsupported(format!(
                                                "邀请链接 {} 对应的对话不受支持",
                                                target.display
                                            ))
                                        })?,
                                    _ => {
                                        return Err(HexError::upstream(format!(
                                            "已加入 {}，但无法获取频道信息",
                                            target.display
                                        )));
                                    }
                                }
                            }
                            Err(e) => {
                                return Err(HexError::upstream(format!(
                                    "加入私密频道 {} 失败: {e}",
                                    target.display
                                )));
                            }
                        }
                    }
                }
            }
        };

        cache_resolved_peer_in_session(&self.session, &resolved).await;
        self.cache
            .write()
            .peer_by_key
            .insert(target.canon_key.clone(), resolved.clone());
        Ok(resolved)
    }

    /// Fetch a single page of messages from a channel via `messages.search` (when `query` non-empty)
    /// or `messages.getHistory` (when `query` empty).
    pub async fn fetch_channel_page(
        &self,
        target: &TgChannelTarget,
        query: &str,
        before_id: i32,
        limit: i32,
        allowed_providers: &HashSet<String>,
    ) -> Result<TgMtprotoPageResult> {
        let eff_limit = if limit <= 0 { 30 } else { limit.min(100) };
        let client = self.ensure_connected().await?;
        let peer = tokio::time::timeout(self.timeout, self.resolve_target(target))
            .await
            .map_err(|_| HexError::Network(format!("解析频道 {} 超时", target.display)))??;

        let q = query.trim();
        let raw_res = if !q.is_empty() {
            tokio::time::timeout(
                self.timeout,
                client.invoke(&tl::functions::messages::Search {
                    peer: peer.input_peer.clone(),
                    q: q.to_owned(),
                    from_id: None,
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: None,
                    filter: tl::enums::MessagesFilter::InputMessagesFilterEmpty,
                    min_date: 0,
                    max_date: 0,
                    offset_id: before_id,
                    add_offset: 0,
                    limit: eff_limit,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                }),
            )
            .await
        } else {
            tokio::time::timeout(
                self.timeout,
                client.invoke(&tl::functions::messages::GetHistory {
                    peer: peer.input_peer.clone(),
                    offset_id: before_id,
                    offset_date: 0,
                    add_offset: 0,
                    limit: eff_limit,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                }),
            )
            .await
        }
        .map_err(|_| HexError::Network(format!("MTProto 拉取频道 {} 超时", target.display)))?
        .map_err(|e| HexError::upstream(format!("MTProto 拉取消息失败: {e}")))?;

        let (msgs, _, _) = extract_tl_messages_and_chats(raw_res);
        let (min_id, max_id) = min_max_msg_id(&msgs);
        let label = if !peer.username.is_empty() {
            peer.username.as_str()
        } else if !peer.title.is_empty() {
            peer.title.as_str()
        } else {
            target.display.as_str()
        };
        let items = parse_mtproto_messages(
            label,
            &peer.username,
            peer.channel_id,
            &msgs,
            allowed_providers,
        );
        let next_before_id = if !msgs.is_empty() && min_id > 1 {
            min_id
        } else {
            0
        };
        Ok(TgMtprotoPageResult {
            items,
            message_blocks: msgs.len(),
            min_msg_id: min_id,
            max_msg_id: max_id,
            next_before_id,
        })
    }

    /// Fetch multiple pages from a channel via MTProto.
    pub async fn fetch_channel_pages(
        &self,
        target: &TgChannelTarget,
        query: &str,
        max_pages: usize,
        per_page: i32,
        allowed_providers: &HashSet<String>,
    ) -> Result<(Vec<SourceItem>, usize, i64, i64)> {
        let pages = max_pages.clamp(1, 5);
        let per_page = if per_page <= 0 { 40 } else { per_page.min(100) };
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        let mut total_blocks = 0usize;
        let mut min_id: i64 = 0;
        let mut max_id: i64 = 0;
        let mut offset_id: i32 = 0;

        for page_idx in 0..pages {
            match self
                .fetch_channel_page(target, query, offset_id, per_page, allowed_providers)
                .await
            {
                Ok(res) => {
                    total_blocks += res.message_blocks;
                    if res.min_msg_id > 0 && (min_id == 0 || res.min_msg_id < min_id) {
                        min_id = res.min_msg_id;
                    }
                    if res.max_msg_id > max_id {
                        max_id = res.max_msg_id;
                    }
                    for it in res.items {
                        if seen.insert(it.external_id.clone()) {
                            all.push(it);
                        }
                    }
                    if res.message_blocks < (per_page as usize)
                        || res.next_before_id <= 0
                        || (offset_id > 0 && res.next_before_id >= i64::from(offset_id))
                    {
                        break;
                    }
                    offset_id = res.next_before_id as i32;
                }
                Err(e) => {
                    if page_idx > 0 && !all.is_empty() {
                        break;
                    }
                    return Err(e);
                }
            }
        }
        Ok((all, total_blocks, min_id, max_id))
    }

    /// Cross-channel global search (`messages.searchGlobal`), skipping 1-on-1 `Peer::User` DMs.
    pub async fn search_global(
        &self,
        query: &str,
        max_pages: usize,
        limit: i32,
        allowed_providers: &HashSet<String>,
    ) -> Result<Vec<SourceItem>> {
        let grouped = self
            .search_global_grouped(query, max_pages, limit, allowed_providers)
            .await?;
        Ok(grouped.into_iter().flat_map(|g| g.items).collect())
    }

    /// Cross-channel global search returning hits grouped by channel (for batch SQLite indexing).
    pub async fn search_global_grouped(
        &self,
        query: &str,
        max_pages: usize,
        limit: i32,
        allowed_providers: &HashSet<String>,
    ) -> Result<Vec<TgGlobalSearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let pages = max_pages.clamp(1, 3);
        let per_page = if limit <= 0 { 40 } else { limit.min(80) };

        let client = self.ensure_connected().await?;
        let mut offset_rate: i32 = 0;
        let mut offset_id: i32 = 0;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        let mut by_channel: HashMap<String, TgGlobalSearchHit> = HashMap::new();
        let mut seen_items: HashSet<String> = HashSet::new();

        for page_idx in 0..pages {
            let call_res = tokio::time::timeout(
                self.timeout,
                client.invoke(&tl::functions::messages::SearchGlobal {
                    broadcasts_only: false,
                    groups_only: false,
                    users_only: false,
                    folder_id: None,
                    community: None,
                    q: q.to_owned(),
                    filter: tl::enums::MessagesFilter::InputMessagesFilterEmpty,
                    min_date: 0,
                    max_date: 0,
                    offset_rate,
                    offset_peer: offset_peer.clone(),
                    offset_id,
                    limit: per_page,
                }),
            )
            .await;

            let raw_res = match call_res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    if page_idx > 0 && !by_channel.is_empty() {
                        break;
                    }
                    return Err(HexError::upstream(format!("MTProto 全局搜索失败: {e}")));
                }
                Err(_) => {
                    if page_idx > 0 && !by_channel.is_empty() {
                        break;
                    }
                    return Err(HexError::Network("MTProto 全局搜索超时".into()));
                }
            };

            let (msgs, chats, users, next_rate) = extract_tl_messages_chats_users(raw_res);
            if msgs.is_empty() {
                break;
            }
            let mut chat_map: HashMap<i64, ResolvedTgPeer> = HashMap::with_capacity(chats.len());
            for c in &chats {
                if let Some(rp) = peer_from_chat(c) {
                    chat_map.insert(rp.channel_id, rp);
                }
            }
            let mut user_map: HashMap<i64, &tl::types::User> = HashMap::with_capacity(users.len());
            for u in &users {
                if let tl::enums::User::User(usr) = u {
                    user_map.insert(usr.id, usr);
                }
            }

            for msg in &msgs {
                let Some((rp, ck)) = peer_info_for_message(msg, &chat_map) else {
                    // Skip 1-on-1 PeerUser DMs
                    continue;
                };
                let label = if !rp.username.is_empty() {
                    rp.username.clone()
                } else if !rp.title.is_empty() {
                    rp.title.clone()
                } else {
                    ck.clone()
                };
                let parsed = parse_mtproto_message(
                    &label,
                    &rp.username,
                    rp.channel_id,
                    msg,
                    allowed_providers,
                );
                if parsed.is_empty() {
                    continue;
                }
                let bucket = by_channel
                    .entry(ck.clone())
                    .or_insert_with(|| TgGlobalSearchHit {
                        channel_key: ck,
                        channel_label: label,
                        items: Vec::new(),
                    });
                for it in parsed {
                    if seen_items.insert(it.external_id.clone()) {
                        bucket.items.push(it);
                    }
                }
            }

            if (msgs.len() as i32) < per_page {
                break;
            }
            let Some(last_msg) = msgs.last() else {
                break;
            };
            let next_input_peer =
                if let Some((last_peer, _)) = peer_info_for_message(last_msg, &chat_map) {
                    last_peer.input_peer
                } else if let tl::enums::Peer::User(pu) = &last_msg.peer_id {
                    match user_map.get(&pu.user_id) {
                        Some(usr) => tl::enums::InputPeer::User(tl::types::InputPeerUser {
                            user_id: usr.id,
                            access_hash: usr.access_hash.unwrap_or(0),
                        }),
                        None => break,
                    }
                } else {
                    break;
                };
            if matches!(next_input_peer, tl::enums::InputPeer::Empty) {
                break;
            }
            offset_rate = if next_rate > 0 {
                next_rate
            } else {
                last_msg.date
            };
            offset_id = last_msg.id;
            offset_peer = next_input_peer;
        }

        Ok(by_channel
            .into_values()
            .filter(|h| !h.items.is_empty())
            .collect())
    }
}

async fn cache_resolved_peer_in_session(session: &SerializableMemorySession, rp: &ResolvedTgPeer) {
    if rp.channel_id <= 0 {
        return;
    }
    if rp.is_channel {
        let _ = session
            .cache_peer(PeerInfo::Channel {
                id: rp.channel_id,
                auth: (rp.access_hash != 0).then(|| PeerAuth::from_hash(rp.access_hash)),
                kind: Some(ChannelKind::Broadcast),
            })
            .await;
        if rp.pts > 0 {
            let _ = session
                .set_update_state(UpdateState::Channel {
                    id: rp.channel_id,
                    pts: rp.pts,
                })
                .await;
        }
    } else {
        let _ = session
            .cache_peer(PeerInfo::Chat { id: rp.channel_id })
            .await;
    }
}

async fn fetch_dialogs_page_with_fallback(
    client: &Client,
    folder_id: i32,
    offset_date: i32,
    offset_id: i32,
    offset_peer: &tl::enums::InputPeer,
    limit: i32,
    allow_exclude_pinned_fallback: bool,
) -> std::result::Result<(tl::enums::messages::Dialogs, i32), InvocationError> {
    let lim = if limit <= 0 {
        JOINED_CHANNELS_DEFAULT_LIMIT
    } else {
        limit
    };
    let call = |req_limit: i32, exclude_pinned: bool| {
        let req = tl::functions::messages::GetDialogs {
            exclude_pinned,
            folder_id: Some(folder_id),
            offset_date,
            offset_id,
            offset_peer: offset_peer.clone(),
            limit: req_limit,
            hash: 0,
        };
        async move { client.invoke(&req).await }
    };

    let mut err = match call(lim, false).await {
        Ok(res) => return Ok((res, lim)),
        Err(e) => e,
    };
    if !is_mtproto_server_5xx(&err) {
        return Err(err);
    }

    if lim > JOINED_CHANNELS_FALLBACK_LIMIT {
        warn!(
            folder_id,
            limit = lim,
            error = %err,
            "messages.getDialogs 5xx; degrading limit to 20"
        );
        match call(JOINED_CHANNELS_FALLBACK_LIMIT, false).await {
            Ok(res2) => return Ok((res2, JOINED_CHANNELS_FALLBACK_LIMIT)),
            Err(e2) => {
                err = e2;
                if !is_mtproto_server_5xx(&err) {
                    return Err(err);
                }
            }
        }
    }

    if allow_exclude_pinned_fallback {
        warn!(
            folder_id,
            error = %err,
            "messages.getDialogs still 5xx; retrying with exclude_pinned=true limit=20"
        );
        match call(JOINED_CHANNELS_FALLBACK_LIMIT, true).await {
            Ok(res3) => return Ok((res3, JOINED_CHANNELS_FALLBACK_LIMIT)),
            Err(e3) => err = e3,
        }
    }

    Err(err)
}

fn dialog_peer_key(peer: &tl::enums::Peer) -> String {
    match peer {
        tl::enums::Peer::Channel(c) => format!("ch:{}", c.channel_id),
        tl::enums::Peer::Chat(c) => format!("chat:{}", c.chat_id),
        tl::enums::Peer::User(u) => format!("user:{}", u.user_id),
    }
}

fn extract_msg_peer_date(msg: &tl::enums::Message) -> Option<(String, i32, i32)> {
    match msg {
        tl::enums::Message::Message(m) => Some((dialog_peer_key(&m.peer_id), m.id, m.date)),
        tl::enums::Message::Service(m) => Some((dialog_peer_key(&m.peer_id), m.id, m.date)),
        tl::enums::Message::Empty(_) => None,
    }
}

fn input_peer_for_dialog(
    peer: &tl::enums::Peer,
    chat_map: &HashMap<i64, &tl::enums::Chat>,
    user_map: &HashMap<i64, &tl::types::User>,
) -> Option<tl::enums::InputPeer> {
    match peer {
        tl::enums::Peer::Channel(c) => {
            if let Some(tl::enums::Chat::Channel(ch)) = chat_map.get(&c.channel_id) {
                Some(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: ch.id,
                    access_hash: ch.access_hash.unwrap_or(0),
                }))
            } else {
                None
            }
        }
        tl::enums::Peer::Chat(c) => Some(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: c.chat_id,
        })),
        tl::enums::Peer::User(u) => user_map.get(&u.user_id).map(|usr| {
            tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id: usr.id,
                access_hash: usr.access_hash.unwrap_or(0),
            })
        }),
    }
}

async fn fetch_joined_channels(
    client: &Client,
    session: &SerializableMemorySession,
) -> Result<(Vec<JoinedTgChannel>, HashMap<i64, ResolvedTgPeer>)> {
    let mut by_id: HashMap<i64, ResolvedTgPeer> = HashMap::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out: Vec<JoinedTgChannel> = Vec::new();

    for folder_id in [0_i32, 1_i32] {
        let mut offset_date: i32 = 0;
        let mut offset_id: i32 = 0;
        let mut offset_peer = tl::enums::InputPeer::Empty;
        let mut prev_cursor_key = String::new();
        let mut page_limit = JOINED_CHANNELS_DEFAULT_LIMIT;
        let mut fetched_in_folder: usize = 0;

        for page in 0..JOINED_CHANNELS_MAX_PAGES {
            let (res, used_limit) = match fetch_dialogs_page_with_fallback(
                client,
                folder_id,
                offset_date,
                offset_id,
                &offset_peer,
                page_limit,
                page == 0,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    if folder_id > 0 || !out.is_empty() {
                        warn!(folder_id, page, collected = out.len(), error = %e, "partial stop fetching joined channels");
                        break;
                    }
                    let msg = if is_mtproto_server_5xx(&e) {
                        format!(
                            "拉取已加入频道失败（Telegram 服务端 500 瞬时故障，已自动重试并降级分页仍未恢复，请稍后重试）: {e}"
                        )
                    } else {
                        format!("拉取已加入频道失败: {e}")
                    };
                    return Err(HexError::upstream(msg));
                }
            };
            if used_limit < page_limit {
                page_limit = used_limit;
            }

            let (dialogs, chats, users, messages, is_full, total_count) = match res {
                tl::enums::messages::Dialogs::Dialogs(d) => {
                    (d.dialogs, d.chats, d.users, d.messages, true, 0usize)
                }
                tl::enums::messages::Dialogs::Slice(d) => (
                    d.dialogs,
                    d.chats,
                    d.users,
                    d.messages,
                    false,
                    d.count.max(0) as usize,
                ),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
            if dialogs.is_empty() {
                break;
            }
            fetched_in_folder += dialogs.len();

            let mut chat_map: HashMap<i64, &tl::enums::Chat> = HashMap::with_capacity(chats.len());
            for c in &chats {
                match c {
                    tl::enums::Chat::Channel(ch) => {
                        chat_map.insert(ch.id, c);
                    }
                    tl::enums::Chat::Chat(cg) => {
                        chat_map.insert(cg.id, c);
                    }
                    _ => {}
                }
            }
            let mut user_map: HashMap<i64, &tl::types::User> = HashMap::with_capacity(users.len());
            for u in &users {
                if let tl::enums::User::User(usr) = u {
                    user_map.insert(usr.id, usr);
                }
            }

            let mut msg_date_by_peer: HashMap<String, i32> = HashMap::with_capacity(messages.len());
            let mut msg_date_by_id: HashMap<i32, i32> = HashMap::with_capacity(messages.len());
            for mc in &messages {
                if let Some((pk, mid, dt)) = extract_msg_peer_date(mc)
                    && dt > 0
                {
                    if !pk.is_empty() {
                        msg_date_by_peer.insert(format!("{pk}:{mid}"), dt);
                    }
                    msg_date_by_id.entry(mid).or_insert(dt);
                }
            }

            for dc in &dialogs {
                let tl::enums::Dialog::Dialog(d) = dc else {
                    continue;
                };
                match &d.peer {
                    tl::enums::Peer::Channel(pc) => {
                        let Some(tl::enums::Chat::Channel(ch)) = chat_map.get(&pc.channel_id)
                        else {
                            continue;
                        };
                        if ch.left || !seen.insert(ch.id) {
                            continue;
                        }
                        let access_hash = ch.access_hash.unwrap_or(0);
                        let username = ch.username.clone().unwrap_or_default();
                        let rp = ResolvedTgPeer {
                            input_peer: tl::enums::InputPeer::Channel(
                                tl::types::InputPeerChannel {
                                    channel_id: ch.id,
                                    access_hash,
                                },
                            ),
                            channel_id: ch.id,
                            access_hash,
                            is_channel: true,
                            pts: d.pts.unwrap_or(0),
                            username: username.clone(),
                            title: ch.title.clone(),
                        };
                        cache_resolved_peer_in_session(session, &rp).await;
                        by_id.insert(ch.id, rp);

                        let id_str = format!("-100{}", ch.id);
                        let target = if username.is_empty() {
                            id_str.clone()
                        } else {
                            username.clone()
                        };
                        out.push(JoinedTgChannel {
                            id: id_str,
                            title: ch.title.clone(),
                            private: username.is_empty(),
                            username,
                            target,
                            broadcast: ch.broadcast,
                        });
                    }
                    tl::enums::Peer::Chat(pc) => {
                        let Some(tl::enums::Chat::Chat(cg)) = chat_map.get(&pc.chat_id) else {
                            continue;
                        };
                        if cg.left || cg.deactivated || !seen.insert(cg.id) {
                            continue;
                        }
                        let rp = ResolvedTgPeer {
                            input_peer: tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
                                chat_id: cg.id,
                            }),
                            channel_id: cg.id,
                            access_hash: 0,
                            is_channel: false,
                            pts: 0,
                            username: String::new(),
                            title: cg.title.clone(),
                        };
                        cache_resolved_peer_in_session(session, &rp).await;
                        by_id.insert(cg.id, rp);

                        let id_str = format!("-{}", cg.id);
                        out.push(JoinedTgChannel {
                            id: id_str.clone(),
                            title: cg.title.clone(),
                            username: String::new(),
                            target: id_str,
                            private: true,
                            broadcast: false,
                        });
                    }
                    tl::enums::Peer::User(_) => {}
                }
            }

            if is_full
                || dialogs.len() < used_limit as usize
                || (total_count > 0 && fetched_in_folder >= total_count)
            {
                break;
            }

            // Walk backwards to find the last non-pinned dialog with a valid pagination cursor
            let mut next_cursor = None;
            for dc in dialogs.iter().rev() {
                let tl::enums::Dialog::Dialog(d) = dc else {
                    continue;
                };
                if d.pinned {
                    continue;
                }
                let Some(ip) = input_peer_for_dialog(&d.peer, &chat_map, &user_map) else {
                    continue;
                };
                let pk = dialog_peer_key(&d.peer);
                let dt = msg_date_by_peer
                    .get(&format!("{pk}:{}", d.top_message))
                    .copied()
                    .or_else(|| msg_date_by_id.get(&d.top_message).copied())
                    .unwrap_or(0);
                if dt <= 0 {
                    continue;
                }
                next_cursor = Some((ip, pk, d.top_message, dt));
                break;
            }
            let Some((next_peer, next_pk, next_id, next_date)) = next_cursor else {
                break;
            };
            let cursor_key = format!("{next_pk}:{next_id}:{next_date}");
            if cursor_key == prev_cursor_key {
                break;
            }
            prev_cursor_key = cursor_key;
            offset_peer = next_peer;
            offset_id = next_id;
            offset_date = next_date;
        }
    }

    Ok((out, by_id))
}

fn find_peer_from_chats(
    chats: &[tl::enums::Chat],
    target_peer: Option<&tl::enums::Peer>,
) -> Option<ResolvedTgPeer> {
    let (want_channel_id, want_chat_id) = match target_peer {
        Some(tl::enums::Peer::Channel(c)) => (c.channel_id, 0),
        Some(tl::enums::Peer::Chat(c)) => (0, c.chat_id),
        _ => (0, 0),
    };
    for c in chats {
        match c {
            tl::enums::Chat::Channel(ch) if want_channel_id == 0 || ch.id == want_channel_id => {
                return peer_from_chat(c);
            }
            tl::enums::Chat::Chat(cg) if want_chat_id == 0 || cg.id == want_chat_id => {
                return peer_from_chat(c);
            }
            _ => {}
        }
    }
    None
}

fn peer_from_chat(chat: &tl::enums::Chat) -> Option<ResolvedTgPeer> {
    match chat {
        tl::enums::Chat::Channel(ch) => {
            let access_hash = ch.access_hash.unwrap_or(0);
            Some(ResolvedTgPeer {
                input_peer: tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: ch.id,
                    access_hash,
                }),
                channel_id: ch.id,
                access_hash,
                is_channel: true,
                pts: 0,
                username: ch.username.clone().unwrap_or_default(),
                title: ch.title.clone(),
            })
        }
        tl::enums::Chat::Chat(cg) => Some(ResolvedTgPeer {
            input_peer: tl::enums::InputPeer::Chat(tl::types::InputPeerChat { chat_id: cg.id }),
            channel_id: cg.id,
            access_hash: 0,
            is_channel: false,
            pts: 0,
            username: String::new(),
            title: cg.title.clone(),
        }),
        _ => None,
    }
}

fn peer_from_updates(upd: &tl::enums::Updates) -> Option<ResolvedTgPeer> {
    match upd {
        tl::enums::Updates::Updates(u) => find_peer_from_chats(&u.chats, None),
        tl::enums::Updates::Combined(u) => find_peer_from_chats(&u.chats, None),
        _ => None,
    }
}

fn extract_tl_messages_and_chats(
    mc: tl::enums::messages::Messages,
) -> (Vec<tl::types::Message>, Vec<tl::enums::Chat>, i32) {
    let (msgs, chats, _users, next_rate) = extract_tl_messages_chats_users(mc);
    (msgs, chats, next_rate)
}

fn extract_tl_messages_chats_users(
    mc: tl::enums::messages::Messages,
) -> (
    Vec<tl::types::Message>,
    Vec<tl::enums::Chat>,
    Vec<tl::enums::User>,
    i32,
) {
    let (raw_msgs, chats, users, next_rate) = match mc {
        tl::enums::messages::Messages::Messages(m) => (m.messages, m.chats, m.users, 0),
        tl::enums::messages::Messages::Slice(m) => {
            (m.messages, m.chats, m.users, m.next_rate.unwrap_or(0))
        }
        tl::enums::messages::Messages::ChannelMessages(m) => (m.messages, m.chats, m.users, 0),
        tl::enums::messages::Messages::NotModified(_) => {
            return (Vec::new(), Vec::new(), Vec::new(), 0);
        }
    };
    let msgs = raw_msgs
        .into_iter()
        .filter_map(|m| match m {
            tl::enums::Message::Message(msg) => Some(msg),
            _ => None,
        })
        .collect();
    (msgs, chats, users, next_rate)
}

fn min_max_msg_id(msgs: &[tl::types::Message]) -> (i64, i64) {
    let mut min_id: i64 = 0;
    let mut max_id: i64 = 0;
    for m in msgs {
        let id = i64::from(m.id);
        if id <= 0 {
            continue;
        }
        if min_id == 0 || id < min_id {
            min_id = id;
        }
        if id > max_id {
            max_id = id;
        }
    }
    (min_id, max_id)
}

fn peer_info_for_message(
    msg: &tl::types::Message,
    chat_map: &HashMap<i64, ResolvedTgPeer>,
) -> Option<(ResolvedTgPeer, String)> {
    match &msg.peer_id {
        tl::enums::Peer::Channel(pc) => {
            if let Some(rp) = chat_map.get(&pc.channel_id) {
                let ck = if !rp.username.is_empty() {
                    format!("public:{}", rp.username.to_ascii_lowercase())
                } else {
                    format!("id:{}", pc.channel_id)
                };
                Some((rp.clone(), ck))
            } else {
                Some((
                    ResolvedTgPeer {
                        input_peer: tl::enums::InputPeer::Empty,
                        channel_id: pc.channel_id,
                        access_hash: 0,
                        is_channel: true,
                        pts: 0,
                        username: String::new(),
                        title: String::new(),
                    },
                    format!("id:{}", pc.channel_id),
                ))
            }
        }
        tl::enums::Peer::Chat(pc) => {
            let rp = chat_map
                .get(&pc.chat_id)
                .cloned()
                .unwrap_or(ResolvedTgPeer {
                    input_peer: tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
                        chat_id: pc.chat_id,
                    }),
                    channel_id: pc.chat_id,
                    access_hash: 0,
                    is_channel: false,
                    pts: 0,
                    username: String::new(),
                    title: String::new(),
                });
            Some((rp, format!("id:{}", pc.chat_id)))
        }
        tl::enums::Peer::User(_) => None, // Ignore 1-on-1 DMs
    }
}

// =============================================================================
// 7. Pure 4-Source MTProto Message Parser
// =============================================================================

/// Parse a single MTProto `tl::types::Message` into `SourceItem`s.
/// - Skips 1-on-1 `Peer::User` direct messages.
/// - Extracts URLs from all 4 sources (deduplicated):
///   1. `MessageEntity::TextUrl`
///   2. `ReplyMarkup::ReplyInlineMarkup` (`InlineButtonType::Url` / `UrlAuth`)
///   3. `MessageMedia::WebPage` (`WebPage::WebPage.url`)
///   4. Plain text regex (`http(s)://`, `magnet:?`, `ed2k://|file|...`)
pub fn parse_mtproto_message(
    channel_label: &str,
    username: &str,
    channel_id: i64,
    msg: &tl::types::Message,
    allowed_providers: &HashSet<String>,
) -> Vec<SourceItem> {
    // Skip 1-on-1 private user DMs; process only channels and group chats.
    if matches!(msg.peer_id, tl::enums::Peer::User(_)) {
        return Vec::new();
    }

    let plain_text = msg.message.trim();
    let mut url_set = HashSet::new();
    let mut raw_urls = Vec::new();
    let mut add_url = |raw: &str| {
        let cleaned = raw
            .trim()
            .trim_end_matches(['.', ',', ';', ')', '>', ']', '】', '）'])
            .to_owned();
        if !cleaned.is_empty() && url_set.insert(cleaned.clone()) {
            raw_urls.push(cleaned);
        }
    };

    // Source 1: TextUrl entities (markdown/hyperlinks)
    if let Some(ref entities) = msg.entities {
        for ent in entities {
            if let tl::enums::MessageEntity::TextUrl(tu) = ent
                && !tu.url.trim().is_empty()
            {
                add_url(&tu.url);
            }
        }
    }

    // Source 2: Inline keyboard button URLs (`ReplyInlineMarkup`)
    if let Some(tl::enums::ReplyMarkup::ReplyInlineMarkup(markup)) = &msg.reply_markup {
        for row in &markup.rows {
            let tl::enums::KeyboardInlineButtonRow::Row(r) = row;
            for btn in &r.buttons {
                let tl::enums::KeyboardInlineButton::Button(b) = btn;
                match &b.r#type {
                    tl::enums::InlineButtonType::Url(u) if !u.url.trim().is_empty() => {
                        add_url(&u.url);
                    }
                    tl::enums::InlineButtonType::UrlAuth(u) if !u.url.trim().is_empty() => {
                        add_url(&u.url);
                    }
                    _ => {}
                }
            }
        }
    }

    // Source 3: WebPage preview media URL
    if let Some(tl::enums::MessageMedia::WebPage(wp_media)) = &msg.media
        && let tl::enums::WebPage::Page(wp) = &wp_media.webpage
        && !wp.url.trim().is_empty()
    {
        add_url(&wp.url);
    }

    // Source 4: Plain text URLs / magnets / ed2k
    for u in find_plain_urls(plain_text) {
        add_url(&u);
    }

    if raw_urls.is_empty() {
        return Vec::new();
    }

    let (title, sub) = extract_title_and_subtitle(plain_text);
    if title.is_empty() {
        return Vec::new();
    }

    let (imdb_id, douban_id, tmdb_id) = extract_media_ids_from_text(plain_text);
    let post_id = format!("{channel_label}/{}", msg.id);
    let detail_url = if !username.trim().is_empty() && msg.id > 0 {
        format!("https://t.me/{}/{}", username.trim(), msg.id)
    } else if channel_id > 0 && msg.id > 0 {
        format!("https://t.me/c/{}/{}", channel_id, msg.id)
    } else {
        String::new()
    };
    let subtitle = if sub.is_empty() {
        format!("tg:@{channel_label}")
    } else {
        format!("{sub} · tg:@{channel_label}")
    };

    let mut out = Vec::new();
    for u in raw_urls {
        let (provider, source_kind) = classify_tg_link(&u);
        if provider.is_empty() {
            continue;
        }
        if !allowed_providers.is_empty()
            && !allowed_providers.contains(&normalize_provider(provider))
        {
            continue;
        }
        let receive_code = if provider == "magnet" || provider == "ed2k" {
            String::new()
        } else {
            extract_proximity_receive_code(&u, plain_text)
        };
        let ext_id = tg_hash_key(channel_label, &post_id, provider, &u);
        let ed2k = if u.to_ascii_lowercase().starts_with("ed2k://") {
            u.clone()
        } else {
            String::new()
        };
        let info_hash = extract_magnet_info_hash(&u).unwrap_or_default();

        out.push(SourceItem {
            external_id: ext_id,
            source_kind: source_kind.into(),
            provider: provider.into(),
            title: title.clone(),
            subtitle: subtitle.clone(),
            detail_url: detail_url.clone(),
            download_url: u,
            receive_code,
            ed2k,
            info_hash,
            imdb_id: imdb_id.clone(),
            douban_id: douban_id.clone(),
            tmdb_id,
            published_at: i64::from(msg.date),
            ..Default::default()
        });
    }
    out
}

/// Parse a slice of MTProto `tl::types::Message` items into `SourceItem`s.
pub fn parse_mtproto_messages(
    channel_label: &str,
    username: &str,
    channel_id: i64,
    msgs: &[tl::types::Message],
    allowed_providers: &HashSet<String>,
) -> Vec<SourceItem> {
    let mut out = Vec::new();
    for msg in msgs {
        out.extend(parse_mtproto_message(
            channel_label,
            username,
            channel_id,
            msg,
            allowed_providers,
        ));
    }
    out
}

fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_mtsender::RpcError;

    #[test]
    fn parses_public_invite_and_numeric_channel_targets_and_dedupes() {
        let raw = "
            @Lsp115, https://t.me/s/Lsp115, lsp115/999;
            https://t.me/+AbCdEf123, +AbCdEf123, https://t.me/joinchat/XyZ987；
            -1001234567890，id:1234567890, https://t.me/c/1234567890/55, 987654321
        ";
        let targets = parse_channel_targets(raw);
        assert_eq!(targets.len(), 5);

        assert_eq!(targets[0].kind, TgChannelKind::Public);
        assert_eq!(targets[0].username, "Lsp115");
        assert_eq!(targets[0].canon_key, "public:lsp115");
        assert!(!targets[0].requires_login());

        assert_eq!(targets[1].kind, TgChannelKind::Invite);
        assert_eq!(targets[1].invite_hash, "AbCdEf123");
        assert_eq!(targets[1].display, "+AbCdEf123");
        assert_eq!(targets[1].canon_key, "invite:AbCdEf123");
        assert!(targets[1].requires_login());

        assert_eq!(targets[2].kind, TgChannelKind::Invite);
        assert_eq!(targets[2].invite_hash, "XyZ987");
        assert_eq!(targets[2].canon_key, "invite:XyZ987");

        assert_eq!(targets[3].kind, TgChannelKind::NumericId);
        assert_eq!(targets[3].channel_id, 1234567890);
        assert_eq!(targets[3].display, "-1001234567890");
        assert_eq!(targets[3].canon_key, "id:1234567890");
        assert!(targets[3].requires_login());

        assert_eq!(targets[4].kind, TgChannelKind::NumericId);
        assert_eq!(targets[4].channel_id, 987654321);
        assert_eq!(targets[4].display, "-100987654321");
        assert_eq!(targets[4].canon_key, "id:987654321");
    }

    #[test]
    fn validates_and_normalizes_proxy_urls() {
        let direct = normalize_tg_proxy_url("direct").unwrap();
        assert!(direct.direct_only);
        assert_eq!(direct.source, "direct");

        let off = normalize_tg_proxy_url("OFF").unwrap();
        assert!(off.direct_only);

        let http = normalize_tg_proxy_url("http://127.0.0.1:7890").unwrap();
        assert!(!http.direct_only);
        assert_eq!(http.scheme, "http");
        assert_eq!(http.url.as_deref(), Some("http://127.0.0.1:7890"));

        let s5h = normalize_tg_proxy_url("socks5h://user:pass@127.0.0.1:7891").unwrap();
        assert_eq!(s5h.scheme, "socks5h");

        assert!(normalize_tg_proxy_url("127.0.0.1:7890").is_err());
        assert!(normalize_tg_proxy_url("ftp://127.0.0.1:21").is_err());
    }

    #[tokio::test]
    async fn serializable_memory_session_roundtrips_json_tg1_std_url_and_legacy_gotd() {
        let sess = SerializableMemorySession::new();
        sess.set_home_dc_id(5).await.unwrap();
        let mut dc5 = sess.dc_option(5).unwrap().unwrap();
        dc5.auth_key = Some([0xAB; 256]);
        sess.set_dc_option(&dc5).await.unwrap();
        sess.cache_peer(PeerInfo::User {
            id: 4242,
            auth: Some(PeerAuth::from_hash(999)),
            bot: Some(false),
            is_self: Some(true),
        })
        .await
        .unwrap();
        sess.set_update_state(UpdateState::Channel { id: 777, pts: 12 })
            .await
            .unwrap();

        // Standard Base64 round-trip
        let token_std = sess.export_token().unwrap();
        let restored = SerializableMemorySession::from_token(&token_std).unwrap();
        assert_eq!(restored.home_dc_id().unwrap(), 5);
        assert_eq!(
            restored.dc_option(5).unwrap().unwrap().auth_key,
            Some([0xAB; 256])
        );
        // Verify PeerId::self_user() resolves the self user!
        assert!(restored.peer(PeerId::self_user()).await.unwrap().is_some());
        assert_eq!(restored.updates_state().await.unwrap().channels.len(), 1);

        // tg1: prefix + URL-safe no-pad Base64 + raw JSON round-trip
        let raw_json_bytes = B64_STD.decode(&token_std).unwrap();
        let raw_json_str = String::from_utf8(raw_json_bytes.clone()).unwrap();
        let from_raw = decode_session_token(&raw_json_str).unwrap();
        assert_eq!(from_raw.home_dc, 5);

        let url_tok = format!("tg1:{}", B64_URL_NO_PAD.encode(&raw_json_bytes));
        let from_url = decode_session_token(&url_tok).unwrap();
        assert_eq!(from_url.home_dc, 5);

        // Legacy Go gotd/td session migration
        let gotd_key = B64_STD.encode([0xCD; 256]);
        let gotd_json = serde_json::json!({
            "Version": 1,
            "Data": {
                "DC": 4,
                "Addr": "149.154.167.92:443",
                "AuthKey": gotd_key,
            }
        })
        .to_string();
        let migrated = decode_session_token(&B64_STD.encode(gotd_json.as_bytes())).unwrap();
        assert_eq!(migrated.home_dc, 4);
        assert_eq!(
            migrated.dc_options.get(&4).unwrap().auth_key,
            Some([0xCD; 256])
        );
    }

    #[test]
    fn rpc_retry_policy_retries_only_5xx_and_short_flood_wait() {
        let e500 = InvocationError::Rpc(RpcError {
            code: 500,
            name: "INTERNAL".into(),
            value: None,
            caused_by: None,
        });
        assert_eq!(
            retry_delay_for_invocation_error(&e500, 1),
            Some(Duration::from_millis(600))
        );
        assert_eq!(
            retry_delay_for_invocation_error(&e500, 2),
            Some(Duration::from_millis(1200))
        );
        assert_eq!(
            retry_delay_for_invocation_error(&e500, 3),
            Some(Duration::from_millis(2400))
        );
        assert_eq!(retry_delay_for_invocation_error(&e500, 4), None);

        let flood_short = InvocationError::Rpc(RpcError {
            code: 420,
            name: "FLOOD_WAIT".into(),
            value: Some(3),
            caused_by: None,
        });
        assert_eq!(
            retry_delay_for_invocation_error(&flood_short, 1),
            Some(Duration::from_secs(3))
        );

        let flood_long = InvocationError::Rpc(RpcError {
            code: 420,
            name: "FLOOD_WAIT".into(),
            value: Some(30),
            caused_by: None,
        });
        assert_eq!(retry_delay_for_invocation_error(&flood_long, 1), None);

        let e401 = InvocationError::Rpc(RpcError {
            code: 401,
            name: "AUTH_KEY_UNREGISTERED".into(),
            value: None,
            caused_by: None,
        });
        assert_eq!(retry_delay_for_invocation_error(&e401, 1), None);
    }

    fn make_blank_tl_message(peer_id: tl::enums::Peer, id: i32, text: &str) -> tl::types::Message {
        tl::types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: true,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id,
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 1_740_500_000,
            message: text.into(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }
    }

    #[test]
    fn parses_mtproto_messages_from_all_four_url_sources_and_skips_user_dms() {
        let mut msg = make_blank_tl_message(
            tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 998877 }),
            1234,
            "片名：沙丘2 (2024) 4K HDR\nTMDB: 693134 tt15239678\n明文链接：https://115cdn.com/s/sw3plain 提取码: ab12\n解压密码: 9999",
        );
        // 1. TextUrl entity
        msg.entities = Some(vec![tl::enums::MessageEntity::TextUrl(
            tl::types::MessageEntityTextUrl {
                offset: 0,
                length: 4,
                url: "https://pan.quark.cn/s/quarkent".into(),
            },
        )]);
        // 2. ReplyInlineMarkup URL button
        msg.reply_markup = Some(tl::enums::ReplyMarkup::ReplyInlineMarkup(
            tl::types::ReplyInlineMarkup {
                force_reply: false,
                rows: vec![tl::enums::KeyboardInlineButtonRow::Row(
                    tl::types::KeyboardInlineButtonRow {
                        buttons: vec![tl::enums::KeyboardInlineButton::Button(
                            tl::types::KeyboardInlineButton {
                                style: None,
                                text: "阿里云盘".into(),
                                r#type: tl::enums::InlineButtonType::Url(
                                    tl::types::InlineButtonTypeUrl {
                                        url: "https://www.alipan.com/s/btnali123".into(),
                                    },
                                ),
                            },
                        )],
                    },
                )],
            },
        ));
        // 3. WebPage preview URL
        msg.media = Some(tl::enums::MessageMedia::WebPage(
            tl::types::MessageMediaWebPage {
                force_large_media: false,
                force_small_media: false,
                manual: false,
                safe: false,
                webpage: tl::enums::WebPage::Page(tl::types::WebPage {
                    has_large_media: false,
                    video_cover_photo: false,
                    id: 1,
                    url: "https://www.123865.com/s/wp123pan#z9x8".into(),
                    display_url: "123865.com".into(),
                    hash: 0,
                    r#type: None,
                    site_name: None,
                    title: None,
                    description: None,
                    photo: None,
                    embed_url: None,
                    embed_type: None,
                    embed_width: None,
                    embed_height: None,
                    duration: None,
                    author: None,
                    document: None,
                    cached_page: None,
                    attributes: None,
                }),
            },
        ));

        let dm = make_blank_tl_message(
            tl::enums::Peer::User(tl::types::PeerUser { user_id: 555 }),
            99,
            "私聊测试\nhttps://115cdn.com/s/sw3dm",
        );

        let items = parse_mtproto_messages("privchan", "", 998877, &[msg, dm], &HashSet::new());
        assert_eq!(items.len(), 4);
        let providers: Vec<&str> = items.iter().map(|i| i.provider.as_str()).collect();
        assert_eq!(providers, vec!["quark", "aliyun", "123", "115"]);
        assert_eq!(items[0].detail_url, "https://t.me/c/998877/1234");
        assert_eq!(items[0].tmdb_id, 693134);
        assert_eq!(items[0].imdb_id, "tt15239678");
        assert_eq!(items[2].receive_code, "z9x8");
        assert_eq!(items[3].receive_code, "ab12");
    }

    #[tokio::test]
    async fn qr_auth_manager_handles_unknown_sessions_2fa_delivery_and_gc() {
        let mgr = TgQrAuthManager::new();

        // Unknown session returns expired (matching Go PollAuthFlow)
        let unk = mgr.poll_qr_login("nonexistent").unwrap();
        assert_eq!(unk.status, "expired");

        // Active scanned session awaiting 2FA
        let mut rx = mgr.insert_mock_session_for_test(
            "sid-2fa",
            "scanned",
            true,
            Instant::now() + Duration::from_secs(60),
        );
        let polled = mgr.poll_qr_login("sid-2fa").unwrap();
        assert_eq!(polled.status, "scanned");
        assert!(polled.result.need_password);

        let msg = mgr.submit_2fa("sid-2fa", "my-cloud-pwd").await.unwrap();
        assert!(msg.contains("已提交"));
        assert_eq!(rx.recv().await.as_deref(), Some("my-cloud-pwd"));

        // Expired session gets garbage collected
        let _rx2 = mgr.insert_mock_session_for_test(
            "sid-old",
            "pending",
            false,
            Instant::now() - Duration::from_secs(10),
        );
        mgr.cleanup_expired();
        assert_eq!(mgr.poll_qr_login("sid-old").unwrap().status, "expired");
    }

    #[tokio::test]
    async fn socks5_to_http_connect_bridge_tunnels_tcp_bytes() {
        // Mock echo target server
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = target_listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            sock.read_exact(&mut buf).await.unwrap();
            sock.write_all(&buf).await.unwrap();
        });

        // Mock HTTP CONNECT proxy verifying Proxy-Authorization
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).await.unwrap();
            let authority = req_line.split_whitespace().nth(1).unwrap().to_owned();
            let mut saw_auth = false;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line
                    .to_ascii_lowercase()
                    .starts_with("proxy-authorization: basic ")
                {
                    saw_auth = true;
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            assert!(saw_auth);
            let mut upstream = TcpStream::connect(authority).await.unwrap();
            let client_stream = reader.into_inner();
            client_stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(client_stream, &mut upstream).await;
        });

        let proxy = normalize_tg_proxy_url(&format!("http://u:p@{proxy_addr}")).unwrap();
        let bridge = MtprotoProxyHandle::start(&proxy).await.unwrap();
        let socks_url = Url::parse(bridge.socks5_url.as_ref().unwrap()).unwrap();
        let mut s = TcpStream::connect((socks_url.host_str().unwrap(), socks_url.port().unwrap()))
            .await
            .unwrap();

        // Perform SOCKS5 handshake + IPv4 CONNECT to target_addr
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut resp = [0u8; 2];
        s.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp, [0x05, 0x00]);

        let ip = match target_addr.ip() {
            IpAddr::V4(v4) => v4.octets(),
            IpAddr::V6(_) => unreachable!(),
        };
        let port = target_addr.port().to_be_bytes();
        s.write_all(&[
            0x05, 0x01, 0x00, 0x01, ip[0], ip[1], ip[2], ip[3], port[0], port[1],
        ])
        .await
        .unwrap();
        let mut reply = [0u8; 10];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 0x00);

        s.write_all(b"PING").await.unwrap();
        let mut echo = [0u8; 4];
        s.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"PING");
    }

    #[test]
    fn m25_parse_single_channel_target_is_utf8_safe_on_non_ascii() {
        let t = parse_single_channel_target("中文频道").unwrap();
        assert_eq!(t.username, "中文频道");
        assert_eq!(t.canon_key, "public:中文频道");

        let t2 = parse_single_channel_target("@资源分享").unwrap();
        assert_eq!(t2.username, "资源分享");

        let t3 = parse_single_channel_target("S/Lsp115").unwrap();
        assert_eq!(t3.canon_key, "public:lsp115");
    }
}
