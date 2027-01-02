use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex as StdMutex, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    application::transcoding::{TranscodingSettings, write_transcoding_settings},
    application::{
        admin_dashboard::DEFAULT_SERVER_NAME,
        home::HomeService,
        metadata_writeback::{
            METADATA_WRITE_TARGET_KEYS, MetadataWriteTarget, resolve_metadata_write_target,
        },
        network_diagnostics::{NetworkDiagnostics, test_network},
        plugins::{PluginService, PluginServiceError},
    },
    network::{
        normalize_proxy_url, proxy_url_from_env, proxy_url_has_credentials, redact_proxy_url,
    },
    storage::Database,
};
use tokio::fs;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum RegistrationModeError {
    InvalidMode,
    Conflict,
    Unavailable,
}

pub(crate) async fn read_registration_mode(
    database: &Database,
) -> Result<crate::storage::StoredRegistrationMode, RegistrationModeError> {
    database
        .registration_mode()
        .await
        .map_err(|_| RegistrationModeError::Unavailable)
}

pub(crate) async fn update_registration_mode(
    database: &Database,
    mode: &str,
    expected_version: i64,
) -> Result<crate::storage::StoredRegistrationMode, RegistrationModeError> {
    use crate::storage::RegistrationMode;
    let mode = match mode {
        "INVITATION_ONLY" => RegistrationMode::InvitationOnly,
        "PUBLIC_EMAIL" => RegistrationMode::PublicEmail,
        _ => return Err(RegistrationModeError::InvalidMode),
    };
    if expected_version < 0 {
        return Err(RegistrationModeError::InvalidMode);
    }
    let current = read_registration_mode(database).await?;
    if current.version != expected_version {
        return Err(RegistrationModeError::Conflict);
    }
    if !database
        .compare_and_set_registration_mode(&current, mode)
        .await
        .map_err(|_| RegistrationModeError::Unavailable)?
    {
        return Err(RegistrationModeError::Conflict);
    }
    read_registration_mode(database).await
}

pub const NETWORK_PROXY_URL_FILE: &str = "network_proxy_url";
/// Plugins listed here are started without the configured outbound proxy: the supervisor does not
/// inject `LUX_PROXY_URL` and removes the proxy variables the child would otherwise inherit.
///
/// Some upstream APIs reject a proxy exit address while accepting the host's own address, and a
/// proxy rule cannot fix that from inside Lux. One plugin id per line (a comma-separated single
/// line also works).
pub const PLUGIN_PROXY_BYPASS_FILE: &str = "plugin_proxy_bypass";
/// Environment fallback for [`PLUGIN_PROXY_BYPASS_FILE`], used by container deployments that do not
/// want to mount another file.
pub const PLUGIN_PROXY_BYPASS_ENV: &str = "LUX_PLUGIN_PROXY_BYPASS";
const MAX_TRUSTED_PROXY_CIDRS: usize = 100;
pub(crate) const DEFAULT_TRUST_PRIVATE_PROXIES: bool = true;
pub(crate) const PRIVATE_PROXY_CIDRS: [&str; 6] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fc00::/7",
];
pub const DEFAULT_LOGIN_BACKGROUND_SOURCE: &str = "STATIC";
pub const RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE: &str = "RECENTLY_ADDED";
pub const LOGIN_BACKGROUND_PLUGIN_SOURCE_PREFIX: &str = "PLUGIN:";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaStrategySettings {
    pub(crate) metadata_language: String,
    pub(crate) image_language: String,
    pub(crate) region: String,
    pub(crate) scraper_id: Option<String>,
    #[serde(default = "default_metadata_refresh_mode")]
    pub(crate) metadata_refresh_mode: String,
    #[serde(default = "default_show_metadata_pending")]
    pub(crate) show_metadata_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) metadata_write_target: Option<String>,
    pub(crate) apply_scope: String,
    pub(crate) images: MediaImageStrategySettings,
    pub(crate) subtitles: MediaSubtitleStrategySettings,
}

impl MediaStrategySettings {
    pub(crate) fn effective_metadata_write_target(&self) -> MetadataWriteTarget {
        resolve_metadata_write_target(
            self.metadata_write_target.as_deref(),
            self.images.write_to_metadata,
        )
    }

    pub(crate) fn normalize_metadata_write_target(&mut self) {
        let target = self.effective_metadata_write_target();
        self.metadata_write_target = Some(target.as_str().to_owned());
        self.images.write_to_metadata = target.mirrors_to_metadata_dir();
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaImageStrategySettings {
    pub(crate) poster: bool,
    #[serde(default = "default_backdrop_enabled")]
    pub(crate) backdrop: bool,
    pub(crate) artwork: bool,
    pub(crate) banner: bool,
    pub(crate) logo: bool,
    pub(crate) thumbnail: bool,
    #[serde(default = "default_thumbnail_scraping_mode")]
    pub(crate) thumbnail_scraping_mode: String,
    #[serde(default)]
    pub(crate) disc: bool,
    #[serde(default)]
    pub(crate) wallpaper: bool,
    #[serde(default)]
    pub(crate) write_to_metadata: bool,
    pub(crate) max_backdrop_count: i64,
    #[serde(default)]
    pub(crate) variant_cache: ImageVariantCacheSettings,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) levels: BTreeMap<String, MediaImageLevelSettings>,
}

pub(crate) const IMAGE_LEVEL_KEYS: [&str; 4] = ["movie", "series", "season", "episode"];
pub(crate) const IMAGE_TYPE_KEYS: [&str; 8] = [
    "poster",
    "backdrop",
    "artwork",
    "logo",
    "thumbnail",
    "banner",
    "disc",
    "wallpaper",
];
pub(crate) const ARTWORK_SOURCE_KEYS: [&str; 2] = ["SCRAPER", "SCREENSHOT"];
pub(crate) const SCRAPER_ROLE_KEYS: [&str; 3] = ["PRIMARY", "BACKUP", "SUPPLEMENT"];
pub(crate) const ARTWORK_OVERWRITE_KEYS: [&str; 4] = ["INHERIT", "KEEP", "FILL", "OVERWRITE"];
pub(crate) const EPISODE_IMAGE_POLICY_KEYS: [&str; 3] =
    ["SCRAPER_STILL", "LOCAL_SCREENSHOT", "NONE"];
pub(crate) const THUMBNAIL_SCRAPING_MODE_KEYS: [&str; 3] =
    ["NONE", "SCREENSHOT_FIRST", "SCRAPER_FIRST"];

/// Per image-type overrides for one media level (movie/series/season/episode).
///
/// Every field is optional so an unset field keeps inheriting the flat image
/// settings, which are the pre-existing global/per-library switches.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ArtworkPolicySettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scraper_roles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) overwrite: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_count: Option<i64>,
    /// Accepted only so strategies saved by older versions, which wrote a per-cell
    /// `minWidth`, still deserialize: the struct denies unknown fields, so without this
    /// field the whole strategy (global or per-library) would fail to load. The value is
    /// ignored and never serialized, so it disappears on the next save.
    #[serde(default, rename = "minWidth", skip_serializing)]
    pub(crate) legacy_min_width: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MediaImageLevelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) thumbnail_scraping_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) episode_image_policy: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) artworks: BTreeMap<String, ArtworkPolicySettings>,
}

pub(crate) fn default_backdrop_enabled() -> bool {
    true
}

pub(crate) const MIN_IMAGE_VARIANT_CACHE_FILES: u64 = 100;
pub(crate) const MAX_IMAGE_VARIANT_CACHE_FILES: u64 = 1_000_000;
pub(crate) const MIN_IMAGE_VARIANT_CACHE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_IMAGE_VARIANT_CACHE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub(crate) const MIN_IMAGE_VARIANT_CONCURRENCY: usize = 1;
pub(crate) const MAX_IMAGE_VARIANT_CONCURRENCY: usize = 4;
pub(crate) const DEFAULT_IMAGE_VARIANT_CACHE_FILES: u64 = 20_000;
pub(crate) const DEFAULT_IMAGE_VARIANT_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub(crate) const DEFAULT_IMAGE_VARIANT_CONCURRENCY: usize = 2;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ImageVariantCacheSettings {
    pub(crate) enabled: bool,
    pub(crate) max_files: u64,
    pub(crate) max_bytes: u64,
    pub(crate) concurrency: usize,
}

impl Default for ImageVariantCacheSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_files: DEFAULT_IMAGE_VARIANT_CACHE_FILES,
            max_bytes: DEFAULT_IMAGE_VARIANT_CACHE_BYTES,
            concurrency: DEFAULT_IMAGE_VARIANT_CONCURRENCY,
        }
    }
}

impl ImageVariantCacheSettings {
    pub(crate) fn is_valid(&self) -> bool {
        (MIN_IMAGE_VARIANT_CACHE_FILES..=MAX_IMAGE_VARIANT_CACHE_FILES).contains(&self.max_files)
            && (MIN_IMAGE_VARIANT_CACHE_BYTES..=MAX_IMAGE_VARIANT_CACHE_BYTES)
                .contains(&self.max_bytes)
            && (MIN_IMAGE_VARIANT_CONCURRENCY..=MAX_IMAGE_VARIANT_CONCURRENCY)
                .contains(&self.concurrency)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaSubtitleStrategySettings {
    pub(crate) auto_download: bool,
    pub(crate) languages: Vec<String>,
    pub(crate) forced_only: bool,
    pub(crate) hearing_impaired: bool,
}

impl Default for MediaStrategySettings {
    fn default() -> Self {
        Self {
            metadata_language: "zh-CN".to_owned(),
            image_language: "zh-CN".to_owned(),
            region: "CN".to_owned(),
            scraper_id: None,
            metadata_refresh_mode: default_metadata_refresh_mode(),
            show_metadata_pending: true,
            metadata_write_target: Some(MetadataWriteTarget::MediaDir.as_str().to_owned()),
            apply_scope: "NEW_CONTENT".to_owned(),
            images: MediaImageStrategySettings {
                poster: true,
                backdrop: true,
                artwork: false,
                banner: false,
                logo: true,
                thumbnail: true,
                thumbnail_scraping_mode:
                    crate::application::thumbnail_policy::DEFAULT_THUMBNAIL_SCRAPING_MODE.to_owned(),
                disc: false,
                wallpaper: false,
                write_to_metadata: false,
                max_backdrop_count: 4,
                variant_cache: ImageVariantCacheSettings::default(),
                levels: BTreeMap::new(),
            },
            subtitles: MediaSubtitleStrategySettings {
                auto_download: false,
                languages: vec!["zh-CN".to_owned()],
                forced_only: false,
                hearing_impaired: false,
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NewUserPermissions {
    pub(crate) library_access_mode: String,
    pub(crate) library_ids: Vec<String>,
    pub(crate) can_download: bool,
    pub(crate) can_play: bool,
    pub(crate) max_simultaneous_playbacks: i64,
    pub(crate) allow_remux: bool,
    pub(crate) allow_audio_transcode: bool,
    pub(crate) allow_video_transcode: bool,
}

impl Default for NewUserPermissions {
    fn default() -> Self {
        Self {
            library_access_mode: "NONE".to_owned(),
            library_ids: Vec::new(),
            can_download: false,
            can_play: true,
            max_simultaneous_playbacks: 2,
            allow_remux: true,
            allow_audio_transcode: true,
            allow_video_transcode: true,
        }
    }
}

impl NewUserPermissions {
    pub(crate) fn has_valid_shape(&self) -> bool {
        self.max_simultaneous_playbacks >= 0
            && self.library_ids.len() <= 100
            && match self.library_access_mode.as_str() {
                "ALL" | "NONE" => self.library_ids.is_empty(),
                "SELECTED" => !self
                    .library_ids
                    .iter()
                    .enumerate()
                    .any(|(index, id)| self.library_ids[..index].contains(id)),
                _ => false,
            }
    }

    pub(crate) fn normalize_empty_selection(&mut self) {
        if self.library_access_mode == "SELECTED" && self.library_ids.is_empty() {
            self.library_access_mode = "NONE".to_owned();
        }
    }

    pub(crate) fn stored_snapshot(&self) -> crate::storage::NewStoredUserPermissions<'_> {
        crate::storage::NewStoredUserPermissions {
            library_access_mode: &self.library_access_mode,
            library_ids: &self.library_ids,
            can_download: self.can_download,
            can_play: self.can_play,
            max_simultaneous_playbacks: self.max_simultaneous_playbacks,
            allow_remux: self.allow_remux,
            allow_audio_transcode: self.allow_audio_transcode,
            allow_video_transcode: self.allow_video_transcode,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkProxySettings {
    pub(crate) configured: bool,
    pub(crate) url: Option<String>,
    pub(crate) has_credentials: bool,
    pub(crate) source: &'static str,
    pub(crate) restart_required: bool,
}

pub(crate) struct AdminSettingsSnapshot {
    pub(crate) server_name: String,
    pub(crate) public_base_url: Option<String>,
    pub(crate) resume_played_percent: i64,
    pub(crate) resume_min_ticks: i64,
    pub(crate) force_admin_library_order: bool,
    pub(crate) user_deletion_grace_days: i64,
    pub(crate) user_activity_retention_days: i64,
    pub(crate) trust_private_proxies: bool,
    pub(crate) trusted_proxy_cidrs: Vec<String>,
    pub(crate) new_user_permissions: NewUserPermissions,
    pub(crate) login_background_source: String,
    pub(crate) login_background_source_status: String,
    pub(crate) media_strategy: MediaStrategySettings,
    pub(crate) transcoding: TranscodingSettings,
    pub(crate) network_proxy: NetworkProxySettings,
}

pub(crate) enum NetworkProxyChange {
    Unchanged,
    Set(Option<String>),
    Invalid,
}

pub(crate) enum PublicBaseUrlChange {
    Unchanged,
    Set(Option<String>),
    Invalid,
}

pub(crate) struct AdminSettingsUpdate {
    pub(crate) server_name: Option<String>,
    pub(crate) public_base_url: PublicBaseUrlChange,
    pub(crate) resume_played_percent: Option<i64>,
    pub(crate) resume_min_ticks: Option<i64>,
    pub(crate) force_admin_library_order: Option<bool>,
    pub(crate) user_deletion_grace_days: Option<i64>,
    pub(crate) user_activity_retention_days: Option<i64>,
    pub(crate) trust_private_proxies: Option<bool>,
    pub(crate) trusted_proxy_cidrs: Option<Vec<String>>,
    pub(crate) new_user_permissions: Option<NewUserPermissions>,
    pub(crate) login_background_source: Option<String>,
    pub(crate) media_strategy: Option<MediaStrategySettings>,
    pub(crate) transcoding: Option<TranscodingSettings>,
    pub(crate) network_proxy: NetworkProxyChange,
}

#[derive(Debug)]
pub(crate) enum AdminSettingsError {
    Unavailable,
    InvalidLoginBackgroundSource,
    LoginBackgroundPluginUnavailable,
    InvalidServerName,
    InvalidPublicBaseUrl,
    InvalidGlobalSettings,
    InvalidUserDeletionGraceDays,
    InvalidUserActivityRetentionDays,
    InvalidTrustedProxyCidrs,
    InvalidNewUserPermissions,
    InvalidTranscodingSettings,
    InvalidNetworkProxy,
    PluginServiceUnavailable,
    Plugin(PluginServiceError),
}

struct StoredAdminSettings {
    server_name: String,
    public_base_url: Option<String>,
    resume_played_percent: i64,
    resume_min_ticks: i64,
    force_admin_library_order: bool,
    user_deletion_grace_days: i64,
    user_activity_retention_days: i64,
    trust_private_proxies: bool,
    trusted_proxy_cidrs: Vec<String>,
    new_user_permissions: NewUserPermissions,
    login_background_source: String,
    media_strategy: MediaStrategySettings,
    transcoding: TranscodingSettings,
}

const ADMIN_SETTINGS_KEYS: [&str; 13] = [
    "resume_played_percent",
    "resume_min_ticks",
    "media_strategy",
    "force_admin_library_order",
    "user_deletion_grace_days",
    "user_activity_retention_days",
    "trust_private_proxies",
    "trusted_proxy_cidrs",
    "new_user_permissions",
    "login_background_source",
    "server_name",
    "public_base_url",
    "transcoding",
];

pub(crate) async fn read_admin_settings(
    database: &Database,
    plugins: Option<&PluginService>,
    config_dir: Option<&Path>,
) -> Result<AdminSettingsSnapshot, ()> {
    let (stored, network_proxy) = tokio::try_join!(read_stored_admin_settings(database), async {
        Ok::<_, ()>(network_proxy_settings(config_dir).await)
    })?;
    let login_background_source_status =
        login_background_source_status(plugins, &stored.login_background_source).await;
    Ok(AdminSettingsSnapshot {
        server_name: stored.server_name,
        public_base_url: stored.public_base_url,
        resume_played_percent: stored.resume_played_percent,
        resume_min_ticks: stored.resume_min_ticks,
        force_admin_library_order: stored.force_admin_library_order,
        user_deletion_grace_days: stored.user_deletion_grace_days,
        user_activity_retention_days: stored.user_activity_retention_days,
        trust_private_proxies: stored.trust_private_proxies,
        trusted_proxy_cidrs: stored.trusted_proxy_cidrs,
        new_user_permissions: stored.new_user_permissions,
        login_background_source: stored.login_background_source,
        login_background_source_status,
        media_strategy: stored.media_strategy,
        transcoding: stored.transcoding,
        network_proxy,
    })
}

pub(crate) async fn update_admin_settings(
    database: &Database,
    home: Option<&HomeService>,
    plugins: Option<&PluginService>,
    config_dir: Option<&Path>,
    update: AdminSettingsUpdate,
) -> Result<AdminSettingsSnapshot, AdminSettingsError> {
    let current = read_stored_admin_settings(database)
        .await
        .map_err(|_| AdminSettingsError::Unavailable)?;
    let login_background_source_was_requested = update.login_background_source.is_some();
    let login_background_source = match update.login_background_source {
        Some(source) if is_valid_login_background_source(&source) => source,
        Some(_) => return Err(AdminSettingsError::InvalidLoginBackgroundSource),
        None => current.login_background_source.clone(),
    };
    let login_background_source_changed =
        login_background_source != current.login_background_source;
    if login_background_source_was_requested
        && login_background_source_changed
        && let Some(plugin_id) = login_background_plugin_id(&login_background_source)
    {
        let provider_available = if let Some(plugins) = plugins {
            plugins
                .validate_login_background_provider(plugin_id)
                .await
                .is_ok()
        } else {
            false
        };
        if !provider_available {
            return Err(AdminSettingsError::LoginBackgroundPluginUnavailable);
        }
    }
    let media_strategy = update.media_strategy.unwrap_or(current.media_strategy);
    let transcoding = match update.transcoding {
        Some(settings) => settings
            .normalized()
            .map_err(|_| AdminSettingsError::InvalidTranscodingSettings)?,
        None => current.transcoding,
    };
    let server_name = match update.server_name {
        Some(name) => normalize_server_name(&name).ok_or(AdminSettingsError::InvalidServerName)?,
        None => current.server_name,
    };
    let public_base_url = match update.public_base_url {
        PublicBaseUrlChange::Unchanged => current.public_base_url,
        PublicBaseUrlChange::Invalid => return Err(AdminSettingsError::InvalidPublicBaseUrl),
        PublicBaseUrlChange::Set(None) => None,
        PublicBaseUrlChange::Set(Some(raw)) => normalize_public_base_url(&raw)?,
    };
    let resume_played_percent = update
        .resume_played_percent
        .unwrap_or(current.resume_played_percent);
    let resume_min_ticks = update.resume_min_ticks.unwrap_or(current.resume_min_ticks);
    let force_admin_library_order = update
        .force_admin_library_order
        .unwrap_or(current.force_admin_library_order);
    let user_deletion_grace_days = update
        .user_deletion_grace_days
        .unwrap_or(current.user_deletion_grace_days);
    if !(1..=3_650).contains(&user_deletion_grace_days) {
        return Err(AdminSettingsError::InvalidUserDeletionGraceDays);
    }
    let user_activity_retention_days = update
        .user_activity_retention_days
        .unwrap_or(current.user_activity_retention_days);
    if !(1..=3_650).contains(&user_activity_retention_days) {
        return Err(AdminSettingsError::InvalidUserActivityRetentionDays);
    }
    let trust_private_proxies = update
        .trust_private_proxies
        .unwrap_or(current.trust_private_proxies);
    let trusted_proxy_cidrs = match update.trusted_proxy_cidrs {
        Some(values) => normalize_trusted_proxy_cidrs(values)?,
        None => current.trusted_proxy_cidrs,
    };
    let trusted_proxy_cidrs_json =
        serde_json::to_string(&trusted_proxy_cidrs).map_err(|_| AdminSettingsError::Unavailable)?;
    let mut new_user_permissions = update
        .new_user_permissions
        .unwrap_or(current.new_user_permissions);
    new_user_permissions.normalize_empty_selection();
    if !new_user_permissions.has_valid_shape()
        || (new_user_permissions.library_access_mode == "SELECTED"
            && !database
                .are_enabled_regular_libraries(&new_user_permissions.library_ids)
                .await
                .map_err(|_| AdminSettingsError::Unavailable)?)
    {
        return Err(AdminSettingsError::InvalidNewUserPermissions);
    }
    let new_user_permissions_json = serde_json::to_string(&new_user_permissions)
        .map_err(|_| AdminSettingsError::Unavailable)?;
    if !(1..=100).contains(&resume_played_percent)
        || resume_min_ticks < 0
        || !validate_media_strategy(&media_strategy)
    {
        return Err(AdminSettingsError::InvalidGlobalSettings);
    }
    let mut media_strategy = media_strategy;
    media_strategy.normalize_metadata_write_target();
    if let Some(scraper_id) = media_strategy.scraper_id.as_deref() {
        let Some(plugins) = plugins else {
            return Err(AdminSettingsError::PluginServiceUnavailable);
        };
        plugins
            .validate_selection(Some(scraper_id))
            .await
            .map_err(AdminSettingsError::Plugin)?;
    }
    let media_strategy_json =
        serde_json::to_string(&media_strategy).map_err(|_| AdminSettingsError::Unavailable)?;
    match update.network_proxy {
        NetworkProxyChange::Unchanged => {}
        NetworkProxyChange::Invalid => {
            config_dir.ok_or(AdminSettingsError::Unavailable)?;
            return Err(AdminSettingsError::InvalidNetworkProxy);
        }
        NetworkProxyChange::Set(requested_proxy) => {
            let config_dir = config_dir.ok_or(AdminSettingsError::Unavailable)?;
            let proxy_url = match requested_proxy {
                None => None,
                Some(value) => {
                    let normalized = normalize_proxy_url(&value)
                        .map_err(|_| AdminSettingsError::InvalidNetworkProxy)?;
                    let current_proxy = read_network_proxy_url_async(config_dir).await;
                    let keep_current_credentials =
                        current_proxy.as_deref().is_some_and(|current| {
                            !proxy_url_has_credentials(&normalized).unwrap_or(true)
                                && redact_proxy_url(current).ok()
                                    == redact_proxy_url(&normalized).ok()
                        });
                    Some(if keep_current_credentials {
                        current_proxy.unwrap_or(normalized)
                    } else {
                        normalized
                    })
                }
            };
            write_network_proxy_url(config_dir, proxy_url.as_deref())
                .await
                .map_err(|_| AdminSettingsError::Unavailable)?;
        }
    }
    write_admin_settings(
        database,
        home,
        plugins,
        AdminSettingsWrite {
            resume_played_percent,
            resume_min_ticks,
            media_strategy_json: &media_strategy_json,
            force_admin_library_order,
            user_deletion_grace_days,
            user_activity_retention_days,
            trust_private_proxies,
            trusted_proxy_cidrs_json: &trusted_proxy_cidrs_json,
            new_user_permissions_json: &new_user_permissions_json,
            login_background_source: &login_background_source,
            server_name: &server_name,
            public_base_url: public_base_url.as_deref(),
            refresh_login_background: login_background_source_changed
                && login_background_plugin_id(&login_background_source).is_some(),
        },
    )
    .await
    .map_err(|_| AdminSettingsError::Unavailable)?;
    write_transcoding_settings(database, &transcoding)
        .await
        .map_err(|_| AdminSettingsError::InvalidTranscodingSettings)?;
    let login_background_source_status =
        login_background_source_status(plugins, &login_background_source).await;
    let network_proxy = network_proxy_settings(config_dir).await;
    Ok(AdminSettingsSnapshot {
        server_name,
        public_base_url,
        resume_played_percent,
        resume_min_ticks,
        force_admin_library_order,
        user_deletion_grace_days,
        user_activity_retention_days,
        trust_private_proxies,
        trusted_proxy_cidrs,
        new_user_permissions,
        login_background_source,
        login_background_source_status,
        media_strategy,
        transcoding,
        network_proxy,
    })
}

async fn read_stored_admin_settings(database: &Database) -> Result<StoredAdminSettings, ()> {
    let values = database
        .list_server_settings(&ADMIN_SETTINGS_KEYS)
        .await
        .map_err(|_| ())?;
    parse_stored_admin_settings(&values)
}

fn parse_stored_admin_settings(
    values: &HashMap<String, String>,
) -> Result<StoredAdminSettings, ()> {
    let resume_played_percent = values
        .get("resume_played_percent")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(90)
        .clamp(1, 100);
    let resume_min_ticks = values
        .get("resume_min_ticks")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1_200_000_000)
        .max(0);
    let mut media_strategy: MediaStrategySettings = match values.get("media_strategy") {
        Some(value) => serde_json::from_str(value).map_err(|_| ())?,
        None => MediaStrategySettings::default(),
    };
    media_strategy.normalize_metadata_write_target();
    let force_admin_library_order =
        values.get("force_admin_library_order").map(String::as_str) == Some("1");
    let user_deletion_grace_days = values
        .get("user_deletion_grace_days")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|days| (1..=3_650).contains(days))
        .unwrap_or(7);
    let user_activity_retention_days = values
        .get("user_activity_retention_days")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|days| (1..=3_650).contains(days))
        .unwrap_or(7);
    let trust_private_proxies =
        parse_trust_private_proxies(values.get("trust_private_proxies").map(String::as_str))?;
    let trusted_proxy_cidrs = match values.get("trusted_proxy_cidrs") {
        Some(stored) => {
            let parsed = serde_json::from_str::<Vec<String>>(stored).map_err(|_| ())?;
            normalize_trusted_proxy_cidrs(parsed).map_err(|_| ())?
        }
        None => Vec::new(),
    };
    let new_user_permissions = match values.get("new_user_permissions") {
        Some(stored) => match serde_json::from_str::<NewUserPermissions>(stored) {
            Ok(mut permissions) => {
                permissions.normalize_empty_selection();
                if permissions.has_valid_shape() {
                    permissions
                } else {
                    NewUserPermissions::default()
                }
            }
            Err(_) => NewUserPermissions::default(),
        },
        None => NewUserPermissions::default(),
    };
    let login_background_source = match values.get("login_background_source") {
        Some(source) if is_valid_login_background_source(source) => source.clone(),
        _ => DEFAULT_LOGIN_BACKGROUND_SOURCE.to_owned(),
    };
    let server_name = match values.get("server_name") {
        Some(name) if !name.trim().is_empty() => name.clone(),
        _ => DEFAULT_SERVER_NAME.to_owned(),
    };
    let public_base_url = values
        .get("public_base_url")
        .and_then(|raw| normalize_public_base_url(raw).ok().flatten());
    let transcoding = match values.get("transcoding") {
        Some(stored) => match serde_json::from_str::<TranscodingSettings>(stored)
            .ok()
            .and_then(|settings| settings.normalized().ok())
        {
            Some(settings) => settings,
            None => {
                tracing::warn!("stored transcoding settings are invalid; using defaults");
                TranscodingSettings::default()
            }
        },
        None => TranscodingSettings::default(),
    };
    Ok(StoredAdminSettings {
        server_name,
        public_base_url,
        resume_played_percent,
        resume_min_ticks,
        force_admin_library_order,
        user_deletion_grace_days,
        user_activity_retention_days,
        trust_private_proxies,
        trusted_proxy_cidrs,
        new_user_permissions,
        login_background_source,
        media_strategy,
        transcoding,
    })
}

fn parse_trust_private_proxies(raw: Option<&str>) -> Result<bool, ()> {
    match raw.map(str::trim) {
        None => Ok(DEFAULT_TRUST_PRIVATE_PROXIES),
        Some("1") | Some("true") => Ok(true),
        Some("0") | Some("false") => Ok(false),
        Some(_) => Err(()),
    }
}

pub(crate) async fn read_trust_private_proxies(database: &Database) -> Result<bool, ()> {
    let stored = database.trust_private_proxies_raw().await.map_err(|_| ())?;
    parse_trust_private_proxies(stored.as_deref())
}

pub(crate) async fn read_trusted_proxy_cidrs(database: &Database) -> Result<Vec<String>, ()> {
    let stored = database.trusted_proxy_cidrs_json().await.map_err(|_| ())?;
    let Some(stored) = stored else {
        return Ok(Vec::new());
    };
    let values = serde_json::from_str::<Vec<String>>(&stored).map_err(|_| ())?;
    normalize_trusted_proxy_cidrs(values).map_err(|_| ())
}

pub(crate) async fn read_effective_trusted_proxy_cidrs(
    database: &Database,
) -> Result<Vec<String>, ()> {
    let values = database
        .list_server_settings(&["trust_private_proxies", "trusted_proxy_cidrs"])
        .await
        .map_err(|_| ())?;
    let trust_private_proxies =
        parse_trust_private_proxies(values.get("trust_private_proxies").map(String::as_str))?;
    let custom_cidrs = match values.get("trusted_proxy_cidrs") {
        Some(stored) => {
            let parsed = serde_json::from_str::<Vec<String>>(stored).map_err(|_| ())?;
            normalize_trusted_proxy_cidrs(parsed).map_err(|_| ())?
        }
        None => Vec::new(),
    };
    let mut effective = Vec::with_capacity(
        custom_cidrs.len()
            + if trust_private_proxies {
                PRIVATE_PROXY_CIDRS.len()
            } else {
                0
            },
    );
    if trust_private_proxies {
        effective.extend(PRIVATE_PROXY_CIDRS.iter().map(|cidr| (*cidr).to_owned()));
    }
    for cidr in custom_cidrs {
        if !effective.iter().any(|existing| existing == &cidr) {
            effective.push(cidr);
        }
    }
    Ok(effective)
}

fn normalize_trusted_proxy_cidrs(values: Vec<String>) -> Result<Vec<String>, AdminSettingsError> {
    if values.len() > MAX_TRUSTED_PROXY_CIDRS {
        return Err(AdminSettingsError::InvalidTrustedProxyCidrs);
    }
    let mut seen = HashSet::with_capacity(values.len());
    let mut normalized = Vec::with_capacity(values.len());
    for value in values {
        let value = crate::application::user_access_rules::normalize_user_access_blacklist_value(
            crate::application::user_access_rules::UserAccessBlacklistRuleType::IpCidr,
            &value,
        )
        .map_err(|_| AdminSettingsError::InvalidTrustedProxyCidrs)?;
        if !seen.insert(value.clone()) {
            return Err(AdminSettingsError::InvalidTrustedProxyCidrs);
        }
        normalized.push(value);
    }
    Ok(normalized)
}

pub(crate) async fn read_new_user_permissions(
    database: &Database,
) -> Result<NewUserPermissions, ()> {
    let stored = database.new_user_permissions_json().await.map_err(|_| ())?;
    let Some(stored) = stored else {
        return Ok(NewUserPermissions::default());
    };
    let Ok(mut permissions) = serde_json::from_str::<NewUserPermissions>(&stored) else {
        return Ok(NewUserPermissions::default());
    };
    permissions.normalize_empty_selection();
    if permissions.has_valid_shape() {
        Ok(permissions)
    } else {
        Ok(NewUserPermissions::default())
    }
}

async fn login_background_source_status(plugins: Option<&PluginService>, source: &str) -> String {
    if let Some(plugins) = plugins {
        plugins.login_background_source_status(source).await
    } else if login_background_plugin_id(source).is_some() {
        "PLUGIN_UNAVAILABLE".to_owned()
    } else {
        "READY".to_owned()
    }
}

pub(crate) async fn network_proxy_settings(config_dir: Option<&Path>) -> NetworkProxySettings {
    if let Some(config_dir) = config_dir
        && let Some(proxy_url) = read_network_proxy_url_async(config_dir).await
    {
        let url = redact_proxy_url(&proxy_url).ok();
        let has_credentials = proxy_url_has_credentials(&proxy_url).unwrap_or(false);
        return NetworkProxySettings {
            configured: true,
            url,
            has_credentials,
            source: "settings",
            restart_required: true,
        };
    }
    if let Ok(Some(proxy_url)) = proxy_url_from_env() {
        return NetworkProxySettings {
            configured: true,
            url: redact_proxy_url(&proxy_url).ok(),
            has_credentials: proxy_url_has_credentials(&proxy_url).unwrap_or(false),
            source: "environment",
            restart_required: true,
        };
    }
    if standard_environment_proxy_configured() {
        return NetworkProxySettings {
            configured: true,
            url: None,
            has_credentials: false,
            source: "environment",
            restart_required: true,
        };
    }
    NetworkProxySettings {
        configured: false,
        url: None,
        has_credentials: false,
        source: "none",
        restart_required: true,
    }
}

pub(crate) async fn network_proxy_for_test(
    config_dir: Option<&Path>,
    requested_proxy: Option<String>,
) -> Result<(Option<String>, &'static str), ()> {
    let current = match config_dir {
        Some(config_dir) => read_network_proxy_url_async(config_dir).await,
        None => None,
    };
    if let Some(requested_proxy) = requested_proxy {
        let normalized = normalize_proxy_url(&requested_proxy).map_err(|_| ())?;
        let keep_current_credentials = current.as_deref().is_some_and(|current| {
            !proxy_url_has_credentials(&normalized).unwrap_or(true)
                && redact_proxy_url(current).ok() == redact_proxy_url(&normalized).ok()
        });
        return Ok((
            Some(if keep_current_credentials {
                current.unwrap_or(normalized)
            } else {
                normalized
            }),
            if keep_current_credentials {
                "settings"
            } else {
                "input"
            },
        ));
    }
    if let Some(current) = current {
        return Ok((Some(current), "settings"));
    }
    if let Ok(Some(proxy_url)) = proxy_url_from_env() {
        return Ok((Some(proxy_url), "environment"));
    }
    Ok((
        None,
        if standard_environment_proxy_configured() {
            "environment"
        } else {
            "none"
        },
    ))
}

pub(crate) async fn test_admin_network_proxy(
    config_dir: Option<&Path>,
    requested_proxy: Option<String>,
) -> Result<(&'static str, NetworkDiagnostics), ()> {
    let (proxy_url, proxy_source) = network_proxy_for_test(config_dir, requested_proxy).await?;
    Ok((proxy_source, test_network(proxy_url.as_deref()).await))
}

pub(crate) fn standard_environment_proxy_configured() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .any(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    })
}

pub(crate) fn default_metadata_refresh_mode() -> String {
    "FILL_MISSING".to_owned()
}

pub(crate) fn default_show_metadata_pending() -> bool {
    true
}

pub(crate) fn default_thumbnail_scraping_mode() -> String {
    crate::application::thumbnail_policy::DEFAULT_THUMBNAIL_SCRAPING_MODE.to_owned()
}

pub(crate) async fn read_media_strategy_settings(
    database: &Database,
) -> Result<MediaStrategySettings, ()> {
    let stored = database.media_strategy_settings().await.map_err(|_| ())?;
    let mut settings: MediaStrategySettings = match stored {
        Some(value) => serde_json::from_str(&value).map_err(|_| ())?,
        None => MediaStrategySettings::default(),
    };
    settings.normalize_metadata_write_target();
    Ok(settings)
}

pub(crate) fn valid_strategy_code(value: &str, max_length: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_length
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
}

pub(crate) fn valid_optional_strategy_code(value: &str, max_length: usize) -> bool {
    value.is_empty() || valid_strategy_code(value, max_length)
}

pub(crate) fn valid_plugin_id(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 64
        && value
            .split('.')
            .all(|segment| valid_strategy_code(segment, 32))
}

pub(crate) fn normalize_server_name(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 80 || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_owned())
}

pub(crate) fn normalize_public_base_url(value: &str) -> Result<Option<String>, AdminSettingsError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(AdminSettingsError::InvalidPublicBaseUrl);
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| AdminSettingsError::InvalidPublicBaseUrl)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AdminSettingsError::InvalidPublicBaseUrl);
    }
    let normalized = trimmed.trim_end_matches('/').to_owned();
    Ok(Some(normalized))
}

pub(crate) async fn read_public_base_url(
    database: &Database,
    config_dir: Option<&Path>,
) -> Option<String> {
    if let Ok(Some(raw)) = database.public_base_url().await
        && let Ok(Some(normalized)) = normalize_public_base_url(&raw)
    {
        return Some(normalized);
    }
    if let Some(dir) = config_dir
        && let Ok(Some(mail_settings)) = crate::application::mail::read_mail_settings(dir).await
        && let Ok(Some(normalized)) = normalize_public_base_url(&mail_settings.site_url)
    {
        return Some(normalized);
    }
    None
}

pub(crate) async fn resolve_effective_outbound_proxy_url(
    config_dir: Option<&Path>,
) -> Option<String> {
    if let Some(dir) = config_dir
        && let Some(configured) = read_network_proxy_url_async(dir).await
    {
        return Some(configured);
    }
    if let Ok(Some(env_proxy)) = proxy_url_from_env() {
        return Some(env_proxy);
    }
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(value) = std::env::var(name)
            && let Ok(normalized) = normalize_proxy_url(&value)
        {
            return Some(normalized);
        }
    }
    None
}

pub(crate) fn validate_media_strategy(settings: &MediaStrategySettings) -> bool {
    valid_strategy_code(&settings.metadata_language, 32)
        && valid_optional_strategy_code(&settings.image_language, 32)
        && valid_strategy_code(&settings.region, 16)
        && matches!(
            settings.apply_scope.as_str(),
            "NEW_CONTENT" | "SELECTED_CONTENT" | "ALL_CONTENT"
        )
        && matches!(
            settings.metadata_refresh_mode.as_str(),
            "FILL_MISSING" | "FULL_REFRESH"
        )
        && settings
            .metadata_write_target
            .as_deref()
            .is_none_or(|target| METADATA_WRITE_TARGET_KEYS.contains(&target))
        && settings
            .scraper_id
            .as_deref()
            .map(valid_plugin_id)
            .unwrap_or(true)
        && THUMBNAIL_SCRAPING_MODE_KEYS.contains(&settings.images.thumbnail_scraping_mode.as_str())
        && (0..=20).contains(&settings.images.max_backdrop_count)
        && settings.images.variant_cache.is_valid()
        && settings
            .images
            .levels
            .iter()
            .all(|(level, value)| valid_image_level(level, value))
        && (1..=8).contains(&settings.subtitles.languages.len())
        && settings
            .subtitles
            .languages
            .iter()
            .all(|value| valid_strategy_code(value, 32))
}

fn valid_image_level(level: &str, value: &MediaImageLevelSettings) -> bool {
    IMAGE_LEVEL_KEYS.contains(&level)
        && value
            .thumbnail_scraping_mode
            .as_deref()
            .is_none_or(|mode| THUMBNAIL_SCRAPING_MODE_KEYS.contains(&mode))
        && value
            .episode_image_policy
            .as_deref()
            .is_none_or(|policy| EPISODE_IMAGE_POLICY_KEYS.contains(&policy))
        && (level == "episode" || value.episode_image_policy.is_none())
        && value
            .artworks
            .iter()
            .all(|(image_type, policy)| valid_artwork_policy(image_type, policy))
}

fn valid_artwork_policy(image_type: &str, policy: &ArtworkPolicySettings) -> bool {
    IMAGE_TYPE_KEYS.contains(&image_type)
        && valid_key_list(policy.sources.as_deref(), &ARTWORK_SOURCE_KEYS)
        && valid_key_list(policy.scraper_roles.as_deref(), &SCRAPER_ROLE_KEYS)
        && policy
            .overwrite
            .as_deref()
            .is_none_or(|overwrite| ARTWORK_OVERWRITE_KEYS.contains(&overwrite))
        && policy
            .max_count
            .is_none_or(|count| (0..=20).contains(&count))
}

fn valid_key_list(value: Option<&[String]>, allowed: &[&str]) -> bool {
    value.is_none_or(|values| {
        !values.is_empty()
            && values.iter().all(|value| allowed.contains(&value.as_str()))
            && values.iter().collect::<HashSet<_>>().len() == values.len()
    })
}

pub(crate) struct AdminSettingsWrite<'a> {
    pub(crate) resume_played_percent: i64,
    pub(crate) resume_min_ticks: i64,
    pub(crate) media_strategy_json: &'a str,
    pub(crate) force_admin_library_order: bool,
    pub(crate) user_deletion_grace_days: i64,
    pub(crate) user_activity_retention_days: i64,
    pub(crate) trust_private_proxies: bool,
    pub(crate) trusted_proxy_cidrs_json: &'a str,
    pub(crate) new_user_permissions_json: &'a str,
    pub(crate) login_background_source: &'a str,
    pub(crate) server_name: &'a str,
    pub(crate) public_base_url: Option<&'a str>,
    pub(crate) refresh_login_background: bool,
}

pub(crate) async fn write_admin_settings(
    database: &Database,
    home: Option<&HomeService>,
    plugins: Option<&PluginService>,
    settings: AdminSettingsWrite<'_>,
) -> Result<(), ()> {
    database
        .set_server_settings(
            settings.resume_played_percent,
            settings.resume_min_ticks,
            settings.media_strategy_json,
            settings.force_admin_library_order,
            settings.login_background_source,
        )
        .await
        .map_err(|_| ())?;
    database
        .set_user_deletion_grace_days(settings.user_deletion_grace_days)
        .await
        .map_err(|_| ())?;
    database
        .set_user_activity_retention_days(settings.user_activity_retention_days)
        .await
        .map_err(|_| ())?;
    database
        .set_trust_private_proxies(settings.trust_private_proxies)
        .await
        .map_err(|_| ())?;
    database
        .set_trusted_proxy_cidrs_json(settings.trusted_proxy_cidrs_json)
        .await
        .map_err(|_| ())?;
    database
        .set_new_user_permissions_json(settings.new_user_permissions_json)
        .await
        .map_err(|_| ())?;
    if settings.refresh_login_background
        && let Some(plugins) = plugins
    {
        plugins.request_login_background_refresh();
    }
    database
        .set_server_name(settings.server_name)
        .await
        .map_err(|_| ())?;
    database
        .set_public_base_url(settings.public_base_url)
        .await
        .map_err(|_| ())?;
    if let Some(home) = home {
        home.invalidate_directory();
    }
    Ok(())
}

pub fn is_valid_login_background_source(value: &str) -> bool {
    matches!(
        value,
        DEFAULT_LOGIN_BACKGROUND_SOURCE | RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE
    ) || login_background_plugin_id(value).is_some()
}

pub fn login_background_plugin_id(source: &str) -> Option<&str> {
    let plugin_id = source.strip_prefix(LOGIN_BACKGROUND_PLUGIN_SOURCE_PREFIX)?;
    if plugin_id.is_empty()
        || plugin_id.len() > 128
        || !plugin_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(plugin_id)
}

pub fn read_network_proxy_url(config_dir: &Path) -> Option<String> {
    read_secret(config_dir.join(NETWORK_PROXY_URL_FILE))
}

/// Plugin ids that must reach their upstream without the configured outbound proxy.
///
/// The file wins over the environment fallback so an operator can keep the list next to the proxy
/// configuration; both accept one id per line or a comma-separated list.
pub fn read_plugin_proxy_bypass(config_dir: &Path) -> Vec<String> {
    let configured = std::fs::read_to_string(config_dir.join(PLUGIN_PROXY_BYPASS_FILE))
        .ok()
        .map(|value| parse_plugin_proxy_bypass(&value))
        .filter(|ids| !ids.is_empty());
    configured.unwrap_or_else(|| {
        std::env::var(PLUGIN_PROXY_BYPASS_ENV)
            .ok()
            .map(|value| parse_plugin_proxy_bypass(&value))
            .unwrap_or_default()
    })
}

pub fn parse_plugin_proxy_bypass(value: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for line in value.lines() {
        // `#` starts a comment that runs to the end of the line.
        let line = line.split('#').next().unwrap_or_default();
        for candidate in line.split([',', ' ', '\t']) {
            let candidate = candidate.trim();
            if candidate.is_empty() {
                continue;
            }
            let candidate = candidate.to_owned();
            if !ids.contains(&candidate) {
                ids.push(candidate);
            }
        }
    }
    ids
}

fn read_secret(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

const NETWORK_PROXY_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_NETWORK_PROXY_CACHE_ENTRIES: usize = 32;

#[derive(Clone)]
struct CachedNetworkProxyUrl {
    value: Option<String>,
    loaded_at: Instant,
}

fn network_proxy_url_cache() -> &'static StdMutex<HashMap<PathBuf, CachedNetworkProxyUrl>> {
    static CACHE: OnceLock<StdMutex<HashMap<PathBuf, CachedNetworkProxyUrl>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn invalidate_network_proxy_url_cache(path: &Path) {
    let mut cache = network_proxy_url_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.remove(path);
}

pub async fn read_network_proxy_url_async(config_dir: &Path) -> Option<String> {
    let path = config_dir.join(NETWORK_PROXY_URL_FILE);
    {
        let cache = network_proxy_url_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(&path)
            && entry.loaded_at.elapsed() < NETWORK_PROXY_CACHE_TTL
        {
            return entry.value.clone();
        }
    }
    let value = fs::read_to_string(&path)
        .await
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    {
        let mut cache = network_proxy_url_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_NETWORK_PROXY_CACHE_ENTRIES && !cache.contains_key(&path) {
            cache.retain(|_, entry| entry.loaded_at.elapsed() < NETWORK_PROXY_CACHE_TTL);
            if cache.len() >= MAX_NETWORK_PROXY_CACHE_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(
            path,
            CachedNetworkProxyUrl {
                value: value.clone(),
                loaded_at: Instant::now(),
            },
        );
    }
    value
}

pub async fn write_network_proxy_url(
    config_dir: &Path,
    proxy_url: Option<&str>,
) -> std::io::Result<()> {
    let path = config_dir.join(NETWORK_PROXY_URL_FILE);
    let result = write_secret_file(config_dir, NETWORK_PROXY_URL_FILE, proxy_url).await;
    invalidate_network_proxy_url_cache(&path);
    result
}

async fn write_secret_file(
    config_dir: &Path,
    file_name: &str,
    value: Option<&str>,
) -> std::io::Result<()> {
    fs::create_dir_all(config_dir).await?;
    let path = config_dir.join(file_name);
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        if let Err(error) = fs::remove_file(path).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        return Ok(());
    };
    let value = format!("{value}\n");
    tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        file.write_all(value.as_bytes())?;
        file.sync_all()
    })
    .await
    .map_err(|error| std::io::Error::other(error.to_string()))?
}

#[cfg(test)]
mod variant_cache_tests {
    use super::*;

    #[test]
    fn parses_a_proxy_bypass_list_from_lines_commas_and_comments() {
        let parsed = parse_plugin_proxy_bypass(
            "org.lux.theintrodb-chapter-source\n  org.lux.douban , # comment\r\norg.lux.tmdb\norg.lux.tmdb\n",
        );
        assert_eq!(
            parsed,
            vec![
                "org.lux.theintrodb-chapter-source".to_owned(),
                "org.lux.douban".to_owned(),
                "org.lux.tmdb".to_owned(),
            ]
        );
        assert!(parse_plugin_proxy_bypass("   \n ").is_empty());
    }

    #[test]
    fn legacy_media_strategy_json_defaults_the_variant_cache_to_off() {
        let value = serde_json::json!({
            "metadataLanguage": "zh-CN",
            "imageLanguage": "zh-CN",
            "region": "CN",
            "scraperId": null,
            "applyScope": "NEW_CONTENT",
            "images": {
                "poster": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "thumbnailScrapingMode": "SCRAPER_FIRST",
                "disc": false,
                "wallpaper": false,
                "writeToMetadata": false,
                "maxBackdropCount": 1,
                "minDownloadWidth": 1280
            },
            "subtitles": {
                "autoDownload": false,
                "languages": ["zh-CN"],
                "forcedOnly": false,
                "hearingImpaired": false
            }
        });
        let settings: MediaStrategySettings = serde_json::from_value(value).expect("legacy json");
        assert_eq!(
            settings.images.variant_cache,
            ImageVariantCacheSettings::default()
        );
        assert!(!settings.images.variant_cache.enabled);
        assert_eq!(settings.images.variant_cache.max_files, 20_000);
        assert_eq!(
            settings.images.variant_cache.max_bytes,
            2 * 1024 * 1024 * 1024
        );
        assert_eq!(settings.images.variant_cache.concurrency, 2);
        assert!(validate_media_strategy(&settings));
    }

    #[test]
    fn variant_cache_ranges_are_validated() {
        let mut settings = MediaStrategySettings::default();
        assert!(validate_media_strategy(&settings));

        settings.images.variant_cache.max_files = 99;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.max_files = 1_000_001;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.max_files = 20_000;

        settings.images.variant_cache.max_bytes = 64 * 1024 * 1024 - 1;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.max_bytes = 64 * 1024 * 1024 * 1024 + 1;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.max_bytes = 2 * 1024 * 1024 * 1024;

        settings.images.variant_cache.concurrency = 0;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.concurrency = 5;
        assert!(!validate_media_strategy(&settings));
        settings.images.variant_cache.concurrency = 4;
        assert!(validate_media_strategy(&settings));
    }
}

#[cfg(test)]
mod image_level_tests {
    use super::*;

    fn policy(enabled: Option<bool>) -> ArtworkPolicySettings {
        ArtworkPolicySettings {
            enabled,
            ..ArtworkPolicySettings::default()
        }
    }

    #[test]
    fn legacy_image_settings_default_the_backdrop_switch_on() {
        let value = serde_json::json!({
            "metadataLanguage": "zh-CN",
            "imageLanguage": "zh-CN",
            "region": "CN",
            "scraperId": null,
            "applyScope": "NEW_CONTENT",
            "images": {
                "poster": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "thumbnailScrapingMode": "SCRAPER_FIRST",
                "disc": false,
                "wallpaper": false,
                "writeToMetadata": false,
                "maxBackdropCount": 1,
                "minDownloadWidth": 1280
            },
            "subtitles": {
                "autoDownload": false,
                "languages": ["zh-CN"],
                "forcedOnly": false,
                "hearingImpaired": false
            }
        });
        let settings: MediaStrategySettings = serde_json::from_value(value).expect("legacy json");
        assert!(settings.images.backdrop);
        assert!(settings.images.levels.is_empty());
        assert!(validate_media_strategy(&settings));
    }

    #[test]
    fn default_settings_keep_backdrops_on_and_artwork_off() {
        let settings = MediaStrategySettings::default();
        assert!(settings.images.backdrop);
        assert!(!settings.images.artwork);
        assert!(settings.images.levels.is_empty());
        assert!(validate_media_strategy(&settings));
    }

    #[test]
    fn empty_levels_are_omitted_from_serialized_settings() {
        let value = serde_json::to_value(MediaStrategySettings::default()).expect("serialize");
        assert!(value["images"].get("levels").is_none());
        assert_eq!(value["images"]["backdrop"], serde_json::Value::Bool(true));
    }

    #[test]
    fn legacy_min_width_keys_load_and_are_dropped_on_save() {
        let value = serde_json::json!({
            "metadataLanguage": "zh-CN",
            "imageLanguage": "zh-CN",
            "region": "CN",
            "scraperId": null,
            "applyScope": "NEW_CONTENT",
            "images": {
                "poster": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "disc": false,
                "wallpaper": false,
                "maxBackdropCount": 2,
                "minDownloadWidth": 1920,
                "levels": {
                    "movie": {
                        "artworks": {
                            "poster": {"overwrite": "FILL", "minWidth": 8193}
                        }
                    }
                }
            },
            "subtitles": {
                "autoDownload": false,
                "languages": ["zh-CN"],
                "forcedOnly": false,
                "hearingImpaired": false
            }
        });
        let settings: MediaStrategySettings =
            serde_json::from_value(value).expect("legacy min-width keys must still load");
        assert!(
            validate_media_strategy(&settings),
            "a removed width value must not invalidate the whole strategy"
        );

        let serialized = serde_json::to_value(&settings).expect("serialize");
        assert!(serialized["images"].get("minDownloadWidth").is_none());
        let poster = &serialized["images"]["levels"]["movie"]["artworks"]["poster"];
        assert_eq!(poster["overwrite"], "FILL");
        assert!(poster.get("minWidth").is_none());
    }

    #[test]
    fn valid_level_overrides_are_accepted() {
        let mut settings = MediaStrategySettings::default();
        settings.images.levels.insert(
            "episode".to_owned(),
            MediaImageLevelSettings {
                thumbnail_scraping_mode: Some("SCREENSHOT_FIRST".to_owned()),
                episode_image_policy: Some("LOCAL_SCREENSHOT".to_owned()),
                artworks: BTreeMap::from([(
                    "poster".to_owned(),
                    ArtworkPolicySettings {
                        enabled: Some(false),
                        sources: Some(vec!["SCRAPER".to_owned(), "SCREENSHOT".to_owned()]),
                        scraper_roles: Some(vec!["PRIMARY".to_owned()]),
                        overwrite: Some("FILL".to_owned()),
                        max_count: Some(1),
                        ..ArtworkPolicySettings::default()
                    },
                )]),
            },
        );
        settings.images.levels.insert(
            "season".to_owned(),
            MediaImageLevelSettings {
                artworks: BTreeMap::from([("backdrop".to_owned(), policy(Some(false)))]),
                ..MediaImageLevelSettings::default()
            },
        );
        assert!(validate_media_strategy(&settings));
    }

    #[test]
    fn unknown_levels_and_types_are_rejected() {
        let mut settings = MediaStrategySettings::default();
        settings
            .images
            .levels
            .insert("collection".to_owned(), MediaImageLevelSettings::default());
        assert!(!validate_media_strategy(&settings));

        let mut settings = MediaStrategySettings::default();
        settings.images.levels.insert(
            "movie".to_owned(),
            MediaImageLevelSettings {
                artworks: BTreeMap::from([("scene".to_owned(), policy(Some(true)))]),
                ..MediaImageLevelSettings::default()
            },
        );
        assert!(!validate_media_strategy(&settings));
    }

    #[test]
    fn invalid_override_values_are_rejected() {
        let invalid = [
            ArtworkPolicySettings {
                sources: Some(vec!["EMBEDDED".to_owned()]),
                ..ArtworkPolicySettings::default()
            },
            ArtworkPolicySettings {
                sources: Some(Vec::new()),
                ..ArtworkPolicySettings::default()
            },
            ArtworkPolicySettings {
                sources: Some(vec!["SCRAPER".to_owned(), "SCRAPER".to_owned()]),
                ..ArtworkPolicySettings::default()
            },
            ArtworkPolicySettings {
                scraper_roles: Some(vec!["FALLBACK".to_owned()]),
                ..ArtworkPolicySettings::default()
            },
            ArtworkPolicySettings {
                overwrite: Some("REPLACE".to_owned()),
                ..ArtworkPolicySettings::default()
            },
            ArtworkPolicySettings {
                max_count: Some(21),
                ..ArtworkPolicySettings::default()
            },
        ];
        for policy in invalid {
            let mut settings = MediaStrategySettings::default();
            settings.images.levels.insert(
                "movie".to_owned(),
                MediaImageLevelSettings {
                    artworks: BTreeMap::from([("poster".to_owned(), policy)]),
                    ..MediaImageLevelSettings::default()
                },
            );
            assert!(!validate_media_strategy(&settings));
        }
    }

    #[test]
    fn episode_image_policy_is_only_allowed_on_the_episode_level() {
        let mut settings = MediaStrategySettings::default();
        settings.images.levels.insert(
            "season".to_owned(),
            MediaImageLevelSettings {
                episode_image_policy: Some("NONE".to_owned()),
                ..MediaImageLevelSettings::default()
            },
        );
        assert!(!validate_media_strategy(&settings));

        let mut settings = MediaStrategySettings::default();
        settings.images.levels.insert(
            "episode".to_owned(),
            MediaImageLevelSettings {
                episode_image_policy: Some("SCRAPER_STILL".to_owned()),
                ..MediaImageLevelSettings::default()
            },
        );
        assert!(validate_media_strategy(&settings));
    }

    #[test]
    fn unknown_override_fields_are_rejected() {
        let raw = serde_json::json!({
            "artworks": { "poster": { "enable": true } }
        });
        assert!(serde_json::from_value::<MediaImageLevelSettings>(raw).is_err());
    }

    #[test]
    fn media_strategy_metadata_write_target_defaults_normalizes_and_validates() {
        let default = MediaStrategySettings::default();
        assert_eq!(default.metadata_write_target.as_deref(), Some("MEDIA_DIR"));
        assert!(!default.images.write_to_metadata);
        assert!(validate_media_strategy(&default));

        let make_legacy = |write_to_metadata: bool, explicit: Option<&str>| {
            let mut value =
                serde_json::to_value(MediaStrategySettings::default()).expect("default json");
            let obj = value.as_object_mut().expect("object");
            match explicit {
                Some(target) => {
                    obj.insert(
                        "metadataWriteTarget".to_owned(),
                        serde_json::Value::String(target.to_owned()),
                    );
                }
                None => {
                    obj.remove("metadataWriteTarget");
                }
            }
            obj.get_mut("images")
                .and_then(serde_json::Value::as_object_mut)
                .expect("images")
                .insert(
                    "writeToMetadata".to_owned(),
                    serde_json::Value::Bool(write_to_metadata),
                );
            serde_json::from_value::<MediaStrategySettings>(value).expect("parse strategy")
        };

        let mut legacy_true = make_legacy(true, None);
        assert!(validate_media_strategy(&legacy_true));
        legacy_true.normalize_metadata_write_target();
        assert_eq!(
            legacy_true.metadata_write_target.as_deref(),
            Some("MEDIA_DIR_AND_METADATA")
        );
        assert!(legacy_true.images.write_to_metadata);

        let mut legacy_false = make_legacy(false, None);
        assert!(validate_media_strategy(&legacy_false));
        legacy_false.normalize_metadata_write_target();
        assert_eq!(
            legacy_false.metadata_write_target.as_deref(),
            Some("MEDIA_DIR")
        );
        assert!(!legacy_false.images.write_to_metadata);

        let mut metadata_only = make_legacy(true, Some("METADATA_ONLY"));
        assert!(validate_media_strategy(&metadata_only));
        metadata_only.normalize_metadata_write_target();
        assert_eq!(
            metadata_only.metadata_write_target.as_deref(),
            Some("METADATA_ONLY")
        );
        assert!(!metadata_only.images.write_to_metadata);

        let invalid = MediaStrategySettings {
            metadata_write_target: Some("INVALID_TARGET".to_owned()),
            ..MediaStrategySettings::default()
        };
        assert!(!validate_media_strategy(&invalid));
    }
}

#[cfg(test)]
mod batched_admin_settings_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn read_admin_settings_batches_all_keys_into_a_single_database_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let (temp, database) = test_database().await?;
        let config_dir = temp.path().join("config");
        database.set_server_name("Studio Lux").await?;
        database
            .set_server_settings(
                88,
                900_000_000,
                &serde_json::to_string(&MediaStrategySettings::default())?,
                true,
                RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE,
            )
            .await?;
        database.set_user_deletion_grace_days(14).await?;
        database.set_user_activity_retention_days(30).await?;

        database.reset_query_count();
        let snapshot = read_admin_settings(&database, None, Some(&config_dir))
            .await
            .expect("batched admin settings");
        assert_eq!(
            database.query_count(),
            1,
            "read_admin_settings must read all server_settings keys in a single SQL query"
        );
        assert_eq!(snapshot.server_name, "Studio Lux");
        assert_eq!(snapshot.resume_played_percent, 88);
        assert_eq!(snapshot.resume_min_ticks, 900_000_000);
        assert!(snapshot.force_admin_library_order);
        assert_eq!(snapshot.user_deletion_grace_days, 14);
        assert_eq!(snapshot.user_activity_retention_days, 30);
        assert_eq!(
            snapshot.login_background_source,
            RECENTLY_ADDED_LOGIN_BACKGROUND_SOURCE
        );
        assert_eq!(snapshot.login_background_source_status, "READY");

        database.close().await;
        Ok(())
    }

    #[test]
    fn normalize_public_base_url_validates_and_trims_trailing_slash() {
        assert_eq!(
            normalize_public_base_url("https://lux.example.com/").expect("valid https url"),
            Some("https://lux.example.com".to_owned())
        );
        assert_eq!(
            normalize_public_base_url("  http://192.168.1.5:8096///  ").expect("valid http url"),
            Some("http://192.168.1.5:8096".to_owned())
        );
        assert_eq!(
            normalize_public_base_url("https://lux.example.com/sub/").expect("valid subpath url"),
            Some("https://lux.example.com/sub".to_owned())
        );
        assert_eq!(
            normalize_public_base_url("   ").expect("blank clears"),
            None
        );
        assert!(normalize_public_base_url("ftp://example.com").is_err());
        assert!(normalize_public_base_url("https://user:pass@example.com").is_err());
        assert!(normalize_public_base_url("https://example.com/?a=1").is_err());
        assert!(normalize_public_base_url("https://example.com/#frag").is_err());
    }
}
