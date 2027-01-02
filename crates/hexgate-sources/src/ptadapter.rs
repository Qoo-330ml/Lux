//! `.hexgate-site.json` v1 custom PT adapter specification, domain-allowlisted sandbox,
//! declarative/script rule executor, read-only preview mode, and built-in AI guide
//! (aligned with Go `pkg/ptadapter/{spec,sandbox,ai_guide}.go`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use boa_engine::error::{EngineError, PanicError, RuntimeLimitError};
use boa_engine::object::builtins::{JsArray, JsDate};
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::{
    Context, JsArgs, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, JsVariant,
    NativeFunction, Source,
};
use hexgate_core::{HexError, Result};
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bencode::{extract_magnet_info_hash, parse_torrent_metadata};
use crate::pt::parse_torznab_rss_items;

pub const CURRENT_FORMAT_VERSION: i32 = 1;
pub const MAX_SCRIPT_BYTES: usize = 512 * 1024;
pub const MAX_PREVIEW_ITEMS: usize = 20;
pub const MAX_HTTP_REQUESTS: u32 = 32;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TORRENT_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 10;
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
pub const PREVIEW_EXEC_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CALL_STACK_SIZE: usize = 128;
pub const MAX_STACK_SIZE: usize = 1024;
pub const MAX_LOOP_ITERATIONS: u64 = 200_000;

const MAX_COMPILED_SELECTORS: usize = 512;
const MAX_HTML_NODES: usize = 65_536;
const MAX_HTML_DOCS: usize = 32;
const MAX_HTML_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 64;
const MAX_JSON_NODES: usize = 50_000;
const MAX_JSON_ARRAY_LEN: usize = 20_000;
const MAX_JSON_STRING_BYTES: usize = 4 * 1024 * 1024;

pub const VALID_OPERATIONS: &[&str] =
    &["latest", "search", "rss", "download", "profile", "messages"];
pub const PREVIEW_OPS: &[&str] = &["latest", "search", "rss", "profile"];

const FORBIDDEN_MANUAL_HEADERS: &[&str] = &[
    "cookie",
    "authorization",
    "x-api-key",
    "proxy-authorization",
];

fn re_valid_adapter_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap())
}

fn re_valid_field_key() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$").unwrap())
}

/// Setting field exposed in a `.hexgate-site.json` adapter package.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub field_type: String,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
}

/// Optional declarative operation rule (used natively in Rust or embedded as JSON in `script`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeclarativeOpRule {
    /// HTTP method (`GET` or `POST`).
    #[serde(default = "default_get")]
    pub method: String,
    /// Path or absolute URL template supporting `{query}`, `{imdb_id}`, `{tmdb_id}`,
    /// `{torrent_id}`, `{download_url}`, `{page}`, `{limit}`, `{rss_url}`, `{base_url}`.
    pub url: String,
    /// Optional request body template (JSON or form).
    #[serde(default)]
    pub body: Option<Value>,
    /// Auth injection mode: `all`, `cookie`, `authorization`, `api_key`, `none`.
    #[serde(default = "default_auth_all")]
    pub auth: String,
    /// Optional extra non-credential request headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Response parser mode: `json`, `rss`, `torrent`, `html`.
    #[serde(default = "default_format_json")]
    pub format: String,
    /// Dot-separated path into JSON response to reach items array (e.g. `"data.items"`).
    #[serde(default)]
    pub items_path: String,
    /// Field mapping for JSON extraction (`torrent_id`, `title`, `subtitle`, `page_url`,
    /// `download_url`, `size_bytes`, `seeders`, `leechers`, `publish_time`, `imdb_id`, `free`, `free_factor`, `hr`, `category`).
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    /// URL template for `page_url` / `download_url` using `{torrent_id}`.
    #[serde(default)]
    pub page_url_template: String,
    #[serde(default)]
    pub download_url_template: String,
}

fn default_get() -> String {
    "GET".into()
}

fn default_auth_all() -> String {
    "all".into()
}

fn default_format_json() -> String {
    "json".into()
}

/// `.hexgate-site.json` v1 custom PT site adapter package.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterPackage {
    #[serde(default)]
    pub format_version: i32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_domains: Vec<String>,
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings_fields: Vec<SettingField>,
    #[serde(default)]
    pub script: String,
    /// Optional declarative operation rules (for zero-JS declarative adapters).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rules: BTreeMap<String, DeclarativeOpRule>,
}

/// Host-injected credentials (never exported in `.hexgate-site.json` or logs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterCredentials {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cookie: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub authorization: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passkey: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rss_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
}

/// Input arguments for a single adapter execution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutionInput {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub imdb_id: String,
    #[serde(default)]
    pub tmdb_id: i64,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub page: i32,
    #[serde(default)]
    pub max_pages: i32,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub torrent_id: String,
    #[serde(default)]
    pub download_url: String,
}

/// Standard torrent item returned by `latest` / `search` / `rss`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterItem {
    pub torrent_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub page_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_url: String,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub seeders: i32,
    #[serde(default)]
    pub leechers: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publish_time: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb_id: String,
    #[serde(default)]
    pub free: bool,
    #[serde(default)]
    pub free_factor: f64,
    #[serde(default)]
    pub hr: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
}

/// User profile returned by `profile`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_level: String,
    #[serde(default)]
    pub uploaded_bytes: i64,
    #[serde(default)]
    pub downloaded_bytes: i64,
    #[serde(default)]
    pub ratio: f64,
    #[serde(default)]
    pub bonus: f64,
    #[serde(default)]
    pub unread_messages: i32,
}

/// Result returned by `download`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterDownloadResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub torrent_base64: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
}

/// Preview output (strictly read-only, capped at `MAX_PREVIEW_ITEMS`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AdapterPreviewResult {
    Items {
        operation: String,
        items: Vec<AdapterItem>,
        truncated: bool,
    },
    Profile {
        profile: AdapterProfile,
    },
}

/// Normalize a domain or URL into a clean lowercase hostname.
pub fn normalize_domain(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HexError::InvalidInput("域名不能为空".into()));
    }
    let parsed = if trimmed.contains("://") {
        reqwest::Url::parse(trimmed)
    } else {
        reqwest::Url::parse(&format!("https://{trimmed}"))
    }
    .map_err(|_| HexError::InvalidInput(format!("无效的域名或 URL: {raw:?}")))?;

    let host = parsed
        .host_str()
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '@'))
    {
        return Err(HexError::InvalidInput(format!("无效的域名: {raw:?}")));
    }
    Ok(host)
}

fn normalize_domain_list(list: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in list {
        if raw.trim().is_empty() {
            continue;
        }
        let d = normalize_domain(raw)?;
        if seen.insert(d.clone()) {
            out.push(d);
        }
    }
    Ok(out)
}

impl AdapterPackage {
    /// Normalize and strictly validate a `.hexgate-site.json` v1 adapter package.
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        if self.format_version == 0 {
            self.format_version = CURRENT_FORMAT_VERSION;
        }
        if self.format_version != CURRENT_FORMAT_VERSION {
            return Err(HexError::InvalidInput(format!(
                "不支持的 format_version={}（当前仅支持 {CURRENT_FORMAT_VERSION}）",
                self.format_version
            )));
        }

        self.id = self.id.trim().to_ascii_lowercase();
        if !re_valid_adapter_id().is_match(&self.id) {
            return Err(HexError::InvalidInput(format!(
                "无效的站点 id {:?}（仅允许小写字母、数字、下划线和短横线，且须以字母或数字开头）",
                self.id
            )));
        }
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            return Err(HexError::InvalidInput("站点名称 name 不能为空".into()));
        }
        self.version = self.version.trim().to_owned();
        if self.version.is_empty() {
            self.version = "1.0.0".into();
        }
        self.description = self.description.trim().to_owned();

        self.domains = normalize_domain_list(&self.domains)?;
        if self.domains.is_empty() {
            return Err(HexError::InvalidInput(
                "domains 至少需要配置一个站点主域名".into(),
            ));
        }
        self.network_domains = normalize_domain_list(&self.network_domains)?;
        self.credential_domains = normalize_domain_list(&self.credential_domains)?;

        let mut seen_ops = HashSet::new();
        let mut clean_ops = Vec::new();
        for op in &self.operations {
            let norm = op.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if !VALID_OPERATIONS.contains(&norm.as_str()) {
                return Err(HexError::InvalidInput(format!(
                    "不支持的操作类型 {op:?}（允许: {}）",
                    VALID_OPERATIONS.join(", ")
                )));
            }
            if seen_ops.insert(norm.clone()) {
                clean_ops.push(norm);
            }
        }
        if clean_ops.is_empty() {
            return Err(HexError::InvalidInput(
                "operations 至少需要声明一个支持的操作（如 latest / search / rss）".into(),
            ));
        }
        self.operations = clean_ops;

        let mut seen_fields = HashSet::new();
        for f in &mut self.settings_fields {
            f.key = f.key.trim().to_owned();
            if !re_valid_field_key().is_match(&f.key) {
                return Err(HexError::InvalidInput(format!(
                    "无效的 settings_fields key: {:?}",
                    f.key
                )));
            }
            if !seen_fields.insert(f.key.clone()) {
                return Err(HexError::InvalidInput(format!(
                    "重复的 settings_fields key: {:?}",
                    f.key
                )));
            }
            f.label = f.label.trim().to_owned();
            if f.label.is_empty() {
                f.label = f.key.clone();
            }
            if f.field_type.trim().is_empty() {
                f.field_type = if f.secret {
                    "password".into()
                } else {
                    "text".into()
                };
            }
        }

        self.script = self.script.trim().to_owned();
        if self.script.is_empty() && self.rules.is_empty() {
            return Err(HexError::InvalidInput("script 脚本内容不能为空".into()));
        }
        if self.script.len() > MAX_SCRIPT_BYTES {
            return Err(HexError::InvalidInput(format!(
                "script 超过最大长度限制（{} KB）",
                MAX_SCRIPT_BYTES / 1024
            )));
        }
        Ok(())
    }

    pub fn supports_operation(&self, op: &str) -> bool {
        let norm = op.trim().to_ascii_lowercase();
        self.operations.iter().any(|o| o == &norm)
    }

    pub fn primary_base_url(&self) -> String {
        self.domains
            .first()
            .map(|d| format!("https://{d}"))
            .unwrap_or_default()
    }

    /// Export a clean `.hexgate-site.json` without any host credentials or local secrets.
    pub fn marshal_export_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self).map_err(|e| HexError::Serialization(e.to_string()))
    }
}

/// Parse and validate `.hexgate-site.json` bytes.
pub fn parse_package_json(raw: &[u8]) -> Result<AdapterPackage> {
    let mut pkg: AdapterPackage = serde_json::from_slice(raw)
        .map_err(|e| HexError::Parse(format!("解析适配包 JSON 失败: {e}")))?;
    pkg.normalize_and_validate()?;
    Ok(pkg)
}

/// Sandbox runtime options controlling base URL, host-injected credentials, and timeout.
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub base_url: String,
    pub credentials: AdapterCredentials,
    pub timeout: Duration,
    pub allow_http_local_ports: bool,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            credentials: AdapterCredentials::default(),
            timeout: Duration::from_secs(20),
            allow_http_local_ports: false,
        }
    }
}

/// HTTP response returned inside the sandbox (with `Set-Cookie` stripped).
#[derive(Debug, Clone)]
pub struct SandboxHttpResponse {
    pub status: u16,
    pub final_url: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// Security-enforcing sandbox HTTP client with strict domain allowlist,
/// forbidden manual credential header checks, redirect validation, and cross-domain credential stripping.
pub struct SandboxHttpClient {
    base_url: String,
    creds: AdapterCredentials,
    primary_set: HashSet<String>,
    network_set: HashSet<String>,
    cred_set: HashSet<String>,
    allow_http_local_ports: bool,
    has_custom_client: bool,
    req_count: AtomicU32,
    http: reqwest::Client,
}

fn effective_exec_timeout(raw: Duration) -> Duration {
    if raw.is_zero() {
        DEFAULT_EXEC_TIMEOUT
    } else {
        raw.min(MAX_EXEC_TIMEOUT)
    }
}

fn is_disallowed_ssrf_ip(ip: std::net::IpAddr) -> bool {
    if hexgate_core::is_private_or_local_ip(ip) || ip.is_multicast() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_broadcast(),
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .is_some_and(|v4| v4.is_multicast() || v4.is_broadcast()),
    }
}

fn is_disallowed_ssrf_url(url: &reqwest::Url) -> bool {
    if hexgate_core::is_private_or_local_url(url.as_str()) {
        return true;
    }
    let Some(raw_host) = url.host_str() else {
        return true;
    };
    let trimmed = raw_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    let host_no_zone = trimmed
        .split_once("%25")
        .or_else(|| trimmed.split_once('%'))
        .map_or(trimmed, |(h, _)| h);
    let low = host_no_zone.to_ascii_lowercase();
    if low == "localhost"
        || low.ends_with(".localhost")
        || low == "host.docker.internal"
        || low.ends_with(".local")
        || low.ends_with(".internal")
        || low.ends_with(".lan")
    {
        return true;
    }
    if let Ok(ip) = host_no_zone.parse::<std::net::IpAddr>() {
        return is_disallowed_ssrf_ip(ip);
    }
    false
}

#[derive(Debug)]
struct SsrfDnsBlockedError(String);

impl std::fmt::Display for SsrfDnsBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SsrfDnsBlockedError {}

/// Custom `reqwest::dns::Resolve` that validates every resolved IP against SSRF rules
/// directly inside the connector so `SandboxHttpClient` reuses one pooled `reqwest::Client`
/// across requests and redirects without DNS-rebinding TOCTOU gaps.
struct SsrfSafeDnsResolver;

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let addrs: Vec<std::net::SocketAddr> = resolved.collect();
            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DNS lookup returned no addresses for {host:?}"),
                ));
                return Err(err);
            }
            if addrs.iter().any(|addr| is_disallowed_ssrf_ip(addr.ip())) {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(SsrfDnsBlockedError(
                    format!("host {host:?} resolved to a disallowed private or local address"),
                ));
                return Err(err);
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn find_ssrf_dns_blocked_error<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a str> {
    let mut current: Option<&'a (dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(blocked) = e.downcast_ref::<SsrfDnsBlockedError>() {
            return Some(blocked.0.as_str());
        }
        current = e.source();
    }
    None
}

impl SandboxHttpClient {
    pub fn new(pkg: &AdapterPackage, opts: &RuntimeOptions) -> Result<Self> {
        let timeout = effective_exec_timeout(opts.timeout);
        // Disable automatic redirects so every hop is manually validated and stripped on cross-domain.
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout);
        if !opts.allow_http_local_ports {
            builder = builder.dns_resolver(Arc::new(SsrfSafeDnsResolver));
        }
        let http = builder
            .build()
            .map_err(|e| HexError::Network(e.to_string()))?;

        Self::new_inner(pkg, opts, http, false)
    }

    /// Construct a sandbox HTTP client backed by a caller-provided `reqwest::Client`
    /// (for example to inherit proxy or TLS settings from `PtSource`).
    /// Note: callers should configure `reqwest::redirect::Policy::none()` on `http`.
    pub fn new_with_client(
        pkg: &AdapterPackage,
        opts: &RuntimeOptions,
        http: reqwest::Client,
    ) -> Result<Self> {
        Self::new_inner(pkg, opts, http, true)
    }

    fn new_inner(
        pkg: &AdapterPackage,
        opts: &RuntimeOptions,
        http: reqwest::Client,
        has_custom_client: bool,
    ) -> Result<Self> {
        let base_url = if opts.base_url.trim().is_empty() {
            pkg.primary_base_url()
        } else {
            opts.base_url.trim().trim_end_matches('/').to_owned()
        };
        let mut primary_set = HashSet::new();
        let mut network_set = HashSet::new();
        let mut cred_set = HashSet::new();

        for d in &pkg.domains {
            let low = d.to_ascii_lowercase();
            primary_set.insert(low.clone());
            network_set.insert(low);
        }
        if let Ok(u) = reqwest::Url::parse(&base_url)
            && let Some(h) = u.host_str()
        {
            let low = h.to_ascii_lowercase();
            primary_set.insert(low.clone());
            network_set.insert(low);
        }
        for d in &pkg.network_domains {
            network_set.insert(d.to_ascii_lowercase());
        }
        for d in &pkg.credential_domains {
            let low = d.to_ascii_lowercase();
            cred_set.insert(low.clone());
            network_set.insert(low);
        }

        Ok(Self {
            base_url,
            creds: opts.credentials.clone(),
            primary_set,
            network_set,
            cred_set,
            allow_http_local_ports: opts.allow_http_local_ports,
            has_custom_client,
            req_count: AtomicU32::new(0),
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn is_host_allowed(&self, host: &str) -> bool {
        let low = host.trim().to_ascii_lowercase();
        !low.is_empty() && self.network_set.contains(&low)
    }

    pub fn is_primary_host(&self, host: &str) -> bool {
        self.primary_set.contains(&host.trim().to_ascii_lowercase())
    }

    /// Primary hosts allow credential injection without `https -> http` scheme downgrade;
    /// `credential_domains` ONLY allow HTTPS on port 443.
    pub fn can_inject_credentials(&self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let low = host.to_ascii_lowercase();
        if self.primary_set.contains(&low) {
            let base_is_https = reqwest::Url::parse(&self.base_url)
                .map(|u| u.scheme().eq_ignore_ascii_case("https"))
                .unwrap_or(true);
            if base_is_https && !url.scheme().eq_ignore_ascii_case("https") {
                return false;
            }
            return true;
        }
        if self.cred_set.contains(&low) {
            return url.scheme().eq_ignore_ascii_case("https")
                && url.port().is_none_or(|p| p == 443);
        }
        false
    }

    pub fn validate_target_url(&self, url: &reqwest::Url) -> Result<()> {
        let scheme = url.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(HexError::InvalidInput(format!(
                "disallowed URL scheme: {scheme}"
            )));
        }
        let host = url.host_str().unwrap_or("");
        if !self.is_host_allowed(host) {
            return Err(HexError::RiskBlocked(format!(
                "host {host:?} is not in adapter domain allowlist"
            )));
        }
        if !self.allow_http_local_ports && is_disallowed_ssrf_url(url) {
            return Err(HexError::RiskBlocked(format!(
                "host {host:?} is a disallowed private or local address"
            )));
        }
        Ok(())
    }

    pub fn resolve_url(&self, raw: &str) -> Result<reqwest::Url> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return reqwest::Url::parse(&self.base_url)
                .map_err(|e| HexError::InvalidInput(format!("invalid base url: {e}")));
        }
        if let Ok(abs) = reqwest::Url::parse(trimmed) {
            return Ok(abs);
        }
        let base = reqwest::Url::parse(&self.base_url)
            .map_err(|e| HexError::InvalidInput(format!("invalid base url: {e}")))?;
        base.join(trimmed)
            .map_err(|e| HexError::InvalidInput(format!("invalid relative url {raw:?}: {e}")))
    }

    pub fn resolve_url_with_base(&self, path: &str, custom_base: Option<&str>) -> String {
        let base_str = custom_base
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.base_url);
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return base_str.to_owned();
        }
        if let Ok(abs) = reqwest::Url::parse(trimmed) {
            return abs.to_string();
        }
        match reqwest::Url::parse(base_str).and_then(|b| b.join(trimmed)) {
            Ok(joined) => joined.to_string(),
            Err(_) => trimmed.to_owned(),
        }
    }

    fn build_headers_for_url(
        &self,
        url: &reqwest::Url,
        extra_headers: &BTreeMap<String, String>,
        auth_mode: &str,
    ) -> Result<HeaderMap> {
        let mut hdrs = HeaderMap::new();
        let ua = if self.creds.user_agent.trim().is_empty() {
            "Mozilla/5.0 (compatible; Hexgate-PT-Adapter/1.0)"
        } else {
            self.creds.user_agent.trim()
        };
        if let Ok(v) = HeaderValue::from_str(ua) {
            hdrs.insert(reqwest::header::USER_AGENT, v);
        }

        for (k, v) in extra_headers {
            let lk = k.trim().to_ascii_lowercase();
            if FORBIDDEN_MANUAL_HEADERS.contains(&lk.as_str()) {
                return Err(HexError::RiskBlocked(format!(
                    "manual {k:?} header is forbidden; use opts.auth instead"
                )));
            }
            if lk.is_empty() {
                continue;
            }
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(lk.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                hdrs.insert(name, val);
            }
        }

        let mode = auth_mode.trim().to_ascii_lowercase();
        let mode = if mode.is_empty() {
            "all"
        } else {
            mode.as_str()
        };
        if mode != "none" && self.can_inject_credentials(url) {
            let inject_cookie = matches!(mode, "all" | "cookie") && !self.creds.cookie.is_empty();
            let inject_auth =
                matches!(mode, "all" | "authorization") && !self.creds.authorization.is_empty();
            let inject_apikey = matches!(mode, "all" | "api_key") && !self.creds.api_key.is_empty();

            if inject_cookie && let Ok(v) = HeaderValue::from_str(&self.creds.cookie) {
                hdrs.insert(reqwest::header::COOKIE, v);
            }
            if inject_auth && let Ok(v) = HeaderValue::from_str(&self.creds.authorization) {
                hdrs.insert(reqwest::header::AUTHORIZATION, v);
            }
            if inject_apikey && let Ok(v) = HeaderValue::from_str(&self.creds.api_key) {
                hdrs.insert(HeaderName::from_static("x-api-key"), v);
            }
        }
        Ok(hdrs)
    }

    /// Execute an HTTP request enforcing domain allowlist, forbidden headers, per-hop redirect
    /// allowlist & credential stripping, request quota, and response byte ceiling.
    pub async fn request(
        &self,
        method: &str,
        raw_url: &str,
        body: Option<Vec<u8>>,
        extra_headers: &BTreeMap<String, String>,
        auth_mode: &str,
        max_bytes: usize,
    ) -> Result<SandboxHttpResponse> {
        self.request_with_deadline(
            method,
            raw_url,
            body,
            extra_headers,
            auth_mode,
            max_bytes,
            None,
        )
        .await
    }

    /// Execute an HTTP request with an optional wall-clock deadline.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_with_deadline(
        &self,
        method: &str,
        raw_url: &str,
        body: Option<Vec<u8>>,
        extra_headers: &BTreeMap<String, String>,
        auth_mode: &str,
        max_bytes: usize,
        deadline: Option<Instant>,
    ) -> Result<SandboxHttpResponse> {
        let count = self.req_count.fetch_add(1, Ordering::SeqCst) + 1;
        if count > MAX_HTTP_REQUESTS {
            return Err(HexError::RateLimited(format!(
                "HTTP request quota exceeded (max {MAX_HTTP_REQUESTS})"
            )));
        }

        let mut cur_url = self.resolve_url(raw_url)?;
        let mut cur_method = method.trim().to_ascii_uppercase();
        if cur_method.is_empty() {
            cur_method = "GET".into();
        }
        let mut cur_body = body;

        for hop in 0..=MAX_REDIRECTS {
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                return Err(HexError::Other("execution timeout or cancelled".into()));
            }
            self.validate_target_url(&cur_url)?;
            // For caller-supplied custom clients (which don't carry `SsrfSafeDnsResolver`),
            // keep explicit pre-connect DNS validation; for default clients, `self.http`
            // enforces SSRF validation directly during DNS resolution inside the connector.
            if !self.allow_http_local_ports && self.has_custom_client {
                let raw_host = cur_url.host_str().unwrap_or("");
                let lookup_host_str = raw_host
                    .trim()
                    .trim_start_matches('[')
                    .trim_end_matches(']');
                let port = cur_url
                    .port_or_known_default()
                    .ok_or_else(|| HexError::InvalidInput("missing URL port".into()))?;
                let lookup_fut = tokio::net::lookup_host((lookup_host_str, port));
                let resolved = if let Some(dl) = deadline {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(HexError::Other("execution timeout or cancelled".into()));
                    }
                    tokio::time::timeout(rem, lookup_fut)
                        .await
                        .map_err(|_| HexError::Other("execution timeout or cancelled".into()))?
                        .map_err(|e| {
                            HexError::Network(format!("DNS lookup failed for {raw_host:?}: {e}"))
                        })?
                } else {
                    lookup_fut.await.map_err(|e| {
                        HexError::Network(format!("DNS lookup failed for {raw_host:?}: {e}"))
                    })?
                };
                let addrs: Vec<std::net::SocketAddr> = resolved.collect();
                if addrs.is_empty() {
                    return Err(HexError::Network(format!(
                        "DNS lookup returned no addresses for {raw_host:?}"
                    )));
                }
                if addrs.iter().any(|addr| is_disallowed_ssrf_ip(addr.ip())) {
                    return Err(HexError::RiskBlocked(format!(
                        "host {raw_host:?} resolved to a disallowed private or local address"
                    )));
                }
            }
            let headers = self.build_headers_for_url(&cur_url, extra_headers, auth_mode)?;
            let req_method = reqwest::Method::from_bytes(cur_method.as_bytes()).map_err(|_| {
                HexError::InvalidInput(format!("invalid HTTP method: {cur_method}"))
            })?;
            let mut req = self
                .http
                .request(req_method, cur_url.clone())
                .headers(headers);
            if let Some(ref b) = cur_body {
                req = req.body(b.clone());
            }

            let map_send_err = |e: reqwest::Error| {
                if let Some(msg) = find_ssrf_dns_blocked_error(&e) {
                    HexError::RiskBlocked(msg.to_owned())
                } else {
                    HexError::Network(format!("HTTP request failed: {}", e.without_url()))
                }
            };

            let send_fut = req.send();
            let mut resp = if let Some(dl) = deadline {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(HexError::Other("execution timeout or cancelled".into()));
                }
                tokio::time::timeout(rem, send_fut)
                    .await
                    .map_err(|_| HexError::Other("execution timeout or cancelled".into()))?
                    .map_err(map_send_err)?
            } else {
                send_fut.await.map_err(map_send_err)?
            };

            let status = resp.status();
            if status.is_redirection()
                && let Some(loc) = resp.headers().get(reqwest::header::LOCATION)
                && let Ok(loc_str) = loc.to_str()
            {
                if hop >= MAX_REDIRECTS {
                    return Err(HexError::Network("redirect limit exceeded".into()));
                }
                cur_url = cur_url
                    .join(loc_str.trim())
                    .map_err(|_| HexError::InvalidInput("invalid redirect Location".into()))?;
                if status.as_u16() == 301 || status.as_u16() == 302 || status.as_u16() == 303 {
                    cur_method = "GET".into();
                    cur_body = None;
                }
                continue;
            }

            let mut resp_headers: HashMap<String, String> = HashMap::new();
            for (k, v) in resp.headers() {
                let lk = k.as_str().to_ascii_lowercase();
                if lk == "set-cookie" {
                    continue;
                }
                if let Ok(s) = v.to_str() {
                    resp_headers
                        .entry(lk)
                        .and_modify(|existing| {
                            existing.push_str(", ");
                            existing.push_str(s);
                        })
                        .or_insert_with(|| s.to_owned());
                }
            }

            let mut body_buf = Vec::new();
            loop {
                let next_chunk = if let Some(dl) = deadline {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(HexError::Other("execution timeout or cancelled".into()));
                    }
                    tokio::time::timeout(rem, resp.chunk())
                        .await
                        .map_err(|_| HexError::Other("execution timeout or cancelled".into()))?
                        .map_err(|_| {
                            HexError::Network("failed reading HTTP response body".into())
                        })?
                } else {
                    resp.chunk().await.map_err(|_| {
                        HexError::Network("failed reading HTTP response body".into())
                    })?
                };
                let Some(chunk) = next_chunk else {
                    break;
                };
                if body_buf.len() + chunk.len() > max_bytes {
                    return Err(HexError::InvalidInput(format!(
                        "HTTP response exceeded size limit ({max_bytes} bytes)"
                    )));
                }
                body_buf.extend_from_slice(&chunk);
            }

            return Ok(SandboxHttpResponse {
                status: status.as_u16(),
                final_url: cur_url.to_string(),
                headers: resp_headers,
                body: body_buf,
            });
        }
        Err(HexError::Network("redirect limit exceeded".into()))
    }
}

/// Resolve declarative rules either from `pkg.rules` or from a JSON-encoded `pkg.script`.
fn resolve_declarative_rule(pkg: &AdapterPackage, operation: &str) -> Option<DeclarativeOpRule> {
    if let Some(rule) = pkg.rules.get(operation) {
        return Some(rule.clone());
    }
    let trimmed = pkg.script.trim();
    if trimmed.starts_with('{') {
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, DeclarativeOpRule>>(trimmed)
            && let Some(rule) = map.get(operation)
        {
            return Some(rule.clone());
        }
        if let Ok(single) = serde_json::from_str::<DeclarativeOpRule>(trimmed)
            && !single.url.trim().is_empty()
        {
            return Some(single);
        }
    }
    None
}

fn interpolate_template(
    tpl: &str,
    base_url: &str,
    creds: &AdapterCredentials,
    input: &ExecutionInput,
    settings: &BTreeMap<String, String>,
) -> String {
    let mut s = tpl.to_owned();
    let page = input.page.max(1);
    let limit = if input.limit == 0 { 50 } else { input.limit };
    s = s.replace("{base_url}", base_url);
    s = s.replace("{rss_url}", creds.rss_url.trim());
    s = s.replace("{query}", &urlencoding::encode(&input.query));
    s = s.replace("{query_raw}", &input.query);
    s = s.replace("{imdb_id}", &urlencoding::encode(&input.imdb_id));
    s = s.replace("{tmdb_id}", &input.tmdb_id.to_string());
    s = s.replace("{media_type}", &urlencoding::encode(&input.media_type));
    s = s.replace("{page}", &page.to_string());
    s = s.replace("{limit}", &limit.to_string());
    s = s.replace("{torrent_id}", &urlencoding::encode(&input.torrent_id));
    s = s.replace("{download_url}", input.download_url.trim());
    for (k, v) in settings {
        s = s.replace(&format!("{{settings.{k}}}"), &urlencoding::encode(v));
    }
    s
}

fn interpolate_json_value(
    val: &Value,
    base_url: &str,
    creds: &AdapterCredentials,
    input: &ExecutionInput,
    settings: &BTreeMap<String, String>,
) -> Value {
    match val {
        Value::String(s) => {
            Value::String(interpolate_template(s, base_url, creds, input, settings))
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| interpolate_json_value(v, base_url, creds, input, settings))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        interpolate_json_value(v, base_url, creds, input, settings),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn json_dot_get<'a>(val: &'a Value, path: &str) -> Option<&'a Value> {
    if path.trim().is_empty() {
        return Some(val);
    }
    let mut cur = val;
    for seg in path.split('.') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        cur = cur.get(seg)?;
    }
    Some(cur)
}

fn val_as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn val_as_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_as_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn val_as_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    }
}

fn build_effective_settings(
    pkg: &AdapterPackage,
    creds: &AdapterCredentials,
) -> BTreeMap<String, String> {
    let mut settings = BTreeMap::new();
    for f in &pkg.settings_fields {
        if !f.default.is_empty() {
            settings.insert(f.key.clone(), f.default.clone());
        }
    }
    for (k, v) in &creds.settings {
        settings.insert(k.clone(), v.clone());
    }
    settings
}

// ============================================================================
// Boa JS Sandbox Runtime (`boa_engine 0.22` + `scraper 0.29`)
// ============================================================================

fn compile_css_selector(selector: &str) -> std::result::Result<scraper::Selector, String> {
    static CACHE: OnceLock<Mutex<HashMap<String, scraper::Selector>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(sel) = guard.get(selector)
    {
        return Ok(sel.clone());
    }
    let parsed = scraper::Selector::parse(selector)
        .map_err(|_| format!("invalid CSS selector {selector:?}"))?;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= MAX_COMPILED_SELECTORS {
            guard.clear();
        }
        guard.insert(selector.to_owned(), parsed.clone());
    }
    Ok(parsed)
}

fn resolve_html_element<'a>(
    doc: &'a scraper::Html,
    path: &[usize],
) -> Option<scraper::ElementRef<'a>> {
    let mut cur = doc.tree.root();
    for &child_idx in path {
        cur = cur.children().nth(child_idx)?;
    }
    scraper::ElementRef::wrap(cur)
}

fn collect_matching_html_paths(
    doc: &scraper::Html,
    scope_path: Option<&[usize]>,
    selector: &scraper::Selector,
) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    let (start_node, scope_elem, base_path) = match scope_path {
        Some(p) => {
            let Some(el) = resolve_html_element(doc, p) else {
                return out;
            };
            (*el, Some(el), p.to_vec())
        }
        None => (doc.tree.root(), None, Vec::new()),
    };

    // Iterative pre-order DFS starting at `start_node` itself to match Go `cascadia.Selector.MatchAll(n)`
    // (which tests `n` first, then recursively tests all descendants in document order).
    let mut stack = vec![(start_node, base_path)];

    while let Some((node, path)) = stack.pop() {
        if let Some(el) = scraper::ElementRef::wrap(node)
            && selector.matches_with_scope(&el, scope_elem)
        {
            out.push(path.clone());
        }
        let children: Vec<_> = node.children().enumerate().collect();
        for (idx, child) in children.into_iter().rev() {
            let mut p = Vec::with_capacity(path.len() + 1);
            p.extend_from_slice(&path);
            p.push(idx);
            stack.push((child, p));
        }
    }
    out
}

struct HtmlNodeEntry {
    doc_idx: usize,
    path: Vec<usize>,
    text_cache: Option<String>,
    html_cache: Option<String>,
}

struct SandboxRuntimeState {
    http: Arc<SandboxHttpClient>,
    rt: tokio::runtime::Handle,
    deadline: Instant,
    html_docs: RefCell<Vec<scraper::Html>>,
    html_total_bytes: RefCell<usize>,
    html_nodes: RefCell<Vec<HtmlNodeEntry>>,
}

fn check_sandbox_deadline(ctx: &Context) -> JsResult<()> {
    if let Some(st) = ctx.get_data::<SandboxRuntimeState>()
        && Instant::now() >= st.deadline
    {
        return Err(JsError::from(PanicError::new(
            "execution timeout or cancelled",
        )));
    }
    Ok(())
}

fn build_html_node_object(
    ctx: &mut Context,
    doc_idx: usize,
    path: Vec<usize>,
) -> JsResult<JsObject> {
    let node_id = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let mut nodes = st.html_nodes.borrow_mut();
        if nodes.len() >= MAX_HTML_NODES {
            return Err(JsNativeError::range()
                .with_message("HTML selection node limit exceeded")
                .into());
        }
        let id = nodes.len();
        nodes.push(HtmlNodeEntry {
            doc_idx,
            path,
            text_cache: None,
            html_cache: None,
        });
        id
    };

    let text_getter = FunctionObjectBuilder::new(
        ctx.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_this, _args, &id, ctx| html_node_get_text(id, ctx),
            node_id,
        ),
    )
    .name(JsString::from("get text"))
    .length(0)
    .constructor(false)
    .build();

    let html_getter = FunctionObjectBuilder::new(
        ctx.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_this, _args, &id, ctx| html_node_get_html(id, ctx),
            node_id,
        ),
    )
    .name(JsString::from("get html"))
    .length(0)
    .constructor(false)
    .build();

    let attrs_getter = FunctionObjectBuilder::new(
        ctx.realm(),
        NativeFunction::from_copy_closure_with_captures(
            |_this, _args, &id, ctx| html_node_get_attrs(id, ctx),
            node_id,
        ),
    )
    .name(JsString::from("get attrs"))
    .length(0)
    .constructor(false)
    .build();

    let select_fn = NativeFunction::from_copy_closure_with_captures(
        |_this, args, &id, ctx| html_node_select(id, args, ctx),
        node_id,
    );

    let accessor_attr = Attribute::ENUMERABLE | Attribute::CONFIGURABLE;
    let obj = ObjectInitializer::new(ctx)
        .accessor(
            JsString::from("text"),
            Some(text_getter),
            None,
            accessor_attr,
        )
        .accessor(
            JsString::from("html"),
            Some(html_getter),
            None,
            accessor_attr,
        )
        .accessor(
            JsString::from("attrs"),
            Some(attrs_getter),
            None,
            accessor_attr,
        )
        .function(select_fn, JsString::from("select"), 1)
        .build();
    Ok(obj)
}

fn build_html_selection_array(
    ctx: &mut Context,
    doc_idx: usize,
    paths: Vec<Vec<usize>>,
) -> JsResult<JsValue> {
    let mut vals = Vec::with_capacity(paths.len());
    for (idx, p) in paths.into_iter().enumerate() {
        if idx.is_multiple_of(256) {
            check_sandbox_deadline(ctx)?;
        }
        let obj = build_html_node_object(ctx, doc_idx, p)?;
        vals.push(obj.into());
    }
    Ok(JsArray::from_iter(vals, ctx).into())
}

fn html_node_get_text(node_id: usize, ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    let text = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let mut nodes = st.html_nodes.borrow_mut();
        let entry = nodes
            .get_mut(node_id)
            .ok_or_else(|| JsNativeError::error().with_message("invalid HTML node handle"))?;
        if let Some(ref cached) = entry.text_cache {
            cached.clone()
        } else {
            let docs = st.html_docs.borrow();
            let computed = docs
                .get(entry.doc_idx)
                .and_then(|d| resolve_html_element(d, &entry.path))
                .map(|el| el.text().collect::<String>().trim().to_owned())
                .unwrap_or_default();
            entry.text_cache = Some(computed.clone());
            computed
        }
    };
    Ok(JsString::from(text.as_str()).into())
}

fn html_node_get_html(node_id: usize, ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    let html = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let mut nodes = st.html_nodes.borrow_mut();
        let entry = nodes
            .get_mut(node_id)
            .ok_or_else(|| JsNativeError::error().with_message("invalid HTML node handle"))?;
        if let Some(ref cached) = entry.html_cache {
            cached.clone()
        } else {
            let docs = st.html_docs.borrow();
            let computed = docs
                .get(entry.doc_idx)
                .and_then(|d| resolve_html_element(d, &entry.path))
                .map(|el| el.html())
                .unwrap_or_default();
            entry.html_cache = Some(computed.clone());
            computed
        }
    };
    Ok(JsString::from(html.as_str()).into())
}

fn html_node_get_attrs(node_id: usize, ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    let pairs: Vec<(String, String)> = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let nodes = st.html_nodes.borrow();
        let entry = nodes
            .get(node_id)
            .ok_or_else(|| JsNativeError::error().with_message("invalid HTML node handle"))?;
        let docs = st.html_docs.borrow();
        docs.get(entry.doc_idx)
            .and_then(|d| resolve_html_element(d, &entry.path))
            .map(|el| {
                el.value()
                    .attrs()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut init = ObjectInitializer::new(ctx);
    for (k, v) in pairs {
        init.property(
            JsString::from(k.as_str()),
            JsString::from(v.as_str()),
            Attribute::all(),
        );
    }
    Ok(init.build().into())
}

fn html_node_select(node_id: usize, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Ok(JsArray::from_iter(Vec::new(), ctx).into());
    }
    let selector_str = args[0].to_string(ctx)?.to_std_string_escaped();
    let selector = compile_css_selector(&selector_str)
        .map_err(|msg| JsNativeError::error().with_message(msg))?;
    let (doc_idx, paths) = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let nodes = st.html_nodes.borrow();
        let entry = nodes
            .get(node_id)
            .ok_or_else(|| JsNativeError::error().with_message("invalid HTML node handle"))?;
        let doc_idx = entry.doc_idx;
        let docs = st.html_docs.borrow();
        let paths = docs
            .get(doc_idx)
            .map(|d| collect_matching_html_paths(d, Some(&entry.path), &selector))
            .unwrap_or_default();
        (doc_idx, paths)
    };
    build_html_selection_array(ctx, doc_idx, paths)
}

struct JsonConvertBudget {
    nodes: usize,
    string_bytes: usize,
    ops: usize,
}

impl JsonConvertBudget {
    fn new() -> Self {
        Self {
            nodes: 0,
            string_bytes: 0,
            ops: 0,
        }
    }

    fn consume_node(&mut self, ctx: &Context) -> JsResult<()> {
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > MAX_JSON_NODES {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "maximum JSON node count exceeded (max {MAX_JSON_NODES})"
                ))
                .into());
        }
        self.tick(ctx)
    }

    fn consume_string(&mut self, bytes: usize) -> JsResult<()> {
        self.string_bytes = self.string_bytes.saturating_add(bytes);
        if self.string_bytes > MAX_JSON_STRING_BYTES {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "maximum JSON string size exceeded (max {MAX_JSON_STRING_BYTES} bytes)"
                ))
                .into());
        }
        Ok(())
    }

    fn tick(&mut self, ctx: &Context) -> JsResult<()> {
        self.ops = self.ops.saturating_add(1);
        if self.ops.is_multiple_of(256) {
            check_sandbox_deadline(ctx)?;
        }
        Ok(())
    }
}

/// Convert any Boa `JsValue` into `serde_json::Value`, invoking own property getters
/// and omitting `undefined` / callable values consistently with ECMAScript JSON rules.
fn js_value_to_json(val: &JsValue, ctx: &mut Context) -> JsResult<Option<Value>> {
    let mut seen = HashSet::new();
    let mut budget = JsonConvertBudget::new();
    js_value_to_json_inner(val, ctx, &mut seen, &mut budget, 0)
}

fn js_value_to_json_inner(
    val: &JsValue,
    ctx: &mut Context,
    seen: &mut HashSet<JsObject>,
    budget: &mut JsonConvertBudget,
    depth: usize,
) -> JsResult<Option<Value>> {
    if depth > MAX_JSON_DEPTH {
        return Err(JsNativeError::range()
            .with_message("maximum JSON nesting depth exceeded")
            .into());
    }
    budget.consume_node(ctx)?;
    match val.variant() {
        JsVariant::Undefined | JsVariant::Symbol(_) => Ok(None),
        JsVariant::Null => Ok(Some(Value::Null)),
        JsVariant::Boolean(b) => Ok(Some(Value::Bool(b))),
        JsVariant::String(s) => {
            if budget.string_bytes.saturating_add(s.len()) > MAX_JSON_STRING_BYTES {
                return Err(JsNativeError::range()
                    .with_message(format!(
                        "maximum JSON string size exceeded (max {MAX_JSON_STRING_BYTES} bytes)"
                    ))
                    .into());
            }
            let owned = s.to_std_string_escaped();
            budget.consume_string(owned.len())?;
            Ok(Some(Value::String(owned)))
        }
        JsVariant::Integer32(i) => Ok(Some(Value::Number(i.into()))),
        JsVariant::Float64(f) => {
            if !f.is_finite() {
                Ok(Some(Value::Null))
            } else if f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
                Ok(Some(Value::Number((f as i64).into())))
            } else {
                Ok(Some(
                    serde_json::Number::from_f64(f)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                ))
            }
        }
        JsVariant::BigInt(bi) => {
            let owned = bi.to_string();
            budget.consume_string(owned.len())?;
            Ok(Some(Value::String(owned)))
        }
        JsVariant::Object(obj) => {
            if obj.is_callable() {
                return Ok(None);
            }
            if let Ok(js_date) = JsDate::from_object(obj.clone()) {
                let ms = js_date.get_time(ctx)?.as_number().unwrap_or(f64::NAN);
                if !ms.is_finite() {
                    return Ok(Some(Value::Null));
                }
                let iso = js_date.to_iso_string(ctx)?;
                let owned = iso.to_string(ctx)?.to_std_string_escaped();
                budget.consume_string(owned.len())?;
                return Ok(Some(Value::String(owned)));
            }
            if !seen.insert(obj.clone()) {
                return Err(JsNativeError::typ()
                    .with_message("cyclic object value")
                    .into());
            }
            let out = if obj.is_array() {
                let js_arr = JsArray::from_object(obj.clone())?;
                let len = js_arr.length(ctx)?;
                if len > MAX_JSON_ARRAY_LEN as u64 {
                    seen.remove(&obj);
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "maximum JSON array length exceeded (max {MAX_JSON_ARRAY_LEN})"
                        ))
                        .into());
                }
                let mut arr = Vec::with_capacity((len as usize).min(4096));
                for idx in 0..len {
                    if (idx as usize).is_multiple_of(256) {
                        check_sandbox_deadline(ctx)?;
                    }
                    let elem = obj.get(idx, ctx)?;
                    let v = js_value_to_json_inner(&elem, ctx, seen, budget, depth + 1)?
                        .unwrap_or(Value::Null);
                    arr.push(v);
                }
                Ok(Some(Value::Array(arr)))
            } else {
                let keys = obj.own_property_keys(ctx)?;
                if keys.len() > MAX_JSON_NODES {
                    seen.remove(&obj);
                    return Err(JsNativeError::range()
                        .with_message(format!(
                            "maximum JSON object key count exceeded (max {MAX_JSON_NODES})"
                        ))
                        .into());
                }
                let mut enum_keys = Vec::with_capacity(keys.len().min(4096));
                {
                    let borrowed = obj.borrow();
                    let props = borrowed.properties();
                    for key in keys {
                        if matches!(key, PropertyKey::Symbol(_)) {
                            continue;
                        }
                        let is_enum = props.get(&key).and_then(|d| d.enumerable()).unwrap_or(true);
                        if is_enum {
                            enum_keys.push(key);
                        }
                    }
                }
                let mut map = serde_json::Map::with_capacity(enum_keys.len().min(4096));
                for (idx, key) in enum_keys.into_iter().enumerate() {
                    if idx.is_multiple_of(256) {
                        check_sandbox_deadline(ctx)?;
                    }
                    let key_str = match &key {
                        PropertyKey::String(s) => s.to_std_string_escaped(),
                        PropertyKey::Index(i) => i.get().to_string(),
                        PropertyKey::Symbol(_) => continue,
                    };
                    budget.consume_string(key_str.len())?;
                    let prop_val = obj.get(key, ctx)?;
                    if let Some(jv) =
                        js_value_to_json_inner(&prop_val, ctx, seen, budget, depth + 1)?
                    {
                        map.insert(key_str, jv);
                    }
                }
                Ok(Some(Value::Object(map)))
            };
            seen.remove(&obj);
            out
        }
    }
}

fn extract_http_opts(
    val: Option<&JsValue>,
    ctx: &mut Context,
) -> JsResult<(String, BTreeMap<String, String>)> {
    let mut auth_mode = "all".to_owned();
    let mut headers = BTreeMap::new();
    let Some(v) = val else {
        return Ok((auth_mode, headers));
    };
    if v.is_undefined() || v.is_null() {
        return Ok((auth_mode, headers));
    }
    let Some(obj) = v.as_object() else {
        return Ok((auth_mode, headers));
    };

    let raw_auth = obj.get(JsString::from("auth"), ctx)?;
    if !raw_auth.is_undefined() && !raw_auth.is_null() {
        let s = raw_auth.to_string(ctx)?.to_std_string_escaped();
        if !s.trim().is_empty() {
            auth_mode = s.trim().to_owned();
        }
    }

    let raw_headers = obj.get(JsString::from("headers"), ctx)?;
    if let Some(hdr_obj) = raw_headers.as_object() {
        let keys = hdr_obj.own_property_keys(ctx)?;
        for key in keys {
            let key_str = match &key {
                PropertyKey::String(s) => s.to_std_string_escaped(),
                PropertyKey::Index(i) => i.get().to_string(),
                PropertyKey::Symbol(_) => continue,
            };
            let hv = hdr_obj.get(key, ctx)?;
            if !hv.is_undefined() && !hv.is_null() {
                let hvs = hv.to_string(ctx)?.to_std_string_escaped();
                headers.insert(key_str, hvs);
            }
        }
    }
    Ok((auth_mode, headers))
}

fn sandbox_http_response_to_js(resp: SandboxHttpResponse, ctx: &mut Context) -> JsResult<JsValue> {
    let mut hdrs_init = ObjectInitializer::new(ctx);
    for (k, v) in resp.headers {
        hdrs_init.property(
            JsString::from(k.as_str()),
            JsString::from(v.as_str()),
            Attribute::all(),
        );
    }
    let hdrs_obj = hdrs_init.build();
    let body_str = String::from_utf8_lossy(&resp.body);
    let out = ObjectInitializer::new(ctx)
        .property(
            JsString::from("status"),
            i32::from(resp.status),
            Attribute::all(),
        )
        .property(
            JsString::from("url"),
            JsString::from(resp.final_url.as_str()),
            Attribute::all(),
        )
        .property(JsString::from("headers"), hdrs_obj, Attribute::all())
        .property(
            JsString::from("body"),
            JsString::from(body_str.as_ref()),
            Attribute::all(),
        )
        .build();
    Ok(out.into())
}

fn map_sandbox_http_err(err: HexError) -> JsError {
    match err {
        HexError::Other(ref msg) if msg.contains("execution timeout") => {
            JsError::from(PanicError::new(msg.as_str()))
        }
        other => JsNativeError::error()
            .with_message(other.to_string())
            .into(),
    }
}

fn js_http_get(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("http_get requires url argument")
            .into());
    }
    let raw_url = args[0].to_string(ctx)?.to_std_string_escaped();
    let (auth_mode, extra_headers) = extract_http_opts(args.get(1), ctx)?;
    let (http, rt, deadline) = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        (Arc::clone(&st.http), st.rt.clone(), st.deadline)
    };
    let resp = rt
        .block_on(http.request_with_deadline(
            "GET",
            &raw_url,
            None,
            &extra_headers,
            &auth_mode,
            MAX_RESPONSE_BYTES,
            Some(deadline),
        ))
        .map_err(map_sandbox_http_err)?;
    sandbox_http_response_to_js(resp, ctx)
}

fn js_http_post(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("http_post requires url argument")
            .into());
    }
    let raw_url = args[0].to_string(ctx)?.to_std_string_escaped();
    let body_bytes = match args.get(1) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            if let Some(s) = v.as_string() {
                Some(s.to_std_string_escaped().into_bytes())
            } else {
                let jv = js_value_to_json(v, ctx)?.unwrap_or(Value::Null);
                let encoded = serde_json::to_vec(&jv).map_err(|_| {
                    JsNativeError::typ().with_message("failed to serialize http_post body")
                })?;
                Some(encoded)
            }
        }
        _ => None,
    };
    let (auth_mode, extra_headers) = extract_http_opts(args.get(2), ctx)?;
    let (http, rt, deadline) = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        (Arc::clone(&st.http), st.rt.clone(), st.deadline)
    };
    let resp = rt
        .block_on(http.request_with_deadline(
            "POST",
            &raw_url,
            body_bytes,
            &extra_headers,
            &auth_mode,
            MAX_RESPONSE_BYTES,
            Some(deadline),
        ))
        .map_err(map_sandbox_http_err)?;
    sandbox_http_response_to_js(resp, ctx)
}

fn js_torrent_get(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("torrent_get requires url argument")
            .into());
    }
    let raw_url = args[0].to_string(ctx)?.to_std_string_escaped();
    let (auth_mode, extra_headers) = extract_http_opts(args.get(1), ctx)?;
    let (http, rt, deadline) = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        (Arc::clone(&st.http), st.rt.clone(), st.deadline)
    };
    let resp = rt
        .block_on(http.request_with_deadline(
            "GET",
            &raw_url,
            None,
            &extra_headers,
            &auth_mode,
            MAX_TORRENT_BYTES,
            Some(deadline),
        ))
        .map_err(map_sandbox_http_err)?;
    if resp.status < 200 || resp.status >= 300 {
        return Err(JsNativeError::error()
            .with_message(format!(
                "torrent_get received non-2xx HTTP status {}",
                resp.status
            ))
            .into());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&resp.body);
    Ok(JsString::from(b64.as_str()).into())
}

fn js_html_select(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.len() < 2 {
        return Err(JsNativeError::typ()
            .with_message("html_select requires (html, selector)")
            .into());
    }
    let raw_html = args[0].to_string(ctx)?.to_std_string_escaped();
    let selector_str = args[1].to_string(ctx)?.to_std_string_escaped();
    let selector = compile_css_selector(&selector_str)
        .map_err(|msg| JsNativeError::error().with_message(msg))?;
    {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        if st.html_docs.borrow().len() >= MAX_HTML_DOCS {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "HTML document limit exceeded (max {MAX_HTML_DOCS})"
                ))
                .into());
        }
        let next_total = st.html_total_bytes.borrow().saturating_add(raw_html.len());
        if next_total > MAX_HTML_TOTAL_BYTES {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "HTML total input byte limit exceeded (max {MAX_HTML_TOTAL_BYTES})"
                ))
                .into());
        }
        *st.html_total_bytes.borrow_mut() = next_total;
    }
    let doc = scraper::Html::parse_document(&raw_html);
    let paths = collect_matching_html_paths(&doc, None, &selector);
    let doc_idx = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        let mut docs = st.html_docs.borrow_mut();
        let idx = docs.len();
        docs.push(doc);
        idx
    };
    build_html_selection_array(ctx, doc_idx, paths)
}

fn parse_rss_xml_for_js(raw_xml: &str) -> std::result::Result<Vec<Value>, &'static str> {
    let trimmed = raw_xml.trim();
    if trimmed.is_empty() || !trimmed.contains('<') {
        return Err("invalid RSS XML");
    }
    let mut reader = Reader::from_str(trimmed);
    let mut buf = Vec::new();
    let mut seen_feed_root = false;
    let mut in_item = false;
    let mut is_atom = false;
    let mut cur_tag = String::new();

    let mut title = String::new();
    let mut guid = String::new();
    let mut link = String::new();
    let mut alt_link = String::new();
    let mut enclosure_url = String::new();
    let mut enclosure_len: i64 = 0;
    let mut pub_date = String::new();
    let mut description = String::new();

    let mut out = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local = tag.rsplit(':').next().unwrap_or(&tag).to_owned();
                if matches!(local.as_str(), "rss" | "channel" | "feed" | "rdf") {
                    seen_feed_root = true;
                }
                if local == "item" || local == "entry" {
                    seen_feed_root = true;
                    in_item = true;
                    is_atom = local == "entry";
                    cur_tag.clear();
                    title.clear();
                    guid.clear();
                    link.clear();
                    alt_link.clear();
                    enclosure_url.clear();
                    enclosure_len = 0;
                    pub_date.clear();
                    description.clear();
                } else if in_item {
                    if local == "enclosure" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).into_owned()
                                });
                            if k == "url" {
                                enclosure_url = v;
                            } else if k == "length" {
                                enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                            }
                        }
                    } else if is_atom && local == "link" {
                        parse_atom_link_attrs(
                            &e,
                            &mut link,
                            &mut alt_link,
                            &mut enclosure_url,
                            &mut enclosure_len,
                        );
                    }
                    cur_tag = local;
                }
            }
            Ok(Event::Empty(e)) => {
                if !in_item {
                    buf.clear();
                    continue;
                }
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local = tag.rsplit(':').next().unwrap_or(&tag);
                if local == "enclosure" {
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = attr
                            .unescape_value()
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
                        if k == "url" {
                            enclosure_url = v;
                        } else if k == "length" {
                            enclosure_len = v.trim().parse::<i64>().unwrap_or(0);
                        }
                    }
                } else if is_atom && local == "link" {
                    parse_atom_link_attrs(
                        &e,
                        &mut link,
                        &mut alt_link,
                        &mut enclosure_url,
                        &mut enclosure_len,
                    );
                }
            }
            Ok(Event::Text(e)) => {
                if in_item {
                    let raw = e.decode().unwrap_or_default();
                    let txt = quick_xml::escape::unescape(&raw)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| raw.into_owned());
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" if !is_atom => link.push_str(&txt),
                        "guid" | "id" => guid.push_str(&txt),
                        "pubdate" | "published" => pub_date.push_str(&txt),
                        "updated" if pub_date.is_empty() => pub_date.push_str(&txt),
                        "description" | "summary" | "content" => description.push_str(&txt),
                        _ => {}
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_item {
                    let resolved = match e.resolve_char_ref() {
                        Ok(Some(ch)) => ch.to_string(),
                        _ => match e.decode().unwrap_or_default().as_ref() {
                            "amp" => "&".to_owned(),
                            "lt" => "<".to_owned(),
                            "gt" => ">".to_owned(),
                            "quot" => "\"".to_owned(),
                            "apos" => "'".to_owned(),
                            other => format!("&{other};"),
                        },
                    };
                    match cur_tag.as_str() {
                        "title" => title.push_str(&resolved),
                        "link" if !is_atom => link.push_str(&resolved),
                        "guid" | "id" => guid.push_str(&resolved),
                        "description" | "summary" | "content" => description.push_str(&resolved),
                        _ => {}
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_item {
                    let txt = String::from_utf8_lossy(&e);
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" if !is_atom => link.push_str(&txt),
                        "guid" | "id" => guid.push_str(&txt),
                        "description" | "summary" | "content" => description.push_str(&txt),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let local = tag.rsplit(':').next().unwrap_or(&tag);
                if (local == "item" || local == "entry") && in_item {
                    in_item = false;
                    let page_url = if is_atom && !alt_link.trim().is_empty() {
                        alt_link.trim().to_owned()
                    } else {
                        link.trim().to_owned()
                    };
                    let dl_url = if !enclosure_url.trim().is_empty() {
                        enclosure_url.trim().to_owned()
                    } else {
                        page_url.clone()
                    };
                    out.push(serde_json::json!({
                        "title": title.trim(),
                        "guid": guid.trim(),
                        "page_url": page_url,
                        "download_url": dl_url,
                        "size": enclosure_len,
                        "publish_time": pub_date.trim(),
                        "description": description.trim(),
                    }));
                } else if in_item && local == cur_tag {
                    cur_tag.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return Err("invalid RSS XML"),
            _ => {}
        }
        buf.clear();
    }

    if !seen_feed_root {
        return Err("invalid RSS XML");
    }
    Ok(out)
}

fn parse_atom_link_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    link: &mut String,
    alt_link: &mut String,
    enclosure_url: &mut String,
    enclosure_len: &mut i64,
) {
    let mut rel = String::new();
    let mut href = String::new();
    let mut length: i64 = 0;
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        let v = attr
            .unescape_value()
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
        match k.as_str() {
            "rel" => rel = v.trim().to_ascii_lowercase(),
            "href" => href = v.trim().to_owned(),
            "length" => length = v.trim().parse::<i64>().unwrap_or(0),
            _ => {}
        }
    }
    if href.is_empty() {
        return;
    }
    if rel == "enclosure" {
        *enclosure_url = href;
        if length > 0 {
            *enclosure_len = length;
        }
    } else if rel == "alternate" || rel.is_empty() {
        if alt_link.is_empty() {
            *alt_link = href.clone();
        }
        if link.is_empty() {
            *link = href;
        }
    }
}

fn js_rss_items(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Err(JsNativeError::typ()
            .with_message("rss_items requires xml string")
            .into());
    }
    let raw_xml = args[0].to_string(ctx)?.to_std_string_escaped();
    let items =
        parse_rss_xml_for_js(&raw_xml).map_err(|msg| JsNativeError::error().with_message(msg))?;
    JsValue::from_json(&Value::Array(items), ctx)
}

fn js_json_parse(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Ok(JsValue::null());
    }
    let text = args[0].to_string(ctx)?.to_std_string_escaped();
    let val: Value = serde_json::from_str(&text)
        .map_err(|_| JsNativeError::error().with_message("invalid JSON string"))?;
    JsValue::from_json(&val, ctx)
}

fn js_json_stringify(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Ok(JsString::from("null").into());
    }
    let jv = js_value_to_json(args.get_or_undefined(0), ctx)?.unwrap_or(Value::Null);
    let s = serde_json::to_string(&jv)
        .map_err(|_| JsNativeError::error().with_message("failed to stringify JSON"))?;
    Ok(JsString::from(s.as_str()).into())
}

fn js_absolute_url(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    let http = {
        let st = ctx.get_data::<SandboxRuntimeState>().ok_or_else(|| {
            JsNativeError::error().with_message("sandbox runtime state unavailable")
        })?;
        Arc::clone(&st.http)
    };
    if args.is_empty() {
        return Ok(JsString::from(http.base_url()).into());
    }
    let path = args[0].to_string(ctx)?.to_std_string_escaped();
    let custom_base = match args.get(1) {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            let s = v.to_string(ctx)?.to_std_string_escaped();
            if s.trim().is_empty() { None } else { Some(s) }
        }
        _ => None,
    };
    let resolved = http.resolve_url_with_base(&path, custom_base.as_deref());
    Ok(JsString::from(resolved.as_str()).into())
}

/// Match Go `net/url.QueryEscape` (`application/x-www-form-urlencoded`, space -> `+`).
fn query_escape(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn js_url_encode(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    check_sandbox_deadline(ctx)?;
    if args.is_empty() {
        return Ok(JsString::from("").into());
    }
    let text = args[0].to_string(ctx)?.to_std_string_escaped();
    let encoded = query_escape(&text);
    Ok(JsString::from(encoded.as_str()).into())
}

fn register_sandbox_builtins(ctx: &mut Context) -> JsResult<()> {
    ctx.register_global_builtin_callable(
        JsString::from("http_get"),
        2,
        NativeFunction::from_fn_ptr(js_http_get),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("http_post"),
        3,
        NativeFunction::from_fn_ptr(js_http_post),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("torrent_get"),
        2,
        NativeFunction::from_fn_ptr(js_torrent_get),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("html_select"),
        2,
        NativeFunction::from_fn_ptr(js_html_select),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("rss_items"),
        1,
        NativeFunction::from_fn_ptr(js_rss_items),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("json_parse"),
        1,
        NativeFunction::from_fn_ptr(js_json_parse),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("json_stringify"),
        1,
        NativeFunction::from_fn_ptr(js_json_stringify),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("absolute_url"),
        2,
        NativeFunction::from_fn_ptr(js_absolute_url),
    )?;
    ctx.register_global_builtin_callable(
        JsString::from("url_encode"),
        1,
        NativeFunction::from_fn_ptr(js_url_encode),
    )?;
    Ok(())
}

fn re_url_query() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(https?://[^\s?#]+)\?[^\s#]+").unwrap())
}

fn redact_and_truncate(raw: &str, creds: &AdapterCredentials, max_chars: usize) -> String {
    let mut s = raw.trim().to_owned();
    for secret in [
        creds.cookie.trim(),
        creds.authorization.trim(),
        creds.api_key.trim(),
        creds.passkey.trim(),
    ] {
        if secret.len() >= 4 {
            s = s.replace(secret, "[REDACTED]");
        }
    }
    s = re_url_query().replace_all(&s, "$1?[REDACTED]").into_owned();
    if s.chars().count() > max_chars {
        let mut truncated: String = s.chars().take(max_chars).collect();
        truncated.push_str("...");
        truncated
    } else {
        s
    }
}

fn sanitize_script_error(err: JsError, ctx: &mut Context, creds: &AdapterCredentials) -> HexError {
    if let Some(engine_err) = err.as_engine() {
        return match engine_err {
            EngineError::RuntimeLimit(RuntimeLimitError::LoopIteration) => {
                HexError::Other("脚本执行中断: 超过最大循环次数或超时限制".into())
            }
            EngineError::RuntimeLimit(
                RuntimeLimitError::Recursion | RuntimeLimitError::StackSize,
            ) => HexError::InvalidInput("脚本执行中断: 超过最大调用栈深度限制".into()),
            EngineError::Panic(p) => HexError::Other(format!(
                "脚本执行中断: {}",
                redact_and_truncate(p.message(), creds, 200)
            )),
        };
    }

    let raw_msg = if let Ok(native) = err.try_native(ctx) {
        let m = native.message().trim();
        if m.is_empty() {
            native.to_string()
        } else {
            m.to_owned()
        }
    } else if let Some(opaque) = err.as_opaque() {
        opaque
            .to_string(ctx)
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_else(|_| err.to_string())
    } else {
        err.to_string()
    };

    let clean = redact_and_truncate(&raw_msg, creds, 200);
    let low = clean.to_ascii_lowercase();
    if low.contains("forbidden")
        || low.contains("allowlist")
        || low.contains("disallowed")
        || low.contains("private or local")
    {
        HexError::RiskBlocked(format!("脚本执行异常: {clean}"))
    } else if low.contains("quota exceeded") {
        HexError::RateLimited(format!("脚本执行异常: {clean}"))
    } else {
        HexError::InvalidInput(format!("脚本执行异常: {clean}"))
    }
}

async fn execute_js_operation(
    pkg: &AdapterPackage,
    operation: &str,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
    http_client: Option<reqwest::Client>,
) -> Result<Value> {
    if pkg.script.trim().is_empty() {
        return Err(HexError::Unsupported(format!(
            "适配包 {:?} 缺少可执行的 script 脚本或声明式规则",
            pkg.id
        )));
    }
    let timeout = effective_exec_timeout(opts.timeout);
    let deadline = Instant::now() + timeout;
    let sandbox_http = Arc::new(match http_client {
        Some(client) => SandboxHttpClient::new_with_client(pkg, opts, client)?,
        None => SandboxHttpClient::new(pkg, opts)?,
    });
    let settings = build_effective_settings(pkg, &opts.credentials);
    let ctx_json = serde_json::json!({
        "base_url": sandbox_http.base_url(),
        "rss_url": opts.credentials.rss_url.trim(),
        "settings": settings,
        "input": {
            "query": input.query,
            "imdb_id": input.imdb_id,
            "tmdb_id": input.tmdb_id,
            "media_type": input.media_type,
            "page": input.page.max(1),
            "max_pages": input.max_pages.max(1),
            "limit": if input.limit == 0 { 50 } else { input.limit },
            "torrent_id": input.torrent_id,
            "download_url": input.download_url,
        }
    });

    let script = pkg.script.clone();
    let op = operation.to_owned();
    let creds = opts.credentials.clone();
    let rt = tokio::runtime::Handle::current();

    let join = tokio::task::spawn_blocking(move || -> Result<Value> {
        let mut js_ctx = Context::default();
        {
            let limits = js_ctx.runtime_limits_mut();
            limits.set_recursion_limit(MAX_CALL_STACK_SIZE);
            limits.set_stack_size_limit(MAX_STACK_SIZE);
            limits.set_loop_iteration_limit(MAX_LOOP_ITERATIONS);
            limits.set_backtrace_limit(20);
        }
        js_ctx.insert_data(SandboxRuntimeState {
            http: sandbox_http,
            rt,
            deadline,
            html_docs: RefCell::new(Vec::new()),
            html_total_bytes: RefCell::new(0),
            html_nodes: RefCell::new(Vec::new()),
        });
        if let Err(e) = register_sandbox_builtins(&mut js_ctx) {
            return Err(sanitize_script_error(e, &mut js_ctx, &creds));
        }

        if let Err(e) = js_ctx.eval(Source::from_bytes(script.as_bytes())) {
            return Err(sanitize_script_error(e, &mut js_ctx, &creds));
        }

        let fn_val = match js_ctx
            .global_object()
            .get(JsString::from(op.as_str()), &mut js_ctx)
        {
            Ok(v) => v,
            Err(e) => return Err(sanitize_script_error(e, &mut js_ctx, &creds)),
        };
        let Some(fn_obj) = fn_val.as_object().filter(|o| o.is_callable()) else {
            return Err(HexError::InvalidInput(format!(
                "脚本中未找到顶层函数 {op}(ctx)"
            )));
        };

        let js_arg = match JsValue::from_json(&ctx_json, &mut js_ctx) {
            Ok(v) => v,
            Err(e) => return Err(sanitize_script_error(e, &mut js_ctx, &creds)),
        };
        let res = match fn_obj.call(&JsValue::undefined(), &[js_arg], &mut js_ctx) {
            Ok(v) => v,
            Err(e) => return Err(sanitize_script_error(e, &mut js_ctx, &creds)),
        };
        if res.is_undefined() || res.is_null() {
            return Ok(Value::Null);
        }
        match js_value_to_json(&res, &mut js_ctx) {
            Ok(Some(v)) => Ok(v),
            Ok(None) => Ok(Value::Null),
            Err(e) => Err(sanitize_script_error(e, &mut js_ctx, &creds)),
        }
    });

    match tokio::time::timeout(timeout, join).await {
        Ok(Ok(res)) => res,
        Ok(Err(join_err)) => Err(HexError::Other(format!("脚本执行任务异常中止: {join_err}"))),
        Err(_) => Err(HexError::Other(
            "脚本执行中断: execution timeout or cancelled".into(),
        )),
    }
}

fn decode_js_adapter_items(raw: Value) -> Result<Vec<AdapterItem>> {
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let list_val = match raw {
        Value::Object(mut map) => match map.remove("items") {
            Some(inner) => inner,
            None => Value::Object(map),
        },
        other => other,
    };
    if list_val.is_null() {
        return Ok(Vec::new());
    }
    let Value::Array(arr) = list_val else {
        return Err(HexError::Parse(
            "脚本返回条目格式不符合契约: 期望数组或 { items: [...] }".into(),
        ));
    };

    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        if elem.is_null() {
            out.push(AdapterItem::default());
            continue;
        }
        let Value::Object(map) = elem else {
            return Err(HexError::Parse(
                "脚本返回条目格式不符合契约: 数组元素必须为对象".into(),
            ));
        };
        out.push(AdapterItem {
            torrent_id: val_as_string(map.get("torrent_id")),
            title: val_as_string(map.get("title")),
            subtitle: val_as_string(map.get("subtitle")),
            page_url: val_as_string(map.get("page_url")),
            download_url: val_as_string(map.get("download_url")),
            size_bytes: val_as_i64(map.get("size_bytes")),
            seeders: val_as_i64(map.get("seeders")) as i32,
            leechers: val_as_i64(map.get("leechers")) as i32,
            publish_time: val_as_string(map.get("publish_time")),
            imdb_id: val_as_string(map.get("imdb_id")),
            free: val_as_bool(map.get("free")),
            free_factor: val_as_f64(map.get("free_factor")),
            hr: val_as_bool(map.get("hr")),
            category: val_as_string(map.get("category")),
        });
    }
    Ok(out)
}

fn decode_js_adapter_download(raw: Value) -> Result<AdapterDownloadResult> {
    if raw.is_null() {
        return Ok(AdapterDownloadResult::default());
    }
    let Value::Object(map) = raw else {
        return Err(HexError::Parse(
            "download 返回格式不符合契约: 期望对象".into(),
        ));
    };
    Ok(AdapterDownloadResult {
        torrent_base64: val_as_string(map.get("torrent_base64")),
        download_url: val_as_string(map.get("download_url")),
        file_name: val_as_string(map.get("file_name")),
    })
}

fn decode_js_adapter_profile(raw: Value) -> Result<AdapterProfile> {
    if raw.is_null() {
        return Ok(AdapterProfile::default());
    }
    let Value::Object(map) = raw else {
        return Err(HexError::Parse(
            "profile 返回格式不符合契约: 期望对象".into(),
        ));
    };
    Ok(AdapterProfile {
        username: val_as_string(map.get("username")),
        user_level: val_as_string(map.get("user_level")),
        uploaded_bytes: val_as_i64(map.get("uploaded_bytes")),
        downloaded_bytes: val_as_i64(map.get("downloaded_bytes")),
        ratio: val_as_f64(map.get("ratio")),
        bonus: val_as_f64(map.get("bonus")),
        unread_messages: val_as_i64(map.get("unread_messages")) as i32,
    })
}

/// Execute `latest`, `search`, or `rss` on a validated `AdapterPackage`
/// (supports declarative `rules`/JSON scripts and real JavaScript via Boa sandbox).
pub async fn execute_items(
    pkg: &AdapterPackage,
    operation: &str,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
) -> Result<Vec<AdapterItem>> {
    execute_items_with_http_client(pkg, operation, input, opts, None).await
}

pub(crate) async fn execute_items_with_http_client(
    pkg: &AdapterPackage,
    operation: &str,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
    http_client: Option<reqwest::Client>,
) -> Result<Vec<AdapterItem>> {
    let mut validated = pkg.clone();
    validated.normalize_and_validate()?;
    let op = operation.trim().to_ascii_lowercase();
    if !validated.supports_operation(&op) {
        return Err(HexError::Unsupported(format!(
            "适配包 {:?} 未声明支持操作 {op:?}",
            validated.id
        )));
    }

    let Some(rule) = resolve_declarative_rule(&validated, &op) else {
        let raw = execute_js_operation(&validated, &op, input, opts, http_client).await?;
        return decode_js_adapter_items(raw);
    };

    let client = match http_client {
        Some(c) => SandboxHttpClient::new_with_client(&validated, opts, c)?,
        None => SandboxHttpClient::new(&validated, opts)?,
    };
    let settings = build_effective_settings(&validated, &opts.credentials);
    let url = interpolate_template(
        &rule.url,
        &client.base_url,
        &opts.credentials,
        input,
        &settings,
    );
    let body_bytes = rule.body.as_ref().map(|b| {
        let interp =
            interpolate_json_value(b, &client.base_url, &opts.credentials, input, &settings);
        serde_json::to_vec(&interp).unwrap_or_default()
    });
    let mut extra_headers = rule.headers.clone();
    if body_bytes.is_some()
        && !extra_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"))
    {
        extra_headers.insert("Content-Type".into(), "application/json".into());
    }

    let resp = client
        .request(
            &rule.method,
            &url,
            body_bytes,
            &extra_headers,
            &rule.auth,
            MAX_RESPONSE_BYTES,
        )
        .await?;
    if resp.status >= 400 {
        return Err(HexError::upstream(format!(
            "adapter {op} HTTP {}",
            resp.status
        )));
    }

    let limit = if input.limit == 0 { 50 } else { input.limit };
    let fmt = rule.format.trim().to_ascii_lowercase();
    if fmt == "rss" {
        let xml = String::from_utf8_lossy(&resp.body);
        let parsed = parse_torznab_rss_items(&xml, &validated.id)?;
        let out = parsed
            .into_iter()
            .take(limit)
            .map(|c| AdapterItem {
                torrent_id: c.external_id,
                title: c.title,
                subtitle: c.subtitle,
                page_url: c.detail_url,
                download_url: c.download_url,
                size_bytes: c.size_bytes,
                seeders: c.seeders.unwrap_or(0),
                leechers: c.leechers.unwrap_or(0),
                publish_time: if c.published_at > 0 {
                    c.published_at.to_string()
                } else {
                    String::new()
                },
                imdb_id: c.imdb_id,
                free: c.download_factor.is_some_and(|f| f == 0.0),
                free_factor: c.download_factor.unwrap_or(1.0),
                hr: c.hit_and_run.unwrap_or(false),
                category: c.category,
            })
            .collect();
        return Ok(out);
    }

    // Default JSON extraction
    let val: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| HexError::Parse(format!("adapter json parse: {e}")))?;
    let items_val = if !rule.items_path.is_empty() {
        json_dot_get(&val, &rule.items_path)
    } else {
        val.get("items")
            .or_else(|| val.pointer("/data/items"))
            .or_else(|| val.pointer("/data/data"))
            .or(Some(&val))
    };
    let Some(arr) = items_val.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };

    let field_key = |logical: &str, default_key: &str| -> String {
        rule.fields
            .get(logical)
            .cloned()
            .unwrap_or_else(|| default_key.to_owned())
    };
    let mut out = Vec::with_capacity(arr.len().min(limit));
    for row in arr.iter().take(limit) {
        let tid = val_as_string(json_dot_get(row, &field_key("torrent_id", "id")));
        let title = val_as_string(json_dot_get(row, &field_key("title", "title")));
        if title.is_empty() {
            continue;
        }
        let subtitle = val_as_string(json_dot_get(row, &field_key("subtitle", "subtitle")));
        let mut page_url = val_as_string(json_dot_get(row, &field_key("page_url", "page_url")));
        if page_url.is_empty() && !rule.page_url_template.is_empty() {
            page_url = rule.page_url_template.replace("{torrent_id}", &tid);
        }
        if !page_url.is_empty()
            && let Ok(abs) = client.resolve_url(&page_url)
        {
            page_url = abs.to_string();
        }
        let mut download_url = val_as_string(json_dot_get(
            row,
            &field_key("download_url", "download_url"),
        ));
        if download_url.is_empty() && !rule.download_url_template.is_empty() {
            download_url = rule.download_url_template.replace("{torrent_id}", &tid);
        }
        if !download_url.is_empty()
            && !download_url.to_ascii_lowercase().starts_with("magnet:?")
            && let Ok(abs) = client.resolve_url(&download_url)
        {
            download_url = abs.to_string();
        }
        let free = val_as_bool(json_dot_get(row, &field_key("free", "is_free")));
        let ff_raw = json_dot_get(row, &field_key("free_factor", "free_factor"));
        let free_factor = if ff_raw.is_some() {
            val_as_f64(ff_raw)
        } else if free {
            0.0
        } else {
            1.0
        };
        out.push(AdapterItem {
            torrent_id: tid,
            title,
            subtitle,
            page_url,
            download_url,
            size_bytes: val_as_i64(json_dot_get(row, &field_key("size_bytes", "size"))),
            seeders: val_as_i64(json_dot_get(row, &field_key("seeders", "seeders"))) as i32,
            leechers: val_as_i64(json_dot_get(row, &field_key("leechers", "leechers"))) as i32,
            publish_time: val_as_string(json_dot_get(
                row,
                &field_key("publish_time", "publish_time"),
            )),
            imdb_id: val_as_string(json_dot_get(row, &field_key("imdb_id", "imdb_id"))),
            free,
            free_factor,
            hr: val_as_bool(json_dot_get(row, &field_key("hr", "hr"))),
            category: val_as_string(json_dot_get(row, &field_key("category", "category"))),
        });
    }
    Ok(out)
}

/// Execute `download` operation (supports declarative rules and Boa JS `download(ctx)`).
pub async fn execute_download(
    pkg: &AdapterPackage,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
) -> Result<AdapterDownloadResult> {
    execute_download_with_http_client(pkg, input, opts, None).await
}

pub(crate) async fn execute_download_with_http_client(
    pkg: &AdapterPackage,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
    http_client: Option<reqwest::Client>,
) -> Result<AdapterDownloadResult> {
    let mut validated = pkg.clone();
    validated.normalize_and_validate()?;
    if !validated.supports_operation("download") {
        return Err(HexError::Unsupported(format!(
            "适配包 {:?} 未声明支持 download 操作",
            validated.id
        )));
    }

    let Some(rule) = resolve_declarative_rule(&validated, "download") else {
        let raw = execute_js_operation(&validated, "download", input, opts, http_client).await?;
        return decode_js_adapter_download(raw);
    };

    let client = match http_client {
        Some(c) => SandboxHttpClient::new_with_client(&validated, opts, c)?,
        None => SandboxHttpClient::new(&validated, opts)?,
    };
    let settings = build_effective_settings(&validated, &opts.credentials);
    let target = interpolate_template(
        &rule.url,
        &client.base_url,
        &opts.credentials,
        input,
        &settings,
    );

    if target.to_ascii_lowercase().starts_with("magnet:?") {
        let _ = extract_magnet_info_hash(&target);
        return Ok(AdapterDownloadResult {
            torrent_base64: String::new(),
            download_url: target,
            file_name: format!("{}.magnet", input.torrent_id),
        });
    }

    let resp = client
        .request(
            &rule.method,
            &target,
            None,
            &rule.headers,
            &rule.auth,
            MAX_TORRENT_BYTES,
        )
        .await?;
    if resp.status >= 400 {
        return Err(HexError::upstream(format!(
            "adapter download HTTP {}",
            resp.status
        )));
    }
    let meta = parse_torrent_metadata(&resp.body)?;
    let file_name = if !meta.name.is_empty() {
        format!("{}.torrent", meta.name)
    } else if !input.torrent_id.is_empty() {
        format!("{}.torrent", input.torrent_id)
    } else {
        format!("{}.torrent", meta.info_hash)
    };
    Ok(AdapterDownloadResult {
        torrent_base64: base64::engine::general_purpose::STANDARD.encode(&resp.body),
        download_url: target,
        file_name,
    })
}

/// Execute `profile` operation (supports declarative rules and Boa JS `profile(ctx)`).
pub async fn execute_profile(
    pkg: &AdapterPackage,
    opts: &RuntimeOptions,
) -> Result<AdapterProfile> {
    execute_profile_with_http_client(pkg, opts, None).await
}

pub(crate) async fn execute_profile_with_http_client(
    pkg: &AdapterPackage,
    opts: &RuntimeOptions,
    http_client: Option<reqwest::Client>,
) -> Result<AdapterProfile> {
    let mut validated = pkg.clone();
    validated.normalize_and_validate()?;
    if !validated.supports_operation("profile") {
        return Err(HexError::Unsupported(format!(
            "适配包 {:?} 未声明支持 profile 操作",
            validated.id
        )));
    }

    let Some(rule) = resolve_declarative_rule(&validated, "profile") else {
        let raw = execute_js_operation(
            &validated,
            "profile",
            &ExecutionInput::default(),
            opts,
            http_client,
        )
        .await?;
        return decode_js_adapter_profile(raw);
    };

    let client = match http_client {
        Some(c) => SandboxHttpClient::new_with_client(&validated, opts, c)?,
        None => SandboxHttpClient::new(&validated, opts)?,
    };
    let settings = build_effective_settings(&validated, &opts.credentials);
    let url = interpolate_template(
        &rule.url,
        &client.base_url,
        &opts.credentials,
        &ExecutionInput::default(),
        &settings,
    );
    let resp = client
        .request(
            &rule.method,
            &url,
            None,
            &rule.headers,
            &rule.auth,
            MAX_RESPONSE_BYTES,
        )
        .await?;
    if resp.status >= 400 {
        return Err(HexError::upstream(format!(
            "adapter profile HTTP {}",
            resp.status
        )));
    }
    let val: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| HexError::Parse(format!("adapter profile json: {e}")))?;
    let root = if !rule.items_path.is_empty() {
        json_dot_get(&val, &rule.items_path).unwrap_or(&val)
    } else {
        val.get("data").unwrap_or(&val)
    };
    let fk = |logical: &str, def: &str| -> String {
        rule.fields
            .get(logical)
            .cloned()
            .unwrap_or_else(|| def.to_owned())
    };
    Ok(AdapterProfile {
        username: val_as_string(json_dot_get(root, &fk("username", "username"))),
        user_level: val_as_string(json_dot_get(root, &fk("user_level", "user_level"))),
        uploaded_bytes: val_as_i64(json_dot_get(root, &fk("uploaded_bytes", "uploaded_bytes"))),
        downloaded_bytes: val_as_i64(json_dot_get(
            root,
            &fk("downloaded_bytes", "downloaded_bytes"),
        )),
        ratio: val_as_f64(json_dot_get(root, &fk("ratio", "ratio"))),
        bonus: val_as_f64(json_dot_get(root, &fk("bonus", "bonus"))),
        unread_messages: val_as_i64(json_dot_get(
            root,
            &fk("unread_messages", "unread_messages"),
        )) as i32,
    })
}

/// Strictly read-only preview execution (ONLY allows `latest`, `search`, `rss`, `profile`,
/// refuses `download`, enforces 15s default / 30s max timeout, and caps output at `MAX_PREVIEW_ITEMS`).
pub async fn execute_preview(
    pkg: &AdapterPackage,
    operation: &str,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
) -> Result<AdapterPreviewResult> {
    execute_preview_with_http_client(pkg, operation, input, opts, None).await
}

/// Strictly read-only preview execution backed by an optional caller-provided `reqwest::Client`
/// (e.g., inheriting PT instance `proxy` / `insecure_tls` settings; callers should configure
/// `reqwest::redirect::Policy::none()` on the client).
pub async fn execute_preview_with_http_client(
    pkg: &AdapterPackage,
    operation: &str,
    input: &ExecutionInput,
    opts: &RuntimeOptions,
    http_client: Option<reqwest::Client>,
) -> Result<AdapterPreviewResult> {
    let op = operation.trim().to_ascii_lowercase();
    if !PREVIEW_OPS.contains(&op.as_str()) {
        return Err(HexError::RiskBlocked(format!(
            "预览接口仅允许只读操作（{}），拒绝执行 {op:?}",
            PREVIEW_OPS.join(", ")
        )));
    }
    let mut preview_opts = opts.clone();
    if preview_opts.timeout.is_zero() || preview_opts.timeout == DEFAULT_EXEC_TIMEOUT {
        preview_opts.timeout = PREVIEW_EXEC_TIMEOUT;
    } else if preview_opts.timeout > MAX_EXEC_TIMEOUT {
        preview_opts.timeout = MAX_EXEC_TIMEOUT;
    }

    if op == "profile" {
        let profile = execute_profile_with_http_client(pkg, &preview_opts, http_client).await?;
        return Ok(AdapterPreviewResult::Profile { profile });
    }
    let mut bounded_input = input.clone();
    if bounded_input.limit == 0 || bounded_input.limit > MAX_PREVIEW_ITEMS + 1 {
        bounded_input.limit = MAX_PREVIEW_ITEMS + 1;
    }
    let mut items =
        execute_items_with_http_client(pkg, &op, &bounded_input, &preview_opts, http_client)
            .await?;
    let truncated = items.len() > MAX_PREVIEW_ITEMS;
    if truncated {
        items.truncate(MAX_PREVIEW_ITEMS);
    }
    Ok(AdapterPreviewResult::Items {
        operation: op,
        items,
        truncated,
    })
}

/// Built-in AI authoring specification for `.hexgate-site.json` v1 adapters
/// (aligned 1:1 with Go `pkg/ptadapter/ai_guide.go`).
pub const AI_GUIDE_MARKDOWN: &str = r#"# Hexgate 自定义 PT 站点适配开发规范（v1 · JS 沙箱）

> 将本说明文档与目标 PT 站的页面 HTML 片段 / API 返回 JSON 一并发送给大模型，即可生成可直接导入 Hexgate 的 `*.hexgate-site.json` 适配包。

---

## 1. 适配包 JSON 结构（`format_version: 1`）

```json
{
  "format_version": 1,
  "id": "example-pt",
  "name": "Example PT",
  "version": "1.0.0",
  "description": "适配 Example PT 站点的搜索、最新列表与种子下载",
  "domains": ["example-pt.org"],
  "network_domains": ["api.example-pt.org"],
  "credential_domains": ["api.example-pt.org"],
  "operations": ["latest", "search", "rss", "download", "profile"],
  "settings_fields": [
    {
      "key": "passkey",
      "label": "RSS Passkey",
      "type": "password",
      "secret": true,
      "placeholder": "可选：用于 RSS 或直下种子"
    }
  ],
  "script": "function latest(ctx) { ... }"
}
```

### 字段说明
- `id`：唯一标识，仅允许小写字母、数字、下划线和短横线（正则 `^[a-z0-9][a-z0-9_-]{0,63}$`）。
- `domains`：站点主域名数组（至少 1 个），自动允许网络访问与宿主凭据注入。
- `network_domains`：可选，脚本需要访问的附加域名白名单（默认不注入凭据）。
- `credential_domains`：可选，允许宿主跨域注入凭据的附加域名（**仅限标准 HTTPS 443 端口**）。
- `operations`：声明脚本已实现的顶层函数，可选值：`latest`、`search`、`rss`、`download`、`profile`、`messages`。
- `settings_fields`：可选的站点自定义扩展参数（导出适配包时永远不包含用户填写的本机值与密钥）。

---

## 2. 必须实现的脚本入口函数

每个在 `operations` 中声明的操作，都必须在 `script` 中定义同名顶层 JavaScript 函数 `function <op>(ctx)`：

### `ctx` 上下文对象结构
```js
{
  base_url: "https://example-pt.org",   // 当前站点实例根地址
  rss_url: "...",                       // 可选自定义 RSS 地址
  settings: { passkey: "..." },         // 用户在 settings_fields 中填写的配置
  input: {
    query: "沙丘",                       // search 关键词
    imdb_id: "tt15239678",              // 可选 IMDb ID
    tmdb_id: 693134,                    // 可选 TMDB ID
    media_type: "movie",                // movie / tv
    page: 1,
    max_pages: 2,
    limit: 50,
    torrent_id: "123456",               // download 时传入的稳定种子 ID
    download_url: ""                    // 可选候选下载链接
  }
}
```

### 各函数标准返回格式
1. `latest(ctx)` / `search(ctx)` / `rss(ctx)`：返回数组 `Array<Item>`（或 `{ items: [...] }`）：
   ```js
   {
     torrent_id: "123456",              // 必填：稳定唯一 ID
     title: "Dune.Part.Two.2024.2160p", // 必填：主标题
     subtitle: "沙丘2 / 简繁中字",        // 可选：副标题
     page_url: "https://example-pt.org/details.php?id=123456",
     download_url: "https://example-pt.org/download.php?id=123456",
     size_bytes: 21474836480,           // 整数（字节）
     seeders: 42,
     leechers: 3,
     publish_time: "2026-01-01T12:00:00Z",
     imdb_id: "tt15239678",
     free: true,                        // 是否免费（2xFree / Free）
     free_factor: 0.0,                  // 下载计费系数：0=Free, 0.5=50%, 1=正常
     hr: false,                         // 是否含 H&R 考核
     category: "movie"
   }
   ```
2. `download(ctx)`：根据 `ctx.input.torrent_id` 或 `ctx.input.download_url` 拉取真实 `.torrent` 并返回：
   ```js
   return {
     torrent_base64: torrent_get(url),
     file_name: ctx.input.torrent_id + ".torrent"
   };
   ```
3. `profile(ctx)`：返回用户统计对象：
   ```js
   return {
     username: "alice",
     user_level: "Power User",
     uploaded_bytes: 1099511627776,
     downloaded_bytes: 107374182400,
     ratio: 10.24,
     bonus: 12345.6,
     unread_messages: 0
   };
   ```

---

## 3. 沙箱内置辅助函数（禁止使用 Node/浏览器外部 API）

| 函数 | 说明 |
| :--- | :--- |
| `http_get(url, opts?)` | 发起受控 GET 请求，返回 `{ status, url, headers, body }`。`opts` 支持 `{ headers, auth }`，其中 `auth` 可选 `"all" | "cookie" | "authorization" | "api_key" | "none"`。 |
| `http_post(url, body, opts?)` | 发起受控 POST 请求（`body` 为字符串或自动转 JSON 的对象）。 |
| `torrent_get(url, opts?)` | 拉取真实 `.torrent` 二进制并转 Base64（自动校验 2xx，上限 10 MB）。 |
| `html_select(html, css)` | CSS 选择器解析 HTML，返回 `[{ text, html, attrs, select(subCss) }]`，支持链式子查询。 |
| `rss_items(xml)` | 解析 RSS 2.0 / Atom XML，返回 `[{ title, guid, page_url, download_url, size, publish_time, description }]`。 |
| `json_parse(text)` / `json_stringify(val)` | JSON 解析与序列化。 |
| `absolute_url(path, base?)` | 将相对路径拼接为绝对 URL（默认以 `ctx.base_url` 为基准）。 |
| `url_encode(text)` | URL Query 参数编码。 |

---

## 4. 安全硬限制（违反将直接中断执行）

1. **严禁手动设置凭据头**：脚本调用 `http_get/http_post/torrent_get` 时**禁止**在 `opts.headers` 中传入 `Cookie`、`Authorization`、`X-API-Key`、`Proxy-Authorization`，必须由宿主按 `opts.auth` 统一注入。
2. **严格域名白名单**：只能请求 `domains` 与 `network_domains` 内的域名；HTTP 重定向每一跳都会重新校验白名单并在跨域时剥离凭据；`credential_domains` 仅允许标准 HTTPS 443 端口。
3. **执行配额**：单次调用最多 **32 次 HTTP 请求**、单响应上限 **16 MB**、种子上限 **10 MB**、执行硬超时 **20 秒**、最大调用栈 **128 层**。
4. **生命周期安全**：新导入或替换的适配包默认停用；预览接口（Preview）仅允许执行只读操作（`latest`/`search`/`rss`/`profile`），最多返回 20 条，绝不触发 `download` 或下载器。

---

## 5. 完整最小可运行示例

```js
function parseSize(text) {
  var m = String(text || "").match(/([\d.]+)\s*(TB|TiB|GB|GiB|MB|MiB|KB|KiB)/i);
  if (!m) return 0;
  var n = parseFloat(m[1]);
  var u = m[2].toUpperCase();
  if (u.indexOf("T") === 0) return Math.round(n * 1099511627776);
  if (u.indexOf("G") === 0) return Math.round(n * 1073741824);
  if (u.indexOf("M") === 0) return Math.round(n * 1048576);
  return Math.round(n * 1024);
}

function search(ctx) {
  var q = url_encode(ctx.input.query || "");
  var resp = http_get(absolute_url("/api/torrents?q=" + q), { auth: "api_key" });
  if (resp.status !== 200) throw new Error("HTTP " + resp.status);
  var data = json_parse(resp.body);
  var list = (data && data.items) || [];
  return list.map(function (it) {
    return {
      torrent_id: String(it.id),
      title: String(it.title || ""),
      subtitle: String(it.subtitle || ""),
      page_url: absolute_url("/torrent/" + it.id),
      download_url: absolute_url("/download/" + it.id),
      size_bytes: Number(it.size || 0),
      seeders: Number(it.seeders || 0),
      leechers: Number(it.leechers || 0),
      free: Boolean(it.is_free),
      free_factor: it.is_free ? 0 : 1,
      hr: Boolean(it.has_hr)
    };
  });
}

function latest(ctx) {
  return search({
    base_url: ctx.base_url,
    rss_url: ctx.rss_url,
    settings: ctx.settings,
    input: { query: "", page: 1, max_pages: 1, limit: ctx.input.limit || 30 }
  });
}

function download(ctx) {
  var target = ctx.input.download_url || absolute_url("/download/" + encodeURIComponent(ctx.input.torrent_id));
  return {
    torrent_base64: torrent_get(target, { auth: "all" }),
    file_name: (ctx.input.torrent_id || "item") + ".torrent"
  };
}
```
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_package_spec_and_security_domain_rules() {
        let raw = r#"{
            "format_version": 1,
            "id": "Example-PT",
            "name": "Example PT",
            "domains": ["https://example-pt.org/"],
            "network_domains": ["cdn.example-pt.org"],
            "credential_domains": ["api.example-pt.org"],
            "operations": ["search", "latest", "download"],
            "script": "function search(ctx) { return []; }"
        }"#;
        let pkg = parse_package_json(raw.as_bytes()).unwrap();
        assert_eq!(pkg.id, "example-pt");
        assert_eq!(pkg.domains, vec!["example-pt.org"]);

        let sandbox = SandboxHttpClient::new(&pkg, &RuntimeOptions::default()).unwrap();
        assert!(sandbox.is_host_allowed("example-pt.org"));
        assert!(sandbox.is_host_allowed("cdn.example-pt.org"));
        assert!(!sandbox.is_host_allowed("evil.com"));

        // Primary domain allows credentials
        let u_primary = reqwest::Url::parse("https://example-pt.org/torrents.php").unwrap();
        assert!(sandbox.can_inject_credentials(&u_primary));
        // network_domains does NOT allow credentials
        let u_cdn = reqwest::Url::parse("https://cdn.example-pt.org/a.png").unwrap();
        assert!(!sandbox.can_inject_credentials(&u_cdn));
        // credential_domains ONLY allows HTTPS port 443
        let u_api_https = reqwest::Url::parse("https://api.example-pt.org/v1").unwrap();
        assert!(sandbox.can_inject_credentials(&u_api_https));
        let u_api_http = reqwest::Url::parse("http://api.example-pt.org/v1").unwrap();
        assert!(!sandbox.can_inject_credentials(&u_api_http));
        let u_api_port = reqwest::Url::parse("https://api.example-pt.org:8443/v1").unwrap();
        assert!(!sandbox.can_inject_credentials(&u_api_port));

        // Forbidden manual headers must be rejected
        let mut bad_hdrs = BTreeMap::new();
        bad_hdrs.insert("Cookie".into(), "steal=1".into());
        assert!(
            sandbox
                .build_headers_for_url(&u_primary, &bad_hdrs, "all")
                .is_err()
        );
    }

    #[tokio::test]
    async fn preview_blocks_download_operation() {
        let pkg = parse_package_json(
            br#"{
                "format_version": 1,
                "id": "demo",
                "name": "Demo",
                "domains": ["demo.local"],
                "operations": ["search", "download"],
                "script": "function download(ctx) {}"
            }"#,
        )
        .unwrap();
        let err = execute_preview(
            &pkg,
            "download",
            &ExecutionInput::default(),
            &RuntimeOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, HexError::RiskBlocked(_)));
    }

    async fn spawn_mock_http<F>(handler: F) -> String
    where
        F: Fn(
                String,
                String,
                HashMap<String, String>,
                Vec<u8>,
            ) -> (u16, Vec<(String, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head_str.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_owned();
                    let path = parts.next().unwrap_or("/").to_owned();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                        }
                    }
                    let content_len = headers
                        .get("content-length")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = buf[(header_end + 4)..].to_vec();
                    while body.len() < content_len {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&tmp[..n]);
                    }
                    body.truncate(content_len);

                    let (status, resp_hdrs, resp_body) = h(method, path, headers, body);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in resp_hdrs {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn js_sandbox_html_search_latest_rss_download_and_profile() {
        let seen_cookie = Arc::new(Mutex::new(String::new()));
        let seen_api_key = Arc::new(Mutex::new(String::new()));
        let seen_post_body = Arc::new(Mutex::new(String::new()));
        let seen_query_path = Arc::new(Mutex::new(String::new()));

        let c_cookie = Arc::clone(&seen_cookie);
        let c_apikey = Arc::clone(&seen_api_key);
        let c_post = Arc::clone(&seen_post_body);
        let c_qpath = Arc::clone(&seen_query_path);

        let base_url = spawn_mock_http(move |method, path, hdrs, body| {
            if path.starts_with("/torrents") {
                *c_cookie.lock().unwrap() = hdrs.get("cookie").cloned().unwrap_or_default();
                *c_qpath.lock().unwrap() = path.clone();
                return (
                    200,
                    vec![
                        ("Content-Type".into(), "text/html; charset=utf-8".into()),
                        ("Set-Cookie".into(), "secret_session=should_be_stripped".into()),
                        ("X-Custom-Resp".into(), "ok-hdr".into()),
                    ],
                    r#"
                    <table>
                      <tr class="row" data-id="101">
                        <td class="title">
                          <a href="/details.php?id=101">Dune.2024.2160p</a>
                          <span class="sub">沙丘2 / 简繁中字</span>
                        </td>
                        <td class="seed">18</td>
                        <td class="leech">3</td>
                      </tr>
                    </table>
                    "#
                    .as_bytes()
                    .to_vec(),
                );
            }
            if path == "/rss.xml" {
                return (
                    200,
                    vec![("Content-Type".into(), "application/xml".into())],
                    br#"<?xml version="1.0" encoding="UTF-8"?>
                    <rss version="2.0"><channel>
                      <item>
                        <title>Severance.S02E01.2160p &amp; HDR</title>
                        <guid>guid-202</guid>
                        <link>https://example.invalid/details/202</link>
                        <enclosure url="/download/202" length="4294967296" type="application/x-bittorrent" />
                        <pubDate>Mon, 01 Jan 2026 00:00:00 +0000</pubDate>
                        <description><![CDATA[High quality release]]></description>
                      </item>
                      <item>
                        <title>FallbackLink.2026</title>
                        <guid>guid-203</guid>
                        <link>https://example.invalid/dl/203.torrent</link>
                      </item>
                    </channel></rss>"#
                        .to_vec(),
                );
            }
            if path == "/download/101" {
                *c_apikey.lock().unwrap() = hdrs.get("x-api-key").cloned().unwrap_or_default();
                return (200, vec![], b"d8:announce15:http://tracker/e".to_vec());
            }
            if method == "POST" && path == "/api/profile" {
                *c_post.lock().unwrap() = String::from_utf8_lossy(&body).to_string();
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    br#"{"user":{"name":"alice","level":"VIP","up":1099511627776,"down":107374182400,"ratio":10.24,"bonus":8888.5,"unread":2}}"#
                        .to_vec(),
                );
            }
            (404, vec![], b"not found".to_vec())
        })
        .await;

        let pkg = AdapterPackage {
            format_version: 1,
            id: "demo-pt".into(),
            name: "Demo PT".into(),
            version: "1.0.0".into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec![
                "search".into(),
                "latest".into(),
                "rss".into(),
                "download".into(),
                "profile".into(),
            ],
            settings_fields: vec![SettingField {
                key: "mode".into(),
                label: "Mode".into(),
                default: "hd".into(),
                ..Default::default()
            }],
            script: r#"
function search(ctx) {
  if (typeof console !== "undefined" || typeof fetch !== "undefined" || typeof setTimeout !== "undefined" || typeof require !== "undefined") {
    throw new Error("unexpected host globals leaked");
  }
  var resp = http_get(absolute_url("/torrents?q=" + url_encode(ctx.input.query) + "&mode=" + url_encode(ctx.settings.mode)), { auth: "cookie" });
  if (resp.headers["set-cookie"]) {
    throw new Error("set-cookie header was not stripped");
  }
  if (resp.headers["x-custom-resp"] !== "ok-hdr") {
    throw new Error("missing custom response header");
  }
  var rows = html_select(resp.body, "tr.row");
  return rows.map(function (row) {
    var link = row.select("td.title a")[0];
    var sub = row.select("span.sub")[0];
    var seed = row.select("td.seed")[0];
    var leech = row.select("td.leech")[0];
    if (link.html.indexOf("<a ") === -1 || link.html.indexOf("Dune.2024.2160p") === -1) {
      throw new Error("bad outer html: " + link.html);
    }
    return {
      torrent_id: row.attrs["data-id"],
      title: link.text,
      subtitle: sub.text,
      page_url: absolute_url(link.attrs.href),
      download_url: absolute_url("/download/" + row.attrs["data-id"]),
      seeders: parseInt(seed.text, 10),
      leechers: parseInt(leech.text, 10),
      free: true,
      free_factor: 0
    };
  });
}

function latest(ctx) {
  return { items: search(ctx) };
}

function rss(ctx) {
  var resp = http_get(absolute_url("/rss.xml"), { auth: "none" });
  return rss_items(resp.body).map(function (it) {
    return {
      torrent_id: it.guid,
      title: it.title,
      subtitle: it.description,
      page_url: it.page_url,
      download_url: absolute_url(it.download_url),
      size_bytes: it.size,
      publish_time: it.publish_time
    };
  });
}

function download(ctx) {
  return {
    torrent_base64: torrent_get(absolute_url("/download/" + ctx.input.torrent_id), { auth: "api_key" }),
    file_name: ctx.input.torrent_id + ".torrent"
  };
}

function profile(ctx) {
  var payload = { action: "me", mode: ctx.settings.mode };
  var serialized = json_stringify(payload);
  var resp = http_post(absolute_url("/api/profile"), payload, {
    auth: "authorization",
    headers: { "Content-Type": "application/json", "X-Payload-Len": String(serialized.length) }
  });
  var data = json_parse(resp.body);
  return {
    username: data.user.name,
    user_level: data.user.level,
    uploaded_bytes: data.user.up,
    downloaded_bytes: data.user.down,
    ratio: data.user.ratio,
    bonus: data.user.bonus,
    unread_messages: data.user.unread
  };
}
"#
            .into(),
            ..Default::default()
        };

        let opts = RuntimeOptions {
            base_url: base_url.clone(),
            credentials: AdapterCredentials {
                cookie: "uid=7; pass=secret".into(),
                api_key: "my-api-key".into(),
                authorization: "Bearer tok-123".into(),
                ..Default::default()
            },
            timeout: Duration::from_secs(10),
            allow_http_local_ports: true,
        };

        // 1. HTML search + chained .select() + .text/.html/.attrs + url_encode (space -> '+') + Set-Cookie stripping
        let items = execute_items(
            &pkg,
            "search",
            &ExecutionInput {
                query: "Dune Part Two".into(),
                ..Default::default()
            },
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(*seen_cookie.lock().unwrap(), "uid=7; pass=secret");
        assert_eq!(
            *seen_query_path.lock().unwrap(),
            "/torrents?q=Dune+Part+Two&mode=hd"
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].torrent_id, "101");
        assert_eq!(items[0].title, "Dune.2024.2160p");
        assert_eq!(items[0].subtitle, "沙丘2 / 简繁中字");
        assert_eq!(items[0].seeders, 18);
        assert_eq!(items[0].leechers, 3);
        assert!(items[0].free);
        assert_eq!(items[0].free_factor, 0.0);
        assert_eq!(items[0].page_url, format!("{base_url}/details.php?id=101"));

        // 2. latest returning `{ items: [...] }` wrapper
        let latest = execute_items(&pkg, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].title, "Dune.2024.2160p");

        // 3. RSS parsing + enclosure fallback + GeneralRef entity unescaping + CData
        let rss_list = execute_items(&pkg, "rss", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        assert_eq!(rss_list.len(), 2);
        assert_eq!(rss_list[0].torrent_id, "guid-202");
        assert_eq!(rss_list[0].title, "Severance.S02E01.2160p & HDR");
        assert_eq!(rss_list[0].subtitle, "High quality release");
        assert_eq!(rss_list[0].size_bytes, 4_294_967_296);
        assert_eq!(rss_list[0].download_url, format!("{base_url}/download/202"));
        assert_eq!(rss_list[1].torrent_id, "guid-203");
        assert_eq!(
            rss_list[1].download_url,
            "https://example.invalid/dl/203.torrent"
        );

        // 4. download via torrent_get + api_key injection
        let dl = execute_download(
            &pkg,
            &ExecutionInput {
                torrent_id: "101".into(),
                ..Default::default()
            },
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(*seen_api_key.lock().unwrap(), "my-api-key");
        assert_eq!(dl.file_name, "101.torrent");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&dl.torrent_base64)
            .unwrap();
        assert_eq!(decoded, b"d8:announce15:http://tracker/e");

        // 5. profile via http_post + json_parse/json_stringify
        let prof = execute_profile(&pkg, &opts).await.unwrap();
        assert_eq!(prof.username, "alice");
        assert_eq!(prof.user_level, "VIP");
        assert_eq!(prof.uploaded_bytes, 1_099_511_627_776);
        assert_eq!(prof.downloaded_bytes, 107_374_182_400);
        assert!((prof.ratio - 10.24).abs() < 1e-6);
        assert!((prof.bonus - 8888.5).abs() < 1e-6);
        assert_eq!(prof.unread_messages, 2);
        let posted: Value = serde_json::from_str(&seen_post_body.lock().unwrap()).unwrap();
        assert_eq!(posted["action"], "me");
        assert_eq!(posted["mode"], "hd");
    }

    #[tokio::test]
    async fn js_sandbox_enforces_security_boundaries_and_limits() {
        let base_url = spawn_mock_http(|_method, path, _hdrs, _body| {
            if path == "/redirect-evil" {
                return (
                    302,
                    vec![("Location".into(), "https://evil.example.com/steal".into())],
                    Vec::new(),
                );
            }
            (
                200,
                vec![("Set-Cookie".into(), "sid=topsecret".into())],
                b"ok".to_vec(),
            )
        })
        .await;

        let make_pkg = |id: &str, script: &str| AdapterPackage {
            format_version: 1,
            id: id.into(),
            name: id.into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec!["latest".into()],
            script: script.into(),
            ..Default::default()
        };
        let opts = RuntimeOptions {
            base_url: base_url.clone(),
            credentials: AdapterCredentials {
                cookie: "uid=1; secret=supersecretvalue".into(),
                authorization: "Bearer secretauthval".into(),
                api_key: "secretapikeyval".into(),
                ..Default::default()
            },
            timeout: Duration::from_secs(5),
            allow_http_local_ports: true,
        };

        // 1. Forbidden manual Cookie / Authorization / X-Api-Key headers
        for hdr in ["Cookie", "Authorization", "X-Api-Key"] {
            let pkg = make_pkg(
                "bad-hdr",
                &format!(
                    r#"function latest(ctx) {{ http_get(absolute_url("/"), {{ headers: {{ "{hdr}": "steal=1" }} }}); return []; }}"#
                ),
            );
            let err = execute_items(&pkg, "latest", &ExecutionInput::default(), &opts)
                .await
                .unwrap_err();
            assert!(
                matches!(err, HexError::RiskBlocked(_)) && err.to_string().contains("forbidden"),
                "expected forbidden header error for {hdr}, got: {err:?}"
            );
        }

        // 2. Domain outside allowlist
        let pkg_evil = make_pkg(
            "evil-host",
            r#"function latest(ctx) { http_get("https://not-allowed.example.com/a"); return []; }"#,
        );
        let err = execute_items(&pkg_evil, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HexError::RiskBlocked(_)) && err.to_string().contains("allowlist"),
            "expected allowlist rejection, got: {err:?}"
        );

        // 3. Redirect to unauthorized host blocked
        let pkg_redir = make_pkg(
            "evil-redir",
            r#"function latest(ctx) { http_get(absolute_url("/redirect-evil")); return []; }"#,
        );
        let err = execute_items(&pkg_redir, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HexError::RiskBlocked(_)) && err.to_string().contains("allowlist"),
            "expected redirect allowlist rejection, got: {err:?}"
        );

        // 4. Infinite loop interrupted cleanly & swiftly (< 2s)
        let pkg_loop = make_pkg("loop-site", "function latest(ctx) { while (true) {} }");
        let started = Instant::now();
        let err = execute_items(&pkg_loop, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("中断"),
            "expected loop interrupt error, got: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "infinite loop took too long: {:?}",
            started.elapsed()
        );

        // 5. Deep recursion rejected cleanly
        let pkg_rec = make_pkg(
            "rec-site",
            "function dive(n) { return dive(n + 1); } function latest(ctx) { return dive(0); }",
        );
        let err = execute_items(&pkg_rec, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("中断") || err.to_string().contains("调用栈"),
            "expected recursion limit error, got: {err:?}"
        );

        // 6. Preview caps output at MAX_PREVIEW_ITEMS (20) with truncated=true
        let pkg_many = make_pkg(
            "many-items",
            r#"
function latest(ctx) {
  var out = [];
  for (var i = 1; i <= 30; i++) {
    out.push({ torrent_id: String(i), title: "Release." + i });
  }
  return out;
}
"#,
        );
        let prev = execute_preview(&pkg_many, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        match prev {
            AdapterPreviewResult::Items {
                items, truncated, ..
            } => {
                assert_eq!(items.len(), MAX_PREVIEW_ITEMS);
                assert!(truncated);
            }
            other => panic!("expected Items preview, got: {other:?}"),
        }

        // 7. Redirect to a `network_domains` host strips all credentials (`Cookie`, `Authorization`, `x-api-key`)
        let net_seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let net_seen_clone = Arc::clone(&net_seen_auth);
        let net_base = spawn_mock_http(move |_method, _path, hdrs, _body| {
            let mut leaked = Vec::new();
            for k in ["cookie", "authorization", "x-api-key"] {
                if let Some(v) = hdrs.get(k) {
                    leaked.push(format!("{k}={v}"));
                }
            }
            *net_seen_clone.lock().unwrap() = leaked;
            (200, vec![], b"net-ok".to_vec())
        })
        .await;
        let net_localhost_url = net_base.replace("127.0.0.1", "localhost");
        let redir_target = format!("{net_localhost_url}/landed");
        let primary_base = spawn_mock_http(move |_method, path, _hdrs, _body| {
            if path == "/hop" {
                return (
                    302,
                    vec![("Location".into(), redir_target.clone())],
                    Vec::new(),
                );
            }
            (200, vec![], b"primary".to_vec())
        })
        .await;
        let pkg_strip = AdapterPackage {
            format_version: 1,
            id: "strip-redir".into(),
            name: "Strip Redir".into(),
            domains: vec!["127.0.0.1".into()],
            network_domains: vec!["localhost".into()],
            operations: vec!["latest".into()],
            script: r#"
function latest(ctx) {
  var r = http_get(absolute_url("/hop"), { auth: "all" });
  if (r.body !== "net-ok") throw new Error("unexpected body: " + r.body);
  return [];
}
"#
            .into(),
            ..Default::default()
        };
        let strip_opts = RuntimeOptions {
            base_url: primary_base,
            ..opts.clone()
        };
        execute_items(
            &pkg_strip,
            "latest",
            &ExecutionInput::default(),
            &strip_opts,
        )
        .await
        .unwrap();
        assert!(
            net_seen_auth.lock().unwrap().is_empty(),
            "credentials should be stripped on redirect to network_domains host, got: {:?}",
            *net_seen_auth.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn declarative_rules_remain_backwards_compatible() {
        let base_url = spawn_mock_http(|_method, _path, _hdrs, _body| {
            (
                200,
                vec![("Content-Type".into(), "application/json".into())],
                br#"{"items":[{"id":"55","title":"Declarative.2026","size":1024,"seeders":9,"is_free":true}]}"#
                    .to_vec(),
            )
        })
        .await;

        let mut rules = BTreeMap::new();
        rules.insert(
            "latest".into(),
            DeclarativeOpRule {
                method: "GET".into(),
                url: "{base_url}/api/latest".into(),
                auth: "none".into(),
                format: "json".into(),
                ..Default::default()
            },
        );
        let pkg = AdapterPackage {
            format_version: 1,
            id: "decl-pt".into(),
            name: "Decl PT".into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec!["latest".into()],
            rules,
            ..Default::default()
        };
        let opts = RuntimeOptions {
            base_url,
            allow_http_local_ports: true,
            ..Default::default()
        };
        let items = execute_items(&pkg, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].torrent_id, "55");
        assert_eq!(items[0].title, "Declarative.2026");
        assert!(items[0].free);
    }

    #[tokio::test]
    async fn p2_11_js_date_serializes_to_rfc3339_and_html_node_select_matches_self() {
        let seen_post_body = Arc::new(Mutex::new(String::new()));
        let post_clone = Arc::clone(&seen_post_body);
        let base_url = spawn_mock_http(move |method, path, _hdrs, body| {
            if method == "POST" && path == "/echo" {
                *post_clone.lock().unwrap() = String::from_utf8_lossy(&body).into_owned();
                return (200, vec![], b"{}".to_vec());
            }
            (200, vec![], b"ok".to_vec())
        })
        .await;

        // 1. JS `Date` objects serialize to RFC3339 strings (and Invalid Date -> null) across
        //    returned items, `json_stringify`, and `http_post` bodies.
        let pkg_date = AdapterPackage {
            format_version: 1,
            id: "date-parity".into(),
            name: "Date Parity".into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec!["latest".into()],
            script: r#"
function latest(ctx) {
  var dt = new Date("2026-01-02T03:04:05.123Z");
  var exact = new Date("2026-06-15T12:00:00Z");
  var invalid = new Date("not-a-date");
  var jsonStr = json_stringify({ at: exact, bad: invalid });
  http_post(absolute_url("/echo"), { sent_at: dt, bad: invalid }, { auth: "none" });
  return [{
    torrent_id: "date-1",
    title: jsonStr,
    publish_time: dt
  }];
}
"#
            .into(),
            ..Default::default()
        };
        let opts = RuntimeOptions {
            base_url,
            timeout: Duration::from_secs(5),
            allow_http_local_ports: true,
            ..Default::default()
        };

        let items = execute_items(&pkg_date, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].publish_time, "2026-01-02T03:04:05.123Z");
        let parsed_pub = chrono::DateTime::parse_from_rfc3339(&items[0].publish_time).unwrap();
        assert_eq!(parsed_pub.timestamp_millis(), 1_767_323_045_123);

        let stringified: Value = serde_json::from_str(&items[0].title).unwrap();
        assert_eq!(stringified["at"], "2026-06-15T12:00:00.000Z");
        assert!(stringified["bad"].is_null());

        let posted: Value = serde_json::from_str(&seen_post_body.lock().unwrap()).unwrap();
        assert_eq!(posted["sent_at"], "2026-01-02T03:04:05.123Z");
        assert!(posted["bad"].is_null());

        // 2. `node.select(selector)` matches Go `cascadia.Selector.MatchAll(n)`: checks the node
        //    itself first, then all descendants in document order.
        let pkg_select = AdapterPackage {
            format_version: 1,
            id: "html-self-select".into(),
            name: "HTML Self Select".into(),
            domains: vec!["127.0.0.1".into()],
            operations: vec!["latest".into()],
            script: r#"
function latest(ctx) {
  var html = '<div class="box" id="outer"><span class="box" id="inner">inner-txt</span><a class="lnk" href="/dl/7">link-txt</a></div>';
  var outer = html_select(html, "div#outer")[0];

  var selfOnly = outer.select("div.box");
  var selfAndDesc = outer.select(".box");
  var descOnly = outer.select("a.lnk");
  var chainedSelf = selfAndDesc[1].select("span#inner");

  return [{
    torrent_id: String(selfOnly.length) + ":" + selfOnly[0].attrs.id,
    title: selfAndDesc.map(function (n) { return n.attrs.id; }).join(","),
    subtitle: descOnly.length + ":" + descOnly[0].text,
    category: chainedSelf.length + ":" + chainedSelf[0].text
  }];
}
"#
            .into(),
            ..Default::default()
        };

        let sel_items = execute_items(&pkg_select, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap();
        assert_eq!(sel_items.len(), 1);
        assert_eq!(sel_items[0].torrent_id, "1:outer");
        assert_eq!(sel_items[0].title, "outer,inner");
        assert_eq!(sel_items[0].subtitle, "1:link-txt");
        assert_eq!(sel_items[0].category, "1:inner-txt");
    }

    #[tokio::test]
    async fn js_sandbox_rejects_sparse_array_and_html_doc_dos() {
        let make_pkg = |id: &str, script: &str| AdapterPackage {
            format_version: 1,
            id: id.into(),
            name: id.into(),
            domains: vec!["example-pt.org".into()],
            operations: vec!["latest".into()],
            script: script.into(),
            ..Default::default()
        };
        let opts = RuntimeOptions {
            timeout: Duration::from_secs(5),
            ..Default::default()
        };

        // 1. Returning a huge sparse array (`new Array(0xFFFFFFFF)`) must fail swiftly without OOM.
        let pkg_sparse = make_pkg(
            "sparse-arr",
            "function latest(ctx) { return new Array(0xFFFFFFFF); }",
        );
        let started = Instant::now();
        let err = execute_items(&pkg_sparse, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("maximum JSON array length exceeded"),
            "expected array length budget error, got: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "sparse array rejection took too long: {:?}",
            started.elapsed()
        );

        // 2. `json_stringify(new Array(0xFFFFFFFF))` must also be rejected swiftly.
        let pkg_stringify = make_pkg(
            "sparse-stringify",
            "function latest(ctx) { json_stringify(new Array(0xFFFFFFFF)); return []; }",
        );
        let err = execute_items(&pkg_stringify, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("maximum JSON array length exceeded"),
            "expected json_stringify array length error, got: {err:?}"
        );

        // 3. Exceeding `MAX_HTML_DOCS` in `html_select` must be rejected.
        let pkg_html = make_pkg(
            "html-doc-cap",
            r#"
function latest(ctx) {
  for (var i = 0; i < 40; i++) {
    html_select("<div>ok</div>", "div");
  }
  return [];
}
"#,
        );
        let err = execute_items(&pkg_html, "latest", &ExecutionInput::default(), &opts)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("HTML document limit exceeded"),
            "expected HTML doc cap error, got: {err:?}"
        );
    }

    #[test]
    fn ssrf_guard_rejects_private_and_local_targets_when_disallowed() {
        let disallowed_targets = [
            ("127.0.0.1", "http://127.0.0.1:8080/api"),
            ("localhost", "http://localhost:8080/api"),
            ("sub.localhost", "http://sub.localhost/api"),
            (
                "169.254.169.254",
                "http://169.254.169.254/latest/meta-data/",
            ),
            ("10.0.0.1", "http://10.0.0.1/admin"),
            ("[::1]", "http://[::1]:8080/api"),
            (
                "100.100.100.200",
                "http://100.100.100.200/latest/meta-data/",
            ),
            (
                "[fd00:ec2::254]",
                "http://[fd00:ec2::254]/latest/meta-data/",
            ),
            ("[fe80::1]", "http://[fe80::1]/"),
            ("0.0.0.0", "http://0.0.0.0/"),
            ("224.0.0.1", "http://224.0.0.1/"),
        ];

        for (domain, raw_url) in disallowed_targets {
            let pkg = AdapterPackage {
                format_version: 1,
                id: "ssrf-test".into(),
                name: "SSRF Test".into(),
                domains: vec![domain.into()],
                operations: vec!["latest".into()],
                script: "function latest(ctx) { return []; }".into(),
                ..Default::default()
            };
            let url = reqwest::Url::parse(raw_url).unwrap();

            // Disallowed by default (`allow_http_local_ports == false`)
            let strict_client = SandboxHttpClient::new(&pkg, &RuntimeOptions::default()).unwrap();
            let err = strict_client.validate_target_url(&url).unwrap_err();
            assert!(
                matches!(err, HexError::RiskBlocked(_)),
                "expected RiskBlocked for {raw_url}, got: {err:?}"
            );

            // Allowed when `allow_http_local_ports == true`
            let local_opts = RuntimeOptions {
                allow_http_local_ports: true,
                ..Default::default()
            };
            let relaxed_client = SandboxHttpClient::new(&pkg, &local_opts).unwrap();
            assert!(
                relaxed_client.validate_target_url(&url).is_ok(),
                "expected {raw_url} to be allowed when allow_http_local_ports=true"
            );
        }

        // Public allowlisted host still passes validation when allow_http_local_ports=false
        let pub_pkg = AdapterPackage {
            format_version: 1,
            id: "pub-pt".into(),
            name: "Public PT".into(),
            domains: vec!["example-pt.org".into()],
            operations: vec!["latest".into()],
            script: "function latest(ctx) { return []; }".into(),
            ..Default::default()
        };
        let pub_client = SandboxHttpClient::new(&pub_pkg, &RuntimeOptions::default()).unwrap();
        let pub_url = reqwest::Url::parse("https://example-pt.org/torrents.php").unwrap();
        assert!(pub_client.validate_target_url(&pub_url).is_ok());
    }
}
