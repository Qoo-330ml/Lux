use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt,
    io::Write,
    path::PathBuf,
    time::Duration,
};

use reqwest::{Client, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::application::plugin_protocol::{
    MAX_PLUGIN_ICON_BYTES, PLUGIN_CATEGORY_DOWNLOADER, PLUGIN_CATEGORY_SOURCE,
    PLUGIN_CATEGORY_STORAGE, PLUGIN_FORMAT_VERSION_V2, PLUGIN_TYPE_VFS_DOWNLOADER,
    PLUGIN_TYPE_VFS_SOURCE, PLUGIN_TYPE_VFS_STORAGE, detect_plugin_icon_content_type,
    editions_support,
};
use crate::network::client_builder_from_env_or;

pub const DEFAULT_PLUGIN_STORE_URL: &str = "https://github.com/Qoo-330ml/Lux-plugins";
const PLUGIN_STORE_URLS_FILE: &str = "plugin_store_urls";
const PLUGIN_STORE_URL_FILE: &str = "plugin_store_url";
pub(crate) const MAX_STORE_SOURCES: usize = 10;
const MAX_STORE_URL_LENGTH: usize = 2048;
const MAX_INDEX_BYTES: usize = 2 * 1024 * 1024;
const MAX_PACKAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_PLUGIN_COUNT: usize = 100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ICON_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
const PACKAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginStoreIndex {
    #[serde(rename = "formatVersion", alias = "format_version")]
    pub format_version: u32,
    #[serde(default, rename = "hexgateRegistry", alias = "hexgate_registry")]
    pub hexgate_registry: Option<String>,
    pub plugins: Vec<PluginStoreEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginStorePackage {
    pub platform: String,
    pub arch: String,
    #[serde(rename = "url", alias = "package")]
    pub package_url: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginStoreEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "iconUrl", alias = "icon_url", alias = "icon")]
    pub icon_url: Option<String>,
    pub category: String,
    #[serde(default, rename = "type")]
    pub plugin_type: String,
    pub version: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default, rename = "manifestUrl", alias = "manifest_url")]
    pub manifest_url: Option<String>,
    #[serde(default, rename = "providerKey", alias = "provider_key")]
    pub provider_key: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, rename = "compatibleEditions", alias = "compatible_editions")]
    pub compatible_editions: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub packages: Vec<PluginStorePackage>,
    #[serde(default, rename = "package")]
    pub package_url: String,
    #[serde(default)]
    pub sha256: String,
}

impl PluginStoreEntry {
    pub fn supports_edition(&self, edition: &str) -> bool {
        editions_support(&self.compatible_editions, edition)
    }

    /// Returns `true` when this store entry represents a Hexgate VFS plugin (`vfs_storage`,
    /// `vfs_source`, or `vfs_downloader`) managed by `hexgate-server`'s plugin host rather than
    /// Lux's `PluginService`.
    pub fn is_hexgate_vfs(&self) -> bool {
        let plugin_type = self.plugin_type.trim();
        let category = self.category.trim();
        let id = self.id.trim();
        plugin_type.eq_ignore_ascii_case(PLUGIN_TYPE_VFS_STORAGE)
            || plugin_type.eq_ignore_ascii_case(PLUGIN_TYPE_VFS_SOURCE)
            || plugin_type.eq_ignore_ascii_case(PLUGIN_TYPE_VFS_DOWNLOADER)
            || category.eq_ignore_ascii_case(PLUGIN_CATEGORY_STORAGE)
            || category.eq_ignore_ascii_case(PLUGIN_CATEGORY_SOURCE)
            || category.eq_ignore_ascii_case(PLUGIN_CATEGORY_DOWNLOADER)
            || id
                .get(..12)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("org.hexgate."))
    }
}

#[derive(Debug)]
pub enum PluginStoreError {
    StoreUnavailable,
    InvalidSource,
    TooManySources,
    InvalidCatalog,
    InvalidPackage,
    PackageIntegrityMismatch,
    UnsupportedPlatform,
    Http(reqwest::Error),
    Io(std::io::Error),
}

impl fmt::Display for PluginStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StoreUnavailable => formatter.write_str("plugin store client is unavailable"),
            Self::InvalidSource => formatter.write_str("plugin store source is invalid"),
            Self::TooManySources => formatter.write_str("too many plugin store sources"),
            Self::InvalidCatalog => formatter.write_str("plugin store catalog is invalid"),
            Self::InvalidPackage => formatter.write_str("plugin package is invalid"),
            Self::PackageIntegrityMismatch => {
                formatter.write_str("plugin package SHA-256 checksum mismatch")
            }
            Self::UnsupportedPlatform => {
                formatter.write_str("plugin package is unavailable for this platform")
            }
            Self::Http(error) => write!(formatter, "plugin store request failed: {error}"),
            Self::Io(error) => write!(formatter, "plugin store file operation failed: {error}"),
        }
    }
}

impl std::error::Error for PluginStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::StoreUnavailable
            | Self::InvalidSource
            | Self::TooManySources
            | Self::InvalidCatalog
            | Self::InvalidPackage
            | Self::PackageIntegrityMismatch
            | Self::UnsupportedPlatform => None,
        }
    }
}

#[derive(Clone)]
pub struct PluginStore {
    config_dir: PathBuf,
    client: Client,
}

impl PluginStore {
    pub fn new(config_dir: PathBuf, proxy_url: Option<String>) -> Result<Self, PluginStoreError> {
        let client = client_builder_from_env_or(proxy_url.as_deref())
            .map_err(|_| PluginStoreError::InvalidSource)?
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent("Lux plugin store")
            .build()
            .map_err(PluginStoreError::Http)?;
        Ok(Self { config_dir, client })
    }

    pub async fn sources(&self) -> Vec<String> {
        if let Some(sources) = self.read_configured_sources().await {
            return sources;
        }
        vec![DEFAULT_PLUGIN_STORE_URL.to_owned()]
    }

    async fn read_configured_sources(&self) -> Option<Vec<String>> {
        for file_name in [PLUGIN_STORE_URLS_FILE, PLUGIN_STORE_URL_FILE] {
            let Ok(value) = fs::read_to_string(self.config_dir.join(file_name)).await else {
                continue;
            };
            let lines = value
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if let Ok(sources) = normalize_store_sources(&lines)
                && !sources.is_empty()
            {
                return Some(sources);
            }
        }
        None
    }

    pub async fn save_sources(&self, sources: &[String]) -> Result<Vec<String>, PluginStoreError> {
        let mut sources = normalize_store_sources(sources)?;
        if sources.is_empty() {
            sources.push(DEFAULT_PLUGIN_STORE_URL.to_owned());
        }
        fs::create_dir_all(&self.config_dir)
            .await
            .map_err(PluginStoreError::Io)?;
        let path = self.config_dir.join(PLUGIN_STORE_URLS_FILE);
        let temporary = self
            .config_dir
            .join(format!(".plugin-store-{}.tmp", Uuid::now_v7()));
        let stored_sources = sources.join("\n") + "\n";
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(stored_sources.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(temporary, path)
        })
        .await
        .map_err(|error| PluginStoreError::Io(std::io::Error::other(error.to_string())))?
        .map_err(PluginStoreError::Io)?;
        Ok(sources)
    }

    pub async fn fetch_catalog(&self) -> Result<PluginStoreIndex, PluginStoreError> {
        let source = self
            .sources()
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| DEFAULT_PLUGIN_STORE_URL.to_owned());
        self.fetch_catalog_from(&source).await
    }

    pub async fn fetch_catalogs(
        &self,
    ) -> Vec<(String, Result<PluginStoreIndex, PluginStoreError>)> {
        let mut tasks = JoinSet::new();
        for (order, source) in self.sources().await.into_iter().enumerate() {
            let store = self.clone();
            tasks.spawn(async move {
                let result = store.fetch_catalog_from(&source).await;
                (order, source, result)
            });
        }
        let mut results = Vec::with_capacity(tasks.len());
        while let Some(joined) = tasks.join_next().await {
            if let Ok(result) = joined {
                results.push(result);
            }
        }
        results.sort_by_key(|(order, _, _)| *order);
        results
            .into_iter()
            .map(|(_, source, result)| (source, result))
            .collect()
    }

    async fn fetch_catalog_from(&self, source: &str) -> Result<PluginStoreIndex, PluginStoreError> {
        let catalog_url = catalog_url(source)?;
        let safe_url = sanitize_url_for_log(catalog_url.as_str());
        let response = self
            .client
            .get(catalog_url.clone())
            .timeout(CATALOG_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(
                    url = %safe_url,
                    is_timeout = error.is_timeout(),
                    is_connect = error.is_connect(),
                    %error,
                    "plugin store catalog HTTP request failed"
                );
                PluginStoreError::Http(error)
            })?
            .error_for_status()
            .map_err(|error| {
                tracing::warn!(
                    url = %safe_url,
                    status = error.status().map(|s| s.as_u16()),
                    %error,
                    "plugin store catalog returned non-success HTTP status"
                );
                PluginStoreError::Http(error)
            })?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_INDEX_BYTES as u64)
        {
            tracing::warn!(
                url = %safe_url,
                content_length = response.content_length(),
                max_bytes = MAX_INDEX_BYTES,
                "plugin store catalog exceeds maximum size"
            );
            return Err(PluginStoreError::InvalidCatalog);
        }
        let bytes =
            read_limited_body(response, MAX_INDEX_BYTES, PluginStoreError::InvalidCatalog).await?;
        parse_catalog_bytes(&bytes, &catalog_url).inspect_err(|error| {
            tracing::warn!(url = %safe_url, %error, "plugin store catalog parse or validation failed");
        })
    }

    pub async fn download_package(
        &self,
        entry: &PluginStoreEntry,
    ) -> Result<PathBuf, PluginStoreError> {
        let (package_url, expected) = select_package(entry).inspect_err(|_| {
            let (platform, arch) = current_platform_and_arch();
            tracing::warn!(
                plugin_id = %entry.id,
                version = %entry.version,
                platform,
                arch,
                "plugin store entry has no package for current platform"
            );
        })?;
        let safe_url = sanitize_url_for_log(package_url);
        let response = self
            .client
            .get(package_url)
            .timeout(PACKAGE_DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(
                    plugin_id = %entry.id,
                    version = %entry.version,
                    url = %safe_url,
                    is_timeout = error.is_timeout(),
                    is_connect = error.is_connect(),
                    %error,
                    "plugin package download HTTP request failed"
                );
                PluginStoreError::Http(error)
            })?
            .error_for_status()
            .map_err(|error| {
                tracing::warn!(
                    plugin_id = %entry.id,
                    version = %entry.version,
                    url = %safe_url,
                    status = error.status().map(|s| s.as_u16()),
                    %error,
                    "plugin package download returned non-success HTTP status"
                );
                PluginStoreError::Http(error)
            })?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PACKAGE_BYTES as u64)
        {
            tracing::warn!(
                plugin_id = %entry.id,
                version = %entry.version,
                url = %safe_url,
                content_length = response.content_length(),
                max_bytes = MAX_PACKAGE_BYTES,
                "plugin package exceeds maximum allowed size"
            );
            return Err(PluginStoreError::InvalidPackage);
        }
        let expected = expected.to_ascii_lowercase();
        let temporary = self
            .config_dir
            .join(format!(".lux-plugin-{}.zip", Uuid::now_v7()));
        fs::create_dir_all(&self.config_dir)
            .await
            .map_err(PluginStoreError::Io)?;
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .await
            .map_err(PluginStoreError::Io)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut hasher = Sha256::new();
        let mut total_bytes: usize = 0;
        let mut response = response;
        let stream_result: Result<(), PluginStoreError> = async {
            while let Some(chunk) = response.chunk().await.map_err(PluginStoreError::Http)? {
                total_bytes = total_bytes.saturating_add(chunk.len());
                if total_bytes > MAX_PACKAGE_BYTES {
                    return Err(PluginStoreError::InvalidPackage);
                }
                hasher.update(&chunk);
                writer
                    .write_all(&chunk)
                    .await
                    .map_err(PluginStoreError::Io)?;
            }
            writer.flush().await.map_err(PluginStoreError::Io)?;
            writer
                .into_inner()
                .sync_all()
                .await
                .map_err(PluginStoreError::Io)?;
            Ok(())
        }
        .await;
        if let Err(error) = stream_result {
            if matches!(error, PluginStoreError::Io(_)) {
                tracing::warn!(
                    plugin_id = %entry.id,
                    version = %entry.version,
                    path = %temporary.display(),
                    %error,
                    "failed to write downloaded plugin archive to disk"
                );
            } else {
                tracing::warn!(
                    plugin_id = %entry.id,
                    version = %entry.version,
                    url = %safe_url,
                    %error,
                    "plugin package body download failed"
                );
            }
            let _ = fs::remove_file(&temporary).await;
            return Err(error);
        }
        let actual = format!("{:x}", hasher.finalize());
        if actual != expected {
            tracing::warn!(
                plugin_id = %entry.id,
                version = %entry.version,
                url = %safe_url,
                expected_sha256 = %expected,
                actual_sha256 = %actual,
                bytes = total_bytes,
                "plugin package SHA-256 checksum mismatch"
            );
            let _ = fs::remove_file(&temporary).await;
            return Err(PluginStoreError::PackageIntegrityMismatch);
        }
        Ok(temporary)
    }

    pub async fn fetch_icon(
        &self,
        icon_url: &str,
    ) -> Result<(Vec<u8>, &'static str), PluginStoreError> {
        let icon_url = validate_store_source(icon_url)?;
        let safe_url = sanitize_url_for_log(icon_url);
        let response = self
            .client
            .get(icon_url)
            .timeout(ICON_DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                tracing::warn!(
                    url = %safe_url,
                    is_timeout = error.is_timeout(),
                    is_connect = error.is_connect(),
                    %error,
                    "plugin store icon HTTP request failed"
                );
                PluginStoreError::Http(error)
            })?
            .error_for_status()
            .map_err(|error| {
                tracing::warn!(
                    url = %safe_url,
                    status = error.status().map(|s| s.as_u16()),
                    %error,
                    "plugin store icon returned non-success HTTP status"
                );
                PluginStoreError::Http(error)
            })?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PLUGIN_ICON_BYTES as u64)
        {
            return Err(PluginStoreError::InvalidPackage);
        }
        let bytes = read_limited_body(
            response,
            MAX_PLUGIN_ICON_BYTES,
            PluginStoreError::InvalidPackage,
        )
        .await?;
        let content_type =
            detect_plugin_icon_content_type(&bytes).ok_or(PluginStoreError::InvalidPackage)?;
        Ok((bytes, content_type))
    }

    pub fn default_index() -> Result<PluginStoreIndex, PluginStoreError> {
        let mut index: PluginStoreIndex = serde_json::from_str(DEFAULT_PLUGIN_INDEX_JSON)
            .map_err(|_| PluginStoreError::InvalidCatalog)?;
        let base = catalog_url(DEFAULT_PLUGIN_STORE_URL)?;
        validate_catalog(&mut index, &base)?;
        Ok(index)
    }
}

fn sanitize_url_for_log(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => raw.split(['?', '#']).next().unwrap_or(raw).to_owned(),
    }
}

fn normalize_store_sources(sources: &[String]) -> Result<Vec<String>, PluginStoreError> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for source in sources {
        let source = validate_store_source(source)?.to_owned();
        if !seen.insert(source.clone()) {
            continue;
        }
        if normalized.len() == MAX_STORE_SOURCES {
            return Err(PluginStoreError::TooManySources);
        }
        normalized.push(source);
    }
    Ok(normalized)
}

pub(crate) fn merge_catalogs(
    catalogs: impl IntoIterator<Item = PluginStoreIndex>,
) -> PluginStoreIndex {
    let mut merged = PluginStoreIndex {
        format_version: 1,
        hexgate_registry: None,
        plugins: Vec::new(),
    };
    let mut positions = HashMap::new();
    for catalog in catalogs {
        if merged.hexgate_registry.is_none() {
            merged.hexgate_registry = catalog.hexgate_registry;
        }
        for entry in catalog.plugins {
            if let Some(position) = positions.get(&entry.id).copied() {
                let current: &mut PluginStoreEntry = &mut merged.plugins[position];
                if is_newer_version(&entry.version, &current.version) {
                    *current = entry;
                }
            } else {
                positions.insert(entry.id.clone(), merged.plugins.len());
                merged.plugins.push(entry);
            }
        }
    }
    merged
}

async fn read_limited_body(
    mut response: reqwest::Response,
    maximum: usize,
    too_large: PluginStoreError,
) -> Result<Vec<u8>, PluginStoreError> {
    let initial_capacity = match response.content_length() {
        Some(len) if len > maximum as u64 => return Err(too_large),
        Some(len) => usize::try_from(len).unwrap_or(maximum).min(maximum),
        None => 0,
    };
    let mut bytes = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = response.chunk().await.map_err(PluginStoreError::Http)? {
        if bytes.len().saturating_add(chunk.len()) > maximum {
            return Err(too_large);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn select_package(entry: &PluginStoreEntry) -> Result<(&str, &str), PluginStoreError> {
    let (platform, arch) = current_platform_and_arch();
    if let Some(package) = entry
        .packages
        .iter()
        .find(|package| package.platform == platform && package.arch == arch)
    {
        return Ok((&package.package_url, &package.sha256));
    }
    if let Some(package) = entry
        .packages
        .iter()
        .find(|package| package.platform == "*" && package.arch == "*")
    {
        return Ok((&package.package_url, &package.sha256));
    }
    if entry.packages.is_empty() && !entry.package_url.is_empty() && !entry.sha256.is_empty() {
        return Ok((&entry.package_url, &entry.sha256));
    }
    Err(PluginStoreError::UnsupportedPlatform)
}

pub(crate) fn is_newer_version(candidate: &str, installed: &str) -> bool {
    let Some(candidate) = ParsedVersion::parse(candidate) else {
        return false;
    };
    let Some(installed) = ParsedVersion::parse(installed) else {
        return false;
    };
    candidate > installed
}

#[derive(Debug, Eq, PartialEq)]
struct ParsedVersion {
    core: [u64; 3],
    prerelease: Option<Vec<VersionIdentifier>>,
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.core.cmp(&other.core) {
            Ordering::Equal => match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(left), Some(right)) => left.cmp(right),
            },
            ordering => ordering,
        }
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Eq, PartialEq)]
enum VersionIdentifier {
    Numeric(u64),
    Text(String),
}

impl Ord for VersionIdentifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(left), Self::Numeric(right)) => left.cmp(right),
            (Self::Numeric(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Text(left), Self::Text(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for VersionIdentifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl ParsedVersion {
    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() || value.starts_with('v') {
            return None;
        }
        let value = value.split_once('+').map_or(value, |(value, _)| value);
        let (core, prerelease) = value
            .split_once('-')
            .map_or((value, None), |(core, prerelease)| (core, Some(prerelease)));
        let mut core_parts = core.split('.');
        let core = [
            parse_version_number(core_parts.next()?)?,
            parse_version_number(core_parts.next()?)?,
            parse_version_number(core_parts.next()?)?,
        ];
        if core_parts.next().is_some() {
            return None;
        }
        let prerelease = match prerelease {
            Some(value) => Some(
                value
                    .split('.')
                    .map(|identifier| {
                        if identifier.is_empty() {
                            return None;
                        }
                        if identifier
                            .chars()
                            .all(|character| character.is_ascii_digit())
                        {
                            if identifier.len() > 1 && identifier.starts_with('0') {
                                return None;
                            }
                            return identifier.parse().ok().map(VersionIdentifier::Numeric);
                        }
                        identifier
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric() || character == '-')
                            .then(|| VersionIdentifier::Text(identifier.to_owned()))
                    })
                    .collect::<Option<Vec<_>>>()?,
            ),
            None => None,
        };
        Some(Self { core, prerelease })
    }
}

fn parse_version_number(value: &str) -> Option<u64> {
    if value.is_empty() || (value.len() > 1 && value.starts_with('0')) {
        return None;
    }
    value.parse().ok()
}

fn current_platform_and_arch() -> (&'static str, &'static str) {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        _ => std::env::consts::OS,
    };
    let arch = match (platform, std::env::consts::ARCH) {
        ("darwin", "aarch64") => "arm64",
        (_, "aarch64") => "aarch64",
        (_, "x86_64") => "x86_64",
        (_, value) => value,
    };
    (platform, arch)
}

pub fn validate_store_source(source: &str) -> Result<&str, PluginStoreError> {
    let source = source.trim();
    if source.is_empty()
        || source.len() > MAX_STORE_URL_LENGTH
        || source.chars().any(char::is_control)
    {
        return Err(PluginStoreError::InvalidSource);
    }
    let url = Url::parse(source).map_err(|_| PluginStoreError::InvalidSource)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(PluginStoreError::InvalidSource);
    }
    Ok(source)
}

pub fn catalog_url(source: &str) -> Result<Url, PluginStoreError> {
    let source = validate_store_source(source)?;
    let url = Url::parse(source).map_err(|_| PluginStoreError::InvalidSource)?;
    let segments = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if url.host_str() == Some("github.com") && segments.len() == 2 {
        return Url::parse(&format!(
            "https://raw.githubusercontent.com/{}/{}/main/index.json",
            segments[0], segments[1]
        ))
        .map_err(|_| PluginStoreError::InvalidSource);
    }
    Ok(url)
}

#[derive(Deserialize)]
struct HexgateRegistryDocument {
    schema: String,
    #[serde(default)]
    plugins: Vec<HexgateRegistryEntry>,
}

#[derive(Deserialize)]
struct HexgateRegistryEntry {
    id: String,
    #[serde(default, rename = "unifiedId", alias = "unified_id")]
    unified_id: Option<String>,
    #[serde(default)]
    category: String,
    #[serde(default, rename = "displayName", alias = "display_name")]
    display_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "latestVersion", alias = "latest_version")]
    latest_version: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "iconUrl", alias = "icon_url", alias = "icon")]
    icon_url: Option<String>,
    #[serde(default, rename = "manifestUrl", alias = "manifest_url")]
    manifest_url: Option<String>,
    #[serde(default, rename = "compatibleEditions", alias = "compatible_editions")]
    compatible_editions: Vec<String>,
}

fn parse_catalog_bytes(
    bytes: &[u8],
    catalog_url: &Url,
) -> Result<PluginStoreIndex, PluginStoreError> {
    if let Ok(mut index) = serde_json::from_slice::<PluginStoreIndex>(bytes) {
        validate_catalog(&mut index, catalog_url)?;
        return Ok(index);
    }
    if let Ok(registry) = serde_json::from_slice::<HexgateRegistryDocument>(bytes)
        && registry
            .schema
            .trim()
            .eq_ignore_ascii_case("hexgate.registry.v1")
    {
        let mut index = convert_hexgate_registry_document(registry, catalog_url);
        validate_catalog(&mut index, catalog_url)?;
        return Ok(index);
    }
    Err(PluginStoreError::InvalidCatalog)
}

fn convert_hexgate_registry_document(
    registry: HexgateRegistryDocument,
    catalog_url: &Url,
) -> PluginStoreIndex {
    let plugins = registry
        .plugins
        .into_iter()
        .map(|entry| {
            let short_id = entry.id.trim().to_owned();
            let unified_id = entry
                .unified_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if short_id
                        .get(..12)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("org.hexgate."))
                    {
                        short_id.clone()
                    } else if !short_id.is_empty() {
                        format!("org.hexgate.{short_id}")
                    } else {
                        String::new()
                    }
                });
            let (category, plugin_type) = match entry.category.trim().to_ascii_lowercase().as_str()
            {
                "storage" => (PLUGIN_CATEGORY_STORAGE, PLUGIN_TYPE_VFS_STORAGE),
                "source" => (PLUGIN_CATEGORY_SOURCE, PLUGIN_TYPE_VFS_SOURCE),
                "downloader" => (PLUGIN_CATEGORY_DOWNLOADER, PLUGIN_TYPE_VFS_DOWNLOADER),
                _ => (PLUGIN_CATEGORY_STORAGE, PLUGIN_TYPE_VFS_STORAGE),
            };
            let display_name = entry
                .display_name
                .as_deref()
                .or(entry.name.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| short_id.clone());
            let version = entry
                .latest_version
                .as_deref()
                .or(entry.version.as_deref())
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let mut aliases = Vec::new();
            if !short_id.is_empty() && !short_id.eq_ignore_ascii_case(&unified_id) {
                aliases.push(short_id);
            }
            let compatible_editions = if entry.compatible_editions.is_empty() {
                vec!["lux-hexgate".to_owned()]
            } else {
                entry.compatible_editions
            };
            PluginStoreEntry {
                id: unified_id,
                name: display_name,
                description: entry.description,
                icon_url: entry.icon_url,
                category: category.to_owned(),
                plugin_type: plugin_type.to_owned(),
                version,
                runtime: "process".to_owned(),
                transport: "uds-http".to_owned(),
                manifest_url: entry.manifest_url,
                provider_key: None,
                aliases,
                compatible_editions,
                capabilities: Vec::new(),
                packages: Vec::new(),
                package_url: String::new(),
                sha256: String::new(),
            }
        })
        .collect();
    PluginStoreIndex {
        format_version: 1,
        hexgate_registry: Some(catalog_url.to_string()),
        plugins,
    }
}

fn validate_catalog(
    index: &mut PluginStoreIndex,
    catalog_url: &Url,
) -> Result<(), PluginStoreError> {
    if !matches!(index.format_version, 1 | PLUGIN_FORMAT_VERSION_V2)
        || index.plugins.len() > MAX_PLUGIN_COUNT
    {
        return Err(PluginStoreError::InvalidCatalog);
    }
    if let Some(raw_registry) = index.hexgate_registry.as_deref() {
        let trimmed = raw_registry.trim();
        if trimmed.is_empty() {
            index.hexgate_registry = None;
        } else {
            let registry_url = catalog_url
                .join(trimmed)
                .map_err(|_| PluginStoreError::InvalidCatalog)?;
            if registry_url.scheme() != "https"
                || registry_url.host_str().is_none()
                || !registry_url.username().is_empty()
                || registry_url.password().is_some()
                || registry_url.fragment().is_some()
            {
                return Err(PluginStoreError::InvalidCatalog);
            }
            index.hexgate_registry = Some(registry_url.to_string());
        }
    }
    let mut ids = std::collections::HashSet::new();
    for entry in &mut index.plugins {
        if entry.id.is_empty()
            || entry.id.len() > 128
            || entry.id.chars().any(|character| {
                !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
            })
            || !ids.insert(entry.id.clone())
            || entry.version.is_empty()
            || entry.version.len() > 128
            || entry.version.contains('/')
        {
            return Err(PluginStoreError::InvalidCatalog);
        }
        if entry.aliases.len() > 16
            || entry.aliases.iter().any(|alias| {
                alias.is_empty()
                    || alias.len() > 64
                    || alias.chars().any(|character| {
                        !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
                    })
            })
        {
            return Err(PluginStoreError::InvalidCatalog);
        }
        if let Some(raw_icon) = entry.icon_url.as_deref() {
            let trimmed = raw_icon.trim();
            if trimmed.is_empty() {
                entry.icon_url = None;
            } else {
                let icon_url = catalog_url
                    .join(trimmed)
                    .map_err(|_| PluginStoreError::InvalidCatalog)?;
                if icon_url.scheme() != "https"
                    || icon_url.host_str().is_none()
                    || !icon_url.username().is_empty()
                    || icon_url.password().is_some()
                    || icon_url.fragment().is_some()
                    || icon_url.as_str().len() > MAX_STORE_URL_LENGTH
                {
                    return Err(PluginStoreError::InvalidCatalog);
                }
                entry.icon_url = Some(icon_url.to_string());
            }
        }
        if let Some(raw_manifest) = entry.manifest_url.as_deref() {
            let trimmed = raw_manifest.trim();
            if trimmed.is_empty() {
                entry.manifest_url = None;
            } else {
                let manifest_url = catalog_url
                    .join(trimmed)
                    .map_err(|_| PluginStoreError::InvalidCatalog)?;
                if manifest_url.scheme() != "https"
                    || manifest_url.host_str().is_none()
                    || !manifest_url.username().is_empty()
                    || manifest_url.password().is_some()
                    || manifest_url.fragment().is_some()
                    || manifest_url.as_str().len() > MAX_STORE_URL_LENGTH
                {
                    return Err(PluginStoreError::InvalidCatalog);
                }
                entry.manifest_url = Some(manifest_url.to_string());
            }
        }
        let mut seen_editions = HashSet::new();
        if entry.compatible_editions.len() > 8
            || entry.compatible_editions.iter().any(|edition| {
                edition.is_empty()
                    || edition.len() > 32
                    || edition.chars().any(|character| {
                        !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
                    })
                    || !seen_editions.insert(edition.as_str())
            })
        {
            return Err(PluginStoreError::InvalidCatalog);
        }
        if entry.packages.is_empty() {
            if entry.package_url.is_empty() {
                if !(entry.is_hexgate_vfs() && entry.manifest_url.is_some()) {
                    return Err(PluginStoreError::InvalidCatalog);
                }
            } else {
                if entry.sha256.len() != 64
                    || !entry
                        .sha256
                        .chars()
                        .all(|character| character.is_ascii_hexdigit())
                {
                    return Err(PluginStoreError::InvalidCatalog);
                }
                entry.packages.push(PluginStorePackage {
                    platform: "*".to_owned(),
                    arch: "*".to_owned(),
                    package_url: entry.package_url.clone(),
                    sha256: entry.sha256.clone(),
                });
            }
        }
        let mut package_targets = std::collections::HashSet::new();
        for package in &mut entry.packages {
            if package.platform.is_empty()
                || package.platform.len() > 32
                || package.platform.chars().any(|character| {
                    !(character.is_ascii_alphanumeric() || matches!(character, '*' | '-' | '_'))
                })
                || package.arch.is_empty()
                || package.arch.len() > 32
                || package.arch.chars().any(|character| {
                    !(character.is_ascii_alphanumeric() || matches!(character, '*' | '-' | '_'))
                })
                || !package_targets.insert((package.platform.clone(), package.arch.clone()))
                || package.sha256.len() != 64
                || !package
                    .sha256
                    .chars()
                    .all(|character| character.is_ascii_hexdigit())
            {
                return Err(PluginStoreError::InvalidCatalog);
            }
            let package_url = catalog_url
                .join(&package.package_url)
                .map_err(|_| PluginStoreError::InvalidCatalog)?;
            if package_url.scheme() != "https"
                || package_url.host_str().is_none()
                || !package_url.username().is_empty()
                || package_url.password().is_some()
                || package_url.fragment().is_some()
            {
                return Err(PluginStoreError::InvalidCatalog);
            }
            package.package_url = package_url.to_string();
        }
        if let Some(first_package) = entry.packages.first() {
            if entry.package_url.is_empty() {
                entry.package_url = first_package.package_url.clone();
                entry.sha256 = first_package.sha256.clone();
            } else {
                entry.package_url = first_package.package_url.clone();
            }
        }
    }
    Ok(())
}

const DEFAULT_PLUGIN_INDEX_JSON: &str = r#"
{
  "formatVersion": 1,
  "hexgateRegistry": "hexgate/registry.json",
  "plugins": [
    {"id":"org.lux.tmdb","name":"TMDb 元数据插件","description":"从 TMDb 提供 Emby 风格电影、剧集和图片元数据。","category":"SCRAPER","version":"0.1.14","runtime":"process","providerKey":"tmdb","aliases":["tmdb"],"compatibleEditions":["lux","lux-hexgate"],"capabilities":["metadata.search","metadata.get","metadata.bundle","metadata.images","metadata.credits","metadata.externalIds","metadata.trailers"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/org.lux.tmdb/org.lux.tmdb-0.1.14-linux-aarch64.zip","sha256":"7a73456f22c5a586c3735138390a7dc962c30c1b72f9b04210afac79c72c732e"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/org.lux.tmdb/org.lux.tmdb-0.1.14-linux-x86_64.zip","sha256":"549363f591cf4618a9b79a3c9d3e4a3c31ae9abfe3a83b462fc50df424458443"}]},
    {"id":"org.lux.douban","name":"豆瓣元数据插件","description":"从豆瓣提供电影、剧集、图片、人物和预告片元数据。公开搜索无需配置；详情接口可配置豆瓣客户端凭据。","category":"SCRAPER","version":"0.1.4","runtime":"process","providerKey":"douban","aliases":["douban"],"compatibleEditions":["lux","lux-hexgate"],"capabilities":["metadata.search","metadata.get","metadata.bundle","metadata.images","metadata.credits","metadata.externalIds","metadata.trailers"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/org.lux.douban/org.lux.douban-0.1.4-linux-aarch64.zip","sha256":"315338dda5aff1976a89df028a1885f90240950987c3f923dc30273e7bcbcedf"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/org.lux.douban/org.lux.douban-0.1.4-linux-x86_64.zip","sha256":"7ee8143b12d6c5f78c1307906cb187f63c27e7dd5b332271cd0ab31a177fe467"}]},
    {"id":"org.lux.strm-media-info","name":"strm媒体信息提取","description":"使用 ffprobe 提取媒体信息，并使用 ffmpeg 生成同时作为海报和缩略图的 STRM 截图。","category":"MEDIA","version":"0.2.0","runtime":"process","compatibleEditions":["lux"],"capabilities":["media.probe"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.strm-media-info-0.2.0-linux-aarch64.zip","sha256":"22977b5f23ab94c22c4e5be83888099f03079570e6b4953e5aea238735fabf82"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.strm-media-info-0.2.0-linux-x86_64.zip","sha256":"65411be32c8566a511d21a02ebd54e326f79f1225750d496fcae85c1302bc50c"}]},
    {"id":"org.lux.ip-hiofd","name":"IP归属地查询增强","description":"通过 Hiofd 查询公网 IP 的归属地信息。","category":"NETWORK","version":"0.1.0","runtime":"process","compatibleEditions":["lux","lux-hexgate"],"capabilities":["ip.location"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.ip-hiofd-0.1.0-linux-aarch64.zip","sha256":"f2e93e49e9b3507cd400720fe0a6480e16e146a1fd15abf945ba861a53255db9"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.ip-hiofd-0.1.0-linux-x86_64.zip","sha256":"d734697e3fafa490a1ade0698f2d1ca74d93d894d3ac23d3098564046bfdaab6"}]},
    {"id":"org.lux.qoo-ip138","name":"ip138 IP归属地查询","description":"通过 ipshudi.com 查询公网 IP 的归属地信息。","category":"NETWORK","version":"0.1.0","runtime":"process","compatibleEditions":["lux","lux-hexgate"],"capabilities":["ip.location"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.qoo-ip138-0.1.0-linux-aarch64.zip","sha256":"8b7879c4d6e82b823f476f8672b878b3aa127ab76c164492317a23a243632bd7"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.qoo-ip138-0.1.0-linux-x86_64.zip","sha256":"9423cfd53247ba55b6ec64fdbc0d9066ae73599c0fd35df8bf609446ca4a971f"}]},
    {"id":"org.lux.intro-outro-detector","name":"片头片尾检测","description":"使用带位误差容忍、对齐和跨分集共识的有界 Chromaprint 指纹识别共同片头和片尾。","category":"MEDIA","version":"0.2.0","runtime":"process","compatibleEditions":["lux"],"capabilities":["chapters.detect"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.intro-outro-detector-0.2.0-linux-aarch64.zip","sha256":"f158f0b933ce16e8f90d955d3cf98703333397b93dfb588154d1b5ec53539a9d"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-3/org.lux.intro-outro-detector-0.2.0-linux-x86_64.zip","sha256":"d7889aebe26835d95de420a5ed2108642a21cfee58a3c293ea92b3b08247207e"}]},
    {"id":"org.lux.theintrodb-chapter-source","name":"TheIntroDB 片头片尾章节源","description":"从 TheIntroDB 查询已标注的片头和片尾，并保存为 Lux 特殊章节；不读取视频、不运行 ffmpeg。","category":"MEDIA","version":"0.1.0","runtime":"process","compatibleEditions":["lux","lux-hexgate"],"capabilities":["chapters.lookup"],"packages":[{"platform":"linux","arch":"aarch64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-4/org.lux.theintrodb-chapter-source-0.1.0-linux-aarch64.zip","sha256":"3bda092043eac413df3796c6f8b874a373bbbe5bb91eb4b427a092b6b3ae1b77"},{"platform":"linux","arch":"x86_64","url":"https://github.com/Qoo-330ml/Lux-plugins/releases/download/build-4/org.lux.theintrodb-chapter-source-0.1.0-linux-x86_64.zip","sha256":"3d78ac2238f690ee928e2f534daba350d47266a5c7121de247777271e4696e4a"}]}
  ]
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn store_entry(id: &str, version: &str) -> PluginStoreEntry {
        PluginStoreEntry {
            id: id.to_owned(),
            name: format!("Plugin {id}"),
            description: String::new(),
            icon_url: None,
            category: "UTILITY".to_owned(),
            plugin_type: String::new(),
            version: version.to_owned(),
            runtime: "process".to_owned(),
            transport: String::new(),
            manifest_url: None,
            provider_key: None,
            aliases: Vec::new(),
            compatible_editions: Vec::new(),
            capabilities: Vec::new(),
            packages: Vec::new(),
            package_url: String::new(),
            sha256: String::new(),
        }
    }

    #[test]
    fn accepts_github_repository_sources_and_resolves_index() {
        let source = validate_store_source(DEFAULT_PLUGIN_STORE_URL).expect("valid source");
        assert_eq!(source, DEFAULT_PLUGIN_STORE_URL);
        assert_eq!(
            catalog_url(source).expect("catalog URL").as_str(),
            "https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/index.json"
        );
    }

    #[test]
    fn rejects_unsafe_store_sources() {
        for source in [
            "http://example.com/index.json",
            "https://user:password@example.com/index.json",
            "https://example.com/index.json#fragment",
            "https://example.com/index.json\nX-Injected: true",
        ] {
            assert!(validate_store_source(source).is_err(), "{source}");
        }
    }

    #[test]
    fn validates_catalog_entries_and_resolves_relative_packages() {
        let mut index = PluginStoreIndex {
            format_version: 1,
            hexgate_registry: Some("hexgate/registry.json".to_owned()),
            plugins: vec![PluginStoreEntry {
                id: "org.lux.example".to_owned(),
                name: "Example".to_owned(),
                description: String::new(),
                category: "UTILITY".to_owned(),
                plugin_type: String::new(),
                version: "1.0.0".to_owned(),
                runtime: "process".to_owned(),
                transport: "uds-http".to_owned(),
                manifest_url: None,
                icon_url: None,
                provider_key: None,
                aliases: Vec::new(),
                compatible_editions: vec!["lux".to_owned()],
                capabilities: Vec::new(),
                packages: Vec::new(),
                package_url: "packages/example.zip".to_owned(),
                sha256: "a".repeat(64),
            }],
        };
        validate_catalog(
            &mut index,
            &Url::parse("https://example.com/store/index.json").expect("base URL"),
        )
        .expect("valid catalog");
        assert_eq!(
            index.hexgate_registry.as_deref(),
            Some("https://example.com/store/hexgate/registry.json")
        );
        assert!(index.plugins[0].supports_edition("lux"));
        assert!(!index.plugins[0].supports_edition("lux-hexgate"));
        assert_eq!(
            index.plugins[0].package_url,
            "https://example.com/store/packages/example.zip"
        );
        assert_eq!(index.plugins[0].packages[0].platform, "*");
    }

    #[test]
    fn embedded_default_catalog_matches_the_published_store_shape() {
        let index = PluginStore::default_index().expect("embedded catalog should be valid");
        assert_eq!(index.format_version, 1);
        assert_eq!(index.plugins.len(), 7);
        assert_eq!(index.plugins[0].id, "org.lux.tmdb");
        assert_eq!(index.plugins[0].version, "0.1.14");
        assert!(
            index.plugins[0]
                .capabilities
                .iter()
                .any(|capability| capability == "metadata.bundle")
        );
        assert_eq!(index.plugins[0].packages.len(), 2);
        assert_eq!(
            index.plugins[0].packages[0].sha256,
            "7a73456f22c5a586c3735138390a7dc962c30c1b72f9b04210afac79c72c732e"
        );
        assert_eq!(
            index.plugins[0].packages[1].sha256,
            "549363f591cf4618a9b79a3c9d3e4a3c31ae9abfe3a83b462fc50df424458443"
        );
        let douban = index
            .plugins
            .iter()
            .find(|plugin| plugin.id == "org.lux.douban")
            .expect("embedded catalog should include Douban");
        assert_eq!(douban.version, "0.1.4");
        assert_eq!(douban.provider_key.as_deref(), Some("douban"));
        assert_eq!(douban.aliases, vec!["douban"]);
        assert_eq!(
            douban.packages[0].sha256,
            "315338dda5aff1976a89df028a1885f90240950987c3f923dc30273e7bcbcedf"
        );
        assert_eq!(
            douban.packages[1].sha256,
            "7ee8143b12d6c5f78c1307906cb187f63c27e7dd5b332271cd0ab31a177fe467"
        );
        assert!(
            douban
                .capabilities
                .iter()
                .any(|capability| capability == "metadata.bundle")
        );
    }

    #[test]
    fn compares_plugin_versions_without_treating_downgrades_as_updates() {
        assert!(is_newer_version("1.1.0", "1.0.9"));
        assert!(is_newer_version("2.0.0", "1.99.99"));
        assert!(is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.1.0"));
        assert!(!is_newer_version("not-semver", "1.0.0"));
    }

    #[test]
    fn selects_the_package_for_the_running_platform_and_architecture() {
        let (platform, arch) = current_platform_and_arch();
        let non_matching_platform = if platform == "linux" {
            "darwin"
        } else {
            "linux"
        };
        let non_matching_arch = if arch == "x86_64" {
            "aarch64"
        } else {
            "x86_64"
        };
        let entry = PluginStoreEntry {
            id: "org.lux.example".to_owned(),
            name: "Example".to_owned(),
            description: String::new(),
            icon_url: None,
            category: "UTILITY".to_owned(),
            plugin_type: String::new(),
            version: "1.0.0".to_owned(),
            runtime: "process".to_owned(),
            transport: String::new(),
            manifest_url: None,
            provider_key: None,
            aliases: Vec::new(),
            compatible_editions: Vec::new(),
            capabilities: Vec::new(),
            packages: vec![
                PluginStorePackage {
                    platform: non_matching_platform.to_owned(),
                    arch: non_matching_arch.to_owned(),
                    package_url: "https://example.com/other.zip".to_owned(),
                    sha256: "a".repeat(64),
                },
                PluginStorePackage {
                    platform: platform.to_owned(),
                    arch: arch.to_owned(),
                    package_url: "https://example.com/current.zip".to_owned(),
                    sha256: "b".repeat(64),
                },
            ],
            package_url: String::new(),
            sha256: String::new(),
        };
        assert_eq!(
            select_package(&entry).expect("matching package").0,
            "https://example.com/current.zip"
        );
    }

    #[tokio::test]
    async fn persists_and_deduplicates_multiple_store_sources() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = PluginStore::new(directory.path().to_owned(), None).expect("store client");
        assert_eq!(store.sources().await, vec![DEFAULT_PLUGIN_STORE_URL]);
        store
            .save_sources(&[
                "https://example.com/lux/index.json".to_owned(),
                "https://plugins.example.com/index.json".to_owned(),
                "https://example.com/lux/index.json".to_owned(),
            ])
            .await
            .expect("save store sources");
        assert_eq!(
            store.sources().await,
            vec![
                "https://example.com/lux/index.json",
                "https://plugins.example.com/index.json",
            ]
        );
    }

    #[tokio::test]
    async fn reads_the_legacy_single_source_file() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(
            directory.path().join(PLUGIN_STORE_URL_FILE),
            "https://example.com/legacy/index.json\n",
        )
        .await
        .expect("write legacy source");
        let store = PluginStore::new(directory.path().to_owned(), None).expect("store client");
        assert_eq!(
            store.sources().await,
            vec!["https://example.com/legacy/index.json"]
        );
    }

    #[tokio::test]
    async fn rejects_more_than_the_bounded_number_of_store_sources() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = PluginStore::new(directory.path().to_owned(), None).expect("store client");
        let sources = (0..=MAX_STORE_SOURCES)
            .map(|index| format!("https://example.com/{index}/index.json"))
            .collect::<Vec<_>>();
        assert!(matches!(
            store.save_sources(&sources).await,
            Err(PluginStoreError::TooManySources)
        ));
    }

    #[test]
    fn merges_store_catalogs_and_keeps_the_newest_entry_for_each_id() {
        let merged = merge_catalogs([
            PluginStoreIndex {
                format_version: 1,
                hexgate_registry: Some("https://example.com/hexgate/registry.json".to_owned()),
                plugins: vec![
                    store_entry("org.lux.alpha", "1.0.0"),
                    store_entry("org.lux.shared", "1.0.0"),
                ],
            },
            PluginStoreIndex {
                format_version: 1,
                hexgate_registry: None,
                plugins: vec![
                    store_entry("org.lux.beta", "2.0.0"),
                    store_entry("org.lux.shared", "1.1.0"),
                ],
            },
        ]);
        assert_eq!(
            merged.hexgate_registry.as_deref(),
            Some("https://example.com/hexgate/registry.json")
        );
        assert_eq!(
            merged
                .plugins
                .iter()
                .map(|entry| (entry.id.as_str(), entry.version.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("org.lux.alpha", "1.0.0"),
                ("org.lux.shared", "1.1.0"),
                ("org.lux.beta", "2.0.0"),
            ]
        );
    }

    #[test]
    fn detects_hexgate_vfs_entries_case_insensitively() {
        let mut hdhive_lower_cat = store_entry("hdhive", "0.4.3");
        hdhive_lower_cat.category = "source".to_owned();
        assert!(hdhive_lower_cat.is_hexgate_vfs());

        let mut hdhive_upper_id = store_entry("ORG.HEXGATE.HDHIVE", "0.4.3");
        hdhive_upper_id.category = "UTILITY".to_owned();
        assert!(hdhive_upper_id.is_hexgate_vfs());

        let mut vfs_type = store_entry("custom.plugin", "1.0.0");
        vfs_type.plugin_type = "VFS_SOURCE".to_owned();
        assert!(vfs_type.is_hexgate_vfs());

        let regular = store_entry("org.lux.tmdb", "0.1.15");
        assert!(!regular.is_hexgate_vfs());
    }

    #[test]
    fn sanitizes_logged_store_urls_by_stripping_query_and_credentials() {
        assert_eq!(
            sanitize_url_for_log("https://user:secret@example.com/a/b.zip?token=abc#frag"),
            "https://example.com/a/b.zip"
        );
    }

    #[test]
    fn resolves_and_validates_store_entry_icon_urls() {
        let base =
            Url::parse("https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/index.json")
                .expect("base url");
        let mut index: PluginStoreIndex = serde_json::from_value(serde_json::json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.lux.tmdb",
                    "name": "TMDb",
                    "category": "SCRAPER",
                    "version": "0.1.14",
                    "icon": "icons/tmdb.svg",
                    "package": "packages/tmdb.zip",
                    "sha256": "a".repeat(64)
                },
                {
                    "id": "org.lux.douban",
                    "name": "Douban",
                    "category": "SCRAPER",
                    "version": "0.1.4",
                    "iconUrl": "https://cdn.example.com/icons/douban.png",
                    "package": "packages/douban.zip",
                    "sha256": "b".repeat(64)
                }
            ]
        }))
        .expect("parse store index");
        validate_catalog(&mut index, &base).expect("valid icon urls");
        assert_eq!(
            index.plugins[0].icon_url.as_deref(),
            Some("https://raw.githubusercontent.com/Qoo-330ml/Lux-plugins/main/icons/tmdb.svg")
        );
        assert_eq!(
            index.plugins[1].icon_url.as_deref(),
            Some("https://cdn.example.com/icons/douban.png")
        );

        let mut bad_index: PluginStoreIndex = serde_json::from_value(serde_json::json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.lux.bad",
                    "name": "Bad",
                    "category": "UTILITY",
                    "version": "0.1.0",
                    "iconUrl": "http://insecure.example.com/icon.png",
                    "package": "packages/bad.zip",
                    "sha256": "c".repeat(64)
                }
            ]
        }))
        .expect("parse bad store index");
        assert!(matches!(
            validate_catalog(&mut bad_index, &base),
            Err(PluginStoreError::InvalidCatalog)
        ));
    }

    #[test]
    fn validates_hexgate_vfs_manifest_url_and_allows_manifest_only_entries() {
        let base =
            Url::parse("https://raw.githubusercontent.com/dysobo/lux-plugins/main/index.json")
                .expect("base url");
        let payload = serde_json::json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.hexgate.hdhaven",
                    "name": "栖影 HDHaven",
                    "type": "vfs_source",
                    "category": "SOURCE",
                    "version": "0.3.4",
                    "aliases": ["hdhaven"],
                    "compatibleEditions": ["lux-hexgate"],
                    "manifestUrl": "hexgate/hdhaven/manifest.json"
                }
            ]
        });
        let index = parse_catalog_bytes(payload.to_string().as_bytes(), &base)
            .expect("manifest-only VFS entry should validate");
        assert_eq!(index.plugins.len(), 1);
        assert!(index.plugins[0].is_hexgate_vfs());
        assert_eq!(
            index.plugins[0].manifest_url.as_deref(),
            Some(
                "https://raw.githubusercontent.com/dysobo/lux-plugins/main/hexgate/hdhaven/manifest.json"
            )
        );
        assert!(index.plugins[0].packages.is_empty());

        let bad_manifest = serde_json::json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.hexgate.hdhaven",
                    "name": "栖影 HDHaven",
                    "type": "vfs_source",
                    "category": "SOURCE",
                    "version": "0.3.4",
                    "manifestUrl": "http://insecure.example.com/manifest.json"
                }
            ]
        });
        assert!(matches!(
            parse_catalog_bytes(bad_manifest.to_string().as_bytes(), &base),
            Err(PluginStoreError::InvalidCatalog)
        ));

        let non_vfs_without_packages = serde_json::json!({
            "formatVersion": 1,
            "plugins": [
                {
                    "id": "org.lux.example",
                    "name": "Example",
                    "category": "UTILITY",
                    "version": "1.0.0",
                    "manifestUrl": "https://example.com/manifest.json"
                }
            ]
        });
        assert!(matches!(
            parse_catalog_bytes(non_vfs_without_packages.to_string().as_bytes(), &base),
            Err(PluginStoreError::InvalidCatalog)
        ));
    }

    #[test]
    fn parses_standalone_hexgate_registry_v1_catalogs() {
        let base = Url::parse(
            "https://raw.githubusercontent.com/dysobo/lux-plugins/main/hexgate/registry.json",
        )
        .expect("base url");
        let payload = serde_json::json!({
            "schema": "hexgate.registry.v1",
            "name": "Dysobo Hexgate Registry",
            "plugins": [
                {
                    "id": "hdhaven",
                    "unified_id": "org.hexgate.hdhaven",
                    "category": "source",
                    "display_name": "栖影 HDHaven",
                    "latest_version": "0.3.4",
                    "version": "0.3.4",
                    "description": "HDHaven 资源源",
                    "manifest_url": "hdhaven/manifest.json"
                },
                {
                    "id": "hdhive",
                    "category": "source",
                    "name": "影巢 HDHive",
                    "version": "0.4.3",
                    "description": "HDHive 资源源",
                    "manifestUrl": "https://raw.githubusercontent.com/dysobo/lux-plugins/main/hexgate/hdhive/manifest.json"
                }
            ]
        });
        let index = parse_catalog_bytes(payload.to_string().as_bytes(), &base)
            .expect("hexgate.registry.v1 should parse");
        assert_eq!(index.plugins.len(), 2);
        assert_eq!(index.plugins[0].id, "org.hexgate.hdhaven");
        assert_eq!(index.plugins[0].aliases, vec!["hdhaven"]);
        assert_eq!(index.plugins[0].category, "SOURCE");
        assert_eq!(index.plugins[0].plugin_type, "vfs_source");
        assert_eq!(index.plugins[0].version, "0.3.4");
        assert_eq!(
            index.plugins[0].manifest_url.as_deref(),
            Some(
                "https://raw.githubusercontent.com/dysobo/lux-plugins/main/hexgate/hdhaven/manifest.json"
            )
        );
        assert_eq!(index.plugins[1].id, "org.hexgate.hdhive");
        assert_eq!(index.plugins[1].aliases, vec!["hdhive"]);
        assert_eq!(index.plugins[1].compatible_editions, vec!["lux-hexgate"]);
        assert!(index.plugins.iter().all(PluginStoreEntry::is_hexgate_vfs));
    }
}
