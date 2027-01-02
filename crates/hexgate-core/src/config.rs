use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::crypto_util::sha256_hex;
use crate::error::{HexError, Result};
use crate::trusted_proxy::{
    IpPrefix, normalize_trusted_proxies, parse_trusted_proxy_prefixes, validate_trusted_proxies,
};

pub const MASKED_SECRET_SENTINEL: &str = "********";
pub const BULLET_SECRET_SENTINEL: &str = "••••••••";
pub const CLEAR_SECRET_SENTINEL: &str = "__CLEAR__";
pub const DEFAULT_TRANSFER_INBOX_DIR: &str = "/Lux收件箱";

pub const TRANSFER_FALLBACK_MAIN: &str = "fallback_main";
pub const TRANSFER_FALLBACK_STRICT_NO_MAIN: &str = "strict_no_main";

pub const UPLOAD_RAPID_COOLDOWN_IMMEDIATE: &str = "immediate";
pub const UPLOAD_RAPID_COOLDOWN_DEFERRED: &str = "deferred";
pub const UPLOAD_RAPID_COOLDOWN_RAPID_ONLY: &str = "rapid_only";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminConfig {
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexgateConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin: Option<AdminConfig>,
    #[serde(default)]
    pub cookies: CookiesConfig,
    #[serde(default)]
    pub open_platform: OpenPlatformConfig,
    #[serde(default)]
    pub system: SystemConfig,
    #[serde(default)]
    pub emby: EmbyConfig,
    #[serde(default)]
    pub lux: LuxIntegrationConfig,
    #[serde(default)]
    pub strm: StrmConfig,
    #[serde(default)]
    pub upload: UploadConfig,
    #[serde(default)]
    pub organizer: OrganizerConfig,
    #[serde(default = "default_movie_policy")]
    pub movie: CategoryPolicyConfig,
    #[serde(default = "default_tv_policy")]
    pub tv: CategoryPolicyConfig,
    #[serde(default)]
    pub subscription: SubscriptionConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub notification: GoNotificationConfig,
    #[serde(default)]
    pub emby_monitor: EmbyMonitorConfig,
    #[serde(default)]
    pub pt_cookie_sync: PtCookieSyncConfig,
    #[serde(default)]
    pub hexpool: HexPoolConfig,
    #[serde(default)]
    pub ip_location: IpLocationConfig,
    #[serde(default)]
    pub file_manager: FileManagerConfig,
    #[serde(default)]
    pub profile: ProfileConfig,
    #[serde(default)]
    pub server: ServerConfig,
    /// Preserve unknown YAML sections (e.g., legacy or future config sections) across saves.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for HexgateConfig {
    fn default() -> Self {
        Self {
            admin: None,
            cookies: CookiesConfig::default(),
            open_platform: OpenPlatformConfig::default(),
            system: SystemConfig::default(),
            emby: EmbyConfig::default(),
            lux: LuxIntegrationConfig::default(),
            strm: StrmConfig::default(),
            upload: UploadConfig::default(),
            organizer: OrganizerConfig::default(),
            movie: default_movie_policy(),
            tv: default_tv_policy(),
            subscription: SubscriptionConfig::default(),
            plugins: PluginsConfig::default(),
            notifications: NotificationsConfig::default(),
            notification: GoNotificationConfig::default(),
            emby_monitor: EmbyMonitorConfig::default(),
            pt_cookie_sync: PtCookieSyncConfig::default(),
            hexpool: HexPoolConfig::default(),
            ip_location: IpLocationConfig::default(),
            file_manager: FileManagerConfig::default(),
            profile: ProfileConfig::default(),
            server: ServerConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    /// Optional secondary 302 playback listener (e.g. `0.0.0.0:2083` for legacy Go STRM compatibility).
    #[serde(default)]
    pub playback_listen_addr: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    #[serde(default = "default_strm_dir")]
    pub strm_dir: String,
    #[serde(default = "default_media_dir")]
    pub media_dir: String,
    #[serde(default = "default_admin_username")]
    pub admin_username: String,
    #[serde(default = "default_admin_password")]
    pub admin_password: String,
    #[serde(default)]
    pub jwt_secret: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            playback_listen_addr: String::new(),
            data_dir: default_data_dir(),
            strm_dir: default_strm_dir(),
            media_dir: default_media_dir(),
            admin_username: default_admin_username(),
            admin_password: default_admin_password(),
            jwt_secret: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundEmbyUser {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundEmbyGroup {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookiesConfig {
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl: u64,
    #[serde(default = "default_sticky_ttl")]
    pub sticky_ttl: u64,
    #[serde(default = "default_qps")]
    pub qps: f64,
    #[serde(default = "default_download_qps")]
    pub download_qps: f64,
    #[serde(default = "default_true")]
    pub sign_in_enabled: bool,
    #[serde(default = "default_transfer_mode")]
    pub transfer_mode: String,
    #[serde(default = "default_transfer_fallback_policy")]
    pub transfer_fallback_policy: String,
    #[serde(default)]
    pub group_fallback_policies: BTreeMap<String, String>,
    #[serde(default)]
    pub direct_main_emby_users: Vec<BoundEmbyUser>,
    #[serde(default)]
    pub direct_main_emby_groups: Vec<BoundEmbyGroup>,
    #[serde(default = "default_instant_transfer_dir")]
    pub instant_transfer_dir: String,
    #[serde(default)]
    pub coplay_copy_enabled: bool,
    #[serde(default = "default_coplay_copy_dir")]
    pub coplay_copy_dir: String,
    #[serde(default = "default_sticky_ttl")]
    pub coplay_session_ttl: u64,
    #[serde(default)]
    pub daily_budget: u64,
    #[serde(default)]
    pub max_read_slots: usize,
    #[serde(default)]
    pub binding_generation_high_water: i64,
    #[serde(default)]
    pub guest_cleanup_enabled: bool,
    #[serde(default = "default_guest_cleanup_low")]
    pub guest_cleanup_low_pct: u32,
    #[serde(default = "default_guest_cleanup_high")]
    pub guest_cleanup_high_pct: u32,
    #[serde(default)]
    pub main_cookies: Vec<CookieAccount>,
    #[serde(default)]
    pub guest_cookies: Vec<CookieAccount>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for CookiesConfig {
    fn default() -> Self {
        Self {
            cache_ttl: default_cache_ttl(),
            sticky_ttl: default_sticky_ttl(),
            qps: default_qps(),
            download_qps: default_download_qps(),
            sign_in_enabled: true,
            transfer_mode: default_transfer_mode(),
            transfer_fallback_policy: default_transfer_fallback_policy(),
            group_fallback_policies: BTreeMap::new(),
            direct_main_emby_users: Vec::new(),
            direct_main_emby_groups: Vec::new(),
            instant_transfer_dir: default_instant_transfer_dir(),
            coplay_copy_enabled: false,
            coplay_copy_dir: default_coplay_copy_dir(),
            coplay_session_ttl: default_sticky_ttl(),
            daily_budget: 0,
            max_read_slots: 0,
            binding_generation_high_water: 0,
            guest_cleanup_enabled: false,
            guest_cleanup_low_pct: default_guest_cleanup_low(),
            guest_cleanup_high_pct: default_guest_cleanup_high(),
            main_cookies: Vec::new(),
            guest_cookies: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl CookiesConfig {
    pub fn effective_transfer_fallback_policy(&self) -> &'static str {
        normalize_transfer_fallback_policy(&self.transfer_fallback_policy)
    }
}

pub fn normalize_transfer_fallback_policy(raw: &str) -> &'static str {
    if raw
        .trim()
        .eq_ignore_ascii_case(TRANSFER_FALLBACK_STRICT_NO_MAIN)
    {
        TRANSFER_FALLBACK_STRICT_NO_MAIN
    } else {
        TRANSFER_FALLBACK_MAIN
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieAccount {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub daily_budget: u64,
    #[serde(default)]
    pub load_balance_enabled: bool,
    #[serde(default)]
    pub public_pool_scope: String,
    #[serde(default)]
    pub public_pool_groups: Vec<BoundEmbyGroup>,
    #[serde(default)]
    pub owner_emby_user_id: String,
    #[serde(default)]
    pub owner_emby_user_name: String,
    #[serde(default)]
    pub personal_transfer_enabled: bool,
    #[serde(default)]
    pub guest_cleanup_enabled: bool,
    #[serde(default = "default_guest_cleanup_low", alias = "guest_cleanup_low_pct")]
    pub guest_cleanup_low: u32,
    #[serde(
        default = "default_guest_cleanup_high",
        alias = "guest_cleanup_high_pct"
    )]
    pub guest_cleanup_high: u32,
    #[serde(default)]
    pub bound_emby_users: Vec<BoundEmbyUser>,
    #[serde(default)]
    pub bound_emby_groups: Vec<BoundEmbyGroup>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for CookieAccount {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            cookie: String::new(),
            daily_budget: 0,
            load_balance_enabled: false,
            public_pool_scope: String::new(),
            public_pool_groups: Vec::new(),
            owner_emby_user_id: String::new(),
            owner_emby_user_name: String::new(),
            personal_transfer_enabled: false,
            guest_cleanup_enabled: false,
            guest_cleanup_low: default_guest_cleanup_low(),
            guest_cleanup_high: default_guest_cleanup_high(),
            bound_emby_users: Vec::new(),
            bound_emby_groups: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl CookieAccount {
    /// Extract canonical UID-based quota key from cookie string (`UID=12345_A1_...`).
    pub fn quota_key(&self) -> String {
        if let Some(uid) = extract_cookie_field(&self.cookie, "UID")
            && let Some(user_id) = parse_user_id_from_uid(&uid)
        {
            return format!("uid:{user_id}");
        }
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            "_default".to_owned()
        } else {
            trimmed.to_owned()
        }
    }

    /// Extract the non-sensitive numeric 115 user ID from `UID=...` for frontend grouping.
    pub fn uid(&self) -> Option<i64> {
        extract_cookie_field(&self.cookie, "UID").and_then(|u| parse_user_id_from_uid(&u))
    }

    /// Extract the non-sensitive device/terminal code (`A1`, `R1`, etc.) from `UID=...`.
    pub fn sso_ent(&self) -> Option<String> {
        extract_cookie_field(&self.cookie, "UID").and_then(|u| parse_sso_ent_from_uid(&u))
    }

    /// Return a safe non-secret cookie preview containing only the `UID=<user_id>_<ssoent>`
    /// grouping hint (stripping `CID`, `SEID`, `KID` and timestamp).
    pub fn safe_uid_hint(&self) -> String {
        match (self.uid(), self.sso_ent()) {
            (Some(uid), Some(ent)) => format!("UID={uid}_{ent}_***"),
            (Some(uid), None) => format!("UID={uid}"),
            _ => String::new(),
        }
    }

    pub fn effective_public_pool_scope(&self) -> &'static str {
        if !self.load_balance_enabled {
            return "";
        }
        match self.public_pool_scope.trim().to_ascii_lowercase().as_str() {
            "groups" => "groups",
            "all" => "all",
            _ => {
                if !self.public_pool_group_ids().is_empty() {
                    "groups"
                } else {
                    "all"
                }
            }
        }
    }

    pub fn personal_transfer_user_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for u in &self.bound_emby_users {
            let id = u.id.trim();
            if !id.is_empty() && seen.insert(id.to_owned()) {
                out.push(id.to_owned());
            }
        }
        out
    }

    pub fn public_pool_group_ids(&self) -> Vec<String> {
        dedupe_group_ids(&self.public_pool_groups)
    }

    pub fn bound_emby_group_ids(&self) -> Vec<String> {
        dedupe_group_ids(&self.bound_emby_groups)
    }
}

fn dedupe_group_ids(groups: &[BoundEmbyGroup]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for g in groups {
        let id = g.id.trim();
        if !id.is_empty() && seen.insert(id.to_owned()) {
            out.push(id.to_owned());
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPlatformConfig {
    #[serde(default = "default_open_client_id")]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub accounts: Vec<OpenPlatformAccount>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for OpenPlatformConfig {
    fn default() -> Self {
        Self {
            client_id: default_open_client_id(),
            client_secret: String::new(),
            redirect_uri: String::new(),
            accounts: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPlatformAccount {
    #[serde(default)]
    pub name: String,
    #[serde(
        default,
        skip_serializing_if = "String::is_empty",
        deserialize_with = "deserialize_string_or_int"
    )]
    pub user_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_open_role")]
    pub role: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(default)]
    pub token_obtained_at: i64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for OpenPlatformAccount {
    fn default() -> Self {
        Self {
            name: String::new(),
            user_id: String::new(),
            enabled: true,
            role: default_open_role(),
            refresh_token: String::new(),
            access_token: String::new(),
            expires_in: 0,
            token_obtained_at: 0,
            extra: BTreeMap::new(),
        }
    }
}

impl OpenPlatformAccount {
    /// Return the persisted 115 user ID, falling back to legacy `extra["user_id"]`
    /// when the structured `user_id` field is empty.
    pub fn effective_user_id(&self) -> String {
        let direct = self.user_id.trim();
        if !direct.is_empty() {
            return direct.to_owned();
        }
        match self.extra.get("user_id") {
            Some(serde_yaml_ng::Value::String(s)) => s.trim().to_owned(),
            Some(serde_yaml_ng::Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    }
}

pub const DEFAULT_PLAYBACK_PORT: u16 = 2083;

/// Extract a valid TCP port (`1..=65535`) from strings like `"2083"`, `":2083"`,
/// `"0.0.0.0:2083"`, `"[::]:2083"`, or `"http://127.0.0.1:2083"`.
pub fn parse_port_from_addr(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none" | "disabled" | "false") {
        return None;
    }
    let (_, without_scheme) = strip_http_schemes(trimmed);
    let authority = without_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/');
    if authority.is_empty() {
        return None;
    }
    if let Ok(port) = authority.parse::<u16>() {
        return (port > 0).then_some(port);
    }
    if let Some((_, port_str)) = authority.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        return (port > 0).then_some(port);
    }
    None
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub public_host: String,
    #[serde(default)]
    pub playback_port: u16,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    #[serde(default)]
    pub webhook_api_key: String,
    #[serde(default)]
    pub shortcut_token: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl SystemConfig {
    /// Validate configured `trusted_proxies` entries (rejects `"*"` and illegal CIDRs; supports `"private"`).
    pub fn validate_trusted_proxies(&self) -> Result<()> {
        validate_trusted_proxies(&self.trusted_proxies)
    }

    /// Parse configured `trusted_proxies` into normalized CIDR prefixes plus any invalid tokens.
    pub fn parsed_trusted_proxies(&self) -> (Vec<IpPrefix>, Vec<String>) {
        parse_trusted_proxy_prefixes(&self.trusted_proxies)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyAdditionalServerConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub port: u16,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaSegmentsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub introdb_enabled: bool,
    #[serde(default = "default_introdb_base_url")]
    pub introdb_base_url: String,
    #[serde(default)]
    pub todb_enabled: bool,
    #[serde(
        default = "default_theintrodb_base_url",
        rename = "todb_base_url",
        alias = "theintrodb_base_url"
    )]
    pub theintrodb_base_url: String,
    #[serde(default)]
    pub todb_api_key: String,
    #[serde(default = "default_true")]
    pub merge_chapters: bool,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for MediaSegmentsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            introdb_enabled: true,
            introdb_base_url: default_introdb_base_url(),
            todb_enabled: false,
            theintrodb_base_url: default_theintrodb_base_url(),
            todb_api_key: String::new(),
            merge_chapters: true,
            use_proxy: false,
            extra: BTreeMap::new(),
        }
    }
}

impl MediaSegmentsConfig {
    pub fn effective_introdb_base_url(&self) -> &str {
        let base = self.introdb_base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            "https://api.introdb.app"
        } else {
            base
        }
    }

    pub fn effective_theintrodb_base_url(&self) -> &str {
        let base = self.theintrodb_base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            "https://api.theintrodb.org"
        } else {
            base
        }
    }

    pub fn is_todb_enabled(&self) -> bool {
        self.enabled && (self.todb_enabled || !self.todb_api_key.trim().is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbyConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_strm_dir")]
    pub hexgate_strm_path: String,
    #[serde(default = "default_strm_dir")]
    pub emby_strm_path: String,
    #[serde(default = "default_true")]
    pub playback_preheat_enabled: bool,
    #[serde(default = "default_true")]
    pub detail_preheat_enabled: bool,
    #[serde(
        default = "default_detail_preheat_debounce_ms",
        rename = "detail_preheat_delay_ms",
        alias = "detail_preheat_debounce_ms"
    )]
    pub detail_preheat_debounce_ms: u64,
    #[serde(default)]
    pub delete_sync_enabled: bool,
    #[serde(default)]
    pub delete_remote_115_enabled: bool,
    #[serde(default)]
    pub delayed_delete_enabled: bool,
    #[serde(default = "default_delayed_delete_hours")]
    pub delayed_delete_hours: u64,
    #[serde(default = "default_delayed_delete_days")]
    pub delayed_delete_days: u64,
    #[serde(default = "default_auto_delete_batch_limit_files")]
    pub auto_delete_batch_limit_files: usize,
    #[serde(default = "default_auto_delete_batch_limit_gb")]
    pub auto_delete_batch_limit_gb: u64,
    #[serde(default)]
    pub event_notify_enabled: bool,
    #[serde(default = "default_emby_event_notify_events")]
    pub event_notify_events: Vec<String>,
    #[serde(default)]
    pub additional_servers: Vec<EmbyAdditionalServerConfig>,
    #[serde(default)]
    pub media_segments: MediaSegmentsConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for EmbyConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            api_key: String::new(),
            hexgate_strm_path: default_strm_dir(),
            emby_strm_path: default_strm_dir(),
            playback_preheat_enabled: true,
            detail_preheat_enabled: true,
            detail_preheat_debounce_ms: default_detail_preheat_debounce_ms(),
            delete_sync_enabled: false,
            delete_remote_115_enabled: false,
            delayed_delete_enabled: false,
            delayed_delete_hours: default_delayed_delete_hours(),
            delayed_delete_days: default_delayed_delete_days(),
            auto_delete_batch_limit_files: default_auto_delete_batch_limit_files(),
            auto_delete_batch_limit_gb: default_auto_delete_batch_limit_gb(),
            event_notify_enabled: false,
            event_notify_events: default_emby_event_notify_events(),
            additional_servers: Vec::new(),
            media_segments: MediaSegmentsConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

impl EmbyConfig {
    pub fn effective_detail_preheat_debounce_ms(&self) -> u64 {
        if self.detail_preheat_debounce_ms == 0 {
            default_detail_preheat_debounce_ms()
        } else {
            self.detail_preheat_debounce_ms.clamp(100, 30_000)
        }
    }

    pub fn effective_delayed_delete_days(&self) -> u64 {
        if self.delayed_delete_days == 0 {
            default_delayed_delete_days()
        } else {
            self.delayed_delete_days
        }
    }

    pub fn effective_delayed_delete_hours(&self) -> u64 {
        if self.delayed_delete_hours == 0 {
            self.effective_delayed_delete_days() * 24
        } else {
            self.delayed_delete_hours
        }
    }

    pub fn effective_batch_limit_files(&self) -> usize {
        if self.auto_delete_batch_limit_files == 0 {
            default_auto_delete_batch_limit_files()
        } else {
            self.auto_delete_batch_limit_files
        }
    }

    pub fn effective_batch_limit_gb(&self) -> u64 {
        if self.auto_delete_batch_limit_gb == 0 {
            default_auto_delete_batch_limit_gb()
        } else {
            self.auto_delete_batch_limit_gb
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LuxIntegrationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_lux_url")]
    pub url: String,
    #[serde(default)]
    pub api_token: String,
    #[serde(default = "default_true")]
    pub trigger_incremental_scan: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for LuxIntegrationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: default_lux_url(),
            api_token: String::new(),
            trigger_incremental_scan: true,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrmLifeEventsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_life_events_poll_secs")]
    pub poll_interval_seconds: u64,
    #[serde(default = "default_life_events_error_backoff_secs")]
    pub error_backoff_seconds: u64,
    #[serde(default = "default_life_events_init_mode")]
    pub init_mode: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for StrmLifeEventsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval_seconds: default_life_events_poll_secs(),
            error_backoff_seconds: default_life_events_error_backoff_secs(),
            init_mode: default_life_events_init_mode(),
            extra: BTreeMap::new(),
        }
    }
}

impl StrmLifeEventsConfig {
    pub fn effective_poll_interval_secs(&self) -> u64 {
        let raw = if self.poll_interval_seconds == 0 {
            default_life_events_poll_secs()
        } else {
            self.poll_interval_seconds
        };
        raw.clamp(60, 86_400)
    }

    pub fn effective_error_backoff_secs(&self) -> u64 {
        let raw = if self.error_backoff_seconds == 0 {
            default_life_events_error_backoff_secs()
        } else {
            self.error_backoff_seconds
        };
        raw.clamp(10, 3_600)
    }

    pub fn effective_init_mode(&self) -> &'static str {
        match self.init_mode.trim().to_ascii_lowercase().as_str() {
            "latest" => "latest",
            _ => "latest",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrmConfig {
    #[serde(default = "default_strm_dir")]
    pub output_dir: String,
    #[serde(default = "default_strm_api_delay_ms")]
    pub api_delay_ms: u64,
    #[serde(default = "default_strm_exts")]
    pub strm_exts: Vec<String>,
    #[serde(default = "default_metadata_exts")]
    pub metadata_exts: Vec<String>,
    #[serde(default)]
    pub redirect_host: String,
    #[serde(default)]
    pub life_events: StrmLifeEventsConfig,
    #[serde(default)]
    pub tasks: Vec<StrmTaskConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for StrmConfig {
    fn default() -> Self {
        Self {
            output_dir: default_strm_dir(),
            api_delay_ms: default_strm_api_delay_ms(),
            strm_exts: default_strm_exts(),
            metadata_exts: default_metadata_exts(),
            redirect_host: String::new(),
            life_events: StrmLifeEventsConfig::default(),
            tasks: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl StrmConfig {
    /// Resolve the effective STRM output directory for `task`, dynamically inheriting
    /// `self.output_dir` (or `default_strm_dir()` if both are blank) whenever `task.output_dir`
    /// is empty (aligned with Go `internal/server/strm.go:258-261`).
    pub fn effective_output_dir(&self, task: &StrmTaskConfig) -> String {
        let task_dir = task.output_dir.trim();
        if !task_dir.is_empty() {
            return task_dir.to_owned();
        }
        let global_dir = self.output_dir.trim();
        if !global_dir.is_empty() {
            global_dir.to_owned()
        } else {
            default_strm_dir()
        }
    }

    /// Resolve the effective STRM redirect host for `task`, falling back to `system_host`
    /// with `task.effective_redirect_port()` (default `2083`) when `self.redirect_host` is empty.
    pub fn effective_redirect_host(&self, system_host: &str, task: &StrmTaskConfig) -> String {
        task.effective_redirect_host(&self.redirect_host, system_host)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrmTaskConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_strm_mode")]
    pub mode: String,
    #[serde(default = "default_strm_mode")]
    pub conflict_mode: String,
    #[serde(default)]
    pub output_dir: String,
    #[serde(default)]
    pub strip_prefix: usize,
    #[serde(default = "default_strm_format")]
    pub strm_format: String,
    #[serde(default, rename = "driver_name", alias = "storage_name")]
    pub storage_name: String,
    #[serde(default = "default_storage_type")]
    pub storage_type: String,
    #[serde(default)]
    pub download_metadata: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub clean_orphans: bool,
    #[serde(default)]
    pub schedule: bool,
    #[serde(default)]
    pub cron_expr: String,
    #[serde(default = "default_strm_media_type")]
    pub media_type: String,
    #[serde(default)]
    pub redirect_port: u16,
    #[serde(default)]
    pub hexpool_exclude: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for StrmTaskConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            mode: default_strm_mode(),
            conflict_mode: default_strm_mode(),
            output_dir: String::new(),
            strip_prefix: 0,
            strm_format: default_strm_format(),
            storage_name: String::new(),
            storage_type: default_storage_type(),
            download_metadata: false,
            enabled: true,
            clean_orphans: true,
            schedule: false,
            cron_expr: String::new(),
            media_type: default_strm_media_type(),
            redirect_port: 0,
            hexpool_exclude: false,
            extra: BTreeMap::new(),
        }
    }
}

impl StrmTaskConfig {
    pub fn is_skip_mode(&self) -> bool {
        !self.mode.trim().eq_ignore_ascii_case("overwrite")
            && !self.conflict_mode.trim().eq_ignore_ascii_case("overwrite")
    }

    pub fn effective_strm_format(&self) -> &'static str {
        if self.strm_format.trim().eq_ignore_ascii_case("path") {
            "path"
        } else {
            "pickcode"
        }
    }

    pub fn effective_redirect_port(&self) -> u16 {
        if self.redirect_port == 0 {
            default_strm_redirect_port()
        } else {
            self.redirect_port
        }
    }

    /// Resolve the effective redirect host URL for this STRM task.
    /// Uses `explicit_redirect_host` (e.g. `strm.redirect_host`) when non-empty, otherwise
    /// derives `http://<system_host>:<redirect_port>` matching Go's `RedirectHostForPort`.
    pub fn effective_redirect_host(
        &self,
        explicit_redirect_host: &str,
        system_host: &str,
    ) -> String {
        normalize_strm_redirect_host(
            explicit_redirect_host,
            system_host,
            self.effective_redirect_port(),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadConfig {
    #[serde(default = "default_upload_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_true")]
    pub rapid_first: bool,
    #[serde(default)]
    pub delete_after_upload: bool,
    #[serde(default)]
    pub tasks: Vec<UploadTaskConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            concurrency: default_upload_concurrency(),
            rapid_first: true,
            delete_after_upload: false,
            tasks: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadTaskConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "local_path", alias = "local_dir")]
    pub local_dir: String,
    #[serde(default, rename = "remote_path", alias = "remote_dir")]
    pub remote_dir: String,
    #[serde(default, rename = "driver_name", alias = "account_name")]
    pub account_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub watch: bool,
    #[serde(default)]
    pub delete_after_upload: bool,
    #[serde(default)]
    pub min_size_mb: u64,
    #[serde(default = "default_upload_conflict_mode")]
    pub conflict_mode: String,
    #[serde(default)]
    pub include_exts: Vec<String>,
    #[serde(default)]
    pub exclude_exts: Vec<String>,
    #[serde(default)]
    pub exclude_dirs: Vec<String>,
    #[serde(default)]
    pub rapid_upload: bool,
    #[serde(default)]
    pub rapid_cooldown_mode: String,
    #[serde(default)]
    pub rapid_cooldown_minutes: Vec<u32>,
    #[serde(default)]
    pub generate_strm: bool,
    #[serde(default = "default_strm_task_index")]
    pub strm_task_index: i64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for UploadTaskConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            local_dir: String::new(),
            remote_dir: String::new(),
            account_name: String::new(),
            enabled: true,
            watch: false,
            delete_after_upload: false,
            min_size_mb: 0,
            conflict_mode: default_upload_conflict_mode(),
            include_exts: Vec::new(),
            exclude_exts: Vec::new(),
            exclude_dirs: Vec::new(),
            rapid_upload: false,
            rapid_cooldown_mode: String::new(),
            rapid_cooldown_minutes: Vec::new(),
            generate_strm: false,
            strm_task_index: default_strm_task_index(),
            extra: BTreeMap::new(),
        }
    }
}

impl UploadTaskConfig {
    pub fn effective_rapid_cooldown_mode(&self) -> &'static str {
        normalize_rapid_cooldown_mode(&self.rapid_cooldown_mode)
    }

    /// Return the explicit STRM task index if `strm_task_index >= 0`, or `None` for `-1` (auto-match).
    pub fn explicit_strm_task_index(&self) -> Option<usize> {
        usize::try_from(self.strm_task_index).ok()
    }

    /// Return the configured driver name, falling back to legacy Go `cookie_name` in `extra`.
    pub fn effective_driver_name(&self) -> &str {
        let primary = self.account_name.trim();
        if !primary.is_empty() {
            return primary;
        }
        self.extra
            .get("cookie_name")
            .and_then(serde_yaml_ng::Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    }
}

pub fn normalize_rapid_cooldown_mode(mode: &str) -> &'static str {
    match mode.trim().to_ascii_lowercase().as_str() {
        "immediate" | "none" | "off" | "disabled" => UPLOAD_RAPID_COOLDOWN_IMMEDIATE,
        "rapid_only" | "rapid-only" | "only_rapid" => UPLOAD_RAPID_COOLDOWN_RAPID_ONLY,
        _ => UPLOAD_RAPID_COOLDOWN_DEFERRED,
    }
}

pub fn normalize_rapid_cooldown_minutes(minutes: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for &m in minutes {
        if m == 0 {
            continue;
        }
        out.push(m.min(24 * 60));
        if out.len() >= 10 {
            break;
        }
    }
    out
}

pub fn normalize_ext_list(exts: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in exts {
        for part in raw.split([',', ';', ' ', '\t', '\n', '\r']) {
            let trimmed = part.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                continue;
            }
            let ext = if trimmed.starts_with('.') {
                trimmed
            } else {
                format!(".{trimmed}")
            };
            if seen.insert(ext.clone()) {
                out.push(ext);
            }
        }
    }
    out
}

pub fn normalize_dir_rule_list(dirs: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in dirs {
        for part in raw.split([',', ';', '\n', '\r']) {
            let cleaned = part.trim().replace('\\', "/");
            let cleaned = cleaned.trim_matches('/');
            if cleaned.is_empty() || cleaned == "." {
                continue;
            }
            let mut segs = Vec::new();
            let mut valid = true;
            for seg in cleaned.split('/') {
                let s = seg.trim();
                if s.is_empty() || s == "." {
                    continue;
                }
                if s == ".." {
                    valid = false;
                    break;
                }
                segs.push(s);
            }
            if !valid || segs.is_empty() {
                continue;
            }
            let rule = segs.join("/");
            if seen.insert(rule.to_ascii_lowercase()) {
                out.push(rule);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizerShareTransferConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_transfer_inbox_dir")]
    pub save_path: String,
    #[serde(default = "default_true")]
    pub auto_organize: bool,
    #[serde(default = "default_true")]
    pub auto_generate_strm: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for OrganizerShareTransferConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            save_path: default_transfer_inbox_dir(),
            auto_organize: true,
            auto_generate_strm: true,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalMetadataConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub nfo: bool,
    #[serde(default)]
    pub poster: bool,
    #[serde(default)]
    pub backdrop: bool,
    #[serde(default)]
    pub banner: bool,
    #[serde(default)]
    pub logo: bool,
    #[serde(default)]
    pub thumb: bool,
    #[serde(default)]
    pub disc: bool,
    #[serde(default)]
    pub fanart_api_key: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizerTaskConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_organizer_task_type")]
    pub task_type: String,
    #[serde(default = "default_organizer_local_mode")]
    pub local_mode: String,
    #[serde(default)]
    pub metadata: LocalMetadataConfig,
    #[serde(default)]
    pub source_path: String,
    #[serde(default)]
    pub movie_dest_path: String,
    #[serde(default)]
    pub tv_dest_path: String,
    #[serde(default)]
    pub driver_name: String,
    #[serde(default)]
    pub auto_generate_strm: bool,
    #[serde(default = "default_strm_task_index")]
    pub strm_task_index: i64,
    #[serde(default)]
    pub schedule: bool,
    #[serde(default = "default_organizer_cron_expr")]
    pub cron_expr: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_organizer_min_video_size_mb")]
    pub min_video_size_mb: u64,
    #[serde(default)]
    pub movie_naming_fields: Vec<String>,
    #[serde(default)]
    pub tv_naming_fields: Vec<String>,
    /// Naming inheritance mode: `""` (auto/legacy: use task fields when non-empty, else follow global),
    /// `"global"` (always follow `organizer.naming`), or `"custom"` (always use task's own fields).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub naming_mode: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for OrganizerTaskConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            task_type: default_organizer_task_type(),
            local_mode: default_organizer_local_mode(),
            metadata: LocalMetadataConfig::default(),
            source_path: String::new(),
            movie_dest_path: String::new(),
            tv_dest_path: String::new(),
            driver_name: String::new(),
            auto_generate_strm: false,
            strm_task_index: default_strm_task_index(),
            schedule: false,
            cron_expr: default_organizer_cron_expr(),
            dry_run: false,
            min_video_size_mb: default_organizer_min_video_size_mb(),
            movie_naming_fields: Vec::new(),
            tv_naming_fields: Vec::new(),
            naming_mode: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl OrganizerTaskConfig {
    /// Return the explicit STRM task index if `strm_task_index >= 0`, or `None` for `-1` (auto-match).
    pub fn explicit_strm_task_index(&self) -> Option<usize> {
        usize::try_from(self.strm_task_index).ok()
    }
}

/// Global organizer naming policy shared by all tasks unless a task explicitly overrides it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingPolicyConfig {
    /// `"fields"` (building-block mode) or `"template"` (custom path template mode).
    #[serde(default = "default_naming_mode")]
    pub mode: String,
    /// Separator used between naming parts in `"fields"` mode (default `" - "`).
    #[serde(default = "default_naming_separator")]
    pub separator: String,
    /// Default movie media-tag fields in order.
    #[serde(default)]
    pub movie_fields: Vec<String>,
    /// Default TV media-tag fields in order.
    #[serde(default)]
    pub tv_fields: Vec<String>,
    /// Season directory format: `"season"` (`Season 1`), `"season_pad"` (`Season 01`), or `"s_pad"` (`S01`).
    #[serde(default = "default_season_dir_format")]
    pub season_dir_format: String,
    /// Append TMDB ID tag to work folder name (e.g. `流浪地球2 (2023) {tmdb-842675}`).
    #[serde(default)]
    pub include_tmdb_id: bool,
    /// Format when `include_tmdb_id` is enabled: `"tmdb"` (`{tmdb-123}`), `"tmdbid"` (`{tmdbid-123}`), or `"bracket"` (`[tmdbid=123]`).
    #[serde(default = "default_tmdb_id_format")]
    pub tmdb_id_format: String,
    /// Include original title in work folder when different from localized title.
    #[serde(default)]
    pub include_original_title: bool,
    /// Include release year in TV episode filename (`标题 (2022) - S01E01`).
    #[serde(default)]
    pub tv_filename_include_year: bool,
    /// Subfolder name for TV extras/variants (default `"extras"`).
    #[serde(default = "default_extras_dir_name")]
    pub extras_dir_name: String,
    /// Custom movie path template when `mode == "template"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub movie_template: String,
    /// Custom TV episode path template when `mode == "template"`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tv_template: String,
    /// Custom TV extras path template when `mode == "template"` (optional).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tv_extra_template: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for NamingPolicyConfig {
    fn default() -> Self {
        Self {
            mode: default_naming_mode(),
            separator: default_naming_separator(),
            movie_fields: Vec::new(),
            tv_fields: Vec::new(),
            season_dir_format: default_season_dir_format(),
            include_tmdb_id: false,
            tmdb_id_format: default_tmdb_id_format(),
            include_original_title: false,
            tv_filename_include_year: false,
            extras_dir_name: default_extras_dir_name(),
            movie_template: String::new(),
            tv_template: String::new(),
            tv_extra_template: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl NamingPolicyConfig {
    pub fn normalize(&mut self) {
        let mode = self.mode.trim().to_ascii_lowercase();
        self.mode = if mode == "template" {
            "template".to_owned()
        } else {
            default_naming_mode()
        };
        if self.separator.is_empty() {
            self.separator = default_naming_separator();
        }
        let sfmt = self.season_dir_format.trim().to_ascii_lowercase();
        self.season_dir_format = match sfmt.as_str() {
            "season_pad" | "s_pad" => sfmt,
            _ => default_season_dir_format(),
        };
        let tid_fmt = self.tmdb_id_format.trim().to_ascii_lowercase();
        self.tmdb_id_format = match tid_fmt.as_str() {
            "tmdbid" | "bracket" => tid_fmt,
            _ => default_tmdb_id_format(),
        };
        if self.extras_dir_name.trim().is_empty() {
            self.extras_dir_name = default_extras_dir_name();
        } else {
            self.extras_dir_name = self.extras_dir_name.trim().to_owned();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizerConfig {
    #[serde(default)]
    pub tmdb_api_key: String,
    #[serde(
        default = "default_tmdb_language",
        rename = "language",
        alias = "tmdb_language"
    )]
    pub tmdb_language: String,
    #[serde(default = "default_organizer_region")]
    pub region: String,
    #[serde(default = "default_movie_template")]
    pub movie_template: String,
    #[serde(default = "default_tv_template")]
    pub tv_template: String,
    #[serde(default)]
    pub movie_target_dir: String,
    #[serde(default)]
    pub tv_target_dir: String,
    #[serde(default)]
    pub anime_target_dir: String,
    #[serde(default)]
    pub share_transfer: OrganizerShareTransferConfig,
    #[serde(default)]
    pub naming: NamingPolicyConfig,
    #[serde(default)]
    pub tasks: Vec<OrganizerTaskConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for OrganizerConfig {
    fn default() -> Self {
        Self {
            tmdb_api_key: String::new(),
            tmdb_language: default_tmdb_language(),
            region: default_organizer_region(),
            movie_template: default_movie_template(),
            tv_template: default_tv_template(),
            movie_target_dir: String::new(),
            tv_target_dir: String::new(),
            anime_target_dir: String::new(),
            share_transfer: OrganizerShareTransferConfig::default(),
            naming: NamingPolicyConfig::default(),
            tasks: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRuleConfig {
    #[serde(default)]
    pub name: String,
    /// Optional target subfolder path (supports multi-level paths such as `动漫/国漫`).
    /// When empty, `name` is used as the subfolder name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub genre_ids: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub original_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin_country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exclude_genre_ids: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exclude_original_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exclude_origin_country: String,
    /// Year or comma-separated years / ranges (e.g. `2020-2026`, `1990-1999,2005`, `2024-`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub year: String,
    /// Minimum TMDB `vote_average` (e.g. `7.5`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vote_average_min: String,
    /// Maximum TMDB `vote_average` (e.g. `10`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vote_average_max: String,
    /// Comma-separated resolutions (e.g. `2160p,4K`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
    /// Comma-separated HDR formats or `any` (e.g. `Dolby Vision,HDR10+`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hdr: String,
    /// Comma-separated release type / source / edition tags (e.g. `Remux,WEB-DL`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release_type: String,
    /// Comma-separated title/filename keywords or `/regex/` patterns.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keywords: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for CategoryRuleConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            folder: String::new(),
            enabled: true,
            genre_ids: String::new(),
            original_language: String::new(),
            origin_country: String::new(),
            exclude_genre_ids: String::new(),
            exclude_original_language: String::new(),
            exclude_origin_country: String::new(),
            year: String::new(),
            vote_average_min: String::new(),
            vote_average_max: String::new(),
            resolution: String::new(),
            hdr: String::new(),
            release_type: String::new(),
            keywords: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl CategoryRuleConfig {
    /// Effective target subfolder path (`folder` when set, otherwise `name`).
    pub fn target_folder(&self) -> &str {
        let folder = self.folder.trim();
        if folder.is_empty() {
            self.name.trim()
        } else {
            folder
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CategoryRuleBody {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    folder: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    genre_ids: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    original_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    origin_country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    exclude_genre_ids: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    exclude_original_language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    exclude_origin_country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    year: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    vote_average_min: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    vote_average_max: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    resolution: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    hdr: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    release_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    keywords: String,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for CategoryRuleBody {
    fn default() -> Self {
        Self {
            folder: String::new(),
            enabled: true,
            genre_ids: String::new(),
            original_language: String::new(),
            origin_country: String::new(),
            exclude_genre_ids: String::new(),
            exclude_original_language: String::new(),
            exclude_origin_country: String::new(),
            year: String::new(),
            vote_average_min: String::new(),
            vote_average_max: String::new(),
            resolution: String::new(),
            hdr: String::new(),
            release_type: String::new(),
            keywords: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Ordered category policy rules (`movie:` / `tv:` in Go `config.yaml`).
///
/// Serializes as an ordered YAML/JSON mapping matching Go's `CategoryPolicy.MarshalYAML`,
/// and deserializes from either a mapping (`{"动画电影": {"genre_ids": "16"}}`), a sequence
/// (`[{"name": "动画电影", "genre_ids": "16"}]`), or null.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CategoryPolicyConfig(pub Vec<CategoryRuleConfig>);

impl CategoryPolicyConfig {
    pub fn rules(&self) -> &[CategoryRuleConfig] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Self-heal a legacy bug where `GET/PUT /api/config` passed `HexgateConfig` through
    /// `serde_json::Value` (`BTreeMap`), scrambling the default category rules into strict
    /// UTF-8 alphabetical order (e.g., putting `国产剧` ahead of `国漫` and `未分类` ahead of
    /// `欧美剧`/`纪录片`/`综艺`).
    ///
    /// Only restores `canonical` when `self` contains the exact same set of rules as
    /// `canonical` (identical names and conditions) AND is currently sorted strictly by rule
    /// name — never overriding custom rules or intentional non-alphabetical user ordering.
    pub fn repair_legacy_sorted_default(&mut self, canonical: &CategoryPolicyConfig) -> bool {
        if self.0.len() != canonical.0.len() || self.0 == canonical.0 || self.0.len() < 2 {
            return false;
        }
        let strictly_sorted_by_name = self.0.windows(2).all(|w| w[0].name < w[1].name);
        if !strictly_sorted_by_name {
            return false;
        }
        let mut expected_sorted = canonical.0.clone();
        expected_sorted.sort_by(|a, b| a.name.cmp(&b.name));
        if self.0 == expected_sorted {
            self.0 = canonical.0.clone();
            return true;
        }
        false
    }
}

impl Serialize for CategoryPolicyConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for rule in &self.0 {
            let name = rule.name.trim();
            if name.is_empty() {
                continue;
            }
            let body = CategoryRuleBody {
                folder: rule.folder.clone(),
                enabled: rule.enabled,
                genre_ids: rule.genre_ids.clone(),
                original_language: rule.original_language.clone(),
                origin_country: rule.origin_country.clone(),
                exclude_genre_ids: rule.exclude_genre_ids.clone(),
                exclude_original_language: rule.exclude_original_language.clone(),
                exclude_origin_country: rule.exclude_origin_country.clone(),
                year: rule.year.clone(),
                vote_average_min: rule.vote_average_min.clone(),
                vote_average_max: rule.vote_average_max.clone(),
                resolution: rule.resolution.clone(),
                hdr: rule.hdr.clone(),
                release_type: rule.release_type.clone(),
                keywords: rule.keywords.clone(),
                extra: rule.extra.clone(),
            };
            map.serialize_entry(name, &body)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CategoryPolicyConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct CategoryPolicyVisitor;

        impl<'de> Visitor<'de> for CategoryPolicyVisitor {
            type Value = CategoryPolicyConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a YAML mapping or sequence of category policy rules")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(CategoryPolicyConfig(Vec::new()))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(CategoryPolicyConfig(Vec::new()))
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut rules = Vec::new();
                while let Some(rule) = seq.next_element::<CategoryRuleConfig>()? {
                    rules.push(rule);
                }
                Ok(CategoryPolicyConfig(rules))
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut rules = Vec::new();
                while let Some((key, body)) =
                    map.next_entry::<String, Option<CategoryRuleBody>>()?
                {
                    let body = body.unwrap_or_default();
                    rules.push(CategoryRuleConfig {
                        name: key.trim().to_owned(),
                        folder: body.folder,
                        enabled: body.enabled,
                        genre_ids: body.genre_ids,
                        original_language: body.original_language,
                        origin_country: body.origin_country,
                        exclude_genre_ids: body.exclude_genre_ids,
                        exclude_original_language: body.exclude_original_language,
                        exclude_origin_country: body.exclude_origin_country,
                        year: body.year,
                        vote_average_min: body.vote_average_min,
                        vote_average_max: body.vote_average_max,
                        resolution: body.resolution,
                        hdr: body.hdr,
                        release_type: body.release_type,
                        keywords: body.keywords,
                        extra: body.extra,
                    });
                }
                Ok(CategoryPolicyConfig(rules))
            }
        }

        deserializer.deserialize_any(CategoryPolicyVisitor)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderPathMapping {
    #[serde(default)]
    pub downloader_id: String,
    #[serde(default)]
    pub remote_prefix: String,
    #[serde(default)]
    pub local_prefix: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscriptionSeedGuard {
    #[serde(default)]
    pub respect_hr: bool,
    #[serde(default)]
    pub min_seed_hours: u32,
    #[serde(default)]
    pub min_seed_ratio: f64,
    #[serde(default)]
    pub auto_delete_after_satisfied: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub scheduler_enabled: Option<bool>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_sub_interval_minutes")]
    pub check_interval_minutes: u64,
    #[serde(default = "default_feed_poll_interval_minutes")]
    pub feed_poll_interval_minutes: u64,
    #[serde(default = "default_active_search_interval_minutes")]
    pub active_search_interval_minutes: u64,
    #[serde(default)]
    pub search_groups_per_tick: usize,
    #[serde(default)]
    pub movie_release_grace_days: u32,
    #[serde(default)]
    pub cloud_offline_timeout_minutes: u64,
    #[serde(default)]
    pub share_watch_interval_minutes: u64,
    #[serde(default)]
    pub share_auto_relink: bool,
    #[serde(default)]
    pub staging_dir: String,
    #[serde(default)]
    pub cleanup_staging_after_upload: bool,
    #[serde(default)]
    pub default_save_dir: String,
    #[serde(default)]
    pub default_downloader_id: String,
    #[serde(default)]
    pub default_storage_id: String,
    #[serde(default, rename = "default_delivery_order", alias = "delivery_order")]
    pub delivery_order: Vec<String>,
    #[serde(default)]
    pub source_order: Vec<String>,
    #[serde(default = "default_stalled_minutes_before_replace")]
    pub stalled_minutes_before_replace: u64,
    #[serde(default = "default_stalled_minutes_before_fallback")]
    pub stalled_minutes_before_fallback: u64,
    #[serde(default)]
    pub trial_min_bytes_growth: u64,
    #[serde(default)]
    pub downloader_path_mappings: Vec<DownloaderPathMapping>,
    #[serde(default)]
    pub seed_guard: SubscriptionSeedGuard,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pt_cookie_sync: Option<PtCookieSyncConfig>,
    #[serde(default = "default_pt_search_mode")]
    pub pt_search_mode: String,
    #[serde(default)]
    pub pt_fallback_24h_enabled: bool,
    #[serde(default)]
    pub pt_verify_rss_metadata: Option<bool>,
    #[serde(default)]
    pub rule_sets: Vec<serde_yaml_ng::Value>,
    #[serde(default = "default_subscription_max_concurrency")]
    pub max_concurrency: usize,
    #[serde(default)]
    pub auto_organize: bool,
    #[serde(default)]
    pub auto_strm: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scheduler_enabled: None,
            dry_run: false,
            check_interval_minutes: default_sub_interval_minutes(),
            feed_poll_interval_minutes: default_feed_poll_interval_minutes(),
            active_search_interval_minutes: default_active_search_interval_minutes(),
            search_groups_per_tick: 0,
            movie_release_grace_days: 0,
            cloud_offline_timeout_minutes: 0,
            share_watch_interval_minutes: 0,
            share_auto_relink: false,
            staging_dir: String::new(),
            cleanup_staging_after_upload: false,
            default_save_dir: String::new(),
            default_downloader_id: String::new(),
            default_storage_id: String::new(),
            delivery_order: Vec::new(),
            source_order: Vec::new(),
            stalled_minutes_before_replace: default_stalled_minutes_before_replace(),
            stalled_minutes_before_fallback: default_stalled_minutes_before_fallback(),
            trial_min_bytes_growth: 0,
            downloader_path_mappings: Vec::new(),
            seed_guard: SubscriptionSeedGuard::default(),
            pt_cookie_sync: None,
            pt_search_mode: default_pt_search_mode(),
            pt_fallback_24h_enabled: false,
            pt_verify_rss_metadata: None,
            rule_sets: Vec::new(),
            max_concurrency: default_subscription_max_concurrency(),
            auto_organize: false,
            auto_strm: false,
            extra: BTreeMap::new(),
        }
    }
}

impl SubscriptionConfig {
    pub fn effective_scheduler_enabled(&self) -> bool {
        self.scheduler_enabled.unwrap_or(true)
    }

    pub fn effective_feed_poll_interval_minutes(&self) -> u64 {
        if self.feed_poll_interval_minutes == 0 {
            default_feed_poll_interval_minutes()
        } else {
            self.feed_poll_interval_minutes
        }
    }

    pub fn effective_active_search_interval_minutes(&self) -> u64 {
        if self.active_search_interval_minutes == 0 {
            default_active_search_interval_minutes()
        } else {
            self.active_search_interval_minutes
        }
    }

    pub fn effective_pt_search_mode(&self) -> &'static str {
        match self.pt_search_mode.trim().to_ascii_lowercase().as_str() {
            "rss_only" => "rss_only",
            "always_active" => "always_active",
            _ => "initial_then_rss",
        }
    }

    pub fn effective_pt_verify_rss_metadata(&self) -> bool {
        self.pt_verify_rss_metadata.unwrap_or(true)
    }
}

/// Core built-in Hexgate plugin IDs pre-installed by default when embedded inside Lux.
/// All other built-in driver catalog entries appear in the unified Plugin Store for on-demand install.
pub const EMBEDDED_CORE_BUILTIN_PLUGINS: &[&str] = &["115", "tg", "qbittorrent"];

/// Canonicalize Hexgate plugin type aliases to their primary catalog ID.
pub fn normalize_plugin_id(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase();
    let stripped = lowered.strip_prefix("org.hexgate.").unwrap_or(&lowered);
    match stripped {
        "p115" | "115" => "115".into(),
        "guangya" | "guangyapan" => "guangyapan".into(),
        "aliyun" | "alipan" => "alipan".into(),
        "pan123" | "123pan" => "123pan".into(),
        "189" | "cloud189" => "cloud189".into(),
        "alist" | "openlist" => "openlist".into(),
        "localfs" | "local" => "local".into(),
        "nullbr" | "dian115" => "dian115".into(),
        "telegram" | "tg" => "tg".into(),
        "rss" | "mikan" | "nyaa" | "dmhy" | "anime" => "anime".into(),
        "torznab" | "pt" => "pt".into(),
        "qb" | "qbittorrent" => "qbittorrent".into(),
        "tr" | "transmission" => "transmission".into(),
        other => other.to_owned(),
    }
}

pub fn is_embedded_core_builtin(plugin_id: &str) -> bool {
    let norm = normalize_plugin_id(plugin_id);
    EMBEDDED_CORE_BUILTIN_PLUGINS.contains(&norm.as_str())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginsConfig {
    #[serde(default)]
    pub instances: Vec<PluginInstanceConfig>,
    /// Embedded Lux mode: optional built-in driver plugins explicitly installed from the store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installed_plugins: Vec<String>,
    /// Embedded Lux mode: plugin types explicitly disabled by the administrator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_plugins: Vec<String>,
    /// Embedded Lux mode: optional built-in driver plugins explicitly uninstalled by the administrator
    /// (prevents auto-reinstalling when dormant instances were kept on uninstall).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uninstalled_plugins: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl PluginsConfig {
    fn contains_plugin_id(list: &[String], plugin_id: &str) -> bool {
        let norm = normalize_plugin_id(plugin_id);
        !norm.is_empty() && list.iter().any(|item| normalize_plugin_id(item) == norm)
    }

    fn insert_plugin_id(list: &mut Vec<String>, plugin_id: &str) {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() {
            return;
        }
        if !Self::contains_plugin_id(list, &norm) {
            list.push(norm);
        }
    }

    fn remove_plugin_id(list: &mut Vec<String>, plugin_id: &str) {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() {
            return;
        }
        list.retain(|item| normalize_plugin_id(item) != norm);
    }

    pub fn is_plugin_disabled(&self, plugin_id: &str) -> bool {
        Self::contains_plugin_id(&self.disabled_plugins, plugin_id)
    }

    pub fn is_plugin_explicitly_installed(&self, plugin_id: &str) -> bool {
        Self::contains_plugin_id(&self.installed_plugins, plugin_id)
    }

    pub fn is_plugin_explicitly_uninstalled(&self, plugin_id: &str) -> bool {
        Self::contains_plugin_id(&self.uninstalled_plugins, plugin_id)
    }

    /// Install an optional plugin (clears any previous uninstalled marker; does not auto-enable).
    pub fn mark_plugin_installed(&mut self, plugin_id: &str) {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() {
            return;
        }
        Self::remove_plugin_id(&mut self.uninstalled_plugins, &norm);
        if !is_embedded_core_builtin(&norm) {
            Self::insert_plugin_id(&mut self.installed_plugins, &norm);
        }
    }

    /// Mark a plugin installed and active (called when user configures/enables an instance).
    pub fn mark_plugin_activated(&mut self, plugin_id: &str) {
        self.mark_plugin_installed(plugin_id);
        Self::remove_plugin_id(&mut self.disabled_plugins, plugin_id);
    }

    /// Explicitly disable or re-enable a plugin type.
    pub fn set_plugin_disabled(&mut self, plugin_id: &str, disabled: bool) {
        if disabled {
            Self::insert_plugin_id(&mut self.disabled_plugins, plugin_id);
        } else {
            Self::remove_plugin_id(&mut self.disabled_plugins, plugin_id);
        }
    }

    /// Uninstall an optional plugin (core built-ins are ignored).
    pub fn mark_plugin_uninstalled(&mut self, plugin_id: &str) {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() || is_embedded_core_builtin(&norm) {
            return;
        }
        Self::remove_plugin_id(&mut self.installed_plugins, &norm);
        Self::remove_plugin_id(&mut self.disabled_plugins, &norm);
        Self::insert_plugin_id(&mut self.uninstalled_plugins, &norm);
    }
}

impl HexgateConfig {
    /// Returns `(configured_count, active_count)` for a given Hexgate plugin ID.
    pub fn count_plugin_configurations(&self, plugin_id: &str) -> (usize, usize) {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() {
            return (0, 0);
        }
        let mut configured = 0usize;
        let mut active = 0usize;

        if norm == "115" {
            for acc in self
                .cookies
                .main_cookies
                .iter()
                .chain(self.cookies.guest_cookies.iter())
            {
                if !acc.cookie.trim().is_empty() {
                    configured += 1;
                    if acc.enabled {
                        active += 1;
                    }
                }
            }
            for acc in &self.open_platform.accounts {
                if !acc.access_token.trim().is_empty() || !acc.refresh_token.trim().is_empty() {
                    configured += 1;
                    if acc.enabled {
                        active += 1;
                    }
                }
            }
        }

        for inst in &self.plugins.instances {
            if normalize_plugin_id(&inst.plugin_type) == norm {
                configured += 1;
                if inst.enabled {
                    active += 1;
                }
            }
        }

        (configured, active)
    }

    pub fn is_plugin_installed_in_embedded(&self, plugin_id: &str, has_external_pkg: bool) -> bool {
        let norm = normalize_plugin_id(plugin_id);
        if norm.is_empty() {
            return false;
        }
        if is_embedded_core_builtin(&norm)
            || has_external_pkg
            || self.plugins.is_plugin_explicitly_installed(&norm)
        {
            return true;
        }
        if self.plugins.is_plugin_explicitly_uninstalled(&norm) {
            return false;
        }
        // Upgrade compatibility: existing configured instances keep the plugin installed.
        self.count_plugin_configurations(&norm).0 > 0
    }

    pub fn is_plugin_enabled_in_embedded(&self, plugin_id: &str, has_external_pkg: bool) -> bool {
        if !self.is_plugin_installed_in_embedded(plugin_id, has_external_pkg) {
            return false;
        }
        if self.plugins.is_plugin_disabled(plugin_id) {
            return false;
        }
        self.count_plugin_configurations(plugin_id).1 > 0
    }
}

/// Complete 9-field host-enforced scheduling & routing policy matching Go's `PluginHostPolicy`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginHostPolicy {
    #[serde(default)]
    pub qps: f64,
    #[serde(default)]
    pub download_qps: f64,
    #[serde(default)]
    pub min_interval_sec: f64,
    #[serde(default)]
    pub jitter_ratio: f64,
    #[serde(default)]
    pub max_concurrent: usize,
    #[serde(default)]
    pub load_balance_enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub bound_emby_users: Vec<BoundEmbyUser>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl PluginHostPolicy {
    pub fn normalize(&mut self) {
        if self.qps < 0.0 {
            self.qps = 0.0;
        }
        if self.download_qps < 0.0 {
            self.download_qps = 0.0;
        }
        if self.min_interval_sec < 0.0 {
            self.min_interval_sec = 0.0;
        }
        self.jitter_ratio = self.jitter_ratio.clamp(0.0, 1.0);
        self.role = self.role.trim().to_ascii_lowercase();
        if !self.bound_emby_users.is_empty() {
            let mut seen = HashSet::new();
            let mut clean = Vec::with_capacity(self.bound_emby_users.len());
            for mut u in std::mem::take(&mut self.bound_emby_users) {
                let id = u.id.trim().to_owned();
                if id.is_empty() || !seen.insert(id.clone()) {
                    continue;
                }
                u.id = id;
                u.name = u.name.trim().to_owned();
                clean.push(u);
            }
            self.bound_emby_users = clean;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginInstanceConfig {
    #[serde(default)]
    pub id: String,
    #[serde(
        default,
        rename = "type",
        alias = "plugin_type",
        alias = "plugin_id",
        alias = "kind"
    )]
    pub plugin_type: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub root_path: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub stream_mode: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(default)]
    pub host_policy: PluginHostPolicy,
    /// Plugin-specific settings (explicit `extra:` mapping in Go & Rust YAML).
    #[serde(default)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
    /// Preserves any unknown top-level fields on a plugin instance across saves.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for PluginInstanceConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            plugin_type: String::new(),
            category: String::new(),
            name: String::new(),
            enabled: true,
            base_url: String::new(),
            root_path: String::new(),
            username: String::new(),
            password: String::new(),
            token: String::new(),
            stream_mode: String::new(),
            insecure_tls: false,
            use_proxy: false,
            host_policy: PluginHostPolicy::default(),
            extra: BTreeMap::new(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

impl PluginInstanceConfig {
    /// Whether this plugin instance has opted in to routing requests through `system.proxy`.
    /// Checks both the first-class `use_proxy` field and legacy `extra["use_proxy"]`.
    pub fn wants_system_proxy(&self) -> bool {
        if self.use_proxy {
            return true;
        }
        match self.extra.get("use_proxy") {
            Some(serde_yaml_ng::Value::Bool(b)) => *b,
            Some(serde_yaml_ng::Value::String(s)) => matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Some(serde_yaml_ng::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            _ => false,
        }
    }

    pub fn normalized_category(&self) -> &'static str {
        match self.category.trim().to_ascii_lowercase().as_str() {
            "source" => "source",
            "downloader" => "downloader",
            "storage" => "storage",
            _ => match self.plugin_type.trim().to_ascii_lowercase().as_str() {
                "pansou" | "tg" | "anime" | "pt" | "dian115" => "source",
                "qbittorrent" | "transmission" => "downloader",
                _ => "storage",
            },
        }
    }

    pub fn matches_emby_user(&self, user_id: &str) -> bool {
        let target = user_id.trim();
        if target.is_empty() {
            return false;
        }
        self.host_policy
            .bound_emby_users
            .iter()
            .any(|u| u.id.trim() == target)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotificationsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(default)]
    pub channels: Vec<NotificationChannelConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationChannelConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `telegram` | `bark` | `server_chan` | `ding_talk` | `we_com` | `webhook`
    #[serde(default, alias = "type")]
    pub kind: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default, alias = "sendkey")]
    pub send_key: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub secret: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for NotificationChannelConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: String::new(),
            enabled: true,
            bot_token: String::new(),
            chat_id: String::new(),
            endpoint: String::new(),
            send_key: String::new(),
            webhook_url: String::new(),
            url: String::new(),
            secret: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Go's top-level `notification:` section, kept 100% round-trip compatible alongside Rust's `notifications:`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoNotificationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(
        default = "default_notification_type",
        rename = "type",
        alias = "channel_type"
    )]
    pub channel_type: String,
    #[serde(
        default = "default_go_notification_events",
        deserialize_with = "deserialize_go_notification_events"
    )]
    pub events: Vec<String>,
    #[serde(default)]
    pub email: EmailNotificationConfig,
    #[serde(default)]
    pub barks: Vec<BarkNotificationConfig>,
    #[serde(default)]
    pub webhooks: Vec<WebhookNotificationConfig>,
    #[serde(default)]
    pub serverchans: Vec<ServerChanNotificationConfig>,
    #[serde(default)]
    pub wechat_work_apps: Vec<WeChatWorkAppNotificationConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for GoNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            use_proxy: false,
            channel_type: default_notification_type(),
            events: default_go_notification_events(),
            email: EmailNotificationConfig::default(),
            barks: Vec::new(),
            webhooks: Vec::new(),
            serverchans: Vec::new(),
            wechat_work_apps: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl GoNotificationConfig {
    /// Convert configured Go channels into equivalent Rust [`NotificationChannelConfig`] items
    /// for interoperability with existing dispatchers.
    pub fn to_notification_channels(&self) -> Vec<NotificationChannelConfig> {
        let mut out = Vec::new();
        for (i, b) in self.barks.iter().enumerate() {
            out.push(NotificationChannelConfig {
                id: format!("go-bark-{}", i + 1),
                name: b.name.clone(),
                kind: "bark".to_owned(),
                enabled: b.enabled,
                endpoint: b.url.clone(),
                ..Default::default()
            });
        }
        for (i, w) in self.webhooks.iter().enumerate() {
            out.push(NotificationChannelConfig {
                id: format!("go-webhook-{}", i + 1),
                name: w.name.clone(),
                kind: "webhook".to_owned(),
                enabled: w.enabled,
                url: w.url.clone(),
                webhook_url: w.url.clone(),
                ..Default::default()
            });
        }
        for (i, s) in self.serverchans.iter().enumerate() {
            out.push(NotificationChannelConfig {
                id: format!("go-serverchan-{}", i + 1),
                name: s.name.clone(),
                kind: "server_chan".to_owned(),
                enabled: s.enabled,
                send_key: s.sendkey.clone(),
                ..Default::default()
            });
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailNotificationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_email_port")]
    pub port: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub from: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for EmailNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: default_email_port(),
            username: String::new(),
            password: String::new(),
            from: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BarkNotificationConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebhookNotificationConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub body: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerChanNotificationConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, alias = "send_key")]
    pub sendkey: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default)]
    pub short: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WeChatWorkAppNotificationConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub corp_id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub encoding_aes_key: String,
    #[serde(default)]
    pub admin_users: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConcurrentStreamControlConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_concurrent_max_streams")]
    pub max_streams: usize,
    #[serde(default = "default_concurrent_risk_action")]
    pub risk_action: String,
    #[serde(default = "default_concurrent_cooldown_secs")]
    pub cooldown_seconds: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for ConcurrentStreamControlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_streams: default_concurrent_max_streams(),
            risk_action: default_concurrent_risk_action(),
            cooldown_seconds: default_concurrent_cooldown_secs(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientControlRule {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, rename = "match", alias = "match_patterns")]
    pub match_patterns: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientControlConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_client_control_risk_action")]
    pub risk_action: String,
    #[serde(default = "default_client_control_cooldown_secs")]
    pub cooldown_seconds: u64,
    #[serde(default)]
    pub rules: Vec<ClientControlRule>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for ClientControlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            risk_action: default_client_control_risk_action(),
            cooldown_seconds: default_client_control_cooldown_secs(),
            rules: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbyMonitorConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(
        default = "default_emby_poll_secs",
        rename = "check_interval",
        alias = "poll_interval_seconds"
    )]
    pub poll_interval_seconds: u64,
    #[serde(
        default = "default_max_concurrent_ips",
        rename = "alert_threshold",
        alias = "max_concurrent_ips"
    )]
    pub max_concurrent_ips: usize,
    /// Canonical Go risk action: `audit` | `stop_session` | `disable_user`
    /// (legacy aliases `alert` / `kick` / `ban` are normalized automatically).
    #[serde(
        default = "default_monitor_action",
        rename = "risk_action",
        alias = "action"
    )]
    pub action: String,
    #[serde(default)]
    pub whitelist: Vec<String>,
    #[serde(default = "default_ipv6_prefix_length")]
    pub ipv6_prefix_length: u8,
    #[serde(default)]
    pub concurrent_stream: ConcurrentStreamControlConfig,
    #[serde(default)]
    pub client_control: ClientControlConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for EmbyMonitorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval_seconds: default_emby_poll_secs(),
            max_concurrent_ips: default_max_concurrent_ips(),
            action: default_monitor_action(),
            whitelist: Vec::new(),
            ipv6_prefix_length: default_ipv6_prefix_length(),
            concurrent_stream: ConcurrentStreamControlConfig::default(),
            client_control: ClientControlConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

impl EmbyMonitorConfig {
    pub fn normalized_risk_action(&self) -> &'static str {
        normalize_monitor_risk_action(&self.action, "disable_user")
    }
}

pub fn normalize_monitor_risk_action(action: &str, fallback: &'static str) -> &'static str {
    match action.trim().to_ascii_lowercase().as_str() {
        "audit" | "alert" => "audit",
        "stop_session" | "kick" => "stop_session",
        "disable_user" | "ban" => "disable_user",
        _ => fallback,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtCookieSyncConfig {
    #[serde(default)]
    pub cookiecloud_enabled: bool,
    #[serde(default)]
    pub cookiecloud_url: String,
    #[serde(default)]
    pub cookiecloud_uuid: String,
    #[serde(default)]
    pub cookiecloud_password: String,
    #[serde(default = "default_cookiecloud_interval_min")]
    pub cookiecloud_interval_min: u64,
    #[serde(default)]
    pub cookiecloud_auto_create: bool,
    #[serde(default)]
    pub cookiecloud_user_agent: String,
    #[serde(default, alias = "use_proxy")]
    pub cookiecloud_use_proxy: bool,
    #[serde(default)]
    pub extension_sync_token: String,
    #[serde(default)]
    pub extension_auto_create: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for PtCookieSyncConfig {
    fn default() -> Self {
        Self {
            cookiecloud_enabled: false,
            cookiecloud_url: String::new(),
            cookiecloud_uuid: String::new(),
            cookiecloud_password: String::new(),
            cookiecloud_interval_min: default_cookiecloud_interval_min(),
            cookiecloud_auto_create: false,
            cookiecloud_user_agent: String::new(),
            cookiecloud_use_proxy: false,
            extension_sync_token: String::new(),
            extension_auto_create: false,
            extra: BTreeMap::new(),
        }
    }
}

impl PtCookieSyncConfig {
    pub fn effective_cookiecloud_interval_min(&self) -> u64 {
        if self.cookiecloud_interval_min == 0 {
            default_cookiecloud_interval_min()
        } else {
            self.cookiecloud_interval_min.clamp(15, 1440)
        }
    }

    pub fn is_configured(&self) -> bool {
        self.cookiecloud_enabled
            || !self.cookiecloud_url.trim().is_empty()
            || !self.cookiecloud_uuid.trim().is_empty()
            || !self.cookiecloud_password.trim().is_empty()
            || self.cookiecloud_auto_create
            || !self.cookiecloud_user_agent.trim().is_empty()
            || self.cookiecloud_use_proxy
            || !self.extension_sync_token.trim().is_empty()
            || self.extension_auto_create
            || self.cookiecloud_interval_min != default_cookiecloud_interval_min()
            || !self.extra.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexPoolConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub pool_url: String,
    #[serde(default)]
    pub node_name: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub node_token: String,
    #[serde(default)]
    pub apply_secret: String,
    #[serde(default)]
    pub approval_status: String,
    #[serde(default)]
    pub callback_url: String,
    #[serde(default)]
    pub callback_secret: String,
    #[serde(default)]
    pub publish_enabled: bool,
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    #[serde(default)]
    pub publish_driver: String,
    #[serde(default)]
    pub publish_mode: String,
    #[serde(default)]
    pub publish_dirs: Vec<String>,
    #[serde(default)]
    pub exclude_dirs: Vec<String>,
    #[serde(default)]
    pub min_file_size_mb: u64,
    #[serde(default)]
    pub exclude_samples: bool,
    #[serde(default)]
    pub only_recognized_media: bool,
    #[serde(default = "default_hexpool_auto_sync_interval_min")]
    pub auto_sync_interval_min: u64,
    #[serde(default)]
    pub assist_enabled: bool,
    #[serde(default = "default_hexpool_assist_max_qps")]
    pub assist_max_qps: f64,
    #[serde(default = "default_hexpool_assist_max_per_hour")]
    pub assist_max_per_hour: u32,
    #[serde(default = "default_hexpool_assist_max_per_day")]
    pub assist_max_per_day: u32,
    #[serde(default = "default_hexpool_assist_max_concurrency")]
    pub assist_max_concurrency: usize,
    #[serde(default)]
    pub receive_driver: String,
    #[serde(default = "default_transfer_inbox_dir")]
    pub receive_dir: String,
    #[serde(default)]
    pub auto_pipeline: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for HexPoolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pool_url: String::new(),
            node_name: String::new(),
            node_id: String::new(),
            node_token: String::new(),
            apply_secret: String::new(),
            approval_status: String::new(),
            callback_url: String::new(),
            callback_secret: String::new(),
            publish_enabled: false,
            auto_sync: true,
            publish_driver: String::new(),
            publish_mode: String::new(),
            publish_dirs: Vec::new(),
            exclude_dirs: Vec::new(),
            min_file_size_mb: 0,
            exclude_samples: false,
            only_recognized_media: false,
            auto_sync_interval_min: default_hexpool_auto_sync_interval_min(),
            assist_enabled: false,
            assist_max_qps: default_hexpool_assist_max_qps(),
            assist_max_per_hour: default_hexpool_assist_max_per_hour(),
            assist_max_per_day: default_hexpool_assist_max_per_day(),
            assist_max_concurrency: default_hexpool_assist_max_concurrency(),
            receive_driver: String::new(),
            receive_dir: default_transfer_inbox_dir(),
            auto_pipeline: false,
            extra: BTreeMap::new(),
        }
    }
}

impl HexPoolConfig {
    pub fn effective_auto_sync_interval_min(&self) -> u64 {
        if self.auto_sync_interval_min == 0 {
            default_hexpool_auto_sync_interval_min()
        } else {
            self.auto_sync_interval_min.clamp(15, 10_080)
        }
    }

    pub fn effective_receive_dir(&self) -> &'static str {
        DEFAULT_TRANSFER_INBOX_DIR
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpLocationConfig {
    #[serde(default = "default_ip_location_provider")]
    pub provider: String,
    #[serde(default)]
    pub use_geocache: bool,
    #[serde(
        default = "default_ip_location_timeout_secs",
        rename = "timeout",
        alias = "timeout_seconds"
    )]
    pub timeout_seconds: u64,
    #[serde(
        default = "default_ip_location_cache_ttl_secs",
        rename = "cache_ttl",
        alias = "cache_ttl_seconds"
    )]
    pub cache_ttl_seconds: u64,
    #[serde(default = "default_ip_location_cache_ttl_days")]
    pub cache_ttl_days: u32,
    #[serde(default)]
    pub iphiofd_enabled: bool,
    #[serde(default)]
    pub iphiofd_url: String,
    #[serde(default)]
    pub iphiofd_token: String,
    #[serde(default)]
    pub iphiofd_db_path: String,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for IpLocationConfig {
    fn default() -> Self {
        Self {
            provider: default_ip_location_provider(),
            use_geocache: false,
            timeout_seconds: default_ip_location_timeout_secs(),
            cache_ttl_seconds: default_ip_location_cache_ttl_secs(),
            cache_ttl_days: default_ip_location_cache_ttl_days(),
            iphiofd_enabled: false,
            iphiofd_url: String::new(),
            iphiofd_token: String::new(),
            iphiofd_db_path: String::new(),
            use_proxy: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalRootConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileManagerConfig {
    #[serde(default = "default_local_roots")]
    pub local_roots: Vec<LocalRootConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for FileManagerConfig {
    fn default() -> Self {
        Self {
            local_roots: default_local_roots(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    #[serde(default, rename = "display_name", alias = "nickname")]
    pub nickname: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub avatar_url: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default = "default_profile_theme")]
    pub theme: String,
    #[serde(default = "default_profile_ui_theme")]
    pub ui_theme: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yaml_ng::Value>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            nickname: String::new(),
            email: String::new(),
            avatar_url: String::new(),
            bio: String::new(),
            theme: default_profile_theme(),
            ui_theme: default_profile_ui_theme(),
            extra: BTreeMap::new(),
        }
    }
}

/// Normalize an `ETag` / `If-Match` / `X-Hexgate-Config-Revision` header value by stripping
/// optional weak prefix (`W/` / `w/`), surrounding quotes, and whitespace.
pub fn normalize_config_revision(raw: &str) -> String {
    let s = raw.trim();
    let s = s
        .strip_prefix("W/")
        .or_else(|| s.strip_prefix("w/"))
        .unwrap_or(s)
        .trim();
    s.trim_matches('"').trim().to_owned()
}

/// Compute a 64-character lowercase SHA-256 hex revision token from raw bytes.
pub fn compute_config_revision_bytes(data: &[u8]) -> String {
    sha256_hex(data)
}

/// Check whether an optional expected revision matches `current` (empty or `"*"` always passes).
pub fn is_config_revision_match(expected: Option<&str>, current: &str) -> bool {
    let Some(raw) = expected else {
        return true;
    };
    let norm = normalize_config_revision(raw);
    if norm.is_empty() || norm == "*" {
        return true;
    }
    norm == normalize_config_revision(current)
}

/// Extract `<host>:<port>` from `host`, matching Go's `gcfg.StandardSTRMHostForPort`.
/// Strips any leading `http://`/`https://` scheme, path suffix, and existing port before
/// joining with `port` (defaulting to `2083` when `port == 0`), properly bracketing IPv6 hosts.
pub fn standard_strm_host_for_port(host: &str, port: u16) -> String {
    let raw = host.trim();
    if raw.is_empty() || raw.contains("请填写") {
        return String::new();
    }
    let eff_port = if port == 0 {
        default_strm_redirect_port()
    } else {
        port
    };
    let (_, without_scheme) = strip_http_schemes(raw);
    let authority = without_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/');
    if authority.is_empty() {
        return String::new();
    }

    let bare_host = strip_authority_port(authority);
    if bare_host.is_empty() {
        return String::new();
    }
    if bare_host.contains(':') {
        format!("[{bare_host}]:{eff_port}")
    } else {
        format!("{bare_host}:{eff_port}")
    }
}

/// Resolve the effective STRM redirect base URL (no trailing slash, no double scheme):
/// - If `explicit_redirect_host` is non-empty (e.g. `strm.redirect_host`), preserves its
///   scheme (`http://` or `https://`, defaulting to `http://`) and any explicit port or path,
///   appending `:{port}` when no explicit port is present.
/// - Otherwise derives `http://<system_host>:<port>` matching Go's `Config.RedirectHostForPort`.
pub fn normalize_strm_redirect_host(
    explicit_redirect_host: &str,
    system_host: &str,
    redirect_port: u16,
) -> String {
    let eff_port = if redirect_port == 0 {
        default_strm_redirect_port()
    } else {
        redirect_port
    };

    let trimmed = explicit_redirect_host.trim().trim_end_matches('/');
    if !trimmed.is_empty() && !trimmed.contains("请填写") {
        let (scheme, rest) = strip_http_schemes(trimmed);
        let (authority, path_suffix) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
            None => (rest, ""),
        };
        let authority = authority.trim();
        if authority.is_empty() {
            return String::new();
        }
        if authority_has_port(authority) {
            return format!("{scheme}{authority}{path_suffix}");
        }
        let formatted_auth = if authority.contains(':') && !authority.starts_with('[') {
            format!("[{authority}]")
        } else {
            authority.to_owned()
        };
        return format!("{scheme}{formatted_auth}:{eff_port}{path_suffix}");
    }

    let host_port = standard_strm_host_for_port(system_host, eff_port);
    if host_port.is_empty() {
        String::new()
    } else {
        format!("http://{host_port}")
    }
}

fn strip_http_schemes(input: &str) -> (&'static str, &str) {
    let mut scheme = "http://";
    let mut rest = input.trim();
    loop {
        if rest
            .as_bytes()
            .get(..8)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
        {
            scheme = "https://";
            rest = &rest[8..];
        } else if rest
            .as_bytes()
            .get(..7)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
        {
            scheme = "http://";
            rest = &rest[7..];
        } else {
            break;
        }
    }
    (scheme, rest)
}

fn authority_has_port(authority: &str) -> bool {
    if let Some(bracket_end) = authority.find(']') {
        let after = &authority[bracket_end + 1..];
        return after
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    if authority.matches(':').count() == 1
        && let Some((_, p)) = authority.rsplit_once(':')
    {
        return !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn strip_authority_port(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return &rest[..end];
    }
    if authority.matches(':').count() == 1
        && let Some((host, p)) = authority.rsplit_once(':')
        && !p.is_empty()
        && p.bytes().all(|b| b.is_ascii_digit())
    {
        return host;
    }
    authority
}

impl HexgateConfig {
    /// Return the configured main 302 playback port from config:
    /// `system.playback_port` > `server.playback_listen_addr` > default `2083`.
    pub fn effective_playback_port(&self) -> u16 {
        if self.system.playback_port > 0 {
            return self.system.playback_port;
        }
        if let Some(port) = parse_port_from_addr(&self.server.playback_listen_addr) {
            return port;
        }
        DEFAULT_PLAYBACK_PORT
    }

    /// Return the runtime-effective main 302 playback port, honoring `HEXGATE_PLAYBACK_ADDR`
    /// env var when explicitly set to a valid port, otherwise falling back to
    /// [`Self::effective_playback_port`].
    pub fn effective_playback_port_with_env(&self) -> u16 {
        if let Ok(env_val) = std::env::var("HEXGATE_PLAYBACK_ADDR")
            && let Some(port) = parse_port_from_addr(&env_val)
        {
            return port;
        }
        self.effective_playback_port()
    }

    /// Resolve the effective STRM redirect port for `task`:
    /// explicit `task.redirect_port` (`> 0`), otherwise [`Self::effective_playback_port_with_env`].
    pub fn effective_strm_task_redirect_port(&self, task: &StrmTaskConfig) -> u16 {
        if task.redirect_port > 0 {
            task.redirect_port
        } else {
            self.effective_playback_port_with_env()
        }
    }

    /// Return Go-compatible default STRM redirect host (`http://<system.host>:<playback_port>`).
    pub fn redirect_host(&self) -> String {
        self.redirect_host_for_port(self.effective_playback_port_with_env())
    }

    /// Return Go-compatible STRM redirect host for `port` (`http://<system.host>:<port>`),
    /// defaulting `port == 0` to [`Self::effective_playback_port_with_env`],
    /// returning `""` if `system.host` is empty or a placeholder.
    pub fn redirect_host_for_port(&self, port: u16) -> String {
        let eff_port = if port > 0 {
            port
        } else {
            self.effective_playback_port_with_env()
        };
        normalize_strm_redirect_host("", &self.system.host, eff_port)
    }

    /// Resolve the effective STRM redirect host for `task`:
    /// prefers explicit `strm.redirect_host` when configured, otherwise falls back to
    /// `http://<system.host>:<effective_strm_task_redirect_port>`.
    pub fn effective_strm_redirect_host(&self, task: &StrmTaskConfig) -> String {
        normalize_strm_redirect_host(
            &self.strm.redirect_host,
            &self.system.host,
            self.effective_strm_task_redirect_port(task),
        )
    }

    /// Returns true if this config file still contains legacy embedded payment sections
    /// (`payment` or `system.payment_secret`) that should be migrated to the external
    /// `org.lux.payment-economy` plugin (ADR-059).
    pub fn has_legacy_payment_config(&self) -> bool {
        self.extra.contains_key("payment") || self.system.extra.contains_key("payment_secret")
    }

    /// Return whether either Rust `notifications` or Go `notification` is enabled.
    pub fn notifications_enabled(&self) -> bool {
        self.notifications.enabled || self.notification.enabled
    }

    /// Return all notification channels from both Rust `notifications.channels` and Go `notification`.
    pub fn effective_notification_channels(&self) -> Vec<NotificationChannelConfig> {
        let mut out = self.notifications.channels.clone();
        if out.is_empty() {
            out.extend(self.notification.to_notification_channels());
        }
        out
    }

    /// Compute an in-process SHA-256 hex revision string for this config snapshot.
    pub fn config_revision(&self) -> String {
        let yaml = serde_yaml_ng::to_string(self).unwrap_or_default();
        compute_config_revision_bytes(yaml.as_bytes())
    }

    /// Normalize legacy Go top-level sections, default bounds, aliases, and bidirectional syncs.
    pub fn normalize_legacy_fields(&mut self) {
        if let Some(admin) = &self.admin {
            if !admin.user.trim().is_empty()
                && (self.server.admin_username.trim().is_empty()
                    || self.server.admin_username == default_admin_username())
            {
                self.server.admin_username = admin.user.trim().to_owned();
            }
            if !is_masked_or_empty(&admin.password)
                && (self.server.admin_password.trim().is_empty()
                    || self.server.admin_password == default_admin_password())
            {
                self.server.admin_password = admin.password.clone();
            }
        }

        // System trusted_proxies normalization (canonicalizes "private" -> "private_ranges", dedupes)
        if !self.system.trusted_proxies.is_empty() {
            self.system.trusted_proxies = normalize_trusted_proxies(&self.system.trusted_proxies);
        }

        // Cookies normalization
        if self.cookies.cache_ttl == 0 {
            self.cookies.cache_ttl = default_cache_ttl();
        }
        if self.cookies.sticky_ttl == 0 {
            self.cookies.sticky_ttl = default_sticky_ttl();
        }
        if self.cookies.qps <= 0.0 {
            self.cookies.qps = default_qps();
        }
        if self.cookies.download_qps <= 0.0 {
            self.cookies.download_qps = default_download_qps();
        }
        if self
            .cookies
            .transfer_mode
            .trim()
            .eq_ignore_ascii_case("off")
        {
            self.cookies.transfer_mode = "off".to_owned();
        } else {
            self.cookies.transfer_mode = "on".to_owned();
        }
        self.cookies.transfer_fallback_policy =
            normalize_transfer_fallback_policy(&self.cookies.transfer_fallback_policy).to_owned();
        if !self.cookies.group_fallback_policies.is_empty() {
            let mut cleaned = BTreeMap::new();
            for (k, v) in &self.cookies.group_fallback_policies {
                let gid = k.trim();
                let p = v.trim().to_ascii_lowercase();
                if !gid.is_empty()
                    && (p == TRANSFER_FALLBACK_MAIN || p == TRANSFER_FALLBACK_STRICT_NO_MAIN)
                {
                    cleaned.insert(gid.to_owned(), p);
                }
            }
            self.cookies.group_fallback_policies = cleaned;
        }
        if self.cookies.instant_transfer_dir.trim().is_empty() {
            self.cookies.instant_transfer_dir = default_instant_transfer_dir();
        }
        normalize_cleanup_watermarks(
            &mut self.cookies.guest_cleanup_low_pct,
            &mut self.cookies.guest_cleanup_high_pct,
        );
        for guest in &mut self.cookies.guest_cookies {
            normalize_cleanup_watermarks(
                &mut guest.guest_cleanup_low,
                &mut guest.guest_cleanup_high,
            );
        }

        // OpenPlatform defaults
        if self.open_platform.client_id.trim().is_empty() {
            self.open_platform.client_id = default_open_client_id();
        }
        for acc in &mut self.open_platform.accounts {
            if acc.role.trim().is_empty() {
                acc.role = default_open_role();
            }
            let effective_uid = acc.effective_user_id();
            acc.user_id = effective_uid;
            acc.extra.remove("user_id");
        }

        // Emby defaults
        if self.emby.hexgate_strm_path.trim().is_empty() {
            self.emby.hexgate_strm_path = default_strm_dir();
        }
        if self.emby.emby_strm_path.trim().is_empty() {
            self.emby.emby_strm_path = self.emby.hexgate_strm_path.clone();
        }
        if self.emby.event_notify_events.is_empty() {
            self.emby.event_notify_events = default_emby_event_notify_events();
        }
        if self.emby.delayed_delete_days == 0 {
            self.emby.delayed_delete_days = default_delayed_delete_days();
        }
        if self.emby.delayed_delete_hours == 0
            || (self.emby.delayed_delete_days != default_delayed_delete_days()
                && self.emby.delayed_delete_hours == default_delayed_delete_hours())
        {
            self.emby.delayed_delete_hours = self.emby.delayed_delete_days * 24;
        } else if self.emby.delayed_delete_hours != default_delayed_delete_hours()
            && self.emby.delayed_delete_days == default_delayed_delete_days()
        {
            self.emby.delayed_delete_days = self.emby.delayed_delete_hours.div_ceil(24);
        }

        // Emby monitor normalization (compatible with Go check_interval/alert_threshold/risk_action)
        if self.emby_monitor.poll_interval_seconds == 0 {
            self.emby_monitor.poll_interval_seconds = default_emby_poll_secs();
        }
        if self.emby_monitor.max_concurrent_ips == 0 {
            self.emby_monitor.max_concurrent_ips = default_max_concurrent_ips();
        }
        self.emby_monitor.action =
            normalize_monitor_risk_action(&self.emby_monitor.action, "disable_user").to_owned();
        if self.emby_monitor.ipv6_prefix_length == 0 || self.emby_monitor.ipv6_prefix_length > 128 {
            self.emby_monitor.ipv6_prefix_length = default_ipv6_prefix_length();
        }
        if self.emby_monitor.concurrent_stream.max_streams == 0 {
            self.emby_monitor.concurrent_stream.max_streams = default_concurrent_max_streams();
        }
        self.emby_monitor.concurrent_stream.risk_action = normalize_monitor_risk_action(
            &self.emby_monitor.concurrent_stream.risk_action,
            "stop_session",
        )
        .to_owned();
        if self.emby_monitor.concurrent_stream.cooldown_seconds == 0 {
            self.emby_monitor.concurrent_stream.cooldown_seconds =
                default_concurrent_cooldown_secs();
        }
        self.emby_monitor.client_control.risk_action =
            normalize_monitor_risk_action(&self.emby_monitor.client_control.risk_action, "audit")
                .to_owned();
        if self.emby_monitor.client_control.cooldown_seconds == 0 {
            self.emby_monitor.client_control.cooldown_seconds =
                default_client_control_cooldown_secs();
        }

        // STRM defaults & Go `mode` ("skip"|"overwrite") vs legacy Rust `mode` ("url"|"path") compat
        if self.strm.output_dir.trim().is_empty() {
            self.strm.output_dir = default_strm_dir();
        }
        if self.strm.api_delay_ms == 0 {
            self.strm.api_delay_ms = default_strm_api_delay_ms();
        }
        if self.strm.strm_exts.is_empty() {
            self.strm.strm_exts = default_strm_exts();
        }
        if self.strm.metadata_exts.is_empty() {
            self.strm.metadata_exts = default_metadata_exts();
        }
        for task in &mut self.strm.tasks {
            task.output_dir = task.output_dir.trim().to_owned();
            let raw_mode = task.mode.trim().to_ascii_lowercase();
            let raw_conflict = task.conflict_mode.trim().to_ascii_lowercase();
            match raw_mode.as_str() {
                "overwrite" => {
                    task.mode = "overwrite".to_owned();
                    task.conflict_mode = "overwrite".to_owned();
                }
                "skip" => {
                    task.mode = "skip".to_owned();
                    if raw_conflict != "overwrite" {
                        task.conflict_mode = "skip".to_owned();
                    }
                }
                "url" | "path" => {
                    // Legacy Rust mode: preserve path format hint if strm_format was unset,
                    // then canonicalize mode to Go's skip/overwrite semantics.
                    if raw_mode == "path" && task.strm_format.trim().is_empty() {
                        task.strm_format = "path".to_owned();
                    }
                    let resolved = if raw_conflict == "overwrite" {
                        "overwrite"
                    } else {
                        "skip"
                    };
                    task.mode = resolved.to_owned();
                    task.conflict_mode = resolved.to_owned();
                }
                _ => {
                    let resolved = if raw_conflict == "overwrite" {
                        "overwrite"
                    } else {
                        "skip"
                    };
                    task.mode = resolved.to_owned();
                    task.conflict_mode = resolved.to_owned();
                }
            }
            task.strm_format = match task.strm_format.trim().to_ascii_lowercase().as_str() {
                "path" => "path".to_owned(),
                _ => "pickcode".to_owned(),
            };
            task.media_type = match task.media_type.trim().to_ascii_lowercase().as_str() {
                "movie" => "movie".to_owned(),
                "tv" => "tv".to_owned(),
                _ => "auto".to_owned(),
            };
        }

        // Upload normalization
        if self.upload.concurrency == 0 {
            self.upload.concurrency = default_upload_concurrency();
        }
        for task in &mut self.upload.tasks {
            if task.account_name.trim().is_empty()
                && let Some(legacy_cookie) = task
                    .extra
                    .get("cookie_name")
                    .and_then(serde_yaml_ng::Value::as_str)
                && !legacy_cookie.trim().is_empty()
            {
                task.account_name = legacy_cookie.trim().to_owned();
            }
            if task.conflict_mode.trim().is_empty() {
                task.conflict_mode = default_upload_conflict_mode();
            }
            task.include_exts = normalize_ext_list(&task.include_exts);
            task.exclude_exts = normalize_ext_list(&task.exclude_exts);
            task.exclude_dirs = normalize_dir_rule_list(&task.exclude_dirs);
            task.rapid_cooldown_minutes =
                normalize_rapid_cooldown_minutes(&task.rapid_cooldown_minutes);
            if !task.rapid_cooldown_mode.trim().is_empty()
                || !task.rapid_cooldown_minutes.is_empty()
            {
                task.rapid_cooldown_mode =
                    normalize_rapid_cooldown_mode(&task.rapid_cooldown_mode).to_owned();
            }
        }

        // Organizer & Category policies
        if self.organizer.tmdb_language.trim().is_empty() {
            self.organizer.tmdb_language = default_tmdb_language();
        }
        if self.organizer.region.trim().is_empty() {
            self.organizer.region = default_organizer_region();
        }
        if self.organizer.movie_template.trim().is_empty() {
            self.organizer.movie_template = default_movie_template();
        }
        if self.organizer.tv_template.trim().is_empty() {
            self.organizer.tv_template = default_tv_template();
        }
        if self.organizer.share_transfer.save_path.trim().is_empty() {
            self.organizer.share_transfer.save_path = default_transfer_inbox_dir();
        }
        self.organizer.naming.normalize();
        for task in &mut self.organizer.tasks {
            if task.task_type.trim().is_empty() {
                task.task_type = default_organizer_task_type();
            }
            if task.local_mode.trim().is_empty() {
                task.local_mode = default_organizer_local_mode();
            }
            if task.cron_expr.trim().is_empty() {
                task.cron_expr = default_organizer_cron_expr();
            }
            if task.min_video_size_mb == 0 {
                task.min_video_size_mb = default_organizer_min_video_size_mb();
            }
            let nm = task.naming_mode.trim().to_ascii_lowercase();
            task.naming_mode = match nm.as_str() {
                "global" | "custom" => nm,
                _ => String::new(),
            };
        }
        if self.movie.is_empty() {
            self.movie = default_movie_policy();
        } else if !self
            .movie
            .repair_legacy_sorted_default(&default_movie_policy())
        {
            self.movie
                .repair_legacy_sorted_default(&classic_movie_policy());
        }
        if self.tv.is_empty() {
            self.tv = default_tv_policy();
        } else if !self.tv.repair_legacy_sorted_default(&default_tv_policy()) {
            self.tv.repair_legacy_sorted_default(&classic_tv_policy());
        }

        // Subscription & bidirectional `pt_cookie_sync` synchronization
        if self.subscription.check_interval_minutes == 0 {
            self.subscription.check_interval_minutes = default_sub_interval_minutes();
        }
        if self.subscription.max_concurrency == 0 {
            self.subscription.max_concurrency = default_subscription_max_concurrency();
        }
        self.sync_pt_cookie_sync_bidirectional();

        // Plugins normalization
        for inst in &mut self.plugins.instances {
            inst.plugin_type = inst.plugin_type.trim().to_ascii_lowercase();
            inst.category = inst.normalized_category().to_owned();
            inst.name = inst.name.trim().to_owned();
            inst.base_url = inst.base_url.trim().to_owned();
            inst.root_path = inst.root_path.trim().to_owned();
            inst.stream_mode = inst.stream_mode.trim().to_owned();
            inst.host_policy.normalize();
        }

        // Go Notification defaults
        if self.notification.channel_type.trim().is_empty() {
            self.notification.channel_type = default_notification_type();
        }
        if self.notification.email.port.trim().is_empty() {
            self.notification.email.port = default_email_port();
        }
        let mut idx = 1usize;
        for b in &mut self.notification.barks {
            if b.name.trim().is_empty() {
                b.name = format!("通知 #{idx}");
            }
            idx += 1;
        }
        for w in &mut self.notification.webhooks {
            if w.name.trim().is_empty() {
                w.name = format!("通知 #{idx}");
            }
            idx += 1;
        }
        for s in &mut self.notification.serverchans {
            if s.name.trim().is_empty() {
                s.name = format!("通知 #{idx}");
            }
            idx += 1;
        }
        for wc in &mut self.notification.wechat_work_apps {
            if wc.name.trim().is_empty() {
                wc.name = format!("通知 #{idx}");
            }
            idx += 1;
        }

        // File manager, Profile, HexPool, IP Location defaults
        if self.file_manager.local_roots.is_empty() {
            self.file_manager.local_roots = default_local_roots();
        }
        if self.profile.theme.trim().is_empty() {
            self.profile.theme = default_profile_theme();
        }
        if self.profile.ui_theme.trim().is_empty() {
            self.profile.ui_theme = default_profile_ui_theme();
        }
        if self.hexpool.receive_dir.trim().is_empty() {
            self.hexpool.receive_dir = default_transfer_inbox_dir();
        }
        if self.ip_location.timeout_seconds == 0 {
            self.ip_location.timeout_seconds = default_ip_location_timeout_secs();
        }
        if self.ip_location.cache_ttl_seconds == 0 {
            self.ip_location.cache_ttl_seconds = default_ip_location_cache_ttl_secs();
        }
    }

    fn sync_pt_cookie_sync_bidirectional(&mut self) {
        let top_cfg = self.pt_cookie_sync.is_configured();
        let sub_cfg = self
            .subscription
            .pt_cookie_sync
            .as_ref()
            .is_some_and(PtCookieSyncConfig::is_configured);

        match (top_cfg, sub_cfg) {
            (false, true) => {
                if let Some(sub) = self.subscription.pt_cookie_sync.clone() {
                    self.pt_cookie_sync = sub;
                }
            }
            (true, false) => {
                self.subscription.pt_cookie_sync = Some(self.pt_cookie_sync.clone());
            }
            (true, true) => {
                if let Some(sub) = self.subscription.pt_cookie_sync.clone() {
                    merge_pt_cookie_sync_missing(&mut self.pt_cookie_sync, &sub);
                    self.subscription.pt_cookie_sync = Some(self.pt_cookie_sync.clone());
                }
            }
            (false, false) => {}
        }
    }

    /// Return a sanitized copy safe for `GET /api/config` responses without leaking raw secrets,
    /// while preserving frontend-required 115 cookie strings (for UID/device grouping),
    /// `system.webhook_api_key` (for Emby/WeChat Work copyable webhook URLs), and Bark/Webhook URLs.
    pub fn masked_for_api(&self) -> Self {
        self.masked_for_api_with_options(false)
    }

    /// Sanitize all secrets across structured fields AND recursively across all `extra` maps.
    /// When `mask_cookies` is `false` (default for [`Self::masked_for_api`]), 115 cookie strings
    /// in `cookies.main_cookies` / `cookies.guest_cookies` are preserved for frontend UID grouping
    /// (matching Go's `GET /api/config`), while passwords/tokens/API keys/payment secrets and
    /// secret keys inside `extra` maps remain masked.
    pub fn masked_for_api_with_options(&self, mask_cookies: bool) -> Self {
        let mut out = self.clone();

        mask_if_nonempty(&mut out.server.admin_password);
        mask_if_nonempty(&mut out.server.jwt_secret);
        mask_extra_map(&mut out.server.extra, true);

        if let Some(admin) = &mut out.admin {
            mask_if_nonempty(&mut admin.password);
            mask_extra_map(&mut admin.extra, true);
        }

        // Preserve `system.webhook_api_key` (Go does not mask it and the frontend embeds it
        // directly into copyable Emby Webhook and WeChat Work callback URLs).
        mask_if_nonempty(&mut out.system.shortcut_token);
        out.system.extra.remove("payment_secret");
        mask_extra_map(&mut out.system.extra, true);

        mask_if_nonempty(&mut out.emby.api_key);
        mask_if_nonempty(&mut out.emby.media_segments.todb_api_key);
        mask_extra_map(&mut out.emby.media_segments.extra, true);
        for srv in &mut out.emby.additional_servers {
            mask_if_nonempty(&mut srv.api_key);
            mask_extra_map(&mut srv.extra, true);
        }
        mask_extra_map(&mut out.emby.extra, true);

        mask_if_nonempty(&mut out.lux.api_token);
        mask_extra_map(&mut out.lux.extra, true);

        mask_if_nonempty(&mut out.organizer.tmdb_api_key);
        mask_extra_map(&mut out.organizer.share_transfer.extra, true);
        for task in &mut out.organizer.tasks {
            mask_if_nonempty(&mut task.metadata.fanart_api_key);
            mask_extra_map(&mut task.metadata.extra, true);
            mask_extra_map(&mut task.extra, true);
        }
        mask_extra_map(&mut out.organizer.extra, true);

        for acc in &mut out.cookies.main_cookies {
            if mask_cookies {
                mask_if_nonempty(&mut acc.cookie);
            }
            mask_extra_map(&mut acc.extra, true);
        }
        for acc in &mut out.cookies.guest_cookies {
            if mask_cookies {
                mask_if_nonempty(&mut acc.cookie);
            }
            mask_extra_map(&mut acc.extra, true);
        }
        mask_extra_map(&mut out.cookies.extra, true);

        mask_if_nonempty(&mut out.open_platform.client_secret);
        for acc in &mut out.open_platform.accounts {
            mask_if_nonempty(&mut acc.refresh_token);
            mask_if_nonempty(&mut acc.access_token);
            mask_extra_map(&mut acc.extra, true);
        }
        mask_extra_map(&mut out.open_platform.extra, true);

        for inst in &mut out.plugins.instances {
            mask_if_nonempty(&mut inst.password);
            mask_if_nonempty(&mut inst.token);
            mask_extra_map(&mut inst.extra, true);
            mask_extra_map(&mut inst.unknown_fields, true);
            mask_extra_map(&mut inst.host_policy.extra, true);
        }
        mask_extra_map(&mut out.plugins.extra, true);

        for ch in &mut out.notifications.channels {
            mask_if_nonempty(&mut ch.bot_token);
            mask_if_nonempty(&mut ch.send_key);
            mask_if_nonempty(&mut ch.secret);
            // Preserve webhook/endpoint URLs so notification UIs remain editable.
            mask_extra_map(&mut ch.extra, true);
        }
        mask_extra_map(&mut out.notifications.extra, true);

        // Go `notification:` section: preserve Bark/Webhook URLs (plain URL inputs in frontend,
        // unmasked in Go) while masking SMTP password, ServerChan sendkey, and WeChat Work secrets.
        mask_if_nonempty(&mut out.notification.email.password);
        mask_extra_map(&mut out.notification.email.extra, true);
        for b in &mut out.notification.barks {
            mask_extra_map(&mut b.extra, true);
        }
        for w in &mut out.notification.webhooks {
            mask_extra_map(&mut w.extra, true);
        }
        for s in &mut out.notification.serverchans {
            mask_if_nonempty(&mut s.sendkey);
            mask_extra_map(&mut s.extra, true);
        }
        for wc in &mut out.notification.wechat_work_apps {
            mask_if_nonempty(&mut wc.secret);
            mask_if_nonempty(&mut wc.token);
            mask_if_nonempty(&mut wc.encoding_aes_key);
            mask_extra_map(&mut wc.extra, true);
        }
        mask_extra_map(&mut out.notification.extra, true);

        // HexPool section
        mask_if_nonempty(&mut out.hexpool.node_token);
        mask_if_nonempty(&mut out.hexpool.apply_secret);
        mask_if_nonempty(&mut out.hexpool.callback_secret);
        mask_extra_map(&mut out.hexpool.extra, true);

        // IP Location section
        mask_if_nonempty(&mut out.ip_location.iphiofd_token);
        mask_extra_map(&mut out.ip_location.extra, true);

        // PT Cookie Sync (top-level & nested in subscription)
        mask_pt_cookie_sync(&mut out.pt_cookie_sync, true);
        if let Some(sub_sync) = &mut out.subscription.pt_cookie_sync {
            mask_pt_cookie_sync(sub_sync, true);
        }

        // Remaining nested extra maps
        mask_extra_map(&mut out.strm.life_events.extra, true);
        for t in &mut out.strm.tasks {
            mask_extra_map(&mut t.extra, true);
        }
        mask_extra_map(&mut out.strm.extra, true);

        for t in &mut out.upload.tasks {
            mask_extra_map(&mut t.extra, true);
        }
        mask_extra_map(&mut out.upload.extra, true);

        for r in &mut out.movie.0 {
            mask_extra_map(&mut r.extra, true);
        }
        for r in &mut out.tv.0 {
            mask_extra_map(&mut r.extra, true);
        }

        mask_extra_map(&mut out.subscription.seed_guard.extra, true);
        for m in &mut out.subscription.downloader_path_mappings {
            mask_extra_map(&mut m.extra, true);
        }
        for v in &mut out.subscription.rule_sets {
            mask_yaml_value(v, true);
        }
        mask_extra_map(&mut out.subscription.extra, true);

        mask_extra_map(&mut out.emby_monitor.concurrent_stream.extra, true);
        mask_extra_map(&mut out.emby_monitor.client_control.extra, true);
        for r in &mut out.emby_monitor.client_control.rules {
            mask_extra_map(&mut r.extra, true);
        }
        mask_extra_map(&mut out.emby_monitor.extra, true);

        for r in &mut out.file_manager.local_roots {
            mask_extra_map(&mut r.extra, true);
        }
        mask_extra_map(&mut out.file_manager.extra, true);
        mask_extra_map(&mut out.profile.extra, true);

        // Strip any legacy payment section from API responses (ADR-059) and recursively mask
        // remaining top-level unknown YAML sections!
        out.extra.remove("payment");
        mask_extra_map(&mut out.extra, true);
        out
    }

    /// Restore any masked (`"********"`) secret fields from `existing` so saving via
    /// `PUT /api/config` never wipes untouched masked credentials or legacy YAML sections,
    /// while explicit empty strings `""` clear the secret instead of restoring the previous value.
    pub fn merge_secrets_from(&mut self, existing: &Self) {
        // Resolve admin / server.admin_password BEFORE normalize_legacy_fields so an explicit
        // edit to server.admin_password is never overwritten by the old admin.password!
        let old_effective_pw = if !existing.server.admin_password.trim().is_empty() {
            existing.server.admin_password.as_str()
        } else {
            existing
                .admin
                .as_ref()
                .map(|a| a.password.as_str())
                .unwrap_or("")
        };

        let server_pw_default_placeholder = self.server.admin_password == default_admin_password()
            && !old_effective_pw.is_empty()
            && old_effective_pw != default_admin_password()
            && self
                .admin
                .as_ref()
                .is_some_and(|a| is_masked_sentinel(&a.password));
        let server_pw_is_new = !is_masked_or_empty(&self.server.admin_password)
            && !server_pw_default_placeholder
            && self.server.admin_password != old_effective_pw;
        let admin_pw_is_new = self.admin.as_ref().is_some_and(|a| {
            !is_masked_or_empty(&a.password)
                && a.password != old_effective_pw
                && (existing.admin.is_some() || a.password != default_admin_password())
        });

        if server_pw_is_new
            && !(self.server.admin_password == default_admin_password() && admin_pw_is_new)
        {
            // User explicitly updated server.admin_password -> propagate to admin.password too!
            if let Some(admin) = &mut self.admin {
                admin.password = self.server.admin_password.clone();
            } else if let Some(old_admin) = &existing.admin {
                let mut synced = old_admin.clone();
                synced.password = self.server.admin_password.clone();
                if !self.server.admin_username.trim().is_empty() {
                    synced.user = self.server.admin_username.clone();
                }
                self.admin = Some(synced);
            }
        } else if admin_pw_is_new {
            let new_pw = self.admin.as_ref().unwrap().password.clone();
            self.server.admin_password = new_pw;
        } else {
            if server_pw_default_placeholder {
                self.server.admin_password = old_effective_pw.to_owned();
            } else {
                restore_secret(&mut self.server.admin_password, old_effective_pw);
            }
            if let Some(admin) = &mut self.admin {
                if existing.admin.is_none()
                    && admin.password == default_admin_password()
                    && !self.server.admin_password.trim().is_empty()
                {
                    admin.password = self.server.admin_password.clone();
                } else {
                    restore_secret(&mut admin.password, old_effective_pw);
                }
            } else if let Some(old_admin) = &existing.admin
                && !self.server.admin_password.trim().is_empty()
            {
                self.admin = Some(old_admin.clone());
            }
        }
        if let (Some(admin), Some(old_admin)) = (&mut self.admin, &existing.admin) {
            restore_extra_map(&mut admin.extra, &old_admin.extra);
        }

        restore_secret(&mut self.server.jwt_secret, &existing.server.jwt_secret);
        restore_extra_map(&mut self.server.extra, &existing.server.extra);

        self.normalize_legacy_fields();

        restore_secret(
            &mut self.system.webhook_api_key,
            &existing.system.webhook_api_key,
        );
        restore_secret(
            &mut self.system.shortcut_token,
            &existing.system.shortcut_token,
        );
        restore_extra_map(&mut self.system.extra, &existing.system.extra);

        restore_secret(&mut self.emby.api_key, &existing.emby.api_key);
        restore_secret(
            &mut self.emby.media_segments.todb_api_key,
            &existing.emby.media_segments.todb_api_key,
        );
        restore_extra_map(
            &mut self.emby.media_segments.extra,
            &existing.emby.media_segments.extra,
        );
        for (idx, srv) in self.emby.additional_servers.iter_mut().enumerate() {
            let old = existing
                .emby
                .additional_servers
                .iter()
                .find(|o| {
                    (!srv.name.is_empty() && o.name == srv.name)
                        || (!srv.url.is_empty() && o.url == srv.url)
                })
                .or_else(|| existing.emby.additional_servers.get(idx));
            if let Some(old) = old {
                restore_secret(&mut srv.api_key, &old.api_key);
                restore_extra_map(&mut srv.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.emby.extra, &existing.emby.extra);

        restore_secret(&mut self.lux.api_token, &existing.lux.api_token);
        restore_extra_map(&mut self.lux.extra, &existing.lux.extra);

        restore_secret(
            &mut self.organizer.tmdb_api_key,
            &existing.organizer.tmdb_api_key,
        );
        restore_extra_map(
            &mut self.organizer.share_transfer.extra,
            &existing.organizer.share_transfer.extra,
        );
        for (idx, task) in self.organizer.tasks.iter_mut().enumerate() {
            let old = existing
                .organizer
                .tasks
                .iter()
                .find(|o| !task.name.is_empty() && o.name == task.name)
                .or_else(|| existing.organizer.tasks.get(idx));
            if let Some(old) = old {
                restore_secret(
                    &mut task.metadata.fanart_api_key,
                    &old.metadata.fanart_api_key,
                );
                restore_extra_map(&mut task.metadata.extra, &old.metadata.extra);
                restore_extra_map(&mut task.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.organizer.extra, &existing.organizer.extra);

        // Cookies: match by name first, then fall back by index so renaming an account never drops its cookie!
        for (idx, acc) in self.cookies.main_cookies.iter_mut().enumerate() {
            let old = existing
                .cookies
                .main_cookies
                .iter()
                .find(|o| !acc.name.trim().is_empty() && o.name == acc.name)
                .or_else(|| existing.cookies.main_cookies.get(idx));
            if let Some(old) = old {
                restore_secret(&mut acc.cookie, &old.cookie);
                restore_extra_map(&mut acc.extra, &old.extra);
            }
        }
        for (idx, acc) in self.cookies.guest_cookies.iter_mut().enumerate() {
            let old = existing
                .cookies
                .guest_cookies
                .iter()
                .find(|o| !acc.name.trim().is_empty() && o.name == acc.name)
                .or_else(|| existing.cookies.guest_cookies.get(idx));
            if let Some(old) = old {
                restore_secret(&mut acc.cookie, &old.cookie);
                restore_extra_map(&mut acc.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.cookies.extra, &existing.cookies.extra);

        // OpenPlatform
        restore_secret(
            &mut self.open_platform.client_secret,
            &existing.open_platform.client_secret,
        );
        for (idx, acc) in self.open_platform.accounts.iter_mut().enumerate() {
            let old = existing
                .open_platform
                .accounts
                .iter()
                .find(|o| !acc.name.trim().is_empty() && o.name == acc.name)
                .or_else(|| existing.open_platform.accounts.get(idx));
            if let Some(old) = old {
                restore_secret(&mut acc.refresh_token, &old.refresh_token);
                restore_secret(&mut acc.access_token, &old.access_token);
                let tokens_changed = (!acc.refresh_token.trim().is_empty()
                    && acc.refresh_token != old.refresh_token)
                    || (!acc.access_token.trim().is_empty()
                        && acc.access_token != old.access_token);
                let old_uid = old.effective_user_id();
                if tokens_changed {
                    // Tokens were replaced: never copy stale `old.user_id` onto the new credentials;
                    // clear it if the UI echoed back the previous UID so DualDriver115 fails closed
                    // until UID backfill verifies the new account's real UID.
                    if !old_uid.is_empty() && acc.user_id.trim() == old_uid {
                        acc.user_id.clear();
                    }
                } else if acc.user_id.trim().is_empty() && !old_uid.is_empty() {
                    acc.user_id = old_uid;
                }
                restore_extra_map(&mut acc.extra, &old.extra);
                acc.extra.remove("user_id");
            }
        }
        restore_extra_map(&mut self.open_platform.extra, &existing.open_platform.extra);

        // Plugins
        for (idx, inst) in self.plugins.instances.iter_mut().enumerate() {
            let old = existing
                .plugins
                .instances
                .iter()
                .find(|o| {
                    (!inst.id.is_empty() && o.id == inst.id)
                        || (!inst.name.is_empty() && o.name == inst.name)
                })
                .or_else(|| existing.plugins.instances.get(idx));
            if let Some(old) = old {
                restore_secret(&mut inst.password, &old.password);
                restore_secret(&mut inst.token, &old.token);
                restore_plugin_extra_map(&mut inst.extra, &old.extra);
                if inst.plugin_type.eq_ignore_ascii_case("pt") {
                    restore_pt_auto_rss_url(inst, old);
                }
                restore_extra_map(&mut inst.unknown_fields, &old.unknown_fields);
                restore_extra_map(&mut inst.host_policy.extra, &old.host_policy.extra);
            }
        }
        restore_extra_map(&mut self.plugins.extra, &existing.plugins.extra);

        // Rust notifications
        for (idx, ch) in self.notifications.channels.iter_mut().enumerate() {
            let old = existing
                .notifications
                .channels
                .iter()
                .find(|o| {
                    (!ch.id.is_empty() && o.id == ch.id)
                        || (!ch.name.is_empty() && o.name == ch.name && o.kind == ch.kind)
                })
                .or_else(|| existing.notifications.channels.get(idx));
            if let Some(old) = old {
                restore_secret(&mut ch.bot_token, &old.bot_token);
                restore_secret(&mut ch.send_key, &old.send_key);
                restore_secret(&mut ch.webhook_url, &old.webhook_url);
                restore_secret(&mut ch.secret, &old.secret);
                restore_secret(&mut ch.endpoint, &old.endpoint);
                restore_extra_map(&mut ch.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.notifications.extra, &existing.notifications.extra);

        // Go notification
        restore_secret(
            &mut self.notification.email.password,
            &existing.notification.email.password,
        );
        restore_extra_map(
            &mut self.notification.email.extra,
            &existing.notification.email.extra,
        );
        for (idx, b) in self.notification.barks.iter_mut().enumerate() {
            let old = existing
                .notification
                .barks
                .iter()
                .find(|o| !b.name.is_empty() && o.name == b.name)
                .or_else(|| existing.notification.barks.get(idx));
            if let Some(old) = old {
                restore_secret(&mut b.url, &old.url);
                restore_extra_map(&mut b.extra, &old.extra);
            }
        }
        for (idx, w) in self.notification.webhooks.iter_mut().enumerate() {
            let old = existing
                .notification
                .webhooks
                .iter()
                .find(|o| !w.name.is_empty() && o.name == w.name)
                .or_else(|| existing.notification.webhooks.get(idx));
            if let Some(old) = old {
                restore_secret(&mut w.url, &old.url);
                restore_extra_map(&mut w.extra, &old.extra);
            }
        }
        for (idx, s) in self.notification.serverchans.iter_mut().enumerate() {
            let old = existing
                .notification
                .serverchans
                .iter()
                .find(|o| !s.name.is_empty() && o.name == s.name)
                .or_else(|| existing.notification.serverchans.get(idx));
            if let Some(old) = old {
                restore_secret(&mut s.sendkey, &old.sendkey);
                restore_extra_map(&mut s.extra, &old.extra);
            }
        }
        for (idx, wc) in self.notification.wechat_work_apps.iter_mut().enumerate() {
            let old = existing
                .notification
                .wechat_work_apps
                .iter()
                .find(|o| {
                    (!wc.name.is_empty() && o.name == wc.name)
                        || (!wc.corp_id.is_empty()
                            && o.corp_id == wc.corp_id
                            && o.agent_id == wc.agent_id)
                })
                .or_else(|| existing.notification.wechat_work_apps.get(idx));
            if let Some(old) = old {
                restore_secret(&mut wc.secret, &old.secret);
                restore_secret(&mut wc.token, &old.token);
                restore_secret(&mut wc.encoding_aes_key, &old.encoding_aes_key);
                restore_extra_map(&mut wc.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.notification.extra, &existing.notification.extra);

        // HexPool
        restore_secret(&mut self.hexpool.node_token, &existing.hexpool.node_token);
        restore_secret(
            &mut self.hexpool.apply_secret,
            &existing.hexpool.apply_secret,
        );
        restore_secret(
            &mut self.hexpool.callback_secret,
            &existing.hexpool.callback_secret,
        );
        restore_extra_map(&mut self.hexpool.extra, &existing.hexpool.extra);

        // IP Location
        restore_secret(
            &mut self.ip_location.iphiofd_token,
            &existing.ip_location.iphiofd_token,
        );
        restore_extra_map(&mut self.ip_location.extra, &existing.ip_location.extra);

        // PT Cookie Sync (top-level & nested in subscription)
        let old_sync_fallback = existing
            .subscription
            .pt_cookie_sync
            .as_ref()
            .filter(|s| s.is_configured())
            .unwrap_or(&existing.pt_cookie_sync);
        restore_pt_cookie_sync(&mut self.pt_cookie_sync, &existing.pt_cookie_sync);
        restore_pt_cookie_sync(&mut self.pt_cookie_sync, old_sync_fallback);
        if let Some(sub_sync) = &mut self.subscription.pt_cookie_sync {
            restore_pt_cookie_sync(sub_sync, old_sync_fallback);
            restore_pt_cookie_sync(sub_sync, &existing.pt_cookie_sync);
        }
        self.sync_pt_cookie_sync_bidirectional();

        // Remaining nested extra maps
        restore_extra_map(
            &mut self.strm.life_events.extra,
            &existing.strm.life_events.extra,
        );
        for (idx, t) in self.strm.tasks.iter_mut().enumerate() {
            let old = existing
                .strm
                .tasks
                .iter()
                .find(|o| !t.name.is_empty() && o.name == t.name)
                .or_else(|| existing.strm.tasks.get(idx));
            if let Some(old) = old {
                restore_extra_map(&mut t.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.strm.extra, &existing.strm.extra);
        for (idx, t) in self.upload.tasks.iter_mut().enumerate() {
            let old = existing
                .upload
                .tasks
                .iter()
                .find(|o| !t.name.is_empty() && o.name == t.name)
                .or_else(|| existing.upload.tasks.get(idx));
            if let Some(old) = old {
                restore_extra_map(&mut t.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.upload.extra, &existing.upload.extra);
        restore_extra_map(
            &mut self.subscription.seed_guard.extra,
            &existing.subscription.seed_guard.extra,
        );
        restore_extra_map(&mut self.subscription.extra, &existing.subscription.extra);
        restore_extra_map(
            &mut self.emby_monitor.concurrent_stream.extra,
            &existing.emby_monitor.concurrent_stream.extra,
        );
        for (idx, r) in self
            .emby_monitor
            .client_control
            .rules
            .iter_mut()
            .enumerate()
        {
            let old = existing
                .emby_monitor
                .client_control
                .rules
                .iter()
                .find(|o| !r.name.is_empty() && o.name == r.name)
                .or_else(|| existing.emby_monitor.client_control.rules.get(idx));
            if let Some(old) = old {
                restore_extra_map(&mut r.extra, &old.extra);
            }
        }
        restore_extra_map(
            &mut self.emby_monitor.client_control.extra,
            &existing.emby_monitor.client_control.extra,
        );
        restore_extra_map(&mut self.emby_monitor.extra, &existing.emby_monitor.extra);
        for (idx, r) in self.file_manager.local_roots.iter_mut().enumerate() {
            let old = existing
                .file_manager
                .local_roots
                .iter()
                .find(|o| !r.name.is_empty() && o.name == r.name)
                .or_else(|| existing.file_manager.local_roots.get(idx));
            if let Some(old) = old {
                restore_extra_map(&mut r.extra, &old.extra);
            }
        }
        restore_extra_map(&mut self.file_manager.extra, &existing.file_manager.extra);
        restore_extra_map(&mut self.profile.extra, &existing.profile.extra);

        // Preserve unknown legacy YAML sections AND restore masked secrets within them!
        restore_extra_map(&mut self.extra, &existing.extra);
    }

    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|e| {
            HexError::Config(format!("failed to read config {}: {e}", path.display()))
        })?;
        let mut cfg: Self = serde_yaml_ng::from_str(&raw).map_err(|e| {
            HexError::Config(format!("failed to parse YAML {}: {e}", path.display()))
        })?;
        cfg.normalize_legacy_fields();
        Ok(cfg)
    }

    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load_from_file(path)
    }

    /// Atomically load the config file and compute its content SHA-256 revision under `config.yaml.lock`.
    pub fn load_with_revision(path: impl AsRef<Path>) -> Result<(Self, String)> {
        let path = path.as_ref();
        with_config_lock(path, || {
            let bytes = std::fs::read(path).map_err(|e| {
                HexError::Config(format!("failed to read config {}: {e}", path.display()))
            })?;
            let rev = compute_config_revision_bytes(&bytes);
            let raw = String::from_utf8(bytes).map_err(|e| {
                HexError::Config(format!("invalid UTF-8 in config {}: {e}", path.display()))
            })?;
            let mut cfg: Self = serde_yaml_ng::from_str(&raw).map_err(|e| {
                HexError::Config(format!("failed to parse YAML {}: {e}", path.display()))
            })?;
            cfg.normalize_legacy_fields();
            Ok((cfg, rev))
        })
    }

    /// Persist config atomically under `config.yaml.lock` (`File::lock()`), writing a `0o600`
    /// temporary file, calling `sync_all()`, and renaming into place.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        with_config_lock(path, || {
            let _ = write_config_atomic_unlocked(self, path)?;
            Ok(())
        })
    }

    /// Optimistically locked atomic save under `config.yaml.lock`.
    /// When `expected_revision` is `None`, empty, or `"*"`, skips revision checking.
    /// Returns the new SHA-256 revision hex string on success.
    pub fn save_to_file_if_match(
        &self,
        path: impl AsRef<Path>,
        expected_revision: Option<&str>,
    ) -> Result<String> {
        let path = path.as_ref();
        with_config_lock(path, || {
            let current_rev = current_file_revision_unlocked(path)?;
            if !is_config_revision_match(expected_revision, &current_rev) {
                return Err(HexError::Config(format!(
                    "config revision conflict: expected {}, current {}",
                    expected_revision.unwrap_or_default(),
                    current_rev
                )));
            }
            write_config_atomic_unlocked(self, path)
        })
    }
}

fn lock_file_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn with_config_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let lock_path = lock_file_path(path);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts.open(&lock_path).map_err(|e| {
        HexError::Config(format!(
            "failed to open config lock {}: {e}",
            lock_path.display()
        ))
    })?;
    lock_file.lock().map_err(|e| {
        HexError::Config(format!(
            "failed to lock config {}: {e}",
            lock_path.display()
        ))
    })?;
    let result = f();
    let _ = lock_file.unlock();
    result
}

fn current_file_revision_unlocked(path: &Path) -> Result<String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(compute_config_revision_bytes(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(compute_config_revision_bytes(&[]))
        }
        Err(e) => Err(HexError::Config(format!(
            "failed to read config revision {}: {e}",
            path.display()
        ))),
    }
}

fn write_config_atomic_unlocked(cfg: &HexgateConfig, path: &Path) -> Result<String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let yaml = serde_yaml_ng::to_string(cfg)
        .map_err(|e| HexError::Config(format!("failed to serialize config: {e}")))?;
    let bytes = yaml.as_bytes();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.yaml");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp.{}",
        uuid::Uuid::now_v7().simple()
    ));

    let write_res: Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut tmp_file = opts.open(&tmp_path)?;
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(compute_config_revision_bytes(bytes))
}

fn normalize_cleanup_watermarks(low: &mut u32, high: &mut u32) {
    if *low == 0 || *low >= 100 || *high <= *low || *high > 100 {
        *low = default_guest_cleanup_low();
        *high = default_guest_cleanup_high();
    }
}

fn merge_pt_cookie_sync_missing(dst: &mut PtCookieSyncConfig, src: &PtCookieSyncConfig) {
    if !dst.cookiecloud_enabled && src.cookiecloud_enabled {
        dst.cookiecloud_enabled = true;
    }
    if dst.cookiecloud_url.trim().is_empty() && !src.cookiecloud_url.trim().is_empty() {
        dst.cookiecloud_url = src.cookiecloud_url.clone();
    }
    if dst.cookiecloud_uuid.trim().is_empty() && !src.cookiecloud_uuid.trim().is_empty() {
        dst.cookiecloud_uuid = src.cookiecloud_uuid.clone();
    }
    if is_masked_sentinel(&dst.cookiecloud_password) && src.cookiecloud_password.trim().is_empty() {
        dst.cookiecloud_password.clear();
    } else if is_masked_or_empty(&dst.cookiecloud_password)
        && !is_masked_or_empty(&src.cookiecloud_password)
    {
        dst.cookiecloud_password = src.cookiecloud_password.clone();
    }
    if dst.cookiecloud_interval_min == default_cookiecloud_interval_min()
        && src.cookiecloud_interval_min != default_cookiecloud_interval_min()
        && src.cookiecloud_interval_min > 0
    {
        dst.cookiecloud_interval_min = src.cookiecloud_interval_min;
    }
    if !dst.cookiecloud_auto_create && src.cookiecloud_auto_create {
        dst.cookiecloud_auto_create = true;
    }
    if dst.cookiecloud_user_agent.trim().is_empty() && !src.cookiecloud_user_agent.trim().is_empty()
    {
        dst.cookiecloud_user_agent = src.cookiecloud_user_agent.clone();
    }
    if is_masked_sentinel(&dst.extension_sync_token) && src.extension_sync_token.trim().is_empty() {
        dst.extension_sync_token.clear();
    } else if is_masked_or_empty(&dst.extension_sync_token)
        && !is_masked_or_empty(&src.extension_sync_token)
    {
        dst.extension_sync_token = src.extension_sync_token.clone();
    }
    if !dst.extension_auto_create && src.extension_auto_create {
        dst.extension_auto_create = true;
    }
    for (k, v) in &src.extra {
        dst.extra.entry(k.clone()).or_insert_with(|| v.clone());
    }
}

fn mask_pt_cookie_sync(sync: &mut PtCookieSyncConfig, mask_cookies: bool) {
    mask_if_nonempty(&mut sync.cookiecloud_password);
    mask_if_nonempty(&mut sync.extension_sync_token);
    mask_extra_map(&mut sync.extra, mask_cookies);
}

fn restore_pt_cookie_sync(next: &mut PtCookieSyncConfig, old: &PtCookieSyncConfig) {
    restore_secret(&mut next.cookiecloud_password, &old.cookiecloud_password);
    restore_secret(&mut next.extension_sync_token, &old.extension_sync_token);
    restore_extra_map(&mut next.extra, &old.extra);
}

fn is_secret_key_for_masking(key: &str, mask_cookies: bool) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower == "token_obtained_at" || lower == "expires_in" {
        return false;
    }
    if lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("passkey")
        || lower.contains("token")
        || lower.contains("sendkey")
        || lower.contains("send_key")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("api_hash")
        || lower.contains("encoding_aes_key")
        || lower.contains("aes_key")
        || lower.contains("private_key")
        || lower.contains("access_key")
        || lower.contains("signing_key")
        || lower == "authorization"
        || lower == "pwd"
    {
        return true;
    }
    if mask_cookies
        && (lower == "cookie"
            || lower == "cookies"
            || lower.ends_with("_cookie")
            || lower.ends_with("_cookies")
            || lower.contains("raw_cookie"))
    {
        return true;
    }
    false
}

fn mask_extra_map(map: &mut BTreeMap<String, serde_yaml_ng::Value>, mask_cookies: bool) {
    for (k, v) in map.iter_mut() {
        if is_secret_key_for_masking(k, mask_cookies) {
            mask_secret_yaml_value(v, mask_cookies);
        } else {
            mask_yaml_value(v, mask_cookies);
        }
    }
}

fn mask_secret_yaml_value(v: &mut serde_yaml_ng::Value, mask_cookies: bool) {
    match v {
        serde_yaml_ng::Value::String(s) => {
            if !s.trim().is_empty() {
                *s = MASKED_SECRET_SENTINEL.to_owned();
            }
        }
        serde_yaml_ng::Value::Mapping(_) | serde_yaml_ng::Value::Sequence(_) => {
            mask_yaml_value(v, mask_cookies);
        }
        _ => {}
    }
}

fn mask_yaml_value(val: &mut serde_yaml_ng::Value, mask_cookies: bool) {
    match val {
        serde_yaml_ng::Value::Mapping(map) => {
            for (k, v) in map.iter_mut() {
                let key_str = k.as_str().unwrap_or("");
                if is_secret_key_for_masking(key_str, mask_cookies) {
                    mask_secret_yaml_value(v, mask_cookies);
                } else {
                    mask_yaml_value(v, mask_cookies);
                }
            }
        }
        serde_yaml_ng::Value::Sequence(seq) => {
            for item in seq.iter_mut() {
                mask_yaml_value(item, mask_cookies);
            }
        }
        _ => {}
    }
}

fn restore_extra_map(
    next: &mut BTreeMap<String, serde_yaml_ng::Value>,
    old: &BTreeMap<String, serde_yaml_ng::Value>,
) {
    for (k, v) in next.iter_mut() {
        if let Some(old_v) = old.get(k) {
            restore_yaml_entry(k, v, old_v);
        }
    }
    for (k, old_v) in old {
        next.entry(k.clone()).or_insert_with(|| old_v.clone());
    }
}

/// Restore masked or omitted secret keys in `PluginInstanceConfig::extra` without resurrecting
/// intentionally deleted non-secret optional fields (e.g. `proxy_url`, `rss_url`, `subgroups`,
/// `exclude_keywords`, `local_save_path`, `default_category`).
fn restore_plugin_extra_map(
    next: &mut BTreeMap<String, serde_yaml_ng::Value>,
    old: &BTreeMap<String, serde_yaml_ng::Value>,
) {
    for (k, v) in next.iter_mut() {
        if is_secret_key_for_masking(k, true)
            && v.as_str()
                .is_some_and(|s| s.trim() == CLEAR_SECRET_SENTINEL)
        {
            *v = serde_yaml_ng::Value::String(String::new());
            continue;
        }
        if let Some(old_v) = old.get(k) {
            restore_yaml_entry(k, v, old_v);
        }
    }
    for (k, old_v) in old {
        if !is_secret_key_for_masking(k, true) {
            continue;
        }
        if old_v.is_null() || old_v.as_str().is_some_and(|s| s.trim().is_empty()) {
            continue;
        }
        next.entry(k.clone()).or_insert_with(|| old_v.clone());
    }
}

/// Preserve PT plugin's auto-derived `auto_rss_url` across partial edits when `base_url` and
/// `passkey` did not change (matching Go `internal/server/plugin_api.go:154-156`).
fn restore_pt_auto_rss_url(inst: &mut PluginInstanceConfig, old: &PluginInstanceConfig) {
    let old_auto = old
        .extra
        .get("auto_rss_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if old_auto.is_empty() {
        return;
    }
    let next_auto = inst
        .extra
        .get("auto_rss_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !next_auto.is_empty() {
        return;
    }
    let old_pk = old
        .extra
        .get("passkey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let next_pk = inst
        .extra
        .get("passkey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if old
        .base_url
        .trim()
        .eq_ignore_ascii_case(inst.base_url.trim())
        && next_pk == old_pk
    {
        inst.extra.insert(
            "auto_rss_url".to_owned(),
            serde_yaml_ng::Value::String(old_auto.to_owned()),
        );
    }
}

fn restore_yaml_entry(key: &str, next: &mut serde_yaml_ng::Value, old: &serde_yaml_ng::Value) {
    if is_secret_key_for_masking(key, true) {
        if next
            .as_str()
            .is_some_and(|s| s.trim() == CLEAR_SECRET_SENTINEL)
        {
            *next = serde_yaml_ng::Value::String(String::new());
            return;
        }
        if next.as_str().is_some_and(is_masked_sentinel)
            && old.as_str().is_some_and(|s| !s.trim().is_empty())
        {
            *next = old.clone();
            return;
        }
    }
    match (next, old) {
        (serde_yaml_ng::Value::Mapping(nm), serde_yaml_ng::Value::Mapping(om)) => {
            for (k, nv) in nm.iter_mut() {
                if let Some(ov) = om.get(k) {
                    let ks = k.as_str().unwrap_or("");
                    restore_yaml_entry(ks, nv, ov);
                }
            }
        }
        (serde_yaml_ng::Value::Sequence(ns), serde_yaml_ng::Value::Sequence(os)) => {
            for (nv, ov) in ns.iter_mut().zip(os.iter()) {
                restore_yaml_entry("", nv, ov);
            }
        }
        _ => {}
    }
}

fn deserialize_string_or_int<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct StringOrIntVisitor;

    impl<'de> Visitor<'de> for StringOrIntVisitor {
        type Value = String;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string, integer, or null")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<String, E> {
            Ok(v.to_owned())
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> std::result::Result<String, E> {
            Ok(v)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<String, E> {
            Ok(v.to_string())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<String, E> {
            Ok(String::new())
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<String, E> {
            Ok(String::new())
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            d: D2,
        ) -> std::result::Result<String, D2::Error> {
            d.deserialize_any(self)
        }
    }

    deserializer.deserialize_any(StringOrIntVisitor)
}

/// Return `true` if `val` (trimmed) matches either secret mask sentinel (`"********"` or
/// `"••••••••"`).
pub fn is_secret_mask_sentinel(val: &str) -> bool {
    let t = val.trim();
    t == MASKED_SECRET_SENTINEL || t == BULLET_SECRET_SENTINEL
}

/// Restore `old_val` into `new_val` when `new_val` is empty or matches any secret mask sentinel
/// (`"********"` / `"••••••••"`), while clearing `new_val` to `""` when explicitly set to
/// `"__CLEAR__"`. Used by plugin instance partial updates (`PUT /api/plugins/.../instances/...`).
pub fn restore_secret_keep_empty(new_val: &mut String, old_val: &str) {
    let trimmed = new_val.trim();
    if trimmed == CLEAR_SECRET_SENTINEL {
        new_val.clear();
        return;
    }
    if trimmed.is_empty() || is_secret_mask_sentinel(trimmed) {
        *new_val = old_val.to_owned();
    }
}

fn mask_if_nonempty(slot: &mut String) {
    if !slot.trim().is_empty() {
        *slot = MASKED_SECRET_SENTINEL.to_owned();
    }
}

fn is_masked_sentinel(s: &str) -> bool {
    is_secret_mask_sentinel(s)
}

fn is_masked_or_empty(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || is_secret_mask_sentinel(t)
}

/// Restore `old` into `next` ONLY when `next` matches a secret mask sentinel
/// (`"********"` or `"••••••••"`). An explicit empty string `""` clears the secret instead of
/// restoring `old`.
fn restore_secret(next: &mut String, old: &str) {
    if is_secret_mask_sentinel(next) && !old.trim().is_empty() {
        *next = old.to_owned();
    }
}

pub fn extract_cookie_field(cookie: &str, key: &str) -> Option<String> {
    for part in cookie.split(';') {
        let mut iter = part.trim().splitn(2, '=');
        let k = iter.next()?.trim();
        let v = iter.next()?.trim();
        if k.eq_ignore_ascii_case(key) && !v.is_empty() {
            return Some(v.to_owned());
        }
    }
    None
}

/// Extract numeric 115 user ID prefix from Cookie UID (e.g., `"123456_A1_..."` -> `123456`).
pub fn parse_user_id_from_uid(uid: &str) -> Option<i64> {
    let trimmed = uid.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefix = trimmed.split('_').next().unwrap_or(trimmed).trim();
    prefix.parse::<i64>().ok().filter(|&id| id > 0)
}

/// Extract terminal/device ssoent segment from Cookie UID (e.g., `"123456_A1_..."` -> `"A1"`).
pub fn parse_sso_ent_from_uid(uid: &str) -> Option<String> {
    let mut parts = uid.trim().split('_');
    let _ = parts.next()?;
    let seg = parts.next()?.trim();
    if seg.is_empty() {
        None
    } else {
        Some(seg.to_ascii_uppercase())
    }
}

fn default_true() -> bool {
    true
}
fn is_true(v: &bool) -> bool {
    *v
}
fn default_naming_mode() -> String {
    "fields".to_owned()
}
fn default_naming_separator() -> String {
    " - ".to_owned()
}
fn default_season_dir_format() -> String {
    "season".to_owned()
}
fn default_tmdb_id_format() -> String {
    "tmdb".to_owned()
}
fn default_extras_dir_name() -> String {
    "extras".to_owned()
}
fn default_listen_addr() -> String {
    "0.0.0.0:2084".to_owned()
}
fn default_data_dir() -> String {
    "/data".to_owned()
}
fn default_strm_dir() -> String {
    "/strm".to_owned()
}
fn default_media_dir() -> String {
    "/media".to_owned()
}
fn default_admin_username() -> String {
    "admin".to_owned()
}
fn default_admin_password() -> String {
    "admin123".to_owned()
}
fn default_cache_ttl() -> u64 {
    1800
}
fn default_sticky_ttl() -> u64 {
    14400
}
fn default_qps() -> f64 {
    0.8
}
fn default_download_qps() -> f64 {
    1.0
}
fn default_transfer_mode() -> String {
    "on".to_owned()
}
fn default_transfer_fallback_policy() -> String {
    TRANSFER_FALLBACK_MAIN.to_owned()
}
fn default_instant_transfer_dir() -> String {
    "/Lux".to_owned()
}
fn default_coplay_copy_dir() -> String {
    "同播复制缓存".to_owned()
}
fn default_guest_cleanup_low() -> u32 {
    70
}
fn default_guest_cleanup_high() -> u32 {
    90
}
pub const DEFAULT_OPEN_CLIENT_ID: &str = "100195135";

fn default_open_client_id() -> String {
    DEFAULT_OPEN_CLIENT_ID.to_owned()
}
fn default_open_role() -> String {
    "admin".to_owned()
}
fn default_lux_url() -> String {
    "http://127.0.0.1:8097".to_owned()
}
fn default_introdb_base_url() -> String {
    "https://api.introdb.app".to_owned()
}
fn default_theintrodb_base_url() -> String {
    "https://api.theintrodb.org".to_owned()
}
fn default_detail_preheat_debounce_ms() -> u64 {
    800
}
fn default_delayed_delete_days() -> u64 {
    7
}
fn default_delayed_delete_hours() -> u64 {
    7 * 24
}
fn default_auto_delete_batch_limit_files() -> usize {
    50
}
fn default_auto_delete_batch_limit_gb() -> u64 {
    200
}
fn default_emby_event_notify_events() -> Vec<String> {
    [
        "playback.start",
        "playback.pause",
        "playback.resume",
        "playback.stop",
        "library.new",
        "library.deleted",
        "library.scan",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
fn default_strm_mode() -> String {
    "skip".to_owned()
}
fn default_strm_api_delay_ms() -> u64 {
    2000
}
fn default_life_events_poll_secs() -> u64 {
    1800
}
fn default_life_events_error_backoff_secs() -> u64 {
    30
}
fn default_life_events_init_mode() -> String {
    "latest".to_owned()
}
fn default_strm_format() -> String {
    "pickcode".to_owned()
}
fn default_strm_media_type() -> String {
    "auto".to_owned()
}
fn default_strm_redirect_port() -> u16 {
    2083
}
fn default_strm_task_index() -> i64 {
    -1
}
fn default_storage_type() -> String {
    "115".to_owned()
}
fn default_upload_concurrency() -> usize {
    2
}
fn default_upload_conflict_mode() -> String {
    "skip".to_owned()
}
fn default_tmdb_language() -> String {
    "zh-CN".to_owned()
}
fn default_organizer_region() -> String {
    "CN".to_owned()
}
fn default_transfer_inbox_dir() -> String {
    DEFAULT_TRANSFER_INBOX_DIR.to_owned()
}
fn default_organizer_task_type() -> String {
    "cloud".to_owned()
}
fn default_organizer_local_mode() -> String {
    "copy".to_owned()
}
fn default_organizer_cron_expr() -> String {
    "*/10 * * * *".to_owned()
}
fn default_organizer_min_video_size_mb() -> u64 {
    100
}
fn default_movie_template() -> String {
    "{title} ({year})/{title} ({year}){ext}".to_owned()
}
fn default_tv_template() -> String {
    "{title} ({year})/Season {season:02}/{title} S{season:02}E{episode:02}{ext}".to_owned()
}
fn default_sub_interval_minutes() -> u64 {
    30
}
fn default_feed_poll_interval_minutes() -> u64 {
    20
}
fn default_active_search_interval_minutes() -> u64 {
    5
}
fn default_stalled_minutes_before_replace() -> u64 {
    30
}
fn default_stalled_minutes_before_fallback() -> u64 {
    120
}
fn default_pt_search_mode() -> String {
    "initial_then_rss".to_owned()
}
fn default_subscription_max_concurrency() -> usize {
    2
}
fn default_emby_poll_secs() -> u64 {
    10
}
fn default_max_concurrent_ips() -> usize {
    2
}
fn default_monitor_action() -> String {
    "disable_user".to_owned()
}
fn default_ipv6_prefix_length() -> u8 {
    64
}
fn default_concurrent_max_streams() -> usize {
    1
}
fn default_concurrent_risk_action() -> String {
    "stop_session".to_owned()
}
fn default_concurrent_cooldown_secs() -> u64 {
    60
}
fn default_client_control_risk_action() -> String {
    "audit".to_owned()
}
fn default_client_control_cooldown_secs() -> u64 {
    300
}
fn default_cookiecloud_interval_min() -> u64 {
    60
}
fn default_notification_type() -> String {
    "all".to_owned()
}
fn default_email_port() -> String {
    "587".to_owned()
}
fn default_go_notification_events() -> Vec<String> {
    [
        "playback",
        "strm",
        "organizer",
        "upload",
        "resource_subscriber",
        "account",
        "emby",
        "system",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
fn deserialize_go_notification_events<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Vec<String>>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(default_go_notification_events))
}
fn default_hexpool_auto_sync_interval_min() -> u64 {
    1440
}
fn default_hexpool_assist_max_qps() -> f64 {
    0.2
}
fn default_hexpool_assist_max_per_hour() -> u32 {
    60
}
fn default_hexpool_assist_max_per_day() -> u32 {
    300
}
fn default_hexpool_assist_max_concurrency() -> usize {
    2
}
fn default_ip_location_provider() -> String {
    "auto".to_owned()
}
fn default_ip_location_timeout_secs() -> u64 {
    10
}
fn default_ip_location_cache_ttl_secs() -> u64 {
    86400
}
fn default_ip_location_cache_ttl_days() -> u32 {
    30
}
fn default_profile_theme() -> String {
    "dark".to_owned()
}
fn default_profile_ui_theme() -> String {
    "default".to_owned()
}
fn default_local_roots() -> Vec<LocalRootConfig> {
    vec![
        LocalRootConfig {
            name: "媒体目录".to_owned(),
            path: "/media".to_owned(),
            extra: BTreeMap::new(),
        },
        LocalRootConfig {
            name: "STRM目录".to_owned(),
            path: "/strm".to_owned(),
            extra: BTreeMap::new(),
        },
    ]
}
/// Default fine-grained regional movie category policy (ordered top-down).
pub fn default_movie_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "日本动画电影".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "华语动画电影".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "CN,HK,TW".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美动画电影".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "US,GB,UK,FR,DE,CA,AU,ES,IT,IE,BE,NL,DK,SE,NO,FI,NZ".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "动画电影".to_owned(),
            genre_ids: "16".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "纪录电影".to_owned(),
            genre_ids: "99".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "华语电影".to_owned(),
            original_language: "zh,cn,bo,za".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日韩电影".to_owned(),
            origin_country: "JP,KR,KP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美电影".to_owned(),
            origin_country: "US,GB,UK,CA,AU,NZ,FR,DE,ES,IT,NL,BE,PT,SE,NO,DK,FI,IE,CH,AT,PL,CZ,RU"
                .to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "外语电影".to_owned(),
            ..Default::default()
        },
    ])
}

/// Default fine-grained regional TV category policy (ordered top-down).
pub fn default_tv_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "国漫".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日番".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美动画".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "US,GB,UK,CA,AU,FR,DE,ES,IT,IE,BE,NL,SE,NO,DK,FI,NZ".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "其他动画".to_owned(),
            genre_ids: "16".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "纪录片".to_owned(),
            genre_ids: "99".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "儿童".to_owned(),
            genre_ids: "10762".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "综艺".to_owned(),
            genre_ids: "10764,10767".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "港台剧".to_owned(),
            origin_country: "HK,TW".to_owned(),
            exclude_origin_country: "CN".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "国产剧".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "美剧".to_owned(),
            origin_country: "US,CA".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "英剧".to_owned(),
            origin_country: "GB,UK,IE,AU,NZ".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧洲剧".to_owned(),
            origin_country: "FR,DE,ES,IT,NL,BE,PT,RU,SE,NO,DK,FI,PL,CH,AT,CZ,TR".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日剧".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "韩剧".to_owned(),
            origin_country: "KR,KP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "东南亚剧".to_owned(),
            origin_country: "TH,SG,MY,ID,VN,PH,IN".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "未分类".to_owned(),
            ..Default::default()
        },
    ])
}

/// Classic compact movie category policy (original 3-category preset).
pub fn classic_movie_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "动画电影".to_owned(),
            genre_ids: "16".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "华语电影".to_owned(),
            original_language: "zh,cn,bo,za".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "外语电影".to_owned(),
            ..Default::default()
        },
    ])
}

/// Classic compact TV category policy (original 9-category preset).
pub fn classic_tv_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "国漫".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日番".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "纪录片".to_owned(),
            genre_ids: "99".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "儿童".to_owned(),
            genre_ids: "10762".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "综艺".to_owned(),
            genre_ids: "10764,10767".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "国产剧".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美剧".to_owned(),
            origin_country: "US,FR,GB,DE,ES,IT,NL,PT,RU,UK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日韩剧".to_owned(),
            origin_country: "JP,KP,KR,TH,IN,SG".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "未分类".to_owned(),
            ..Default::default()
        },
    ])
}

/// Multi-level nested + 4K quality movie category preset.
pub fn nested_movie_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "4K 电影专区".to_owned(),
            folder: "4K电影".to_owned(),
            resolution: "2160p,4K".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日本动画电影".to_owned(),
            folder: "动画电影/日本动画".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "华语动画电影".to_owned(),
            folder: "动画电影/华语动画".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "CN,HK,TW".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "其他动画电影".to_owned(),
            folder: "动画电影/欧美及其他".to_owned(),
            genre_ids: "16".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "纪录电影".to_owned(),
            folder: "纪录电影".to_owned(),
            genre_ids: "99".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "华语电影".to_owned(),
            folder: "华语电影".to_owned(),
            original_language: "zh,cn,bo,za".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美电影".to_owned(),
            folder: "外语电影/欧美".to_owned(),
            origin_country: "US,GB,UK,CA,AU,NZ,FR,DE,ES,IT,NL,BE,PT,SE,NO,DK,FI,IE,CH,AT,PL,CZ,RU"
                .to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日韩电影".to_owned(),
            folder: "外语电影/日韩".to_owned(),
            origin_country: "JP,KR,KP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "其他外语电影".to_owned(),
            folder: "外语电影/其他".to_owned(),
            ..Default::default()
        },
    ])
}

/// Multi-level nested TV category preset (grouping anime / dramas / docs cleanly).
pub fn nested_tv_policy() -> CategoryPolicyConfig {
    CategoryPolicyConfig(vec![
        CategoryRuleConfig {
            name: "国漫".to_owned(),
            folder: "动漫/国漫".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日番".to_owned(),
            folder: "动漫/日番".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧美动画".to_owned(),
            folder: "动漫/欧美动画".to_owned(),
            genre_ids: "16".to_owned(),
            origin_country: "US,GB,UK,CA,AU,FR,DE,ES,IT,IE,BE,NL,SE,NO,DK,FI,NZ".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "其他动画".to_owned(),
            folder: "动漫/其他动画".to_owned(),
            genre_ids: "16".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "纪录片".to_owned(),
            folder: "纪录与综艺/纪录片".to_owned(),
            genre_ids: "99".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "综艺".to_owned(),
            folder: "纪录与综艺/综艺".to_owned(),
            genre_ids: "10764,10767".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "儿童".to_owned(),
            folder: "儿童".to_owned(),
            genre_ids: "10762".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "港台剧".to_owned(),
            folder: "华语剧/港台剧".to_owned(),
            origin_country: "HK,TW".to_owned(),
            exclude_origin_country: "CN".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "国产剧".to_owned(),
            folder: "华语剧/国产剧".to_owned(),
            origin_country: "CN,TW,HK".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "美剧".to_owned(),
            folder: "欧美剧/美剧".to_owned(),
            origin_country: "US,CA".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "英剧".to_owned(),
            folder: "欧美剧/英剧".to_owned(),
            origin_country: "GB,UK,IE,AU,NZ".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "欧洲剧".to_owned(),
            folder: "欧美剧/欧洲剧".to_owned(),
            origin_country: "FR,DE,ES,IT,NL,BE,PT,RU,SE,NO,DK,FI,PL,CH,AT,CZ,TR".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "日剧".to_owned(),
            folder: "亚洲剧/日剧".to_owned(),
            origin_country: "JP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "韩剧".to_owned(),
            folder: "亚洲剧/韩剧".to_owned(),
            origin_country: "KR,KP".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "东南亚剧".to_owned(),
            folder: "亚洲剧/东南亚剧".to_owned(),
            origin_country: "TH,SG,MY,ID,VN,PH,IN".to_owned(),
            ..Default::default()
        },
        CategoryRuleConfig {
            name: "未分类".to_owned(),
            ..Default::default()
        },
    ])
}
fn default_strm_exts() -> Vec<String> {
    [
        ".mkv", ".mp4", ".avi", ".mov", ".wmv", ".webm", ".m4v", ".ts", ".m2ts", ".iso", ".mp3",
        ".flac", ".wav", ".aac", ".ogg", ".wma", ".m4a", ".ape", ".opus", ".alac", ".dsf", ".dff",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
fn default_metadata_exts() -> Vec<String> {
    [
        ".ass", ".srt", ".ssa", ".sub", ".idx", ".vtt", ".nfo", ".jpg", ".jpeg", ".png",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_temp_dir(label: &str) -> PathBuf {
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = base.join(format!(
            "hexgate-core-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_uid_and_sso_ent() {
        assert_eq!(parse_user_id_from_uid("987654_A1_1700000000"), Some(987654));
        assert_eq!(
            parse_sso_ent_from_uid("987654_a1_1700000000").as_deref(),
            Some("A1")
        );
        assert_eq!(parse_user_id_from_uid(""), None);
    }

    #[test]
    fn parses_cookie_account_quota_key() {
        let acc = CookieAccount {
            name: "main".into(),
            enabled: true,
            cookie: "CID=abc; UID=123456_A1_999; SEID=xyz".into(),
            daily_budget: 0,
            ..Default::default()
        };
        assert_eq!(acc.quota_key(), "uid:123456");
        assert_eq!(acc.safe_uid_hint(), "UID=123456_A1_***");
    }

    #[test]
    fn all_default_structs_have_nonzero_sane_defaults() {
        let cfg = HexgateConfig::default();
        assert_eq!(cfg.upload.concurrency, 2);
        assert!(cfg.upload.rapid_first);
        assert!(!cfg.organizer.movie_template.is_empty());
        assert!(!cfg.organizer.tv_template.is_empty());
        assert_eq!(cfg.organizer.tmdb_language, "zh-CN");
        assert_eq!(cfg.organizer.region, "CN");
        assert!(cfg.subscription.enabled);
        assert!(cfg.subscription.check_interval_minutes > 0);
        assert_eq!(cfg.subscription.max_concurrency, 2);
        assert_eq!(cfg.open_platform.client_id, "100195135");
        assert_eq!(cfg.emby.hexgate_strm_path, "/strm");
        assert!(cfg.emby.playback_preheat_enabled);
        assert!(cfg.emby.detail_preheat_enabled);
        assert_eq!(cfg.emby.detail_preheat_debounce_ms, 800);
        assert!(cfg.emby.media_segments.enabled);
        assert!(cfg.emby.media_segments.merge_chapters);
        assert_eq!(cfg.lux.url, "http://127.0.0.1:8097");
        assert!(cfg.lux.trigger_incremental_scan);
        assert_eq!(cfg.emby_monitor.ipv6_prefix_length, 64);
        assert_eq!(cfg.emby_monitor.poll_interval_seconds, 10);
        assert_eq!(cfg.emby_monitor.max_concurrent_ips, 2);
        assert!(!cfg.movie.is_empty());
        assert!(!cfg.tv.is_empty());
        assert!(CookieAccount::default().enabled);
        assert_eq!(OpenPlatformAccount::default().role, "admin");
        assert!(OpenPlatformAccount::default().enabled);
        assert!(PluginInstanceConfig::default().enabled);
        assert!(NotificationChannelConfig::default().enabled);
        assert_eq!(StrmTaskConfig::default().mode, "skip");
        assert_eq!(StrmTaskConfig::default().strm_format, "pickcode");
        assert_eq!(StrmTaskConfig::default().redirect_port, 0);
        assert_eq!(StrmTaskConfig::default().effective_redirect_port(), 2083);
        assert!(StrmTaskConfig::default().clean_orphans);
        assert_eq!(UploadTaskConfig::default().conflict_mode, "skip");
        assert!(UploadTaskConfig::default().enabled);
        assert_eq!(UploadTaskConfig::default().strm_task_index, -1);
        assert_eq!(OrganizerTaskConfig::default().strm_task_index, -1);
        assert_eq!(HexPoolConfig::default().auto_sync_interval_min, 1440);
        assert_eq!(IpLocationConfig::default().cache_ttl_days, 30);
        assert_eq!(FileManagerConfig::default().local_roots.len(), 2);
    }

    #[test]
    fn loads_legacy_go_admin_preserves_extra_and_masks_secrets() {
        let raw = r#"
admin:
  user: superadmin
  password: secret-go-password
emby:
  url: http://127.0.0.1:8096
  api_key: emby-secret-key
legacy_section:
  keep_me: true
  nested:
    app_secret: raw-nested-secret
    callback_secret: raw-cb-secret
    node_token: raw-node-tok
    apply_secret: raw-apply-sec
    encoding_aes_key: raw-aes-key
    sendkey: raw-sendkey
    cookie: UID=1_A1_2; CID=raw
"#;
        let mut cfg: HexgateConfig = serde_yaml_ng::from_str(raw).unwrap();
        cfg.normalize_legacy_fields();
        assert_eq!(cfg.server.admin_username, "superadmin");
        assert_eq!(cfg.server.admin_password, "secret-go-password");
        assert!(cfg.extra.contains_key("legacy_section"));

        let masked = cfg.masked_for_api();
        assert_eq!(masked.server.admin_password, MASKED_SECRET_SENTINEL);
        assert_eq!(masked.emby.api_key, MASKED_SECRET_SENTINEL);
        let masked_yaml = serde_yaml_ng::to_string(&masked).unwrap();
        for leaked in [
            "raw-nested-secret",
            "raw-cb-secret",
            "raw-node-tok",
            "raw-apply-sec",
            "raw-aes-key",
            "raw-sendkey",
            "CID=raw",
        ] {
            assert!(
                !masked_yaml.contains(leaked),
                "masked_for_api leaked {leaked} in:\n{masked_yaml}"
            );
        }

        let mut edited = masked.clone();
        edited.emby.url = "http://10.0.0.2:8096".into();
        edited.extra.clear();
        edited.merge_secrets_from(&cfg);
        assert_eq!(edited.server.admin_password, "secret-go-password");
        assert_eq!(edited.emby.api_key, "emby-secret-key");
        assert_eq!(edited.emby.url, "http://10.0.0.2:8096");
        assert!(edited.extra.contains_key("legacy_section"));
    }

    #[test]
    fn changing_server_admin_password_never_rolls_back_to_old_admin_password() {
        let raw = r#"
admin:
  user: superadmin
  password: old-go-password
"#;
        let mut existing: HexgateConfig = serde_yaml_ng::from_str(raw).unwrap();
        existing.normalize_legacy_fields();
        assert_eq!(existing.server.admin_password, "old-go-password");

        let mut edited = existing.masked_for_api();
        assert_eq!(edited.server.admin_password, MASKED_SECRET_SENTINEL);
        assert_eq!(
            edited.admin.as_ref().unwrap().password,
            MASKED_SECRET_SENTINEL
        );

        // User edits server.admin_password in the UI while admin.password remains masked
        edited.server.admin_password = "brand-new-password-2026".into();
        edited.merge_secrets_from(&existing);

        assert_eq!(edited.server.admin_password, "brand-new-password-2026");
        assert_eq!(
            edited.admin.as_ref().unwrap().password,
            "brand-new-password-2026"
        );
    }

    #[test]
    fn renaming_cookie_account_falls_back_by_index_and_preserves_secret() {
        let mut existing = HexgateConfig::default();
        existing.cookies.main_cookies.push(CookieAccount {
            name: "old-name".into(),
            cookie: "UID=42_A1_1; CID=secret-cid; SEID=secret-seid".into(),
            ..Default::default()
        });

        // Default masked_for_api() preserves 115 cookie strings (for frontend UID/device grouping)
        // while masking other high-security secrets.
        existing.emby.api_key = "emby-secret".into();
        let api_view = existing.masked_for_api();
        assert_eq!(
            api_view.cookies.main_cookies[0].cookie,
            "UID=42_A1_1; CID=secret-cid; SEID=secret-seid"
        );
        assert_eq!(api_view.emby.api_key, MASKED_SECRET_SENTINEL);

        // Strict masked_for_api_with_options(true) masks 115 cookies too, and renaming still
        // restores the previous cookie when the mask sentinel is returned.
        let mut edited = existing.masked_for_api_with_options(true);
        assert_eq!(
            edited.cookies.main_cookies[0].cookie,
            MASKED_SECRET_SENTINEL
        );
        edited.cookies.main_cookies[0].name = "renamed-main".into();
        edited.merge_secrets_from(&existing);

        assert_eq!(
            edited.cookies.main_cookies[0].cookie,
            "UID=42_A1_1; CID=secret-cid; SEID=secret-seid"
        );
    }

    #[test]
    fn go_yaml_round_trip_preserves_all_known_and_unknown_nested_fields() {
        let raw = r#"
admin:
  user: go-admin
  password: go-password
  admin_unknown: 123
cookies:
  transfer_mode: "on"
  transfer_fallback_policy: strict_no_main
  group_fallback_policies:
    grp1: strict_no_main
  daily_budget: 500
  max_read_slots: 4
  binding_generation_high_water: 9
  nested_cookie_future_flag: keep_me
  main_cookies:
    - name: 主号
      enabled: true
      cookie: "UID=1001_A1_1; CID=c1; SEID=s1"
      load_balance_enabled: true
      public_pool_scope: groups
      owner_emby_user_id: emby-u1
      personal_transfer_enabled: true
      account_future_field: keep_account
open_platform:
  client_id: "999"
  client_secret: open-sec
  redirect_uri: https://example.com/cb
  accounts:
    - name: open1
      enabled: true
      role: guest
      refresh_token: rt-1
      access_token: at-1
      expires_in: 7200
      token_obtained_at: 1700000000
system:
  host: 192.168.1.10
  trusted_proxies:
    - "192.168.1.1/32, private"
  webhook_api_key: hook-only-key
  shortcut_token: sc-tok
  sys_future_field: keep_sys
emby:
  url: http://emby:8096
  api_key: emby-key
  detail_preheat_delay_ms: 1200
  delayed_delete_enabled: true
  delayed_delete_days: 14
  additional_servers:
    - name: SubEmby
      enabled: true
      url: http://emby2:8096
      api_key: sub-key
      port: 2077
  media_segments:
    enabled: true
    todb_base_url: https://custom.todb
    todb_api_key: todb-sec
    merge_chapters: true
emby_monitor:
  enabled: true
  check_interval: 15
  alert_threshold: 3
  risk_action: stop_session
  whitelist:
    - admin-user
  ipv6_prefix_length: 56
  concurrent_stream:
    enabled: true
    max_streams: 2
    risk_action: stop_session
    cooldown_seconds: 90
  client_control:
    enabled: true
    risk_action: audit
    rules:
      - name: BlockBadClient
        enabled: true
        match:
          - badclient
strm:
  output_dir: /strm-custom
  api_delay_ms: 1500
  life_events:
    enabled: true
    poll_interval_seconds: 600
    error_backoff_seconds: 45
    init_mode: latest
  tasks:
    - name: 剧集
      path: /Media/TV
      mode: overwrite
      driver_name: 主号
      schedule: true
      cron_expr: "0 */2 * * *"
      media_type: tv
      redirect_port: 2077
      hexpool_exclude: true
upload:
  tasks:
    - name: 自动上传
      local_path: /downloads
      remote_path: /Inbox
      driver_name: 主号
      conflict_mode: overwrite
      include_exts: ["mkv", ".mp4"]
      exclude_dirs: ["/@eaDir/"]
      rapid_upload: true
      rapid_cooldown_mode: deferred
      rapid_cooldown_minutes: [30, 90]
      generate_strm: true
      strm_task_index: 1
organizer:
  tmdb_api_key: tmdb-sec
  language: en-US
  region: US
  tasks:
    - name: 每日整理
      task_type: local
      local_mode: hardlink
      source_path: /downloads
      movie_dest_path: /media/movies
      tv_dest_path: /media/tv
      driver_name: 主号
      auto_generate_strm: true
      strm_task_index: 0
      schedule: true
      cron_expr: "*/15 * * * *"
      min_video_size_mb: 200
      metadata:
        enabled: true
        nfo: true
        fanart_api_key: fanart-sec
movie:
  动画电影:
    genre_ids: "16"
  外语电影: {}
subscription:
  pt_search_mode: rss_only
  default_delivery_order:
    - cloud
    - pt
  pt_cookie_sync:
    cookiecloud_enabled: true
    cookiecloud_url: https://cc.example.com
    cookiecloud_uuid: cc-uuid
    cookiecloud_password: cc-pass
    extension_sync_token: ext-tok
notification:
  enabled: true
  events: ["strm", "emby"]
  barks:
    - enabled: true
      url: https://api.day.app/bark-secret-key
  serverchans:
    - enabled: true
      sendkey: SCT-secret-key
  wechat_work_apps:
    - enabled: true
      corp_id: ww1
      agent_id: "100001"
      secret: wecom-secret
      token: wecom-tok
      encoding_aes_key: wecom-aes-key
payment:
  enabled: true
  support_contact: "@admin"
  xorpay:
    aid: "12345"
    app_secret: xorpay-secret
    pay_type: native
hexpool:
  enabled: true
  pool_url: https://pool.example.com
  node_id: node-1
  node_token: pool-node-token
  apply_secret: pool-apply-secret
  callback_secret: pool-cb-secret
  publish_enabled: true
  auto_sync: true
ip_location:
  use_geocache: true
  timeout: 12
  cache_ttl: 3600
  iphiofd_token: iph-tok
file_manager:
  local_roots:
    - name: Downloads
      path: /downloads
profile:
  display_name: Qoo
  avatar_url: https://example.com/a.png
  bio: media hub
  theme: light
plugins:
  instances:
    - name: alist-1
      type: openlist
      enabled: true
      base_url: http://127.0.0.1:5244
      root_path: /Media
      stream_mode: proxy
      insecure_tls: true
      token: alist-tok
      host_policy:
        qps: 1.5
        max_concurrent: 3
        priority: 10
      extra:
        api_key: plugin-extra-secret
      plugin_future_field: keep_plugin
"#;
        let dir = test_temp_dir("roundtrip");
        let path = dir.join("config.yaml");
        std::fs::write(&path, raw).unwrap();

        let (cfg, rev1) = HexgateConfig::load_with_revision(&path).unwrap();
        assert_eq!(cfg.cookies.transfer_fallback_policy, "strict_no_main");
        assert_eq!(cfg.cookies.extra["nested_cookie_future_flag"], "keep_me");
        assert_eq!(
            cfg.cookies.main_cookies[0].extra["account_future_field"],
            "keep_account"
        );
        assert_eq!(cfg.emby.detail_preheat_debounce_ms, 1200);
        assert_eq!(cfg.emby.additional_servers[0].port, 2077);
        assert_eq!(
            cfg.emby.media_segments.theintrodb_base_url,
            "https://custom.todb"
        );
        assert_eq!(cfg.emby_monitor.poll_interval_seconds, 15);
        assert_eq!(cfg.emby_monitor.max_concurrent_ips, 3);
        assert_eq!(cfg.emby_monitor.action, "stop_session");
        assert_eq!(cfg.emby_monitor.ipv6_prefix_length, 56);
        assert_eq!(cfg.strm.tasks[0].storage_name, "主号");
        assert_eq!(cfg.strm.tasks[0].mode, "overwrite");
        assert_eq!(cfg.strm.tasks[0].redirect_port, 2077);
        assert_eq!(cfg.upload.tasks[0].local_dir, "/downloads");
        assert_eq!(cfg.upload.tasks[0].remote_dir, "/Inbox");
        assert_eq!(cfg.upload.tasks[0].account_name, "主号");
        assert_eq!(cfg.upload.tasks[0].include_exts, vec![".mkv", ".mp4"]);
        assert_eq!(cfg.upload.tasks[0].exclude_dirs, vec!["@eaDir"]);
        assert_eq!(cfg.organizer.tmdb_language, "en-US");
        assert_eq!(cfg.organizer.tasks[0].local_mode, "hardlink");
        assert_eq!(cfg.movie.rules().len(), 2);
        assert_eq!(cfg.movie.rules()[0].name, "动画电影");
        assert_eq!(cfg.subscription.delivery_order, vec!["cloud", "pt"]);
        // Bidirectional pt_cookie_sync synced from subscription -> top-level!
        assert!(cfg.pt_cookie_sync.cookiecloud_enabled);
        assert_eq!(cfg.pt_cookie_sync.cookiecloud_password, "cc-pass");
        assert_eq!(cfg.pt_cookie_sync.extension_sync_token, "ext-tok");
        assert_eq!(cfg.profile.nickname, "Qoo");
        assert_eq!(cfg.plugins.instances[0].root_path, "/Media");
        assert_eq!(cfg.plugins.instances[0].host_policy.max_concurrent, 3);
        assert_eq!(
            cfg.plugins.instances[0].unknown_fields["plugin_future_field"],
            "keep_plugin"
        );

        // Legacy payment YAML section loads without breaking startup (ADR-059) and is
        // completely stripped from `masked_for_api()` responses so secrets never leak.
        assert!(cfg.has_legacy_payment_config());

        // Masking must redact ALL high-security secrets across notification/hexpool/plugins/etc.,
        // while preserving 115 cookie strings, system.webhook_api_key, and Bark/Webhook URLs for frontend UIs.
        let masked_cfg = cfg.masked_for_api();
        assert!(!masked_cfg.has_legacy_payment_config());
        assert_eq!(masked_cfg.system.webhook_api_key, "hook-only-key");
        assert_eq!(
            masked_cfg.cookies.main_cookies[0].cookie,
            "UID=1001_A1_1; CID=c1; SEID=s1"
        );
        assert_eq!(
            masked_cfg.notification.barks[0].url,
            "https://api.day.app/bark-secret-key"
        );
        let masked_yaml = serde_yaml_ng::to_string(&masked_cfg).unwrap();
        for secret in [
            "go-password",
            "open-sec",
            "sc-tok",
            "emby-key",
            "sub-key",
            "todb-sec",
            "tmdb-sec",
            "fanart-sec",
            "cc-pass",
            "ext-tok",
            "SCT-secret-key",
            "wecom-secret",
            "wecom-tok",
            "wecom-aes-key",
            "xorpay-secret",
            "pool-node-token",
            "pool-apply-secret",
            "pool-cb-secret",
            "iph-tok",
            "alist-tok",
            "plugin-extra-secret",
        ] {
            assert!(
                !masked_yaml.contains(secret),
                "secret {secret:?} leaked in masked_for_api!"
            );
        }

        // Save with optimistic lock (stripping W/ and quotes) + reload verifies zero field loss!
        let rev2 = cfg
            .save_to_file_if_match(&path, Some(&format!(r#"W/"{rev1}""#)))
            .unwrap();
        assert!(cfg.save_to_file_if_match(&path, Some("stale-rev")).is_err());
        assert_ne!(rev2, "");

        let reloaded = HexgateConfig::load_from_file(&path).unwrap();
        assert_eq!(
            reloaded.cookies.extra["nested_cookie_future_flag"],
            "keep_me"
        );
        assert_eq!(
            reloaded.cookies.main_cookies[0].extra["account_future_field"],
            "keep_account"
        );
        assert_eq!(reloaded.system.extra["sys_future_field"], "keep_sys");
        assert_eq!(
            reloaded.plugins.instances[0].unknown_fields["plugin_future_field"],
            "keep_plugin"
        );
        assert_eq!(reloaded.admin.as_ref().unwrap().extra["admin_unknown"], 123);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trusted_proxies_validation_rejects_wildcard() {
        let mut cfg = HexgateConfig::default();
        cfg.system.trusted_proxies = vec!["192.168.1.1/32, private".into()];
        cfg.normalize_legacy_fields();
        assert_eq!(
            cfg.system.trusted_proxies,
            vec!["192.168.1.1/32", "private_ranges"]
        );
        assert!(cfg.system.validate_trusted_proxies().is_ok());

        cfg.system.trusted_proxies.push("*".into());
        assert!(cfg.system.validate_trusted_proxies().is_err());
    }

    #[test]
    fn supports_bidirectional_pt_cookie_sync_and_category_json_array() {
        // Top-level pt_cookie_sync -> subscription.pt_cookie_sync
        let mut cfg = HexgateConfig::default();
        cfg.pt_cookie_sync.cookiecloud_enabled = true;
        cfg.pt_cookie_sync.cookiecloud_url = "https://cc.local".into();
        cfg.pt_cookie_sync.extension_sync_token = "tok-top".into();
        cfg.normalize_legacy_fields();
        let nested = cfg.subscription.pt_cookie_sync.as_ref().unwrap();
        assert!(nested.cookiecloud_enabled);
        assert_eq!(nested.cookiecloud_url, "https://cc.local");
        assert_eq!(nested.extension_sync_token, "tok-top");

        // CategoryPolicyConfig deserializes from JSON array as well as YAML mapping
        let from_json: CategoryPolicyConfig =
            serde_json::from_str(r#"[{"name":"动画电影","genre_ids":"16"},{"name":"外语电影"}]"#)
                .unwrap();
        assert_eq!(from_json.rules().len(), 2);
        assert_eq!(from_json.rules()[0].name, "动画电影");
        assert_eq!(from_json.rules()[0].genre_ids, "16");

        // Legacy Rust strm task mode="url" with strm_format="path" normalizes cleanly
        let mut strm_cfg: HexgateConfig = serde_yaml_ng::from_str(
            r#"
strm:
  tasks:
    - name: legacy
      path: /Media
      mode: url
      strm_format: path
"#,
        )
        .unwrap();
        strm_cfg.normalize_legacy_fields();
        assert_eq!(strm_cfg.strm.tasks[0].mode, "skip");
        assert_eq!(strm_cfg.strm.tasks[0].strm_format, "path");
        assert!(strm_cfg.strm.tasks[0].is_skip_mode());
    }

    #[test]
    fn concurrent_locked_saves_produce_valid_atomic_config_with_0600_mode() {
        let dir = test_temp_dir("concurrent-save");
        let path = dir.join("config.yaml");

        std::thread::scope(|s| {
            for i in 0..8usize {
                let path_ref = &path;
                s.spawn(move || {
                    let mut cfg = HexgateConfig::default();
                    cfg.system.host = format!("10.0.0.{i}");
                    cfg.save_to_file(path_ref).unwrap();
                });
            }
        });

        let loaded = HexgateConfig::load_from_file(&path).unwrap();
        assert!(loaded.system.host.starts_with("10.0.0."));
        assert!(dir.join("config.yaml.lock").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_go_json_serialization_prevents_merge_defaults_duplicate_field_errors() {
        let mut cfg = HexgateConfig::default();
        cfg.emby.detail_preheat_debounce_ms = 1200;
        cfg.emby.media_segments.theintrodb_base_url = "https://custom.todb".into();
        cfg.emby_monitor.poll_interval_seconds = 15;
        cfg.emby_monitor.max_concurrent_ips = 3;
        cfg.emby_monitor.action = "stop_session".into();
        cfg.ip_location.timeout_seconds = 12;
        cfg.ip_location.cache_ttl_seconds = 3600;
        cfg.organizer.tmdb_language = "en-US".into();
        cfg.subscription.delivery_order = vec!["cloud".into(), "pt".into()];
        cfg.profile.nickname = "Qoo".into();
        cfg.strm.tasks.push(StrmTaskConfig {
            name: "Movies".into(),
            path: "/Movies".into(),
            storage_name: "主号".into(),
            ..Default::default()
        });
        cfg.upload.tasks.push(UploadTaskConfig {
            name: "Uploads".into(),
            local_dir: "/local".into(),
            remote_dir: "/remote".into(),
            account_name: "主号".into(),
            strm_task_index: -1,
            ..Default::default()
        });
        cfg.organizer.tasks.push(OrganizerTaskConfig {
            name: "Org".into(),
            strm_task_index: -1,
            ..Default::default()
        });

        let mut val = serde_json::to_value(&cfg).unwrap();

        // Confirm exact Go/frontend canonical keys are emitted (and NOT old Rust field names!)
        assert_eq!(val["emby"]["detail_preheat_delay_ms"], 1200);
        assert!(val["emby"].get("detail_preheat_debounce_ms").is_none());
        assert_eq!(
            val["emby"]["media_segments"]["todb_base_url"],
            "https://custom.todb"
        );
        assert!(
            val["emby"]["media_segments"]
                .get("theintrodb_base_url")
                .is_none()
        );

        assert_eq!(val["emby_monitor"]["check_interval"], 15);
        assert_eq!(val["emby_monitor"]["alert_threshold"], 3);
        assert_eq!(val["emby_monitor"]["risk_action"], "stop_session");
        assert!(val["emby_monitor"].get("poll_interval_seconds").is_none());
        assert!(val["emby_monitor"].get("max_concurrent_ips").is_none());
        assert!(val["emby_monitor"].get("action").is_none());

        assert_eq!(val["ip_location"]["timeout"], 12);
        assert_eq!(val["ip_location"]["cache_ttl"], 3600);
        assert!(val["ip_location"].get("timeout_seconds").is_none());
        assert!(val["ip_location"].get("cache_ttl_seconds").is_none());

        assert_eq!(val["strm"]["tasks"][0]["driver_name"], "主号");
        assert!(val["strm"]["tasks"][0].get("storage_name").is_none());

        assert_eq!(val["upload"]["tasks"][0]["local_path"], "/local");
        assert_eq!(val["upload"]["tasks"][0]["remote_path"], "/remote");
        assert_eq!(val["upload"]["tasks"][0]["driver_name"], "主号");
        assert_eq!(val["upload"]["tasks"][0]["strm_task_index"], -1);
        assert!(val["upload"]["tasks"][0].get("local_dir").is_none());
        assert!(val["upload"]["tasks"][0].get("remote_dir").is_none());
        assert!(val["upload"]["tasks"][0].get("account_name").is_none());

        assert_eq!(val["organizer"]["language"], "en-US");
        assert!(val["organizer"].get("tmdb_language").is_none());
        assert_eq!(val["organizer"]["tasks"][0]["strm_task_index"], -1);

        assert_eq!(
            val["subscription"]["default_delivery_order"],
            serde_json::json!(["cloud", "pt"])
        );
        assert!(val["subscription"].get("delivery_order").is_none());

        assert_eq!(val["profile"]["display_name"], "Qoo");
        assert!(val["profile"].get("nickname").is_none());

        // Simulate frontend mergeDefaults spreading returned object AND overwriting Go canonical keys:
        // must round-trip cleanly into HexgateConfig with ZERO duplicate-field errors!
        val["emby"]["detail_preheat_delay_ms"] = serde_json::json!(900);
        val["emby"]["media_segments"]["todb_base_url"] =
            serde_json::json!("https://api.theintrodb.org");
        val["emby_monitor"]["check_interval"] = serde_json::json!(20);
        val["emby_monitor"]["alert_threshold"] = serde_json::json!(4);
        val["emby_monitor"]["risk_action"] = serde_json::json!("audit");
        val["ip_location"]["timeout"] = serde_json::json!(15);
        val["ip_location"]["cache_ttl"] = serde_json::json!(7200);
        val["strm"]["tasks"][0]["driver_name"] = serde_json::json!("副号");
        val["upload"]["tasks"][0]["local_path"] = serde_json::json!("/dl2");
        val["upload"]["tasks"][0]["remote_path"] = serde_json::json!("/rm2");
        val["upload"]["tasks"][0]["driver_name"] = serde_json::json!("副号");
        val["organizer"]["language"] = serde_json::json!("zh-TW");
        val["profile"]["display_name"] = serde_json::json!("Admin");

        let roundtripped: HexgateConfig = serde_json::from_value(val).unwrap();
        assert_eq!(roundtripped.emby.detail_preheat_debounce_ms, 900);
        assert_eq!(roundtripped.emby_monitor.poll_interval_seconds, 20);
        assert_eq!(roundtripped.emby_monitor.max_concurrent_ips, 4);
        assert_eq!(roundtripped.emby_monitor.action, "audit");
        assert_eq!(roundtripped.ip_location.timeout_seconds, 15);
        assert_eq!(roundtripped.ip_location.cache_ttl_seconds, 7200);
        assert_eq!(roundtripped.strm.tasks[0].storage_name, "副号");
        assert_eq!(roundtripped.upload.tasks[0].local_dir, "/dl2");
        assert_eq!(roundtripped.upload.tasks[0].remote_dir, "/rm2");
        assert_eq!(roundtripped.upload.tasks[0].account_name, "副号");
        assert_eq!(roundtripped.upload.tasks[0].strm_task_index, -1);
        assert_eq!(roundtripped.organizer.tmdb_language, "zh-TW");
        assert_eq!(roundtripped.organizer.tasks[0].strm_task_index, -1);
        assert_eq!(roundtripped.profile.nickname, "Admin");

        // Legacy Rust field names still deserialize cleanly via serde alias!
        let legacy_rust_yaml = r#"
emby:
  detail_preheat_debounce_ms: 1500
  media_segments:
    theintrodb_base_url: https://legacy.todb
emby_monitor:
  poll_interval_seconds: 25
  max_concurrent_ips: 5
  action: audit
ip_location:
  timeout_seconds: 18
  cache_ttl_seconds: 4000
strm:
  tasks:
    - name: LegacyStrm
      path: /Videos
      storage_name: legacy-115
upload:
  tasks:
    - name: LegacyUpload
      local_dir: /old-local
      remote_dir: /old-remote
      account_name: legacy-acc
organizer:
  tmdb_language: ja-JP
subscription:
  delivery_order: ["pt"]
profile:
  nickname: LegacyNick
"#;
        let legacy: HexgateConfig = serde_yaml_ng::from_str(legacy_rust_yaml).unwrap();
        assert_eq!(legacy.emby.detail_preheat_debounce_ms, 1500);
        assert_eq!(
            legacy.emby.media_segments.theintrodb_base_url,
            "https://legacy.todb"
        );
        assert_eq!(legacy.emby_monitor.poll_interval_seconds, 25);
        assert_eq!(legacy.emby_monitor.max_concurrent_ips, 5);
        assert_eq!(legacy.emby_monitor.action, "audit");
        assert_eq!(legacy.ip_location.timeout_seconds, 18);
        assert_eq!(legacy.ip_location.cache_ttl_seconds, 4000);
        assert_eq!(legacy.strm.tasks[0].storage_name, "legacy-115");
        assert_eq!(legacy.upload.tasks[0].local_dir, "/old-local");
        assert_eq!(legacy.upload.tasks[0].remote_dir, "/old-remote");
        assert_eq!(legacy.upload.tasks[0].account_name, "legacy-acc");
        assert_eq!(legacy.organizer.tmdb_language, "ja-JP");
        assert_eq!(legacy.subscription.delivery_order, vec!["pt"]);
        assert_eq!(legacy.profile.nickname, "LegacyNick");

        // Go YAML containing BOTH driver_name and cookie_name in UploadTask must not duplicate-field!
        let go_dual_upload = r#"
upload:
  tasks:
    - name: DualFields
      local_path: /a
      remote_path: /b
      driver_name: primary-115
      cookie_name: ""
    - name: LegacyCookieOnly
      local_path: /c
      remote_path: /d
      driver_name: ""
      cookie_name: legacy-cookie-driver
"#;
        let mut dual: HexgateConfig = serde_yaml_ng::from_str(go_dual_upload).unwrap();
        dual.normalize_legacy_fields();
        assert_eq!(dual.upload.tasks[0].account_name, "primary-115");
        assert_eq!(dual.upload.tasks[1].account_name, "legacy-cookie-driver");
        assert_eq!(
            dual.upload.tasks[1].effective_driver_name(),
            "legacy-cookie-driver"
        );
    }

    #[test]
    fn strm_task_index_supports_negative_one_and_clean_orphans_defaults_true() {
        let yaml = r#"
strm:
  tasks:
    - name: DefaultOrphans
      path: /Movies
    - name: OptOutOrphans
      path: /TV
      clean_orphans: false
organizer:
  tasks:
    - name: AutoMatch
    - name: ExplicitNeg
      strm_task_index: -1
    - name: ExplicitIdx
      strm_task_index: 2
upload:
  tasks:
    - name: AutoUpload
    - name: ExplicitNegUpload
      strm_task_index: -1
    - name: ExplicitIdxUpload
      strm_task_index: 1
"#;
        let cfg: HexgateConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(cfg.strm.tasks[0].clean_orphans);
        assert!(!cfg.strm.tasks[1].clean_orphans);

        assert_eq!(cfg.organizer.tasks[0].strm_task_index, -1);
        assert_eq!(cfg.organizer.tasks[0].explicit_strm_task_index(), None);
        assert_eq!(cfg.organizer.tasks[1].strm_task_index, -1);
        assert_eq!(cfg.organizer.tasks[1].explicit_strm_task_index(), None);
        assert_eq!(cfg.organizer.tasks[2].strm_task_index, 2);
        assert_eq!(cfg.organizer.tasks[2].explicit_strm_task_index(), Some(2));

        assert_eq!(cfg.upload.tasks[0].strm_task_index, -1);
        assert_eq!(cfg.upload.tasks[0].explicit_strm_task_index(), None);
        assert_eq!(cfg.upload.tasks[1].strm_task_index, -1);
        assert_eq!(cfg.upload.tasks[1].explicit_strm_task_index(), None);
        assert_eq!(cfg.upload.tasks[2].strm_task_index, 1);
        assert_eq!(cfg.upload.tasks[2].explicit_strm_task_index(), Some(1));

        // JSON round-trip preserves -1 cleanly
        let json = serde_json::to_string(&cfg).unwrap();
        let back: HexgateConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.organizer.tasks[0].strm_task_index, -1);
        assert_eq!(back.upload.tasks[0].strm_task_index, -1);
    }

    #[test]
    fn effective_strm_redirect_host_matches_go_fallback_and_edge_cases() {
        let mut cfg = HexgateConfig::default();
        cfg.system.host = "192.168.1.10".into();

        let default_task = StrmTaskConfig::default();
        assert_eq!(cfg.redirect_host(), "http://192.168.1.10:2083");
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "http://192.168.1.10:2083"
        );

        let custom_port_task = StrmTaskConfig {
            redirect_port: 2077,
            ..Default::default()
        };
        assert_eq!(
            cfg.effective_strm_redirect_host(&custom_port_task),
            "http://192.168.1.10:2077"
        );

        // Strips existing scheme, panel port, and trailing slash on system.host (Go parity)
        cfg.system.host = "http://192.168.1.10:2084/".into();
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "http://192.168.1.10:2083"
        );
        assert_eq!(
            cfg.effective_strm_redirect_host(&custom_port_task),
            "http://192.168.1.10:2077"
        );

        // IPv6 host
        cfg.system.host = "::1".into();
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "http://[::1]:2083"
        );
        cfg.system.host = "http://[2001:db8::1]:2084/".into();
        assert_eq!(
            cfg.effective_strm_redirect_host(&custom_port_task),
            "http://[2001:db8::1]:2077"
        );

        // Explicit strm.redirect_host overrides system.host, preserves https & avoids double scheme/trailing slash
        cfg.strm.redirect_host = "https://strm.example.com/".into();
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "https://strm.example.com:2083"
        );
        cfg.strm.redirect_host = "http://http://10.0.0.5:2099///".into();
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "http://10.0.0.5:2099"
        );

        // Custom system.playback_port automatically applies to default STRM tasks (redirect_port == 0)
        cfg.strm.redirect_host.clear();
        cfg.system.host = "192.168.1.10".into();
        cfg.system.playback_port = 9083;
        assert_eq!(cfg.effective_playback_port(), 9083);
        assert_eq!(cfg.redirect_host(), "http://192.168.1.10:9083");
        assert_eq!(
            cfg.effective_strm_redirect_host(&default_task),
            "http://192.168.1.10:9083"
        );
        // Explicit per-task redirect_port still overrides system.playback_port
        assert_eq!(
            cfg.effective_strm_redirect_host(&custom_port_task),
            "http://192.168.1.10:2077"
        );

        // Empty or placeholder system.host with empty redirect_host returns ""
        cfg.system.playback_port = 0;
        cfg.strm.redirect_host.clear();
        cfg.system.host.clear();
        assert_eq!(cfg.effective_strm_redirect_host(&default_task), "");
        cfg.system.host = "请填写本机IP".into();
        assert_eq!(cfg.effective_strm_redirect_host(&default_task), "");
    }

    #[test]
    fn secret_restoration_preserves_on_sentinel_and_clears_on_empty_string() {
        let mut existing = HexgateConfig::default();
        existing.server.admin_password = "real-admin-pw".into();
        existing.server.jwt_secret = "real-jwt".into();
        existing.system.webhook_api_key = "real-webhook-key".into();
        existing.emby.api_key = "real-emby-key".into();
        existing.organizer.tmdb_api_key = "real-tmdb-key".into();
        existing.hexpool.node_token = "real-node-tok".into();
        existing.pt_cookie_sync.cookiecloud_password = "real-cc-pw".into();
        existing.pt_cookie_sync.extension_sync_token = "real-ext-tok".into();
        existing.cookies.main_cookies.push(CookieAccount {
            name: "main".into(),
            cookie: "UID=12345_A1_999; CID=c1; SEID=s1".into(),
            ..Default::default()
        });
        existing.notification.barks.push(BarkNotificationConfig {
            name: "Bark".into(),
            enabled: true,
            url: "https://api.day.app/my-bark-key".into(),
            ..Default::default()
        });
        existing
            .notification
            .webhooks
            .push(WebhookNotificationConfig {
                name: "Hook".into(),
                enabled: true,
                url: "https://hooks.example.com/notify".into(),
                ..Default::default()
            });
        existing
            .notification
            .serverchans
            .push(ServerChanNotificationConfig {
                name: "SC".into(),
                enabled: true,
                sendkey: "SCT-real".into(),
                ..Default::default()
            });
        existing.extra.insert(
            "custom_secret".into(),
            serde_yaml_ng::Value::String("real-extra-secret".into()),
        );
        existing.normalize_legacy_fields();

        // 1. masked_for_api() preserves 115 cookie, webhook_api_key, Bark/Webhook URLs; masks secrets.
        let masked = existing.masked_for_api();
        assert_eq!(
            masked.cookies.main_cookies[0].cookie,
            "UID=12345_A1_999; CID=c1; SEID=s1"
        );
        assert_eq!(masked.system.webhook_api_key, "real-webhook-key");
        assert_eq!(
            masked.notification.barks[0].url,
            "https://api.day.app/my-bark-key"
        );
        assert_eq!(
            masked.notification.webhooks[0].url,
            "https://hooks.example.com/notify"
        );
        assert_eq!(masked.emby.api_key, MASKED_SECRET_SENTINEL);
        assert_eq!(masked.organizer.tmdb_api_key, MASKED_SECRET_SENTINEL);
        assert_eq!(
            masked.notification.serverchans[0].sendkey,
            MASKED_SECRET_SENTINEL
        );
        assert_eq!(
            masked.extra["custom_secret"],
            serde_yaml_ng::Value::String(MASKED_SECRET_SENTINEL.into())
        );

        // 2. Round-trip with mask sentinels restores ALL secrets cleanly
        //    (even when frontend mergeDefaults injects default admin.password = "admin123").
        let mut untouched = masked.clone();
        untouched.admin = Some(AdminConfig {
            user: "admin".into(),
            password: default_admin_password(),
            extra: BTreeMap::new(),
        });
        untouched.merge_secrets_from(&existing);
        assert_eq!(untouched.server.admin_password, "real-admin-pw");
        assert_eq!(untouched.admin.as_ref().unwrap().password, "real-admin-pw");
        assert_eq!(untouched.server.jwt_secret, "real-jwt");
        assert_eq!(untouched.emby.api_key, "real-emby-key");
        assert_eq!(untouched.organizer.tmdb_api_key, "real-tmdb-key");
        assert_eq!(untouched.hexpool.node_token, "real-node-tok");
        assert_eq!(untouched.pt_cookie_sync.cookiecloud_password, "real-cc-pw");
        assert_eq!(untouched.notification.serverchans[0].sendkey, "SCT-real");
        assert_eq!(
            untouched.extra["custom_secret"],
            serde_yaml_ng::Value::String("real-extra-secret".into())
        );

        // 3. Explicit empty string "" CLEARS secrets instead of restoring old values!
        let mut cleared = masked.clone();
        cleared.emby.api_key = String::new();
        cleared.organizer.tmdb_api_key = String::new();
        cleared.hexpool.node_token = String::new();
        cleared.pt_cookie_sync.cookiecloud_password = String::new();
        cleared.notification.serverchans[0].sendkey = String::new();
        cleared.cookies.main_cookies[0].cookie = String::new();
        cleared.notification.barks[0].url = String::new();
        cleared.extra.insert(
            "custom_secret".into(),
            serde_yaml_ng::Value::String(String::new()),
        );
        cleared.merge_secrets_from(&existing);

        assert_eq!(cleared.emby.api_key, "");
        assert_eq!(cleared.organizer.tmdb_api_key, "");
        assert_eq!(cleared.hexpool.node_token, "");
        assert_eq!(cleared.pt_cookie_sync.cookiecloud_password, "");
        assert_eq!(
            cleared
                .subscription
                .pt_cookie_sync
                .as_ref()
                .unwrap()
                .cookiecloud_password,
            ""
        );
        assert_eq!(cleared.notification.serverchans[0].sendkey, "");
        assert_eq!(cleared.cookies.main_cookies[0].cookie, "");
        assert_eq!(cleared.notification.barks[0].url, "");
        assert_eq!(
            cleared.extra["custom_secret"],
            serde_yaml_ng::Value::String(String::new())
        );
        // Meanwhile untouched sentinel fields were still restored!
        assert_eq!(cleared.server.admin_password, "real-admin-pw");
        assert_eq!(cleared.server.jwt_secret, "real-jwt");
        assert_eq!(cleared.pt_cookie_sync.extension_sync_token, "real-ext-tok");
    }

    #[test]
    fn strm_task_output_dir_defaults_empty_and_inherits_global_strm_output_dir() {
        assert_eq!(StrmTaskConfig::default().output_dir, "");

        let raw = r#"
strm:
  output_dir: /data/custom-strm
  tasks:
    - name: Movies
      path: /Media/Movies
    - name: ExplicitTV
      path: /Media/TV
      output_dir: /data/override-tv
"#;
        let mut cfg: HexgateConfig = serde_yaml_ng::from_str(raw).unwrap();
        cfg.normalize_legacy_fields();

        // Task omitting output_dir stays empty and dynamically inherits global strm.output_dir
        assert_eq!(cfg.strm.tasks[0].output_dir, "");
        assert_eq!(
            cfg.strm.effective_output_dir(&cfg.strm.tasks[0]),
            "/data/custom-strm"
        );
        assert_eq!(
            cfg.strm.effective_output_dir(&cfg.strm.tasks[1]),
            "/data/override-tv"
        );

        // Changing global strm.output_dir dynamically updates inherited task output_dir
        cfg.strm.output_dir = "/mnt/nas/strm".into();
        assert_eq!(
            cfg.strm.effective_output_dir(&cfg.strm.tasks[0]),
            "/mnt/nas/strm"
        );
        assert_eq!(
            cfg.strm.effective_output_dir(&cfg.strm.tasks[1]),
            "/data/override-tv"
        );
    }

    #[test]
    fn open_platform_account_persists_user_id_and_preserves_across_mask_and_merge() {
        let raw = r#"
open_platform:
  accounts:
    - name: open-str
      user_id: "123456"
      access_token: at-1
      refresh_token: rt-1
    - name: open-int
      user_id: 654321
      access_token: at-2
      refresh_token: rt-2
"#;
        let mut cfg: HexgateConfig = serde_yaml_ng::from_str(raw).unwrap();
        cfg.normalize_legacy_fields();
        assert_eq!(cfg.open_platform.accounts[0].user_id, "123456");
        assert_eq!(cfg.open_platform.accounts[0].effective_user_id(), "123456");
        assert_eq!(cfg.open_platform.accounts[1].user_id, "654321");
        assert_eq!(cfg.open_platform.accounts[1].effective_user_id(), "654321");

        // Legacy extra["user_id"] fallback when user_id field is empty
        let mut legacy = OpenPlatformAccount {
            name: "legacy".into(),
            ..Default::default()
        };
        legacy.extra.insert(
            "user_id".into(),
            serde_yaml_ng::Value::String("778899".into()),
        );
        assert_eq!(legacy.effective_user_id(), "778899");

        // masked_for_api keeps user_id unmasked, and merge_secrets_from preserves user_id even if omitted by client
        let masked = cfg.masked_for_api();
        assert_eq!(masked.open_platform.accounts[0].user_id, "123456");
        assert_eq!(
            masked.open_platform.accounts[0].access_token,
            MASKED_SECRET_SENTINEL
        );

        let mut submitted = masked.clone();
        submitted.open_platform.accounts[0].user_id.clear();
        submitted.merge_secrets_from(&cfg);
        assert_eq!(submitted.open_platform.accounts[0].user_id, "123456");
        assert_eq!(submitted.open_platform.accounts[0].access_token, "at-1");
        assert_eq!(submitted.open_platform.accounts[0].refresh_token, "rt-1");

        // Round-trip serialization preserves user_id cleanly without duplicate keys
        let yaml = serde_yaml_ng::to_string(&submitted).unwrap();
        let reloaded: HexgateConfig = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(reloaded.open_platform.accounts[0].user_id, "123456");
        assert_eq!(reloaded.open_platform.accounts[1].user_id, "654321");
    }

    #[test]
    fn secret_mask_sentinel_handles_asterisk_bullet_and_keep_empty_helper() {
        assert!(is_secret_mask_sentinel("********"));
        assert!(is_secret_mask_sentinel("  ********  "));
        assert!(is_secret_mask_sentinel("••••••••"));
        assert!(is_secret_mask_sentinel("  ••••••••  "));
        assert!(!is_secret_mask_sentinel(""));
        assert!(!is_secret_mask_sentinel("real-token"));

        // restore_secret_keep_empty preserves on empty / asterisk / bullet, clears on __CLEAR__, replaces on new value
        let mut v_empty = String::new();
        restore_secret_keep_empty(&mut v_empty, "old-secret");
        assert_eq!(v_empty, "old-secret");

        let mut v_star = MASKED_SECRET_SENTINEL.to_owned();
        restore_secret_keep_empty(&mut v_star, "old-secret");
        assert_eq!(v_star, "old-secret");

        let mut v_bullet = BULLET_SECRET_SENTINEL.to_owned();
        restore_secret_keep_empty(&mut v_bullet, "old-secret");
        assert_eq!(v_bullet, "old-secret");

        let mut v_bullet_no_old = BULLET_SECRET_SENTINEL.to_owned();
        restore_secret_keep_empty(&mut v_bullet_no_old, "");
        assert_eq!(v_bullet_no_old, "");

        let mut v_clear = CLEAR_SECRET_SENTINEL.to_owned();
        restore_secret_keep_empty(&mut v_clear, "old-secret");
        assert_eq!(v_clear, "");

        let mut v_new = "new-secret".to_owned();
        restore_secret_keep_empty(&mut v_new, "old-secret");
        assert_eq!(v_new, "new-secret");

        // Generic merge_secrets_from also recognizes bullet sentinel while keeping "" as clear
        let mut existing = HexgateConfig::default();
        existing.emby.api_key = "real-emby".into();
        existing.organizer.tmdb_api_key = "real-tmdb".into();
        existing.extra.insert(
            "api_token".into(),
            serde_yaml_ng::Value::String("real-extra-tok".into()),
        );

        let mut edited = HexgateConfig::default();
        edited.emby.api_key = BULLET_SECRET_SENTINEL.to_owned();
        edited.organizer.tmdb_api_key = String::new();
        edited.extra.insert(
            "api_token".into(),
            serde_yaml_ng::Value::String(BULLET_SECRET_SENTINEL.to_owned()),
        );
        edited.merge_secrets_from(&existing);
        assert_eq!(edited.emby.api_key, "real-emby");
        assert_eq!(edited.organizer.tmdb_api_key, "");
        assert_eq!(
            edited.extra["api_token"],
            serde_yaml_ng::Value::String("real-extra-tok".into())
        );
    }

    #[test]
    fn plugin_extra_merge_does_not_resurrect_deleted_non_secret_keys() {
        let mut existing = HexgateConfig::default();
        let mut old_pt = PluginInstanceConfig {
            id: "pt-1".into(),
            plugin_type: "pt".into(),
            name: "MyPT".into(),
            base_url: "https://pt.example.com".into(),
            ..Default::default()
        };
        old_pt.extra.insert(
            "passkey".into(),
            serde_yaml_ng::Value::String("secret-passkey".into()),
        );
        old_pt.extra.insert(
            "cookie".into(),
            serde_yaml_ng::Value::String("c_secure_uid=123".into()),
        );
        old_pt.extra.insert(
            "api_key".into(),
            serde_yaml_ng::Value::String("secret-api-key".into()),
        );
        old_pt.extra.insert(
            "auto_rss_url".into(),
            serde_yaml_ng::Value::String("https://pt.example.com/torrentrss.php?passkey=x".into()),
        );
        for (k, v) in [
            ("proxy_url", "http://127.0.0.1:7890"),
            ("rss_url", "https://pt.example.com/custom.xml"),
            ("subgroups", "LoliHouse"),
            ("exclude_keywords", "CAM"),
            ("local_save_path", "/downloads/pt"),
            ("default_category", "anime"),
        ] {
            old_pt
                .extra
                .insert(k.into(), serde_yaml_ng::Value::String(v.into()));
        }
        old_pt.unknown_fields.insert(
            "future_plugin_flag".into(),
            serde_yaml_ng::Value::Bool(true),
        );
        existing.plugins.instances.push(old_pt);

        // User deletes all non-secret extra fields, omits passkey/auto_rss_url,
        // clears cookie via CLEAR_SECRET_SENTINEL, and echoes masked api_key.
        let mut edited = HexgateConfig::default();
        let mut next_pt = PluginInstanceConfig {
            id: "pt-1".into(),
            plugin_type: "pt".into(),
            name: "MyPT".into(),
            base_url: "https://pt.example.com".into(),
            ..Default::default()
        };
        next_pt.extra.insert(
            "cookie".into(),
            serde_yaml_ng::Value::String(CLEAR_SECRET_SENTINEL.into()),
        );
        next_pt.extra.insert(
            "api_key".into(),
            serde_yaml_ng::Value::String(MASKED_SECRET_SENTINEL.into()),
        );
        edited.plugins.instances.push(next_pt);

        edited.merge_secrets_from(&existing);
        let merged = &edited.plugins.instances[0];

        // Deleted optional non-secret keys MUST stay deleted!
        for deleted_key in [
            "proxy_url",
            "rss_url",
            "subgroups",
            "exclude_keywords",
            "local_save_path",
            "default_category",
        ] {
            assert!(
                !merged.extra.contains_key(deleted_key),
                "deleted non-secret key {deleted_key} must not be resurrected"
            );
        }

        // Omitted secret key (passkey), masked secret key (api_key), and unchanged PT auto_rss_url preserved
        assert_eq!(
            merged.extra.get("passkey"),
            Some(&serde_yaml_ng::Value::String("secret-passkey".into()))
        );
        assert_eq!(
            merged.extra.get("api_key"),
            Some(&serde_yaml_ng::Value::String("secret-api-key".into()))
        );
        assert_eq!(
            merged.extra.get("auto_rss_url"),
            Some(&serde_yaml_ng::Value::String(
                "https://pt.example.com/torrentrss.php?passkey=x".into()
            ))
        );
        // Explicitly cleared secret via CLEAR_SECRET_SENTINEL becomes ""
        assert_eq!(
            merged.extra.get("cookie"),
            Some(&serde_yaml_ng::Value::String(String::new()))
        );
        // Unknown flattened fields on PluginInstanceConfig are still preserved
        assert_eq!(
            merged.unknown_fields.get("future_plugin_flag"),
            Some(&serde_yaml_ng::Value::Bool(true))
        );

        // Changing PT base_url must NOT resurrect old auto_rss_url
        let mut changed_url = HexgateConfig::default();
        changed_url.plugins.instances.push(PluginInstanceConfig {
            id: "pt-1".into(),
            plugin_type: "pt".into(),
            name: "MyPT".into(),
            base_url: "https://new-pt.example.com".into(),
            ..Default::default()
        });
        changed_url.merge_secrets_from(&existing);
        assert!(
            !changed_url.plugins.instances[0]
                .extra
                .contains_key("auto_rss_url")
        );
    }

    #[test]
    fn hexpool_auto_sync_defaults_true_and_honors_explicit_false() {
        assert!(HexPoolConfig::default().auto_sync);

        let omitted: HexgateConfig =
            serde_yaml_ng::from_str("hexpool:\n  enabled: true\n").unwrap();
        assert!(
            omitted.hexpool.auto_sync,
            "omitted hexpool.auto_sync must default to true for Go config parity"
        );

        let disabled: HexgateConfig =
            serde_yaml_ng::from_str("hexpool:\n  enabled: true\n  auto_sync: false\n").unwrap();
        assert!(!disabled.hexpool.auto_sync);
    }

    #[test]
    fn go_notification_events_distinguishes_omitted_null_empty_and_explicit() {
        let expected_default = default_go_notification_events();

        // 1. Omitted -> default events
        let omitted_yaml: GoNotificationConfig =
            serde_yaml_ng::from_str("enabled: true\n").unwrap();
        assert_eq!(omitted_yaml.events, expected_default);
        let omitted_json: GoNotificationConfig =
            serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(omitted_json.events, expected_default);

        // 2. Explicit null -> default events
        let null_yaml: GoNotificationConfig =
            serde_yaml_ng::from_str("enabled: true\nevents: null\n").unwrap();
        assert_eq!(null_yaml.events, expected_default);
        let null_json: GoNotificationConfig =
            serde_json::from_str(r#"{"enabled":true,"events":null}"#).unwrap();
        assert_eq!(null_json.events, expected_default);

        // 3. Explicit empty [] -> empty vec (mute all)
        let empty_yaml: GoNotificationConfig =
            serde_yaml_ng::from_str("enabled: true\nevents: []\n").unwrap();
        assert!(empty_yaml.events.is_empty());
        let empty_json: GoNotificationConfig =
            serde_json::from_str(r#"{"enabled":true,"events":[]}"#).unwrap();
        assert!(empty_json.events.is_empty());

        // 4. Explicit subset -> exact subset
        let subset_yaml: GoNotificationConfig =
            serde_yaml_ng::from_str("enabled: true\nevents: [\"playback\"]\n").unwrap();
        assert_eq!(subset_yaml.events, vec!["playback".to_owned()]);
        let subset_json: GoNotificationConfig =
            serde_json::from_str(r#"{"enabled":true,"events":["playback"]}"#).unwrap();
        assert_eq!(subset_json.events, vec!["playback".to_owned()]);
    }

    #[test]
    fn legacy_payment_yaml_loads_tolerantly_and_is_stripped_from_api_view() {
        let legacy_yaml = r#"
system:
  payment_secret: legacy-secret-value
payment:
  enabled: true
  provider: xorpay
  xorpay:
    aid: "12345"
    app_secret: legacy-xorpay-secret
"#;
        let cfg: HexgateConfig = serde_yaml_ng::from_str(legacy_yaml).unwrap();
        assert!(cfg.has_legacy_payment_config());

        let masked = cfg.masked_for_api();
        assert!(!masked.has_legacy_payment_config());
        let serialized = serde_yaml_ng::to_string(&masked).unwrap();
        assert!(!serialized.contains("legacy-secret-value"));
        assert!(!serialized.contains("legacy-xorpay-secret"));
        assert!(!serialized.contains("payment_secret"));
        assert!(!serialized.contains("xorpay"));
    }

    #[test]
    fn category_policy_repairs_legacy_alphabetized_default_without_touching_custom() {
        for canonical in [default_tv_policy(), classic_tv_policy()] {
            let mut alphabetized = canonical.clone();
            alphabetized.0.sort_by(|a, b| a.name.cmp(&b.name));
            assert_ne!(alphabetized, canonical);

            let mut cfg = HexgateConfig {
                tv: alphabetized,
                ..Default::default()
            };
            cfg.normalize_legacy_fields();
            assert_eq!(
                cfg.tv, canonical,
                "alphabetically scrambled default/classic tv policy must self-heal to canonical order"
            );
        }

        let canonical = default_tv_policy();
        // Intentional custom non-alphabetical reorder of default rules must be preserved
        let mut custom_order = canonical.clone();
        custom_order.0.swap(0, 1); // 日番 before 国漫
        let expected_custom = custom_order.clone();
        let mut cfg_custom = HexgateConfig {
            tv: custom_order,
            ..Default::default()
        };
        cfg_custom.normalize_legacy_fields();
        assert_eq!(cfg_custom.tv, expected_custom);

        // Custom rule set (even if alphabetically sorted) must be preserved
        let custom_rules = CategoryPolicyConfig(vec![
            CategoryRuleConfig {
                name: "A剧".into(),
                origin_country: "CN".into(),
                ..Default::default()
            },
            CategoryRuleConfig {
                name: "B剧".into(),
                ..Default::default()
            },
        ]);
        let expected_rules = custom_rules.clone();
        let mut cfg_custom_rules = HexgateConfig {
            tv: custom_rules,
            ..Default::default()
        };
        cfg_custom_rules.normalize_legacy_fields();
        assert_eq!(cfg_custom_rules.tv, expected_rules);
    }

    #[test]
    fn extended_category_rule_and_naming_policy_roundtrip() {
        let policy = CategoryPolicyConfig(vec![CategoryRuleConfig {
            name: "港台剧".into(),
            folder: "华语剧/港台剧".into(),
            enabled: true,
            origin_country: "HK,TW".into(),
            exclude_origin_country: "CN".into(),
            year: "2000-2026".into(),
            vote_average_min: "7.0".into(),
            resolution: "2160p,1080p".into(),
            hdr: "Dolby Vision".into(),
            keywords: "TVB".into(),
            ..Default::default()
        }]);
        let json = serde_json::to_string(&policy).unwrap();
        let decoded: CategoryPolicyConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, policy);
        assert_eq!(decoded.0[0].target_folder(), "华语剧/港台剧");

        let mut naming = NamingPolicyConfig {
            mode: "TEMPLATE".into(),
            separator: "".into(),
            season_dir_format: "SEASON_PAD".into(),
            tmdb_id_format: "TMDBID".into(),
            extras_dir_name: " ".into(),
            ..Default::default()
        };
        naming.normalize();
        assert_eq!(naming.mode, "template");
        assert_eq!(naming.separator, " - ");
        assert_eq!(naming.season_dir_format, "season_pad");
        assert_eq!(naming.tmdb_id_format, "tmdbid");
        assert_eq!(naming.extras_dir_name, "extras");
    }

    #[test]
    fn m25_strip_http_schemes_is_utf8_safe_on_non_ascii() {
        assert_eq!(
            strip_http_schemes("中文域名.测试"),
            ("http://", "中文域名.测试")
        );
        assert_eq!(
            strip_http_schemes("a中文://host"),
            ("http://", "a中文://host")
        );
        assert_eq!(
            strip_http_schemes("HTTPS://example.com"),
            ("https://", "example.com")
        );
        assert_eq!(
            strip_http_schemes("http://HTTPS://example.com"),
            ("https://", "example.com")
        );
    }
}
