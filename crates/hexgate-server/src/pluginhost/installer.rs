//! Hot-installable external plugin package installer (`PluginInstaller`):
//! - Inspects remote `hexgate.plugin.v1` manifests, `hexgate.registry.v1` indexes, and direct
//!   artifacts with automatic credential extraction & scrubbing.
//! - Extracts `.tar.gz`/`.tgz` and `.zip` packages safely (ZipSlip, symlink/hardlink rejection,
//!   256 MiB decompressed cap, macOS metadata ignore).
//! - Validates binary format & target architecture (ELF / Mach-O / Fat / PE) and probes the
//!   candidate binary over UDS before atomically swapping it into `<install_root>` with automatic
//!   `.bak` rollback on startup failure.
//! - Persists provenance to `<install_root>/installed.json` and supports manifest-based update
//!   checks, in-place upgrades, and clean uninstallation.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use flate2::read::GzDecoder;
use futures_util::StreamExt as _;
use hexgate_core::{HexError, Result};
use parking_lot::RwLock;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_TYPE, HeaderName, HeaderValue, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;
use uuid::Uuid;

use super::adapters::base64_encode;
use super::binfmt::{
    host_arch, host_os, host_platform, inspect_binary_file,
    validate_binary_file_for_current_platform,
};
use super::manager::{
    DirCleanupGuard, ExternalPluginSnapshot, PLUGIN_BINARY_PREFIXES, PluginHostManager,
    ProbedPluginInfo, category_subdir_and_prefix, ensure_executable, is_valid_plugin_id,
    normalize_plugin_id, validate_category,
};

pub const PLUGIN_PACKAGE_SCHEMA_V1: &str = "hexgate.plugin.v1";
pub const PLUGIN_REGISTRY_SCHEMA_V1: &str = "hexgate.registry.v1";

pub const MAX_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_EXTRACT_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

const INSTALLER_USER_AGENT: &str = "Lux-PluginInstaller/1.0";

/// Reports whether runtime external plugin package installation is enabled.
/// Controlled by `LUX_ALLOW_PLUGIN_INSTALL` (with legacy `HEXGATE_ALLOW_PLUGIN_INSTALL`
/// fallback; defaults to `true`; disabled on `0`, `false`, `no`, `off`, `disabled`).
pub fn is_install_enabled() -> bool {
    let raw = std::env::var("LUX_ALLOW_PLUGIN_INSTALL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("HEXGATE_ALLOW_PLUGIN_INSTALL")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    let Some(raw) = raw else {
        return true;
    };
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off" | "disabled"
    )
}

// ============================================================================
// Public Request / Response / Record Schemas (1:1 with Go `installer.go`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostEnvironmentInfo {
    pub os: String,
    pub arch: String,
    pub platform: String,
    pub install_enabled: bool,
    pub install_root: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackageArtifactSpec {
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginPackageManifest {
    pub schema: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub min_core_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(
        default,
        alias = "iconUrl",
        alias = "icon",
        skip_serializing_if = "String::is_empty"
    )]
    pub icon_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub released_at: String,
    #[serde(
        default,
        rename = "compatibleEditions",
        alias = "compatible_editions",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub compatible_editions: Vec<String>,
    #[serde(default)]
    pub artifacts: BTreeMap<String, PackageArtifactSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginRegistryEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(
        default,
        alias = "iconUrl",
        alias = "icon",
        skip_serializing_if = "String::is_empty"
    )]
    pub icon_url: String,
    #[serde(
        default,
        rename = "compatibleEditions",
        alias = "compatible_editions",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub compatible_editions: Vec<String>,
    pub manifest_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub artifact_sha256: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub installed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub installed_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub installed_source: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_update: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginRegistryIndex {
    pub schema: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
    #[serde(default)]
    pub plugins: Vec<PluginRegistryEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstalledPluginRecord {
    pub id: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_version: String,
    pub binary_name: String,
    pub binary_path: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub size: i64,
    /// `"upload"` | `"url"` | `"manifest_url"`
    pub install_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    pub installed_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledMetadataFile {
    version: u32,
    #[serde(default)]
    plugins: BTreeMap<String, InstalledPluginRecord>,
}

impl Default for InstalledMetadataFile {
    fn default() -> Self {
        Self {
            version: 1,
            plugins: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InspectUrlRequest {
    pub url: String,
    #[serde(default)]
    pub auth_header: Option<String>,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(default)]
    pub proxy_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InspectUrlResult {
    /// `"manifest"` | `"registry"` | `"artifact"`
    pub kind: String,
    pub url: String,
    pub host_platform: String,
    pub platform_supported: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_platforms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PluginPackageManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_artifact: Option<PackageArtifactSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<PluginRegistryIndex>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filename: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub content_length: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub existing: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub existing_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub existing_source: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_update: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallBytesOptions {
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub allow_overwrite: bool,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub install_method: Option<String>,
    #[serde(default)]
    pub package_version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallUrlRequest {
    pub url: String,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub auth_header: Option<String>,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub allow_overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPluginView {
    pub id: String,
    pub category: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub socket_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub binary_path: String,
    pub source: String,
    pub removable: bool,
    pub has_builtin_fallback: bool,
    pub manifest: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_meta: Option<InstalledPluginRecord>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_upgrade: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallResult {
    pub ok: bool,
    pub package: InstalledPluginView,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replaced: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub previous_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckUpdateResult {
    pub plugin_id: String,
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub released_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    pub platform_ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UninstallResult {
    pub ok: bool,
    pub deleted_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback_builtin: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub removed_state: bool,
}

/// Error returned by install/upgrade APIs, distinguishing `409 Conflict` from general errors.
#[derive(Debug)]
pub enum InstallError {
    Conflict {
        plugin_id: String,
        existing_version: String,
        incoming_version: String,
        existing_source: String,
    },
    Hex(HexError),
}

impl InstallError {
    pub fn into_hex_error(self) -> HexError {
        match self {
            Self::Hex(e) => e,
            conflict @ Self::Conflict { .. } => HexError::InvalidInput(conflict.to_string()),
        }
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                plugin_id,
                existing_version,
                incoming_version,
                ..
            } => write!(
                f,
                "插件「{plugin_id}」已存在（当前版本 {existing_version}，待安装版本 {incoming_version}），如需覆盖升级请确认覆盖"
            ),
            Self::Hex(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<HexError> for InstallError {
    fn from(value: HexError) -> Self {
        Self::Hex(value)
    }
}

impl From<std::io::Error> for InstallError {
    fn from(value: std::io::Error) -> Self {
        Self::Hex(HexError::Io(value))
    }
}

// ============================================================================
// URL Credential Extraction & Scrubbing
// ============================================================================

/// Extracts optional embedded credentials from a remote plugin URL (userinfo such as
/// `https://<token>@host/path`, `https://bearer:<token>@host/path`, `https://user:pass@host/path`,
/// or query parameters `?token=` / `access_token=` / `private_token=` / `auth_token=`).
///
/// Returns `(clean_fetch_url, effective_auth_header, sanitized_source_url)` where
/// `sanitized_source_url` NEVER contains userinfo or token query parameters so secrets are never
/// persisted into `installed.json`.
pub fn extract_remote_url_and_auth(
    raw_url: &str,
    explicit_auth_header: Option<&str>,
) -> Result<(String, Option<String>, String)> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(HexError::InvalidInput("下载链接不能为空".into()));
    }
    let parsed =
        Url::parse(trimmed).map_err(|e| HexError::InvalidInput(format!("链接格式无效: {e}")))?;
    match parsed.scheme().to_ascii_lowercase().as_str() {
        "http" | "https" => {}
        _ => {
            return Err(HexError::InvalidInput(
                "仅支持 http:// 或 https:// 协议链接".into(),
            ));
        }
    }
    if parsed.host_str().is_none_or(|h| h.trim().is_empty()) {
        return Err(HexError::InvalidInput("链接缺少主机名".into()));
    }

    let mut effective_auth = explicit_auth_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if effective_auth.is_none() {
        let raw_user = parsed.username();
        let raw_pass = parsed.password();
        let user = urlencoding::decode(raw_user)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw_user.to_owned());
        let user = user.trim();
        let pass = raw_pass.map(|p| {
            urlencoding::decode(p)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| p.to_owned())
        });
        let pass_trimmed = pass.as_deref().map(str::trim).unwrap_or("");

        if !user.is_empty() && pass_trimmed.is_empty() {
            effective_auth = Some(format!("Bearer {user}"));
        } else if !pass_trimmed.is_empty() {
            match user.to_ascii_lowercase().as_str() {
                "" | "bearer" | "token" | "x-access-token" | "oauth2" | "pat" | "gh" | "github" => {
                    effective_auth = Some(format!("Bearer {pass_trimmed}"));
                }
                _ => {
                    let encoded = base64_encode(format!("{user}:{pass_trimmed}").as_bytes());
                    effective_auth = Some(format!("Basic {encoded}"));
                }
            }
        }
    }

    let mut req_url = parsed.clone();
    let _ = req_url.set_username("");
    let _ = req_url.set_password(None);

    let mut san_url = parsed.clone();
    let _ = san_url.set_username("");
    let _ = san_url.set_password(None);

    let strip_req_token = parsed.host_str().is_some_and(is_github_host);
    if parsed.query().is_some() {
        let mut req_pairs: Vec<(String, String)> = Vec::new();
        let mut san_pairs: Vec<(String, String)> = Vec::new();
        for (k, v) in parsed.query_pairs() {
            if is_token_query_param(&k) {
                if effective_auth.is_none() && !v.trim().is_empty() {
                    effective_auth = Some(format!("Bearer {}", v.trim()));
                }
                if !strip_req_token {
                    req_pairs.push((k.into_owned(), v.into_owned()));
                }
                continue;
            }
            let k = k.into_owned();
            let v = v.into_owned();
            req_pairs.push((k.clone(), v.clone()));
            san_pairs.push((k, v));
        }

        if req_pairs.is_empty() {
            req_url.set_query(None);
        } else {
            let mut qp = req_url.query_pairs_mut();
            qp.clear();
            for (k, v) in &req_pairs {
                qp.append_pair(k, v);
            }
        }
        if san_pairs.is_empty() {
            san_url.set_query(None);
        } else {
            let mut qp = san_url.query_pairs_mut();
            qp.clear();
            for (k, v) in &san_pairs {
                qp.append_pair(k, v);
            }
        }
    }

    Ok((req_url.to_string(), effective_auth, san_url.to_string()))
}

fn is_token_query_param(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "token" | "access_token" | "private_token" | "auth_token"
    )
}

fn is_github_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "raw.githubusercontent.com" | "github.com" | "api.github.com"
    )
}

fn apply_optional_auth_header(
    mut req: reqwest::RequestBuilder,
    auth_header: Option<&str>,
) -> reqwest::RequestBuilder {
    let Some(raw) = auth_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return req;
    };
    if let Some((k, v)) = raw.split_once(':') {
        let key = k.trim();
        let val = v.trim();
        if !key.is_empty()
            && !val.is_empty()
            && !key.chars().any(char::is_whitespace)
            && let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(val),
            )
        {
            req = req.header(hn, hv);
            return req;
        }
    }
    let auth_value = if raw.contains(' ') {
        raw.to_owned()
    } else {
        format!("Bearer {raw}")
    };
    req.header(AUTHORIZATION, auth_value)
}

fn same_origin(a: &Url, b: &Url) -> bool {
    if !a.scheme().eq_ignore_ascii_case(b.scheme()) {
        return false;
    }
    let (Some(ha), Some(hb)) = (a.host_str(), b.host_str()) else {
        return false;
    };
    ha.eq_ignore_ascii_case(hb) && a.port_or_known_default() == b.port_or_known_default()
}

fn inherited_auth_for_target(
    origin: &Url,
    target_raw: &str,
    effective_auth: Option<&str>,
) -> Option<String> {
    let auth = effective_auth?;
    let target_url = Url::parse(target_raw.trim()).ok()?;
    same_origin(origin, &target_url).then(|| auth.to_owned())
}

fn resolve_relative_artifact_url(base_url: &str, target: &str) -> Result<String> {
    let t = target.trim();
    if t.is_empty() {
        return Err(HexError::InvalidInput("产物下载链接不能为空".into()));
    }
    let base = Url::parse(base_url)
        .map_err(|e| HexError::InvalidInput(format!("基础链接格式无效: {e}")))?;
    let resolved = base
        .join(t)
        .map_err(|e| HexError::InvalidInput(format!("解析产物链接失败: {e}")))?;
    let _ = extract_remote_url_and_auth(resolved.as_str(), None)?;
    Ok(resolved.to_string())
}

// ============================================================================
// PluginInstaller
// ============================================================================

/// Handles remote inspection, verified binary/archive installation, atomic rollback,
/// provenance persistence (`installed.json`), update checks, upgrades, and uninstallation.
pub struct PluginInstaller {
    manager: Arc<PluginHostManager>,
    install_lock: AsyncMutex<()>,
    default_proxy_url: RwLock<Option<String>>,
}

impl PluginInstaller {
    pub fn new(manager: Arc<PluginHostManager>) -> Self {
        Self {
            manager,
            install_lock: AsyncMutex::new(()),
            default_proxy_url: RwLock::new(None),
        }
    }

    pub fn with_proxy_url(self, proxy_url: Option<String>) -> Self {
        self.set_default_proxy_url(proxy_url);
        self
    }

    /// Dynamically updates the default live proxy URL (e.g., when `config.system.proxy` is reloaded).
    pub fn set_default_proxy_url(&self, proxy_url: Option<String>) {
        let normalized = proxy_url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        *self.default_proxy_url.write() = normalized;
    }

    /// Returns the currently configured live default proxy URL, if any.
    pub fn default_proxy_url(&self) -> Option<String> {
        self.default_proxy_url.read().clone()
    }

    pub fn manager(&self) -> &Arc<PluginHostManager> {
        &self.manager
    }

    /// Returns host platform metadata and install root status.
    pub fn host_info(&self) -> HostEnvironmentInfo {
        HostEnvironmentInfo {
            os: host_os().to_owned(),
            arch: host_arch().to_owned(),
            platform: host_platform(),
            install_enabled: is_install_enabled(),
            install_root: self.manager.install_root().to_string_lossy().into_owned(),
        }
    }

    /// Returns all persisted external plugin installation records from `<install_root>/installed.json`.
    pub fn list_installed_records(&self) -> BTreeMap<String, InstalledPluginRecord> {
        self.load_installed_metadata().plugins
    }

    fn installed_metadata_path(&self) -> PathBuf {
        self.manager.install_root().join("installed.json")
    }

    fn load_installed_metadata(&self) -> InstalledMetadataFile {
        let path = self.installed_metadata_path();
        let Ok(raw) = std::fs::read(&path) else {
            return InstalledMetadataFile::default();
        };
        serde_json::from_slice::<InstalledMetadataFile>(&raw).unwrap_or_default()
    }

    fn save_installed_metadata(&self, mut meta: InstalledMetadataFile) -> Result<()> {
        if meta.version == 0 {
            meta.version = 1;
        }
        let path = self.installed_metadata_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_vec_pretty(&meta)
            .map_err(|e| HexError::Serialization(format!("serialize installed.json: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, raw)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn ensure_install_dirs(&self) -> Result<()> {
        let root = self.manager.install_root();
        for sub in ["drivers", "sources", "downloaders", "staging"] {
            std::fs::create_dir_all(root.join(sub))?;
        }
        std::fs::create_dir_all(self.manager.state_dir())?;
        std::fs::create_dir_all(self.manager.tmp_dir())?;
        Ok(())
    }

    fn build_http_client(
        &self,
        use_proxy: bool,
        override_proxy_url: Option<&str>,
        timeout: Duration,
    ) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder().timeout(timeout);
        let chosen_proxy: Option<String> = if use_proxy {
            override_proxy_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| self.default_proxy_url.read().clone())
        } else {
            None
        };
        if let Some(proxy_str) = chosen_proxy.as_deref() {
            match proxy_str.to_ascii_lowercase().as_str() {
                "direct" | "none" | "off" => {
                    builder = builder.no_proxy();
                }
                _ => {
                    let proxy = reqwest::Proxy::all(proxy_str).map_err(|e| {
                        HexError::InvalidInput(format!("代理地址格式无效 {proxy_str:?}: {e}"))
                    })?;
                    builder = builder.proxy(proxy);
                }
            }
        } else if !use_proxy {
            builder = builder.no_proxy();
        }
        builder
            .build()
            .map_err(|e| HexError::Network(format!("build installer http client: {e}")))
    }

    fn lookup_existing_plugin_meta(&self, plugin_id: &str) -> Option<(String, String)> {
        let id = normalize_plugin_id(plugin_id);
        let running = self.manager.get_running_plugin(&id);
        let slots = self.manager.discover_binary_slots();
        let records = self.load_installed_metadata().plugins;

        let record_version = records
            .get(&id)
            .map(|r| r.version.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_owned);

        if let Some(snap) = running {
            let ver = record_version
                .or_else(|| {
                    snap.manifest
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            return Some((ver, snap.source));
        }
        if let Some(slot) = slots.get(&id) {
            let ver = records
                .get(&id)
                .map(|r| r.version.clone())
                .unwrap_or_default();
            return Some((ver, slot.source.clone()));
        }
        if let Some(rec) = records.get(&id) {
            let src = if self.manager.has_builtin(&id) {
                "override"
            } else {
                "external"
            };
            return Some((rec.version.clone(), src.to_owned()));
        }
        if self.manager.has_builtin(&id) {
            return Some((env!("CARGO_PKG_VERSION").to_owned(), "builtin".to_owned()));
        }
        None
    }

    /// Inspects a remote URL to determine whether it serves a `hexgate.plugin.v1` manifest,
    /// a `hexgate.registry.v1` index, or a direct binary/archive artifact.
    pub async fn inspect_url(&self, req: InspectUrlRequest) -> Result<InspectUrlResult> {
        let (fetch_url, effective_auth, sanitized_url) =
            extract_remote_url_and_auth(&req.url, req.auth_header.as_deref())?;
        let client = self.build_http_client(
            req.use_proxy,
            req.proxy_url.as_deref(),
            Duration::from_secs(30),
        )?;

        let http_req = apply_optional_auth_header(
            client
                .get(&fetch_url)
                .header(USER_AGENT, INSTALLER_USER_AGENT)
                .header(ACCEPT, "application/json, application/octet-stream, */*"),
            effective_auth.as_deref(),
        );

        let mut resp = http_req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("访问链接失败: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let snippet_bytes = resp.bytes().await.unwrap_or_default();
            let snippet = String::from_utf8_lossy(&snippet_bytes[..snippet_bytes.len().min(512)])
                .trim()
                .to_owned();
            return Err(HexError::Network(format!(
                "远端返回 HTTP {}: {}",
                status.as_u16(),
                snippet
            )));
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let content_disposition = resp
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let content_length = resp.content_length().map(|v| v as i64).unwrap_or(-1);

        let first_chunk = resp
            .chunk()
            .await
            .map_err(|e| HexError::Network(format!("读取远端响应失败: {e}")))?
            .unwrap_or_default();
        let first_non_ws = first_chunk
            .iter()
            .copied()
            .find(|b| !b.is_ascii_whitespace());
        let looks_json = content_type.contains("json") || first_non_ws == Some(b'{');

        if looks_json {
            let mut full_json = Vec::with_capacity(first_chunk.len());
            if first_chunk.len() > MAX_MANIFEST_BYTES {
                return Err(HexError::InvalidInput(format!(
                    "清单 JSON 文件过大（超过 {} MiB）",
                    MAX_MANIFEST_BYTES >> 20
                )));
            }
            full_json.extend_from_slice(&first_chunk);
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| HexError::Network(format!("读取清单内容失败: {e}")))?
            {
                if full_json.len() + chunk.len() > MAX_MANIFEST_BYTES {
                    return Err(HexError::InvalidInput(format!(
                        "清单 JSON 文件过大（超过 {} MiB）",
                        MAX_MANIFEST_BYTES >> 20
                    )));
                }
                full_json.extend_from_slice(&chunk);
            }

            if let Ok(val) = serde_json::from_slice::<Value>(&full_json) {
                match val.get("schema").and_then(Value::as_str).map(str::trim) {
                    Some(PLUGIN_PACKAGE_SCHEMA_V1) => {
                        let mf: PluginPackageManifest =
                            serde_json::from_value(val).map_err(|e| {
                                HexError::InvalidInput(format!("解析插件清单 JSON 失败: {e}"))
                            })?;
                        return self.build_manifest_inspect_result(&sanitized_url, mf);
                    }
                    Some(PLUGIN_REGISTRY_SCHEMA_V1) => {
                        let reg: PluginRegistryIndex =
                            serde_json::from_value(val).map_err(|e| {
                                HexError::InvalidInput(format!("解析插件仓库索引 JSON 失败: {e}"))
                            })?;
                        return Ok(self.build_registry_inspect_result(&sanitized_url, reg));
                    }
                    _ => {
                        if let Some(reg) = parse_unified_lux_index_as_hexgate_registry(&val) {
                            return Ok(self.build_registry_inspect_result(&sanitized_url, reg));
                        }
                    }
                }
            }
            if content_type.contains("json") {
                return Err(HexError::InvalidInput(format!(
                    "无法识别的 JSON 清单格式（缺少 schema: {PLUGIN_PACKAGE_SCHEMA_V1:?} / {PLUGIN_REGISTRY_SCHEMA_V1:?} 或统一 index.json formatVersion）"
                )));
            }
        }

        let filename = filename_from_response(&sanitized_url, &content_disposition);
        Ok(InspectUrlResult {
            kind: "artifact".to_owned(),
            url: sanitized_url,
            host_platform: host_platform(),
            platform_supported: true,
            filename,
            content_length,
            ..Default::default()
        })
    }

    fn build_manifest_inspect_result(
        &self,
        manifest_url: &str,
        mut mf: PluginPackageManifest,
    ) -> Result<InspectUrlResult> {
        mf.id = normalize_plugin_id(&mf.id);
        if !is_valid_plugin_id(&mf.id) {
            return Err(HexError::InvalidInput(format!(
                "清单插件 ID 非法: {:?}",
                mf.id
            )));
        }

        let available_platforms: Vec<String> = mf.artifacts.keys().cloned().collect();
        let host_key = host_platform();

        let mut platform_supported = false;
        let mut matched_artifact = None;
        if let Some(art) = mf.artifacts.get(&host_key)
            && !art.url.trim().is_empty()
        {
            let resolved = resolve_relative_artifact_url(manifest_url, &art.url)?;
            let mut resolved_art = art.clone();
            resolved_art.url = resolved;
            platform_supported = true;
            matched_artifact = Some(resolved_art);
        }

        let mut existing = false;
        let mut existing_version = String::new();
        let mut existing_source = String::new();
        let mut has_update = false;
        if let Some((ver, src)) = self.lookup_existing_plugin_meta(&mf.id) {
            existing = true;
            has_update = !mf.version.is_empty() && !ver.is_empty() && mf.version != ver;
            existing_version = ver;
            existing_source = src;
        }

        Ok(InspectUrlResult {
            kind: "manifest".to_owned(),
            url: manifest_url.to_owned(),
            host_platform: host_key,
            platform_supported,
            available_platforms,
            manifest: Some(mf),
            matched_artifact,
            existing,
            existing_version,
            existing_source,
            has_update,
            ..Default::default()
        })
    }

    fn build_registry_inspect_result(
        &self,
        registry_url: &str,
        mut reg: PluginRegistryIndex,
    ) -> InspectUrlResult {
        for entry in &mut reg.plugins {
            entry.id = normalize_plugin_id(&entry.id);
            if let Ok(resolved) = resolve_relative_artifact_url(registry_url, &entry.manifest_url) {
                entry.manifest_url = resolved;
            }
            if let Some((ver, src)) = self.lookup_existing_plugin_meta(&entry.id) {
                entry.installed = true;
                entry.has_update =
                    !entry.version.is_empty() && !ver.is_empty() && entry.version != ver;
                entry.installed_version = ver;
                entry.installed_source = src;
            }
        }
        InspectUrlResult {
            kind: "registry".to_owned(),
            url: registry_url.to_owned(),
            host_platform: host_platform(),
            platform_supported: true,
            registry: Some(reg),
            ..Default::default()
        }
    }

    /// Validates, probes, and atomically installs a plugin from raw uploaded/downloaded bytes.
    pub async fn install_from_bytes(
        &self,
        filename: &str,
        bytes: &[u8],
        opts: InstallBytesOptions,
    ) -> std::result::Result<InstallResult, InstallError> {
        self.install_from_bytes_inner(filename, bytes, opts, None)
            .await
    }

    async fn install_from_bytes_inner(
        &self,
        filename: &str,
        bytes: &[u8],
        opts: InstallBytesOptions,
        test_probe_override: Option<ProbedPluginInfo>,
    ) -> std::result::Result<InstallResult, InstallError> {
        if !is_install_enabled() {
            return Err(InstallError::Hex(HexError::RiskBlocked(
                "当前环境已禁用在线插件安装（LUX_ALLOW_PLUGIN_INSTALL=false）".into(),
            )));
        }
        if bytes.is_empty() {
            return Err(InstallError::Hex(HexError::InvalidInput(
                "上传的插件文件为空".into(),
            )));
        }
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(InstallError::Hex(HexError::InvalidInput(format!(
                "插件文件大小超过上限（最大 {} MiB）",
                MAX_UPLOAD_BYTES >> 20
            ))));
        }

        let payload_sha = sha256_hex(bytes);
        if let Some(expected_raw) = opts.expected_sha256.as_deref() {
            let expected = normalize_sha256_hex(expected_raw);
            if !expected.is_empty() && !payload_sha.eq_ignore_ascii_case(&expected) {
                return Err(InstallError::Hex(HexError::InvalidInput(format!(
                    "SHA-256 校验失败: 期望 {expected}，实际 {payload_sha}"
                ))));
            }
        }

        self.ensure_install_dirs()?;

        let staging_dir = self
            .manager
            .install_root()
            .join("staging")
            .join(format!("install-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&staging_dir)?;
        let _staging_guard = DirCleanupGuard::new(staging_dir.clone());

        let extracted =
            extract_or_resolve_binary_with_meta(bytes, filename, &staging_dir.join("extracted"))?;
        let candidate_bin = extracted.binary_path;

        validate_binary_file_for_current_platform(&candidate_bin)?;
        ensure_executable(&candidate_bin)?;

        let (bin_sha, bin_size) = file_sha256_and_size(&candidate_bin)?;

        let probed = if let Some(mock_probed) = test_probe_override.clone() {
            mock_probed
        } else {
            self.manager.probe_binary(&candidate_bin).await?
        };
        let declared_version = opts
            .package_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                extracted
                    .manifest_version
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_owned);

        let plugin_id = normalize_plugin_id(&probed.id);
        if !is_valid_plugin_id(&plugin_id) {
            return Err(InstallError::Hex(HexError::InvalidInput(format!(
                "插件 Manifest 返回的 ID 非法: {:?}",
                probed.id
            ))));
        }
        if let Some(expected_id) = opts.plugin_id.as_deref() {
            let norm_expected = normalize_plugin_id(expected_id);
            if !norm_expected.is_empty() && norm_expected != plugin_id {
                return Err(InstallError::Hex(HexError::InvalidInput(format!(
                    "插件 ID 与清单声明不一致: 清单为 {norm_expected:?}，二进制实际返回 {plugin_id:?}"
                ))));
            }
        }

        let category = validate_category(&probed.category)?;
        let (subdir, prefix) = category_subdir_and_prefix(category);
        let target_dir = self.manager.install_root().join(subdir);
        std::fs::create_dir_all(&target_dir)?;
        let binary_name = format!("{prefix}{plugin_id}");
        let target_path = target_dir.join(&binary_name);

        let _install_guard = self.install_lock.lock().await;

        let existing_slots = self.manager.discover_binary_slots();
        let existing_slot = existing_slots.get(&plugin_id);
        let existing_meta = self.lookup_existing_plugin_meta(&plugin_id);

        let has_existing = existing_meta.is_some();
        let prev_version = existing_meta
            .as_ref()
            .map(|(v, _)| v.clone())
            .unwrap_or_default();
        // Overriding a built-in plugin with an external package is non-destructive (uninstalling
        // falls back to the built-in implementation), so allow it without requiring a second
        // confirmation. Only guard against overwriting an already-installed external/override/socket
        // plugin when `allow_overwrite` is false.
        if let Some((_, existing_source)) = existing_meta
            && existing_source != "builtin"
            && !opts.allow_overwrite
        {
            return Err(InstallError::Conflict {
                plugin_id,
                existing_version: prev_version,
                incoming_version: declared_version
                    .clone()
                    .unwrap_or_else(|| probed.version.clone()),
                existing_source,
            });
        }

        // Stop any currently running external plugin process before swapping its binary.
        let _ = self.manager.stop_plugin(&plugin_id).await;

        // Clean up stale external binary in a different category folder if category changed.
        if let Some(slot) = existing_slot
            && let Some(ref old_ext) = slot.external_path
            && old_ext != &target_path
        {
            let _ = std::fs::remove_file(old_ext);
        }

        let tmp_target = target_path.with_extension("tmp");
        copy_file_atomic_stage(&candidate_bin, &tmp_target)?;

        let backup_path = if target_path.exists() {
            let bak = target_path.with_extension("bak");
            let _ = std::fs::remove_file(&bak);
            if let Err(e) = std::fs::rename(&target_path, &bak) {
                let _ = std::fs::remove_file(&tmp_target);
                return Err(InstallError::Hex(HexError::Io(e)));
            }
            Some(bak)
        } else {
            None
        };

        if let Err(e) = std::fs::rename(&tmp_target, &target_path) {
            let _ = std::fs::remove_file(&tmp_target);
            if let Some(ref bak) = backup_path {
                let _ = std::fs::rename(bak, &target_path);
            }
            return Err(InstallError::Hex(HexError::Io(e)));
        }

        // Start newly installed binary; automatically roll back to `.bak` on startup failure.
        let live_snapshot: ExternalPluginSnapshot =
            if let Some(ref mock_probed) = test_probe_override {
                let has_builtin = self.manager.has_builtin(&plugin_id);
                ExternalPluginSnapshot {
                    id: plugin_id.clone(),
                    category: category.to_owned(),
                    binary_path: target_path.to_string_lossy().into_owned(),
                    socket_path: String::new(),
                    boot_id: Uuid::new_v4().to_string(),
                    source: if has_builtin {
                        "override".to_owned()
                    } else {
                        "external".to_owned()
                    },
                    removable: true,
                    has_builtin_fallback: has_builtin,
                    running: false,
                    manifest: mock_probed.manifest.clone(),
                }
            } else {
                match self.manager.reload_plugin(&plugin_id).await {
                    Ok(snap) => snap,
                    Err(start_err) => {
                        let _ = std::fs::remove_file(&target_path);
                        if let Some(ref bak) = backup_path {
                            let _ = std::fs::rename(bak, &target_path);
                            let _ = self.manager.reload_plugin(&plugin_id).await;
                        }
                        return Err(InstallError::Hex(HexError::Network(format!(
                            "新插件启动失败并已自动回滚: {start_err}"
                        ))));
                    }
                }
            };

        if let Some(ref bak) = backup_path {
            let _ = std::fs::remove_file(bak);
        }

        let now_str = Utc::now().to_rfc3339();
        let install_method = opts
            .install_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("upload")
            .to_owned();
        let source_url = opts
            .source_url
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();

        let mut meta = self.load_installed_metadata();
        let installed_at = meta
            .plugins
            .get(&plugin_id)
            .map(|p| p.installed_at.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| now_str.clone());

        let effective_version = declared_version
            .or_else(|| {
                live_snapshot
                    .manifest
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| probed.version.clone());

        let record = InstalledPluginRecord {
            id: plugin_id.clone(),
            category: live_snapshot.category.clone(),
            display_name: live_snapshot
                .manifest
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(&probed.display_name)
                .to_owned(),
            version: effective_version.clone(),
            api_version: live_snapshot
                .manifest
                .get("api_version")
                .and_then(Value::as_str)
                .unwrap_or(&probed.api_version)
                .to_owned(),
            binary_name,
            binary_path: target_path.to_string_lossy().into_owned(),
            sha256: bin_sha,
            size: bin_size,
            install_method: install_method.clone(),
            source_url: source_url.clone(),
            installed_at,
            updated_at: now_str,
        };
        meta.plugins.insert(plugin_id.clone(), record.clone());
        self.save_installed_metadata(meta)?;

        let mut view_manifest = live_snapshot.manifest;
        if !effective_version.is_empty()
            && let Some(obj) = view_manifest.as_object_mut()
        {
            obj.insert("version".into(), Value::String(effective_version));
        }

        let can_upgrade = install_method == "manifest_url" && !source_url.is_empty();
        let view = InstalledPluginView {
            id: live_snapshot.id,
            category: live_snapshot.category,
            running: live_snapshot.running,
            socket_path: live_snapshot.socket_path,
            binary_path: live_snapshot.binary_path,
            source: live_snapshot.source,
            removable: live_snapshot.removable,
            has_builtin_fallback: live_snapshot.has_builtin_fallback,
            manifest: view_manifest,
            install_meta: Some(record),
            can_upgrade,
        };

        Ok(InstallResult {
            ok: true,
            package: view,
            replaced: has_existing,
            previous_version: prev_version,
        })
    }

    /// Downloads and installs a plugin from a remote manifest URL, registry index URL (+`plugin_id`),
    /// or direct binary/archive URL.
    pub async fn install_from_url(
        &self,
        req: InstallUrlRequest,
    ) -> std::result::Result<InstallResult, InstallError> {
        self.install_from_url_depth(req, 0).await
    }

    fn install_from_url_depth<'a>(
        &'a self,
        req: InstallUrlRequest,
        depth: u8,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<InstallResult, InstallError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if !is_install_enabled() {
                return Err(InstallError::Hex(HexError::RiskBlocked(
                    "当前环境已禁用在线插件安装（LUX_ALLOW_PLUGIN_INSTALL=false）".into(),
                )));
            }
            if depth > 2 {
                return Err(InstallError::Hex(HexError::InvalidInput(
                    "插件索引嵌套层级过深".into(),
                )));
            }

            let (req_url, effective_auth, _sanitized) =
                extract_remote_url_and_auth(&req.url, req.auth_header.as_deref())?;
            let origin_url = Url::parse(&req_url)
                .map_err(|e| HexError::InvalidInput(format!("链接格式无效: {e}")))?;

            let inspected = self
                .inspect_url(InspectUrlRequest {
                    url: req.url.clone(),
                    auth_header: effective_auth.clone(),
                    use_proxy: req.use_proxy,
                    proxy_url: req.proxy_url.clone(),
                })
                .await?;

            let (
                download_url,
                expected_sha256,
                expected_plugin_id,
                source_url,
                install_method,
                package_version,
            ) = match inspected.kind.as_str() {
                "registry" => {
                    let target_id = req
                        .plugin_id
                        .as_deref()
                        .map(normalize_plugin_id)
                        .unwrap_or_default();
                    if target_id.is_empty() {
                        return Err(InstallError::Hex(HexError::InvalidInput(
                            "该链接为多插件索引，请指定要安装的 plugin_id".into(),
                        )));
                    }
                    let reg = inspected.registry.ok_or_else(|| {
                        InstallError::Hex(HexError::InvalidInput("仓库索引为空".into()))
                    })?;
                    let entry = reg
                        .plugins
                        .into_iter()
                        .find(|e| e.id == target_id)
                        .ok_or_else(|| {
                            InstallError::Hex(HexError::NotFound(format!(
                                "仓库索引中未找到插件: {target_id}"
                            )))
                        })?;
                    let next_auth = inherited_auth_for_target(
                        &origin_url,
                        &entry.manifest_url,
                        effective_auth.as_deref(),
                    );
                    let inherited_sha = req.sha256.or_else(|| {
                        let s = entry.artifact_sha256.trim();
                        (!s.is_empty()).then(|| s.to_owned())
                    });
                    let sub_req = InstallUrlRequest {
                        url: entry.manifest_url,
                        plugin_id: Some(entry.id),
                        sha256: inherited_sha,
                        auth_header: next_auth,
                        use_proxy: req.use_proxy,
                        proxy_url: req.proxy_url,
                        allow_overwrite: req.allow_overwrite,
                    };
                    return self.install_from_url_depth(sub_req, depth + 1).await;
                }
                "manifest" => {
                    let mf = inspected.manifest.ok_or_else(|| {
                        InstallError::Hex(HexError::InvalidInput("插件清单为空".into()))
                    })?;
                    let art = inspected
                        .matched_artifact
                        .filter(|_| inspected.platform_supported)
                        .ok_or_else(|| {
                            InstallError::Hex(HexError::InvalidInput(format!(
                                "插件「{}」不提供当前平台（{}）的构建产物，可用平台: {}",
                                mf.id,
                                host_platform(),
                                inspected.available_platforms.join(", ")
                            )))
                        })?;
                    let sha = if !art.sha256.trim().is_empty() {
                        Some(art.sha256)
                    } else {
                        req.sha256.clone()
                    };
                    let pkg_ver = {
                        let v = mf.version.trim();
                        (!v.is_empty()).then(|| v.to_owned())
                    };
                    (
                        art.url,
                        sha,
                        Some(mf.id),
                        Some(inspected.url),
                        "manifest_url".to_owned(),
                        pkg_ver,
                    )
                }
                _ => (
                    req_url,
                    req.sha256.clone(),
                    req.plugin_id.clone(),
                    Some(inspected.url),
                    "url".to_owned(),
                    None,
                ),
            };

            let dl_inherited_auth =
                inherited_auth_for_target(&origin_url, &download_url, effective_auth.as_deref());
            let (dl_fetch_url, dl_auth, _) =
                extract_remote_url_and_auth(&download_url, dl_inherited_auth.as_deref())?;
            let client = self.build_http_client(
                req.use_proxy,
                req.proxy_url.as_deref(),
                Duration::from_secs(180),
            )?;
            let dl_req = apply_optional_auth_header(
                client
                    .get(&dl_fetch_url)
                    .header(USER_AGENT, INSTALLER_USER_AGENT),
                dl_auth.as_deref(),
            );
            let resp = dl_req
                .send()
                .await
                .map_err(|e| HexError::Network(format!("下载插件包失败: {e}")))?;
            if !resp.status().is_success() {
                return Err(InstallError::Hex(HexError::Network(format!(
                    "下载插件包失败（HTTP {}）",
                    resp.status().as_u16()
                ))));
            }
            if let Some(cl) = resp.content_length()
                && cl > MAX_UPLOAD_BYTES as u64
            {
                return Err(InstallError::Hex(HexError::InvalidInput(format!(
                    "插件包体积超过限制（最大 {} MiB）",
                    MAX_UPLOAD_BYTES >> 20
                ))));
            }
            let content_disposition = resp
                .headers()
                .get(CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let filename = filename_from_response(&download_url, &content_disposition);

            let mut payload = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk =
                    chunk.map_err(|e| HexError::Network(format!("读取插件包下载流失败: {e}")))?;
                if payload.len() + chunk.len() > MAX_UPLOAD_BYTES {
                    return Err(InstallError::Hex(HexError::InvalidInput(format!(
                        "插件包体积超过限制（最大 {} MiB）",
                        MAX_UPLOAD_BYTES >> 20
                    ))));
                }
                payload.extend_from_slice(&chunk);
            }

            self.install_from_bytes(
                &filename,
                &payload,
                InstallBytesOptions {
                    plugin_id: expected_plugin_id,
                    expected_sha256,
                    allow_overwrite: req.allow_overwrite,
                    source_url,
                    install_method: Some(install_method),
                    package_version,
                },
            )
            .await
        })
    }

    /// Checks a `manifest_url`-installed plugin for a newer remote release using the live
    /// default proxy when `use_proxy` is true.
    pub async fn check_update(
        &self,
        id: &str,
        auth_header: Option<&str>,
        use_proxy: bool,
    ) -> Result<CheckUpdateResult> {
        self.check_update_with_proxy(id, auth_header, use_proxy, None)
            .await
    }

    /// Checks a `manifest_url`-installed plugin for a newer remote release, honoring an explicit
    /// live `proxy_url` override (falling back to the installer's live `default_proxy_url`).
    pub async fn check_update_with_proxy(
        &self,
        id: &str,
        auth_header: Option<&str>,
        use_proxy: bool,
        proxy_url: Option<&str>,
    ) -> Result<CheckUpdateResult> {
        let plugin_id = normalize_plugin_id(id);
        let meta = self.load_installed_metadata();
        let rec = meta.plugins.get(&plugin_id).ok_or_else(|| {
            HexError::InvalidInput(format!(
                "插件「{plugin_id}」不是通过清单链接安装，无法自动检查更新"
            ))
        })?;
        if rec.install_method != "manifest_url" || rec.source_url.trim().is_empty() {
            return Err(HexError::InvalidInput(format!(
                "插件「{plugin_id}」不是通过清单链接安装，无法自动检查更新"
            )));
        }

        let inspected = self
            .inspect_url(InspectUrlRequest {
                url: rec.source_url.clone(),
                auth_header: auth_header.map(str::to_owned),
                use_proxy,
                proxy_url: proxy_url.map(str::to_owned),
            })
            .await?;

        let mf = inspected
            .manifest
            .filter(|_| inspected.kind == "manifest")
            .ok_or_else(|| HexError::InvalidInput("来源链接不再返回有效的插件清单 JSON".into()))?;

        let current_version = Some(rec.version.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.manager.get_running_plugin(&plugin_id).and_then(|s| {
                    s.manifest
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                })
            })
            .unwrap_or_default();

        let latest_version = mf.version;
        let has_update = !latest_version.is_empty()
            && !current_version.is_empty()
            && latest_version != current_version;

        Ok(CheckUpdateResult {
            plugin_id,
            current_version,
            latest_version,
            has_update,
            released_at: mf.released_at,
            source_url: rec.source_url.clone(),
            platform_ok: inspected.platform_supported,
        })
    }

    /// Upgrades a `manifest_url`-installed plugin in place using the live default proxy when
    /// `use_proxy` is true.
    pub async fn upgrade_from_manifest(
        &self,
        id: &str,
        auth_header: Option<&str>,
        use_proxy: bool,
    ) -> std::result::Result<InstallResult, InstallError> {
        self.upgrade_from_manifest_with_proxy(id, auth_header, use_proxy, None)
            .await
    }

    /// Upgrades a `manifest_url`-installed plugin in place, honoring an explicit live `proxy_url`
    /// override on both manifest inspection and artifact download.
    pub async fn upgrade_from_manifest_with_proxy(
        &self,
        id: &str,
        auth_header: Option<&str>,
        use_proxy: bool,
        proxy_url: Option<&str>,
    ) -> std::result::Result<InstallResult, InstallError> {
        let plugin_id = normalize_plugin_id(id);
        let meta = self.load_installed_metadata();
        let rec = meta.plugins.get(&plugin_id).ok_or_else(|| {
            InstallError::Hex(HexError::InvalidInput(format!(
                "插件「{plugin_id}」不是通过清单链接安装，无法一键升级"
            )))
        })?;
        if rec.install_method != "manifest_url" || rec.source_url.trim().is_empty() {
            return Err(InstallError::Hex(HexError::InvalidInput(format!(
                "插件「{plugin_id}」不是通过清单链接安装，无法一键升级"
            ))));
        }

        self.install_from_url(InstallUrlRequest {
            url: rec.source_url.clone(),
            plugin_id: Some(plugin_id),
            sha256: None,
            auth_header: auth_header.map(str::to_owned),
            use_proxy,
            proxy_url: proxy_url.map(str::to_owned),
            allow_overwrite: true,
        })
        .await
    }

    /// Uninstalls an externally installed plugin binary, cleans `installed.json`, and optionally
    /// deletes `<state_dir>/<id>`.
    pub async fn uninstall_plugin(&self, id: &str, delete_state: bool) -> Result<UninstallResult> {
        if !is_install_enabled() {
            return Err(HexError::RiskBlocked(
                "当前环境已禁用在线插件管理（LUX_ALLOW_PLUGIN_INSTALL=false）".into(),
            ));
        }
        let plugin_id = normalize_plugin_id(id);
        if plugin_id.is_empty() {
            return Err(HexError::InvalidInput("插件 ID 不能为空".into()));
        }

        let _install_guard = self.install_lock.lock().await;

        let slots = self.manager.discover_binary_slots();
        let slot = slots.get(&plugin_id);
        let mut meta = self.load_installed_metadata();
        let record = meta.plugins.get(&plugin_id).cloned();

        let ext_binary = slot
            .and_then(|s| s.external_path.clone())
            .or_else(|| record.as_ref().map(|r| PathBuf::from(&r.binary_path)));

        let removable = slot.map(|s| s.removable).unwrap_or(record.is_some());
        if !removable || ext_binary.is_none() {
            return Err(HexError::InvalidInput(format!(
                "插件「{plugin_id}」为内置插件或不存在外置安装包，无法卸载"
            )));
        }

        let _ = self.manager.stop_plugin(&plugin_id).await;

        if let Some(path) = ext_binary
            && path.exists()
        {
            std::fs::remove_file(&path)?;
        }

        meta.plugins.remove(&plugin_id);
        self.save_installed_metadata(meta)?;

        let mut removed_state = false;
        if delete_state {
            let state_target = self.manager.state_dir().join(&plugin_id);
            if state_target.exists() && std::fs::remove_dir_all(&state_target).is_ok() {
                removed_state = true;
            }
        }

        let fallback_builtin = slot
            .map(|s| s.has_builtin_fallback)
            .unwrap_or_else(|| self.manager.has_builtin(&plugin_id));
        if fallback_builtin && slot.and_then(|s| s.builtin_path.as_ref()).is_some() {
            let _ = self.manager.reload_plugin(&plugin_id).await;
        }

        Ok(UninstallResult {
            ok: true,
            deleted_id: plugin_id,
            fallback_builtin,
            removed_state,
        })
    }
}

// ============================================================================
// Safe Archive Extraction & Binary Discovery
// ============================================================================

struct ExtractedPluginArtifact {
    binary_path: PathBuf,
    manifest_version: Option<String>,
}

#[cfg(test)]
fn extract_or_resolve_binary(
    payload_bytes: &[u8],
    original_name: &str,
    extract_dir: &Path,
) -> Result<PathBuf> {
    extract_or_resolve_binary_with_meta(payload_bytes, original_name, extract_dir)
        .map(|extracted| extracted.binary_path)
}

fn extract_or_resolve_binary_with_meta(
    payload_bytes: &[u8],
    original_name: &str,
    extract_dir: &Path,
) -> Result<ExtractedPluginArtifact> {
    let lower_name = original_name.trim().to_ascii_lowercase();
    let is_gzip = payload_bytes.len() >= 2 && payload_bytes[0] == 0x1F && payload_bytes[1] == 0x8B;
    let is_zip = payload_bytes.len() >= 4
        && payload_bytes[0] == b'P'
        && payload_bytes[1] == b'K'
        && payload_bytes[2] == 0x03
        && payload_bytes[3] == 0x04;

    if is_gzip || lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        extract_tar_gz_safe(payload_bytes, extract_dir)?;
        let (entrypoint, manifest_version) = resolve_unified_zip_manifest(extract_dir)?;
        let binary_path = match entrypoint {
            Some(path) => path,
            None => pick_extracted_plugin_binary(extract_dir)?,
        };
        return Ok(ExtractedPluginArtifact {
            binary_path,
            manifest_version,
        });
    }
    if is_zip || lower_name.ends_with(".zip") {
        extract_zip_safe(payload_bytes, extract_dir)?;
        let (entrypoint, manifest_version) = resolve_unified_zip_manifest(extract_dir)?;
        let binary_path = match entrypoint {
            Some(path) => path,
            None => pick_extracted_plugin_binary(extract_dir)?,
        };
        return Ok(ExtractedPluginArtifact {
            binary_path,
            manifest_version,
        });
    }

    // Raw executable binary directly uploaded.
    std::fs::create_dir_all(extract_dir)?;
    let raw_path = extract_dir.join("payload.bin");
    std::fs::write(&raw_path, payload_bytes)?;
    Ok(ExtractedPluginArtifact {
        binary_path: raw_path,
        manifest_version: None,
    })
}

/// Safely extracts a `.tar.gz` / `.tgz` archive enforcing ZipSlip checks, symlink/hardlink
/// rejection, ignored macOS metadata entries, and the 256 MiB decompressed byte cap.
pub(crate) fn extract_tar_gz_safe(archive_bytes: &[u8], dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    let gz = GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| HexError::InvalidInput(format!("解压 tar.gz 失败: {e}")))?;

    let mut total_written: u64 = 0;
    for entry_res in entries {
        let mut entry =
            entry_res.map_err(|e| HexError::InvalidInput(format!("读取 tar.gz 条目失败: {e}")))?;
        let raw_name_bytes = entry.path_bytes();
        let raw_name = std::str::from_utf8(&raw_name_bytes)
            .map_err(|_| HexError::InvalidInput("压缩包包含非 UTF-8 路径条目".into()))?;
        let entry_type = entry.header().entry_type();

        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(HexError::InvalidInput(format!(
                "压缩包不允许包含符号链接或硬链接条目: {raw_name:?}"
            )));
        }

        let trimmed_dir = raw_name.trim_end_matches('/');
        if trimmed_dir.is_empty() || trimmed_dir == "." || trimmed_dir == "./" {
            continue;
        }
        let rel = sanitize_archive_member_path(trimmed_dir)?;
        if entry_type.is_dir() || is_ignored_archive_entry(&rel) {
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }

        let target = dest_dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let remaining = MAX_EXTRACT_BYTES.saturating_sub(total_written);
        if remaining == 0 {
            return Err(HexError::InvalidInput(format!(
                "插件压缩包解压后体积超过限制（{} MiB）",
                MAX_EXTRACT_BYTES >> 20
            )));
        }
        let written = write_limited_file(&target, &mut entry, remaining)?;
        total_written += written;
    }
    Ok(())
}

/// Safely extracts a `.zip` archive enforcing ZipSlip checks, symlink rejection, ignored macOS
/// metadata entries, and the 256 MiB decompressed byte cap.
pub(crate) fn extract_zip_safe(archive_bytes: &[u8], dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)?;
    let mut zr = zip::ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|e| HexError::InvalidInput(format!("打开 zip 压缩包失败: {e}")))?;

    let mut total_written: u64 = 0;
    for i in 0..zr.len() {
        let mut zf = zr
            .by_index(i)
            .map_err(|e| HexError::InvalidInput(format!("读取 zip 条目失败: {e}")))?;
        let raw_name = zf
            .name()
            .map_err(|e| HexError::InvalidInput(format!("读取 zip 条目名称失败: {e}")))?
            .into_owned();

        let is_unix_symlink = zf.unix_mode().is_some_and(|m| (m & 0o170_000) == 0o120_000);
        if zf.is_symlink() || is_unix_symlink {
            return Err(HexError::InvalidInput(format!(
                "压缩包不允许包含符号链接条目: {raw_name:?}"
            )));
        }

        let trimmed_dir = raw_name.trim_end_matches('/');
        if trimmed_dir.is_empty() || trimmed_dir == "." || trimmed_dir == "./" {
            continue;
        }
        let rel = sanitize_archive_member_path(trimmed_dir)?;
        if zf.is_dir() || is_ignored_archive_entry(&rel) {
            continue;
        }

        let target = dest_dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let remaining = MAX_EXTRACT_BYTES.saturating_sub(total_written);
        if remaining == 0 {
            return Err(HexError::InvalidInput(format!(
                "插件压缩包解压后体积超过限制（{} MiB）",
                MAX_EXTRACT_BYTES >> 20
            )));
        }
        let written = write_limited_file(&target, &mut zf, remaining)?;
        total_written += written;
    }
    Ok(())
}

/// Validates an archive member path, rejecting NUL bytes, backslashes, absolute paths, and `..`
/// traversal segments (ZipSlip protection).
pub(crate) fn sanitize_archive_member_path(raw: &str) -> Result<String> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(HexError::InvalidInput(format!(
            "压缩包包含非法路径字符: {raw:?}"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return Err(HexError::InvalidInput(format!(
            "压缩包包含绝对路径条目: {raw:?}"
        )));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(HexError::InvalidInput(format!(
                "压缩包包含越界路径条目: {raw:?}"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(HexError::InvalidInput(format!(
            "压缩包包含无效路径条目: {raw:?}"
        )));
    }
    Ok(parts.join("/"))
}

fn is_ignored_archive_entry(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    rel == "__MACOSX"
        || rel.starts_with("__MACOSX/")
        || base.starts_with("._")
        || base == ".DS_Store"
}

fn parse_unified_lux_index_as_hexgate_registry(val: &Value) -> Option<PluginRegistryIndex> {
    let fmt = val
        .get("formatVersion")
        .or_else(|| val.get("format_version"))
        .and_then(Value::as_u64)?;
    if !matches!(fmt, 1 | 2) {
        return None;
    }
    let items = val.get("plugins").and_then(Value::as_array)?;
    let cur_os = host_os();
    let cur_arch = host_arch();

    let mut plugins = Vec::new();
    for item in items {
        let raw_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let plugin_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let raw_category = item
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_hexgate = matches!(plugin_type, "vfs_storage" | "vfs_source" | "vfs_downloader")
            || matches!(raw_category, "STORAGE" | "SOURCE" | "DOWNLOADER")
            || raw_id.starts_with("org.hexgate.");
        if !is_hexgate {
            continue;
        }

        let short_id = item
            .get("aliases")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().filter_map(Value::as_str).next())
            .map(normalize_plugin_id)
            .filter(|id| is_valid_plugin_id(id))
            .unwrap_or_else(|| normalize_plugin_id(raw_id));
        if !is_valid_plugin_id(&short_id) {
            continue;
        }

        let category = match (plugin_type, raw_category) {
            ("vfs_source", _) | (_, "SOURCE") => "source",
            ("vfs_downloader", _) | (_, "DOWNLOADER") => "downloader",
            _ => "storage",
        }
        .to_owned();

        let compatible_editions = item
            .get("compatibleEditions")
            .or_else(|| item.get("compatible_editions"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let explicit_manifest = item
            .get("manifestUrl")
            .or_else(|| item.get("manifest_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let (manifest_url, artifact_sha256) = if let Some(url) = explicit_manifest {
            (url, String::new())
        } else if let Some((url, sha)) = select_unified_package_for_host(item, cur_os, cur_arch) {
            (url, sha)
        } else {
            continue;
        };

        plugins.push(PluginRegistryEntry {
            id: short_id,
            category,
            display_name: item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            version: item
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            description: item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            icon_url: item
                .get("iconUrl")
                .or_else(|| item.get("icon_url"))
                .or_else(|| item.get("icon"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned(),
            compatible_editions,
            manifest_url,
            artifact_sha256,
            installed: false,
            installed_version: String::new(),
            installed_source: String::new(),
            has_update: false,
        });
    }

    Some(PluginRegistryIndex {
        schema: PLUGIN_REGISTRY_SCHEMA_V1.to_owned(),
        name: "Lux Unified Plugin Store".to_owned(),
        updated_at: String::new(),
        plugins,
    })
}

fn select_unified_package_for_host(
    item: &Value,
    cur_os: &str,
    cur_arch: &str,
) -> Option<(String, String)> {
    let packages = item.get("packages").and_then(Value::as_array)?;
    for pkg in packages {
        let p_os = pkg
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let p_arch = pkg.get("arch").and_then(Value::as_str).unwrap_or_default();
        let os_match = p_os.eq_ignore_ascii_case(cur_os) || p_os == "*";
        let arch_match = match cur_arch {
            "amd64" => matches!(p_arch, "amd64" | "x86_64" | "*"),
            "arm64" => matches!(p_arch, "arm64" | "aarch64" | "*"),
            other => p_arch.eq_ignore_ascii_case(other) || p_arch == "*",
        };
        if os_match && arch_match {
            let url = pkg
                .get("url")
                .or_else(|| pkg.get("package"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let sha = pkg
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            return Some((url.to_owned(), sha));
        }
    }
    None
}

fn resolve_unified_zip_manifest(extract_dir: &Path) -> Result<(Option<PathBuf>, Option<String>)> {
    let manifest_path = extract_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok((None, None));
    }
    let bytes = std::fs::read(&manifest_path)?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| HexError::InvalidInput(format!("解析插件包内 manifest.json 失败: {e}")))?;
    let manifest_version = val
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(files) = val.get("files").and_then(Value::as_array) {
        for file_entry in files {
            let Some(rel_raw) = file_entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            let rel = sanitize_archive_member_path(rel_raw)?;
            let full = extract_dir.join(&rel);
            if !full.is_file() {
                return Err(HexError::InvalidInput(format!(
                    "插件压缩包缺少 manifest.json 声明的文件: {rel}"
                )));
            }
            if let Some(expected_sha) = file_entry
                .get("sha256")
                .and_then(Value::as_str)
                .map(normalize_sha256_hex)
                .filter(|s| !s.is_empty())
            {
                let (actual_sha, _) = file_sha256_and_size(&full)?;
                if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
                    return Err(HexError::InvalidInput(format!(
                        "插件文件 {rel} SHA-256 校验失败: 期望 {expected_sha}，实际 {actual_sha}"
                    )));
                }
            }
        }
    }

    let Some(entrypoint_raw) = val
        .get("runtime")
        .and_then(|r| r.get("entrypoint"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok((None, manifest_version));
    };
    let rel = sanitize_archive_member_path(entrypoint_raw)?;
    let full = extract_dir.join(&rel);
    if !full.is_file() {
        return Err(HexError::InvalidInput(format!(
            "插件压缩包缺少 runtime.entrypoint 指定的可执行文件: {rel}"
        )));
    }
    Ok((Some(full), manifest_version))
}

fn pick_extracted_plugin_binary(extract_dir: &Path) -> Result<PathBuf> {
    let mut preferred = Vec::new();
    let mut candidates = Vec::new();
    collect_binary_candidates(extract_dir, &mut preferred, &mut candidates)?;

    if preferred.len() == 1 {
        return Ok(preferred.remove(0));
    }
    if preferred.len() > 1 {
        preferred.sort();
        return Ok(preferred.remove(0));
    }
    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }
    if candidates.len() > 1 {
        return Err(HexError::InvalidInput(
            "压缩包内包含多个可执行文件，请仅打包单个插件二进制".into(),
        ));
    }
    Err(HexError::InvalidInput(
        "压缩包内未找到有效的可执行插件二进制文件".into(),
    ))
}

fn collect_binary_candidates(
    dir: &Path,
    preferred: &mut Vec<PathBuf>,
    candidates: &mut Vec<PathBuf>,
) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_binary_candidates(&path, preferred, candidates)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = base.to_ascii_lowercase();
        if [
            ".md", ".txt", ".json", ".yaml", ".yml", ".sha256", ".sig", ".asc",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
        {
            continue;
        }
        if PLUGIN_BINARY_PREFIXES.iter().any(|p| base.starts_with(p)) {
            preferred.push(path);
            continue;
        }
        if inspect_binary_file(&path).is_ok() {
            candidates.push(path);
        }
    }
    Ok(())
}

fn write_limited_file<R: Read>(dst: &Path, reader: &mut R, max_bytes: u64) -> Result<u64> {
    let mut file = std::fs::File::create(dst)?;
    let mut limited = reader.take(max_bytes + 1);
    let written = std::io::copy(&mut limited, &mut file)?;
    if written > max_bytes {
        let _ = std::fs::remove_file(dst);
        return Err(HexError::InvalidInput("插件解压大小超过上限".into()));
    }
    ensure_executable(dst)?;
    Ok(written)
}

fn copy_file_atomic_stage(src: &Path, dst: &Path) -> Result<()> {
    std::fs::copy(src, dst)?;
    if let Err(e) = ensure_executable(dst) {
        let _ = std::fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

fn file_sha256_and_size(path: &Path) -> Result<(String, i64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total as i64))
}

fn normalize_sha256_hex(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower
        .strip_prefix("sha256:")
        .unwrap_or(&lower)
        .trim()
        .to_owned()
}

fn filename_from_response(url_str: &str, content_disposition: &str) -> String {
    for part in content_disposition.split(';') {
        let trimmed = part.trim();
        if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("filename=") {
            let name = trimmed[9..].trim().trim_matches(|c| c == '"' || c == '\'');
            if let Some(base) = Path::new(name).file_name().and_then(|s| s.to_str())
                && !base.is_empty()
            {
                return base.to_owned();
            }
        }
    }
    if let Ok(u) = Url::parse(url_str)
        && let Some(seg) = u.path_segments().and_then(|mut s| s.next_back())
        && !seg.is_empty()
    {
        return seg.to_owned();
    }
    "plugin.bin".to_owned()
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

// ============================================================================
// Comprehensive Installer Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::io::Write as _;

    use axum::http::{StatusCode, header};
    use axum::routing::get;
    use axum::{Json, Router};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use serde_json::json;
    use tokio::net::TcpListener;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::pluginhost::binfmt::make_synthetic_binary;
    use crate::pluginhost::manager::PluginHostConfig;

    fn external_tempdir() -> tempfile::TempDir {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).expect("create external .tmp");
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        tempfile::tempdir_in(base).expect("create tempdir")
    }

    fn make_installer(root: &Path, builtins: &[&str]) -> PluginInstaller {
        let data_dir = root.join("data");
        let builtin_ids: HashSet<String> = builtins.iter().map(|s| (*s).to_owned()).collect();
        let mgr = Arc::new(PluginHostManager::new(PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugin-state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids,
        }));
        PluginInstaller::new(mgr)
    }

    fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (name, data) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                builder.append_data(&mut hdr, *name, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().unix_permissions(0o755);
            for (name, data) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn url_credential_extraction_and_scrubbing() {
        // 1. user:pass -> Basic auth, scrubbed from both fetch and sanitized URLs
        let (fetch, auth, san) =
            extract_remote_url_and_auth("https://alice:s3cr3t@plugins.example.com/pkg.json", None)
                .unwrap();
        assert_eq!(fetch, "https://plugins.example.com/pkg.json");
        assert_eq!(san, "https://plugins.example.com/pkg.json");
        assert_eq!(
            auth.as_deref(),
            Some(format!("Basic {}", base64_encode(b"alice:s3cr3t")).as_str())
        );

        // 2. bearer:tok -> Bearer token
        let (fetch, auth, san) =
            extract_remote_url_and_auth("https://bearer:ghp_abc123@example.com/p.json", None)
                .unwrap();
        assert_eq!(fetch, "https://example.com/p.json");
        assert_eq!(san, "https://example.com/p.json");
        assert_eq!(auth.as_deref(), Some("Bearer ghp_abc123"));

        // 3. bare token userinfo -> Bearer token
        let (_fetch, auth, san) =
            extract_remote_url_and_auth("https://tok999@example.com/p.json", None).unwrap();
        assert_eq!(auth.as_deref(), Some("Bearer tok999"));
        assert!(!san.contains("tok999"));

        // 4. ?token= query param -> Bearer token, stripped from sanitized URL (and from GitHub fetch URL)
        let (fetch, auth, san) = extract_remote_url_and_auth(
            "https://raw.githubusercontent.com/org/repo/main/plugin.json?token=SECRET&v=2",
            None,
        )
        .unwrap();
        assert_eq!(auth.as_deref(), Some("Bearer SECRET"));
        assert!(!san.contains("SECRET"));
        assert!(san.contains("v=2"));
        assert!(!fetch.contains("SECRET"));
        assert!(fetch.contains("v=2"));

        // Non-GitHub ?token= keeps query param on fetch URL, but still scrubs sanitized URL!
        let (fetch_other, auth_other, san_other) = extract_remote_url_and_auth(
            "https://files.example.com/plugin.json?access_token=MYTOK&keep=1",
            None,
        )
        .unwrap();
        assert_eq!(auth_other.as_deref(), Some("Bearer MYTOK"));
        assert!(fetch_other.contains("access_token=MYTOK"));
        assert!(!san_other.contains("MYTOK"));
        assert!(san_other.contains("keep=1"));

        // Explicit auth_header overrides URL credentials, while still scrubbing URL!
        let (_, auth_explicit, san_explicit) = extract_remote_url_and_auth(
            "https://alice:pw@example.com/m.json?token=qtok",
            Some("X-API-Key: custom-key"),
        )
        .unwrap();
        assert_eq!(auth_explicit.as_deref(), Some("X-API-Key: custom-key"));
        assert_eq!(san_explicit, "https://example.com/m.json");
    }

    #[test]
    fn safe_tar_gz_and_zip_extraction_plus_zipslip_and_symlink_rejection() {
        let dir = external_tempdir();
        let current_bin = make_synthetic_binary(host_os(), host_arch());

        // Valid tar.gz with __MACOSX junk ignored
        let tgz = build_tar_gz(&[
            ("__MACOSX/._hexgate-driver-demo", b"junk"),
            (".DS_Store", b"junk"),
            ("hexgate-driver-demo", &current_bin),
        ]);
        let tgz_out = dir.path().join("tgz_ok");
        extract_tar_gz_safe(&tgz, &tgz_out).expect("safe tar.gz extract");
        let picked = pick_extracted_plugin_binary(&tgz_out).expect("pick tar.gz bin");
        assert_eq!(picked.file_name().unwrap(), "hexgate-driver-demo");

        // Valid zip
        let zip_bytes = build_zip(&[
            ("nested/hexgate-source-mypt", &current_bin),
            ("README.md", b"# readme"),
        ]);
        let zip_out = dir.path().join("zip_ok");
        extract_zip_safe(&zip_bytes, &zip_out).expect("safe zip extract");
        let picked_zip = pick_extracted_plugin_binary(&zip_out).expect("pick zip bin");
        assert_eq!(picked_zip.file_name().unwrap(), "hexgate-source-mypt");

        // ZipSlip in zip (`../evil`)
        let zip_slip = build_zip(&[("../evil", &current_bin)]);
        let err = extract_zip_safe(&zip_slip, &dir.path().join("zip_slip")).unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));
        assert!(err.to_string().contains("越界路径"));

        // ZipSlip in tar.gz (`sub/../../evil`) — manually craft raw header name bytes
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut hdr = tar::Header::new_gnu();
            let path_bytes = b"../evil";
            hdr.as_gnu_mut().unwrap().name[..path_bytes.len()].copy_from_slice(path_bytes);
            hdr.set_size(4);
            hdr.set_mode(0o755);
            hdr.set_entry_type(tar::EntryType::Regular);
            hdr.set_cksum();
            gz.write_all(hdr.as_bytes()).unwrap();
            let mut block = [0u8; 512];
            block[..4].copy_from_slice(b"evil");
            gz.write_all(&block).unwrap();
            gz.write_all(&[0u8; 1024]).unwrap();
        }
        let tar_slip = gz.finish().unwrap();
        let err = extract_tar_gz_safe(&tar_slip, &dir.path().join("tar_slip")).unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));

        // Symlink rejection in tar.gz
        let mut gz_sym = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz_sym);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_entry_type(tar::EntryType::Symlink);
            hdr.set_size(0);
            hdr.set_mode(0o777);
            builder
                .append_link(&mut hdr, "evil-link", "/etc/passwd")
                .unwrap();
            builder.finish().unwrap();
        }
        let tar_sym = gz_sym.finish().unwrap();
        let err = extract_tar_gz_safe(&tar_sym, &dir.path().join("tar_sym")).unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));
        assert!(err.to_string().contains("符号链接"));

        // Symlink rejection in zip
        let mut zip_sym_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_sym_buf);
            let opts = SimpleFileOptions::default();
            zw.add_symlink("evil-link", "/etc/passwd", opts).unwrap();
            zw.finish().unwrap();
        }
        let err =
            extract_zip_safe(&zip_sym_buf.into_inner(), &dir.path().join("zip_sym")).unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));
        assert!(err.to_string().contains("符号链接"));
    }

    #[tokio::test]
    async fn sha256_mismatch_conflict_409_and_installed_json_persistence() {
        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &["115"]);
        let bin = make_synthetic_binary(host_os(), host_arch());

        // 1. SHA-256 mismatch is rejected before probing
        let sha_err = installer
            .install_from_bytes(
                "hexgate-driver-customx",
                &bin,
                InstallBytesOptions {
                    expected_sha256: Some(
                        "0000000000000000000000000000000000000000000000000000000000000000".into(),
                    ),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            sha_err,
            InstallError::Hex(HexError::InvalidInput(_))
        ));
        assert!(sha_err.to_string().contains("SHA-256"));

        // 2. Successful install persists installed.json
        let probed_v1 = ProbedPluginInfo {
            id: "customx".into(),
            category: "storage".into(),
            display_name: "Custom X".into(),
            version: "1.0.0".into(),
            api_version: "vfs.v1".into(),
            manifest: json!({
                "id": "customx",
                "category": "storage",
                "display_name": "Custom X",
                "version": "1.0.0",
                "api_version": "vfs.v1"
            }),
        };
        let res = installer
            .install_from_bytes_inner(
                "hexgate-driver-customx",
                &bin,
                InstallBytesOptions {
                    expected_sha256: Some(sha256_hex(&bin)),
                    source_url: Some("https://plugins.example.com/customx.json".into()),
                    install_method: Some("manifest_url".into()),
                    ..Default::default()
                },
                Some(probed_v1),
            )
            .await
            .expect("install v1");
        assert!(res.ok);
        assert!(!res.replaced);
        assert!(res.package.can_upgrade);

        let records = installer.list_installed_records();
        let rec = records.get("customx").expect("installed.json record");
        assert_eq!(rec.version, "1.0.0");
        assert_eq!(rec.install_method, "manifest_url");
        assert_eq!(rec.source_url, "https://plugins.example.com/customx.json");
        assert!(Path::new(&rec.binary_path).exists());

        // 3. Re-installing without allow_overwrite yields InstallError::Conflict (409)
        let probed_v2 = ProbedPluginInfo {
            id: "customx".into(),
            category: "storage".into(),
            display_name: "Custom X".into(),
            version: "2.0.0".into(),
            api_version: "vfs.v1".into(),
            manifest: json!({
                "id": "customx",
                "category": "storage",
                "display_name": "Custom X",
                "version": "2.0.0",
                "api_version": "vfs.v1"
            }),
        };
        let conflict = installer
            .install_from_bytes_inner(
                "hexgate-driver-customx",
                &bin,
                InstallBytesOptions {
                    allow_overwrite: false,
                    ..Default::default()
                },
                Some(probed_v2.clone()),
            )
            .await
            .unwrap_err();
        match conflict {
            InstallError::Conflict {
                plugin_id,
                existing_version,
                incoming_version,
                existing_source,
            } => {
                assert_eq!(plugin_id, "customx");
                assert_eq!(existing_version, "1.0.0");
                assert_eq!(incoming_version, "2.0.0");
                assert_eq!(existing_source, "external");
            }
            other => panic!("expected InstallError::Conflict, got {other:?}"),
        }

        // 4. Overwrite succeeds and updates installed.json
        let upgraded = installer
            .install_from_bytes_inner(
                "hexgate-driver-customx",
                &bin,
                InstallBytesOptions {
                    allow_overwrite: true,
                    install_method: Some("manifest_url".into()),
                    source_url: Some("https://plugins.example.com/customx.json".into()),
                    ..Default::default()
                },
                Some(probed_v2),
            )
            .await
            .expect("overwrite v2");
        assert!(upgraded.replaced);
        assert_eq!(upgraded.previous_version, "1.0.0");
        assert_eq!(
            installer.list_installed_records()["customx"].version,
            "2.0.0"
        );

        // 5. Uninstall removes binary & installed.json entry
        let uninstalled = installer
            .uninstall_plugin("customx", true)
            .await
            .expect("uninstall");
        assert!(uninstalled.ok);
        assert_eq!(uninstalled.deleted_id, "customx");
        assert!(!uninstalled.fallback_builtin);
        assert!(!installer.list_installed_records().contains_key("customx"));
    }

    #[tokio::test]
    async fn inspect_url_supports_manifest_registry_and_direct_artifact() {
        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &["115"]);
        let plat = host_platform();
        let plat_clone = plat.clone();

        let app = Router::new()
            .route(
                "/manifest.json",
                get(move || {
                    let p = plat_clone.clone();
                    async move {
                        Json(json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "115",
                            "category": "storage",
                            "display_name": "115 Cloud External",
                            "version": "9.9.9",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": "./bin/hexgate-driver-115.tar.gz",
                                    "sha256": "deadbeef",
                                    "size": 1234
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/registry.json",
                get(|| async {
                    Json(json!({
                        "schema": "hexgate.registry.v1",
                        "name": "Official Test Registry",
                        "plugins": [
                            {
                                "id": "115",
                                "category": "storage",
                                "display_name": "115 Cloud",
                                "version": "9.9.9",
                                "manifest_url": "./manifest.json"
                            },
                            {
                                "id": "extnew",
                                "category": "source",
                                "display_name": "Brand New Source",
                                "version": "1.0.0",
                                "manifest_url": "./extnew.json"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/direct/hexgate-driver-demo.tar.gz",
                get(|| async {
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "application/gzip"),
                            (
                                header::CONTENT_DISPOSITION,
                                "attachment; filename=\"hexgate-driver-demo.tar.gz\"",
                            ),
                        ],
                        vec![0x1F, 0x8B, 0x08, 0x00, 0x00],
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Single-plugin manifest
        let mf_res = installer
            .inspect_url(InspectUrlRequest {
                url: format!("http://{addr}/manifest.json"),
                ..Default::default()
            })
            .await
            .expect("inspect manifest");
        assert_eq!(mf_res.kind, "manifest");
        assert!(mf_res.platform_supported);
        assert_eq!(mf_res.host_platform, plat);
        assert!(mf_res.existing);
        assert_eq!(mf_res.existing_source, "builtin");
        assert!(mf_res.has_update);
        assert_eq!(
            mf_res.matched_artifact.unwrap().url,
            format!("http://{addr}/bin/hexgate-driver-115.tar.gz")
        );

        // 2. Multi-plugin registry
        let reg_res = installer
            .inspect_url(InspectUrlRequest {
                url: format!("http://{addr}/registry.json"),
                ..Default::default()
            })
            .await
            .expect("inspect registry");
        assert_eq!(reg_res.kind, "registry");
        let reg = reg_res.registry.unwrap();
        assert_eq!(reg.plugins.len(), 2);
        assert!(reg.plugins[0].installed);
        assert!(reg.plugins[0].has_update);
        assert_eq!(
            reg.plugins[0].manifest_url,
            format!("http://{addr}/manifest.json")
        );
        assert!(!reg.plugins[1].installed);

        // 3. Direct artifact
        let art_res = installer
            .inspect_url(InspectUrlRequest {
                url: format!("http://{addr}/direct/hexgate-driver-demo.tar.gz"),
                ..Default::default()
            })
            .await
            .expect("inspect artifact");
        assert_eq!(art_res.kind, "artifact");
        assert_eq!(art_res.filename, "hexgate-driver-demo.tar.gz");
        assert_eq!(art_res.content_length, 5);

        server.abort();
    }

    #[tokio::test]
    async fn check_update_and_upgrade_honor_live_proxy_override_and_default_proxy_updates() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &[]);
        let plat = host_platform();

        // Spawn a lightweight HTTP forward proxy server that serves the manifest & artifact URLs
        // ONLY when traffic arrives through the proxy (using a non-routable hostname!).
        let proxy_manifest_hits = Arc::new(AtomicUsize::new(0));
        let proxy_artifact_hits = Arc::new(AtomicUsize::new(0));
        let mh = proxy_manifest_hits.clone();
        let ah = proxy_artifact_hits.clone();
        let plat_for_proxy = plat.clone();

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_url = format!("http://{proxy_addr}");

        let proxy_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let mh = mh.clone();
                let ah = ah.clone();
                let p = plat_for_proxy.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, content_type, body) = if first_line.contains("/manifest.json") {
                        mh.fetch_add(1, Ordering::SeqCst);
                        let manifest = json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "proxydemo",
                            "category": "storage",
                            "display_name": "Proxy Demo",
                            "version": "2.0.0",
                            "api_version": "vfs.v1",
                            "released_at": "2026-12-26T00:00:00Z",
                            "artifacts": {
                                p: {
                                    "url": "http://plugin-proxy-test.invalid/pkg/hexgate-driver-proxydemo.bin",
                                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                                }
                            }
                        })
                        .to_string();
                        ("200 OK", "application/json", manifest.into_bytes())
                    } else if first_line.contains("/pkg/hexgate-driver-proxydemo.bin") {
                        ah.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            "application/octet-stream",
                            b"fake-payload-for-sha-mismatch".to_vec(),
                        )
                    } else {
                        ("404 Not Found", "text/plain", b"not found".to_vec())
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        // Seed installed.json with a manifest_url pointing to the non-routable test host
        let mut meta = InstalledMetadataFile::default();
        meta.plugins.insert(
            "proxydemo".into(),
            InstalledPluginRecord {
                id: "proxydemo".into(),
                category: "storage".into(),
                display_name: "Proxy Demo".into(),
                version: "1.0.0".into(),
                api_version: "vfs.v1".into(),
                binary_name: "hexgate-driver-proxydemo".into(),
                binary_path: dir
                    .path()
                    .join("plugins/drivers/hexgate-driver-proxydemo")
                    .to_string_lossy()
                    .into_owned(),
                sha256: "abc".into(),
                size: 10,
                install_method: "manifest_url".into(),
                source_url: "http://plugin-proxy-test.invalid/manifest.json".into(),
                installed_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        );
        installer.save_installed_metadata(meta).unwrap();

        // 1. check_update_with_proxy honors explicit live proxy_url override
        let chk = installer
            .check_update_with_proxy("proxydemo", None, true, Some(&proxy_url))
            .await
            .expect("check_update_with_proxy via live proxy");
        assert!(chk.has_update);
        assert_eq!(chk.current_version, "1.0.0");
        assert_eq!(chk.latest_version, "2.0.0");
        assert!(chk.platform_ok);
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 1);

        // 2. upgrade_from_manifest_with_proxy routes BOTH manifest AND artifact fetch through live proxy
        let upg_err = installer
            .upgrade_from_manifest_with_proxy("proxydemo", None, true, Some(&proxy_url))
            .await
            .unwrap_err();
        // Fails at SHA-256 verification AFTER downloading the artifact through the proxy!
        assert!(
            matches!(upg_err, InstallError::Hex(HexError::InvalidInput(ref m)) if m.contains("SHA-256")),
            "expected SHA-256 error after proxied artifact download, got: {upg_err:?}"
        );
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 2);
        assert_eq!(proxy_artifact_hits.load(Ordering::SeqCst), 1);

        // 3. Updating installer's live default_proxy_url makes legacy check_update(..., true) use it too
        installer.set_default_proxy_url(Some(proxy_url.clone()));
        assert_eq!(
            installer.default_proxy_url().as_deref(),
            Some(proxy_url.as_str())
        );
        let chk2 = installer
            .check_update("proxydemo", None, true)
            .await
            .expect("check_update via updated live default_proxy_url");
        assert!(chk2.has_update);
        assert_eq!(proxy_manifest_hits.load(Ordering::SeqCst), 3);

        proxy_task.abort();
    }

    #[test]
    fn wave27_d4_same_origin_checks_scheme_host_and_port() {
        let u = |raw: &str| Url::parse(raw).unwrap();

        assert!(same_origin(
            &u("https://plugins.example.com/a/manifest.json"),
            &u("https://PLUGINS.EXAMPLE.COM:443/b/pkg.tar.gz"),
        ));
        assert!(same_origin(
            &u("http://127.0.0.1/a"),
            &u("http://127.0.0.1:80/b"),
        ));
        assert!(same_origin(
            &u("http://[::1]:8080/a"),
            &u("http://[::1]:8080/b"),
        ));
        assert!(!same_origin(
            &u("http://plugins.example.com/a"),
            &u("https://plugins.example.com/a"),
        ));
        assert!(!same_origin(
            &u("https://a.example.com/a"),
            &u("https://b.example.com/a"),
        ));
        assert!(!same_origin(
            &u("http://127.0.0.1:8080/a"),
            &u("http://127.0.0.1:8081/a"),
        ));
    }

    #[tokio::test]
    async fn wave27_d4_install_from_url_blocks_cross_origin_auth_and_preserves_same_origin() {
        use axum::http::HeaderMap;
        use parking_lot::Mutex;

        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &[]);
        let plat = host_platform();
        let dummy_sha = "0000000000000000000000000000000000000000000000000000000000000000";

        let same_art_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let same_mf_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cross_art_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cross_cred_art_auths: Arc<Mutex<Vec<Option<String>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cross_reg_mf_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cross_reg_art_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));

        fn extract_auth(headers: &HeaderMap) -> Option<String> {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        }

        // Origin B (cross-origin server on a separate port)
        let cross_art_rec = cross_art_auths.clone();
        let cross_cred_rec = cross_cred_art_auths.clone();
        let cross_reg_mf_rec = cross_reg_mf_auths.clone();
        let cross_reg_art_rec = cross_reg_art_auths.clone();
        let plat_b = plat.clone();
        let app_b = Router::new()
            .route(
                "/pkg-cross.bin",
                get(move |headers: HeaderMap| {
                    let rec = cross_art_rec.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            b"cross-origin-artifact".to_vec(),
                        )
                    }
                }),
            )
            .route(
                "/pkg-cross-cred.bin",
                get(move |headers: HeaderMap| {
                    let rec = cross_cred_rec.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            b"cross-origin-cred-artifact".to_vec(),
                        )
                    }
                }),
            )
            .route(
                "/reg-manifest.json",
                get(move |headers: HeaderMap| {
                    let rec = cross_reg_mf_rec.clone();
                    let p = plat_b.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        Json(json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "crossreg",
                            "category": "storage",
                            "display_name": "Cross Registry Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": "./pkg-reg-cross.bin",
                                    "sha256": dummy_sha
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/pkg-reg-cross.bin",
                get(move |headers: HeaderMap| {
                    let rec = cross_reg_art_rec.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            b"cross-reg-artifact".to_vec(),
                        )
                    }
                }),
            );

        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let server_b = tokio::spawn(async move {
            let _ = axum::serve(listener_b, app_b).await;
        });

        // Origin A (entry server)
        let same_mf_rec = same_mf_auths.clone();
        let same_art_rec = same_art_auths.clone();
        let plat_a1 = plat.clone();
        let plat_a2 = plat.clone();
        let plat_a3 = plat;
        let app_a = Router::new()
            .route(
                "/same-manifest.json",
                get(move |headers: HeaderMap| {
                    let rec = same_mf_rec.clone();
                    let p = plat_a1.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        Json(json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "sameplug",
                            "category": "storage",
                            "display_name": "Same Origin Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": "./pkg-same.bin",
                                    "sha256": dummy_sha
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/pkg-same.bin",
                get(move |headers: HeaderMap| {
                    let rec = same_art_rec.clone();
                    async move {
                        rec.lock().push(extract_auth(&headers));
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            b"same-origin-artifact".to_vec(),
                        )
                    }
                }),
            )
            .route(
                "/cross-manifest.json",
                get(move || {
                    let p = plat_a2.clone();
                    async move {
                        Json(json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "crossplug",
                            "category": "storage",
                            "display_name": "Cross Origin Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": format!("http://{addr_b}/pkg-cross.bin"),
                                    "sha256": dummy_sha
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/cross-manifest-cred.json",
                get(move || {
                    let p = plat_a3.clone();
                    async move {
                        Json(json!({
                            "schema": "hexgate.plugin.v1",
                            "id": "crosscred",
                            "category": "storage",
                            "display_name": "Cross Origin Cred Plugin",
                            "version": "1.0.0",
                            "api_version": "vfs.v1",
                            "artifacts": {
                                p: {
                                    "url": format!("http://cdn-own-tok@{addr_b}/pkg-cross-cred.bin"),
                                    "sha256": dummy_sha
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/registry.json",
                get(move || async move {
                    Json(json!({
                        "schema": "hexgate.registry.v1",
                        "name": "Mixed Registry",
                        "plugins": [
                            {
                                "id": "sameplug",
                                "category": "storage",
                                "display_name": "Same Origin Plugin",
                                "version": "1.0.0",
                                "manifest_url": "./same-manifest.json"
                            },
                            {
                                "id": "crossreg",
                                "category": "storage",
                                "display_name": "Cross Registry Plugin",
                                "version": "1.0.0",
                                "manifest_url": format!("http://{addr_b}/reg-manifest.json")
                            }
                        ]
                    }))
                }),
            );

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let server_a = tokio::spawn(async move {
            let _ = axum::serve(listener_a, app_a).await;
        });

        let assert_sha_err = |res: std::result::Result<InstallResult, InstallError>| {
            let err = res.unwrap_err();
            assert!(
                matches!(err, InstallError::Hex(HexError::InvalidInput(ref m)) if m.contains("SHA-256")),
                "expected SHA-256 mismatch after download, got: {err:?}"
            );
        };

        // 1. Same-origin manifest -> artifact preserves entry Authorization header.
        assert_sha_err(
            installer
                .install_from_url(InstallUrlRequest {
                    url: format!("http://{addr_a}/same-manifest.json"),
                    auth_header: Some("Bearer entry-secret-token".into()),
                    ..Default::default()
                })
                .await,
        );
        assert_eq!(
            *same_art_auths.lock(),
            vec![Some("Bearer entry-secret-token".to_owned())]
        );

        // 2. Cross-origin manifest -> artifact strips entry Authorization header.
        assert_sha_err(
            installer
                .install_from_url(InstallUrlRequest {
                    url: format!("http://{addr_a}/cross-manifest.json"),
                    auth_header: Some("Bearer entry-secret-token".into()),
                    ..Default::default()
                })
                .await,
        );
        assert_eq!(*cross_art_auths.lock(), vec![None]);

        // 3. Cross-origin manifest -> artifact with target's own userinfo uses target credential, never entry credential.
        assert_sha_err(
            installer
                .install_from_url(InstallUrlRequest {
                    url: format!("http://{addr_a}/cross-manifest-cred.json"),
                    auth_header: Some("Bearer entry-secret-token".into()),
                    ..Default::default()
                })
                .await,
        );
        assert_eq!(
            *cross_cred_art_auths.lock(),
            vec![Some("Bearer cdn-own-tok".to_owned())]
        );

        // 4. Cross-origin registry -> manifest_url strips entry Authorization header on recursive fetch.
        assert_sha_err(
            installer
                .install_from_url(InstallUrlRequest {
                    url: format!("http://{addr_a}/registry.json"),
                    plugin_id: Some("crossreg".into()),
                    auth_header: Some("Bearer entry-secret-token".into()),
                    ..Default::default()
                })
                .await,
        );
        assert_eq!(*cross_reg_mf_auths.lock(), vec![None]);
        assert_eq!(*cross_reg_art_auths.lock(), vec![None]);

        // 5. Same-origin registry -> manifest_url -> artifact preserves entry Authorization header.
        same_mf_auths.lock().clear();
        same_art_auths.lock().clear();
        assert_sha_err(
            installer
                .install_from_url(InstallUrlRequest {
                    url: format!("http://{addr_a}/registry.json"),
                    plugin_id: Some("sameplug".into()),
                    auth_header: Some("Bearer entry-secret-token".into()),
                    ..Default::default()
                })
                .await,
        );
        assert_eq!(
            *same_mf_auths.lock(),
            vec![Some("Bearer entry-secret-token".to_owned())]
        );
        assert_eq!(
            *same_art_auths.lock(),
            vec![Some("Bearer entry-secret-token".to_owned())]
        );

        server_a.abort();
        server_b.abort();
    }

    #[test]
    fn parse_unified_lux_index_filters_hexgate_vfs_plugins() {
        let cur_os = host_os();
        let cur_arch = if host_arch() == "amd64" {
            "x86_64"
        } else {
            "aarch64"
        };
        let val = json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.lux.tmdb",
                    "name": "TMDb",
                    "category": "SCRAPER",
                    "type": "metadata",
                    "version": "0.1.15",
                    "transport": "uds-http",
                    "compatibleEditions": ["lux", "lux-hexgate"],
                    "packages": []
                },
                {
                    "id": "org.hexgate.webdav",
                    "name": "WebDAV",
                    "category": "STORAGE",
                    "type": "vfs_storage",
                    "aliases": ["webdav"],
                    "version": "0.2.0",
                    "transport": "uds-http",
                    "compatibleEditions": ["lux-hexgate"],
                    "manifestUrl": "hexgate/webdav/manifest.json",
                    "packages": []
                },
                {
                    "id": "org.hexgate.hdhive",
                    "name": "HDHive",
                    "category": "SOURCE",
                    "type": "vfs_source",
                    "version": "0.2.0",
                    "transport": "uds-http",
                    "compatibleEditions": ["lux-hexgate"],
                    "packages": [
                        {
                            "platform": cur_os,
                            "arch": cur_arch,
                            "url": "https://example.com/hdhive.zip",
                            "sha256": "a".repeat(64)
                        }
                    ]
                }
            ]
        });

        let reg =
            parse_unified_lux_index_as_hexgate_registry(&val).expect("unified index should parse");
        assert_eq!(reg.plugins.len(), 2);
        assert_eq!(reg.plugins[0].id, "webdav");
        assert_eq!(reg.plugins[0].category, "storage");
        assert_eq!(reg.plugins[0].manifest_url, "hexgate/webdav/manifest.json");
        assert_eq!(reg.plugins[1].id, "hdhive");
        assert_eq!(reg.plugins[1].category, "source");
        assert_eq!(
            reg.plugins[1].manifest_url,
            "https://example.com/hdhive.zip"
        );
        assert_eq!(reg.plugins[1].artifact_sha256, "a".repeat(64));
    }

    #[test]
    fn unified_zip_manifest_verifies_sha256_and_resolves_entrypoint() {
        let tmp = external_tempdir();
        let bin_bytes = make_synthetic_binary(host_os(), host_arch());
        let bin_sha = sha256_hex(&bin_bytes);

        let zip_buf = {
            let mut cursor = Cursor::new(Vec::new());
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            zw.start_file("bin/hexgate-driver-webdav", opts).unwrap();
            zw.write_all(&bin_bytes).unwrap();
            zw.start_file("manifest.json", opts).unwrap();
            let mf = json!({
                "formatVersion": 2,
                "id": "org.hexgate.webdav",
                "apiVersion": 3,
                "runtime": {
                    "kind": "process",
                    "transport": "uds-http",
                    "entrypoint": "bin/hexgate-driver-webdav"
                },
                "files": [
                    { "path": "bin/hexgate-driver-webdav", "sha256": bin_sha }
                ]
            });
            zw.write_all(mf.to_string().as_bytes()).unwrap();
            zw.finish().unwrap();
            cursor.into_inner()
        };

        let extract_dir = tmp.path().join("ok");
        let resolved = extract_or_resolve_binary(&zip_buf, "org.hexgate.webdav.zip", &extract_dir)
            .expect("valid unified zip");
        assert_eq!(resolved, extract_dir.join("bin/hexgate-driver-webdav"));

        // Tampered file sha256 must be rejected.
        let bad_zip = {
            let mut cursor = Cursor::new(Vec::new());
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            zw.start_file("bin/hexgate-driver-webdav", opts).unwrap();
            zw.write_all(&bin_bytes).unwrap();
            zw.start_file("manifest.json", opts).unwrap();
            let mf = json!({
                "formatVersion": 2,
                "id": "org.hexgate.webdav",
                "runtime": { "entrypoint": "bin/hexgate-driver-webdav" },
                "files": [
                    { "path": "bin/hexgate-driver-webdav", "sha256": "0".repeat(64) }
                ]
            });
            zw.write_all(mf.to_string().as_bytes()).unwrap();
            zw.finish().unwrap();
            cursor.into_inner()
        };
        let err = extract_or_resolve_binary(&bad_zip, "bad.zip", &tmp.path().join("bad"))
            .expect_err("corrupted sha256 must fail");
        assert!(err.to_string().contains("SHA-256"), "{err}");
    }

    #[tokio::test]
    async fn package_version_overrides_hardcoded_binary_version_in_record_view_and_update_check() {
        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &[]);
        let plat = host_platform();
        let bin_bytes = make_synthetic_binary(host_os(), host_arch());
        let bin_sha = sha256_hex(&bin_bytes);

        let zip_buf = {
            let mut cursor = Cursor::new(Vec::new());
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            zw.start_file("bin/hexgate-source-dian115", opts).unwrap();
            zw.write_all(&bin_bytes).unwrap();
            zw.start_file("manifest.json", opts).unwrap();
            let mf = json!({
                "formatVersion": 2,
                "id": "org.hexgate.dian115",
                "version": "0.2.2",
                "apiVersion": 3,
                "runtime": {
                    "kind": "process",
                    "transport": "uds-http",
                    "entrypoint": "bin/hexgate-source-dian115"
                },
                "files": [
                    { "path": "bin/hexgate-source-dian115", "sha256": bin_sha }
                ]
            });
            zw.write_all(mf.to_string().as_bytes()).unwrap();
            zw.finish().unwrap();
            cursor.into_inner()
        };

        let hardcoded_probe = ProbedPluginInfo {
            id: "dian115".into(),
            category: "source".into(),
            display_name: "颠影 115".into(),
            version: "0.1.0".into(),
            api_version: "vfs.v1".into(),
            manifest: json!({
                "id": "dian115",
                "category": "source",
                "display_name": "颠影 115",
                "version": "0.1.0",
                "api_version": "vfs.v1"
            }),
        };

        // 1. Installing a unified zip without explicit package_version adopts zip manifest.json version.
        let installed = installer
            .install_from_bytes_inner(
                "org.hexgate.dian115-0.2.2-linux-x86_64.zip",
                &zip_buf,
                InstallBytesOptions {
                    expected_sha256: Some(sha256_hex(&zip_buf)),
                    install_method: Some("upload".into()),
                    ..Default::default()
                },
                Some(hardcoded_probe.clone()),
            )
            .await
            .expect("install unified zip");
        assert_eq!(installed.package.manifest["version"], "0.2.2");
        assert_eq!(
            installed.package.install_meta.as_ref().unwrap().version,
            "0.2.2"
        );
        assert_eq!(
            installer.list_installed_records()["dian115"].version,
            "0.2.2"
        );

        // 2. Conflict reports manifest package versions rather than binary's hardcoded 0.1.0.
        let conflict = installer
            .install_from_bytes_inner(
                "org.hexgate.dian115-0.2.3-linux-x86_64.zip",
                &zip_buf,
                InstallBytesOptions {
                    allow_overwrite: false,
                    package_version: Some("0.2.3".into()),
                    ..Default::default()
                },
                Some(hardcoded_probe.clone()),
            )
            .await
            .expect_err("conflict without overwrite");
        match conflict {
            InstallError::Conflict {
                existing_version,
                incoming_version,
                ..
            } => {
                assert_eq!(existing_version, "0.2.2");
                assert_eq!(incoming_version, "0.2.3");
            }
            other => panic!("expected InstallError::Conflict, got {other:?}"),
        }

        // 3. Overwrite with manifest_url + package_version 0.2.3 updates record & satisfies check_update.
        let plat_clone = plat.clone();
        let app = Router::new().route(
            "/manifest.json",
            get(move || {
                let p = plat_clone.clone();
                async move {
                    Json(json!({
                        "schema": PLUGIN_PACKAGE_SCHEMA_V1,
                        "id": "dian115",
                        "category": "source",
                        "display_name": "颠影 115",
                        "version": "0.2.3",
                        "api_version": "vfs.v1",
                        "artifacts": {
                            p: {
                                "url": "./dian115.zip",
                                "sha256": "deadbeef",
                                "size": 128
                            }
                        }
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let manifest_url = format!("http://{addr}/manifest.json");
        let upgraded = installer
            .install_from_bytes_inner(
                "org.hexgate.dian115-0.2.3-linux-x86_64.zip",
                &zip_buf,
                InstallBytesOptions {
                    allow_overwrite: true,
                    install_method: Some("manifest_url".into()),
                    source_url: Some(manifest_url),
                    package_version: Some("0.2.3".into()),
                    ..Default::default()
                },
                Some(hardcoded_probe),
            )
            .await
            .expect("upgrade to 0.2.3");
        assert!(upgraded.replaced);
        assert_eq!(upgraded.previous_version, "0.2.2");
        assert_eq!(upgraded.package.manifest["version"], "0.2.3");
        assert_eq!(
            installer.list_installed_records()["dian115"].version,
            "0.2.3"
        );

        let chk = installer
            .check_update_with_proxy("dian115", None, false, None)
            .await
            .expect("check update after upgrade");
        assert_eq!(chk.current_version, "0.2.3");
        assert_eq!(chk.latest_version, "0.2.3");
        assert!(!chk.has_update);

        server.abort();
    }

    #[tokio::test]
    async fn installing_external_package_over_builtin_skips_overwrite_conflict() {
        let dir = external_tempdir();
        let installer = make_installer(dir.path(), &["dian115"]);
        let bin = make_synthetic_binary(host_os(), host_arch());

        let probed_v1 = ProbedPluginInfo {
            id: "dian115".into(),
            category: "source".into(),
            display_name: "颠影 115".into(),
            version: "0.3.2".into(),
            api_version: "vfs.v1".into(),
            manifest: json!({
                "id": "dian115",
                "category": "source",
                "display_name": "颠影 115",
                "version": "0.3.2",
                "api_version": "vfs.v1"
            }),
        };

        // 1. Overriding a pure built-in plugin succeeds directly even when allow_overwrite=false.
        let installed = installer
            .install_from_bytes_inner(
                "hexgate-source-dian115",
                &bin,
                InstallBytesOptions {
                    allow_overwrite: false,
                    install_method: Some("upload".into()),
                    ..Default::default()
                },
                Some(probed_v1),
            )
            .await
            .expect("builtin plugin should allow external override without confirmation");
        assert!(installed.replaced);
        assert_eq!(installed.previous_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(installed.package.source, "override");
        assert!(installed.package.has_builtin_fallback);
        assert_eq!(
            installer.list_installed_records()["dian115"].version,
            "0.3.2"
        );

        // 2. Once an external override is installed, overwriting it without allow_overwrite still
        // yields InstallError::Conflict (409).
        let probed_v2 = ProbedPluginInfo {
            id: "dian115".into(),
            category: "source".into(),
            display_name: "颠影 115".into(),
            version: "0.3.3".into(),
            api_version: "vfs.v1".into(),
            manifest: json!({
                "id": "dian115",
                "category": "source",
                "display_name": "颠影 115",
                "version": "0.3.3",
                "api_version": "vfs.v1"
            }),
        };
        let conflict = installer
            .install_from_bytes_inner(
                "hexgate-source-dian115",
                &bin,
                InstallBytesOptions {
                    allow_overwrite: false,
                    install_method: Some("upload".into()),
                    ..Default::default()
                },
                Some(probed_v2.clone()),
            )
            .await
            .expect_err("overwriting an existing override must still require allow_overwrite");
        match conflict {
            InstallError::Conflict {
                plugin_id,
                existing_version,
                incoming_version,
                existing_source,
            } => {
                assert_eq!(plugin_id, "dian115");
                assert_eq!(existing_version, "0.3.2");
                assert_eq!(incoming_version, "0.3.3");
                assert_eq!(existing_source, "override");
            }
            other => panic!("expected InstallError::Conflict, got {other:?}"),
        }

        // 3. Explicit allow_overwrite=true upgrades the existing override cleanly.
        let upgraded = installer
            .install_from_bytes_inner(
                "hexgate-source-dian115",
                &bin,
                InstallBytesOptions {
                    allow_overwrite: true,
                    install_method: Some("upload".into()),
                    ..Default::default()
                },
                Some(probed_v2),
            )
            .await
            .expect("explicit overwrite of existing override succeeds");
        assert!(upgraded.replaced);
        assert_eq!(upgraded.previous_version, "0.3.2");
        assert_eq!(
            installer.list_installed_records()["dian115"].version,
            "0.3.3"
        );
    }
}
