pub mod cron;
pub mod danmaku_xml;
pub mod schema;

use std::{collections::BTreeMap, fmt, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::{Host, Url};

use crate::cron::validate_cron;
use crate::danmaku_xml::validate_danmaku_xml;

pub const PLUGIN_FORMAT_VERSION: u32 = 1;
pub const PLUGIN_FORMAT_VERSION_V2: u32 = 2;
pub const PLUGIN_API_VERSION: u32 = 1;
pub const PLUGIN_API_VERSION_V2: u32 = 2;
pub const PLUGIN_API_VERSION_V3: u32 = 3;
pub const PLUGIN_TRANSPORT_STDIO_JSONRPC: &str = "stdio-jsonrpc";
pub const PLUGIN_TRANSPORT_UDS_HTTP: &str = "uds-http";
pub const LUX_PLUGIN_MAGIC_ENV: &str = "LUX_PLUGIN_MAGIC";
pub const LUX_PLUGIN_MAGIC_VALUE: &str = "lux.uds.v1";
pub const HEXGATE_PLUGIN_MAGIC_ENV: &str = "HEXGATE_PLUGIN_MAGIC";
pub const HEXGATE_PLUGIN_MAGIC_VALUE: &str = "hexgate.vfs.v1";
pub const LUX_HOST_CALLBACK_TOKEN_ENV: &str = "LUX_HOST_CALLBACK_TOKEN";
pub const LUX_PLUGIN_STATE_DIR_ENV: &str = "LUX_PLUGIN_STATE_DIR";
pub const LUX_PLUGIN_STRM_SCHEME: &str = "lux-plugin";
pub const LUX_EDITION_STANDARD: &str = "lux";
pub const LUX_EDITION_HEXGATE: &str = "lux-hexgate";
pub const ALL_LUX_EDITIONS: [&str; 2] = [LUX_EDITION_STANDARD, LUX_EDITION_HEXGATE];

pub fn is_valid_lux_edition(value: &str) -> bool {
    ALL_LUX_EDITIONS.contains(&value)
}

/// Returns whether a plugin declaring `compatible_editions` can run on `edition`.
///
/// An omitted/empty list means universal compatibility with every Lux edition so legacy
/// manifests and store entries stay backward-compatible.
pub fn editions_support(compatible_editions: &[String], edition: &str) -> bool {
    compatible_editions.is_empty() || compatible_editions.iter().any(|entry| entry == edition)
}
pub const PLUGIN_CATEGORY_SCRAPER: &str = "SCRAPER";
pub const PLUGIN_CATEGORY_MEDIA: &str = "MEDIA";
pub const PLUGIN_CATEGORY_NETWORK: &str = "NETWORK";
pub const PLUGIN_CATEGORY_NOTIFICATION: &str = "NOTIFICATION";
pub const PLUGIN_CATEGORY_MIGRATION: &str = "MIGRATION";
pub const PLUGIN_CATEGORY_UTILITY: &str = "UTILITY";
pub const PLUGIN_CATEGORY_AUTOMATION: &str = "AUTOMATION";
pub const PLUGIN_CATEGORY_INTEGRATION: &str = "INTEGRATION";
pub const PLUGIN_CATEGORY_STORAGE: &str = "STORAGE";
pub const PLUGIN_CATEGORY_SOURCE: &str = "SOURCE";
pub const PLUGIN_CATEGORY_DOWNLOADER: &str = "DOWNLOADER";
pub const PLUGIN_TYPE_MEDIA_PROBE: &str = "media_probe";
pub const PLUGIN_TYPE_IP_LOCATION: &str = "ip_location";
pub const PLUGIN_TYPE_STRM_RESOLVER: &str = "strm_resolver";
pub const PLUGIN_TYPE_CHAPTER_DETECTOR: &str = "chapter_detector";
pub const PLUGIN_TYPE_NOTIFICATION: &str = "notification";
pub const PLUGIN_TYPE_DATA_MIGRATION: &str = "data_migration";
pub const PLUGIN_TYPE_DANMAKU: &str = "danmaku";
pub const PLUGIN_TYPE_SUBTITLE: &str = "subtitle";
pub const PLUGIN_TYPE_LOGIN_BACKGROUND: &str = "login_background";
pub const PLUGIN_TYPE_GENERAL: &str = "general";
pub const PLUGIN_TYPE_VFS_STORAGE: &str = "vfs_storage";
pub const PLUGIN_TYPE_VFS_SOURCE: &str = "vfs_source";
pub const PLUGIN_TYPE_VFS_DOWNLOADER: &str = "vfs_downloader";
pub const VFS_STORAGE_CAPABILITY: &str = "vfs.storage";
pub const VFS_SOURCE_CAPABILITY: &str = "vfs.source";
pub const VFS_DOWNLOADER_CAPABILITY: &str = "vfs.downloader";
pub const EVENTS_SUBSCRIBE_CAPABILITY: &str = "events.subscribe";
pub const TASKS_RUN_CAPABILITY: &str = "tasks.run";
pub const SUBTITLE_SEARCH_CAPABILITY: &str = "subtitle.search";
pub const SUBTITLE_DOWNLOAD_CAPABILITY: &str = "subtitle.download";
pub const UI_PANEL_CAPABILITY: &str = "ui.panel";
pub const HTTP_PUBLIC_WEBHOOK_CAPABILITY: &str = "http.public_webhook";
pub const QUOTA_CHARGE_HOOK_CAPABILITY: &str = "quota.charge_hook";
pub const PLUGIN_TASK_TYPE_PREFIX: &str = "PLUGIN_TASK:";
pub const HOST_API_KV_SELF: &str = "kv.self";
pub const HOST_API_CATALOG_READ: &str = "catalog.read";
pub const HOST_API_PLAYBACK_READ: &str = "playback.read";
pub const HOST_API_PLAYBACK_WRITE: &str = "playback.write";
pub const HOST_API_SIDECAR_SUBTITLE_WRITE: &str = "sidecar.subtitle.write";
pub const HOST_API_SIDECAR_DANMAKU_WRITE: &str = "sidecar.danmaku.write";
pub const HOST_API_METADATA_CHAPTERS_WRITE: &str = "metadata.chapters.write";
pub const HOST_API_METADATA_RATINGS_WRITE: &str = "metadata.ratings.write";
pub const HOST_API_TASK_PROGRESS: &str = "task.progress";
pub const HOST_API_STRM_WRITE: &str = "strm.write";
pub const HOST_API_METADATA_READ: &str = "metadata.read";
pub const HOST_API_USERS_READ: &str = "users.read";
pub const HOST_API_USERS_LIFECYCLE: &str = "users.lifecycle";
pub const HOST_API_NOTIFICATIONS_SEND: &str = "notifications.send";
pub const HOST_API_RUNTIME_PUBLIC_URL: &str = "runtime.public_url";
pub const HOST_API_ORGANIZER_NAMING_READ: &str = "organizer.naming.read";
pub const HOST_API_P115_PROXY: &str = "p115.proxy";
pub const HOST_API_HEXPOOL_PROBE_PROXY: &str = "hexpool.probe.proxy";
pub const ALL_HOST_API_PERMISSIONS: [&str; 18] = [
    HOST_API_KV_SELF,
    HOST_API_CATALOG_READ,
    HOST_API_PLAYBACK_READ,
    HOST_API_PLAYBACK_WRITE,
    HOST_API_SIDECAR_SUBTITLE_WRITE,
    HOST_API_SIDECAR_DANMAKU_WRITE,
    HOST_API_METADATA_CHAPTERS_WRITE,
    HOST_API_METADATA_RATINGS_WRITE,
    HOST_API_TASK_PROGRESS,
    HOST_API_STRM_WRITE,
    HOST_API_METADATA_READ,
    HOST_API_USERS_READ,
    HOST_API_USERS_LIFECYCLE,
    HOST_API_NOTIFICATIONS_SEND,
    HOST_API_RUNTIME_PUBLIC_URL,
    HOST_API_ORGANIZER_NAMING_READ,
    HOST_API_P115_PROXY,
    HOST_API_HEXPOOL_PROBE_PROXY,
];
pub const MAX_SUBTITLE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_PLUGIN_STRM_CONTENT_BYTES: usize = 8 * 1024;
pub const MAX_PLUGIN_STRM_SCAN_PATHS: usize = 500;
pub const MAX_PLUGIN_STRM_USER_AGENT_BYTES: usize = 512;
pub const MAX_PLUGIN_UI_REQUEST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PLUGIN_UI_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_PLUGIN_WEBHOOK_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_PLUGIN_WEBHOOK_RESPONSE_BYTES: usize = 256 * 1024;
pub const MAX_PLUGIN_UI_MOUNTS: usize = 16;
pub const MAX_PLUGIN_PUBLIC_WEBHOOKS: usize = 16;
pub const PLUGIN_UI_MOUNT_ADMIN_NAV: &str = "admin_nav";
pub const PLUGIN_UI_MOUNT_ADMIN_USER_DETAIL: &str = "admin_user_detail_section";
pub const PLUGIN_UI_MOUNT_USER_PORTAL_NAV: &str = "user_portal_nav";
pub const PLUGIN_UI_MOUNT_PUBLIC_PAGE: &str = "public_page";
pub const ALL_PLUGIN_UI_MOUNT_PLACEMENTS: [&str; 4] = [
    PLUGIN_UI_MOUNT_ADMIN_NAV,
    PLUGIN_UI_MOUNT_ADMIN_USER_DETAIL,
    PLUGIN_UI_MOUNT_USER_PORTAL_NAV,
    PLUGIN_UI_MOUNT_PUBLIC_PAGE,
];
pub const MAX_PLUGIN_ICON_BYTES: usize = 512 * 1024;
pub const MAX_PLUGIN_ICON_PATH_BYTES: usize = 256;
pub const ALLOWED_PLUGIN_ICON_EXTENSIONS: [&str; 6] = ["svg", "png", "webp", "jpg", "jpeg", "ico"];
pub const ALLOWED_SUBTITLE_FORMATS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
pub const ALL_SUBSCRIBABLE_EVENTS: [&str; 10] = [
    "MEDIA_ADDED",
    "MEDIA_REMOVED",
    "METADATA_UPDATED",
    "SCAN_COMPLETED",
    "SCAN_FAILED",
    "JOB_FAILED",
    "PLAYBACK_STARTED",
    "PLAYBACK_PAUSED",
    "PLAYBACK_PROGRESS",
    "PLAYBACK_STOPPED",
];
pub const MAX_PLUGIN_KV_KEY_CHARS: usize = 256;
pub const MAX_PLUGIN_KV_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_PLUGIN_KV_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const PLUGIN_CONFIG_CHANGED_METHOD: &str = "plugin.config_changed";
pub const EVENT_DISPATCH_METHOD: &str = "event.dispatch";
pub const TASK_RUN_METHOD: &str = "task.run";
pub const TASK_CANCEL_METHOD: &str = "task.cancel";
pub const HOST_KV_GET_METHOD: &str = "host.kv.get";
pub const HOST_KV_SET_METHOD: &str = "host.kv.set";
pub const HOST_KV_DELETE_METHOD: &str = "host.kv.delete";
pub const HOST_KV_LIST_METHOD: &str = "host.kv.list";
pub const HOST_LIBRARY_LIST_METHOD: &str = "host.library.list";
pub const HOST_ITEM_GET_METHOD: &str = "host.item.get";
pub const HOST_ITEM_LIST_METHOD: &str = "host.item.list";
pub const HOST_PLAYBACK_USER_STATE_METHOD: &str = "host.playback.userState";
pub const HOST_PLAYBACK_MARK_PLAYED_METHOD: &str = "host.playback.markPlayed";
pub const HOST_PLAYBACK_UPDATE_PROGRESS_METHOD: &str = "host.playback.updateProgress";
pub const HOST_SIDECAR_WRITE_SUBTITLE_METHOD: &str = "host.sidecar.writeSubtitle";
pub const HOST_SIDECAR_WRITE_DANMAKU_METHOD: &str = "host.sidecar.writeDanmaku";
pub const HOST_ITEM_UPSERT_CHAPTERS_METHOD: &str = "host.item.upsertChapters";
pub const HOST_ITEM_UPSERT_RATINGS_METHOD: &str = "host.item.upsertRatings";
pub const HOST_TASK_REPORT_PROGRESS_METHOD: &str = "host.task.reportProgress";
pub const HOST_STRM_UPSERT_METHOD: &str = "host.strm.upsert";
pub const HOST_STRM_DELETE_METHOD: &str = "host.strm.delete";
pub const HOST_STRM_TRIGGER_SCAN_METHOD: &str = "host.strm.triggerScan";
pub const HOST_METADATA_SEARCH_METHOD: &str = "host.metadata.search";
pub const HOST_USERS_GET_METHOD: &str = "host.users.get";
pub const HOST_USERS_LIST_METHOD: &str = "host.users.list";
pub const HOST_USERS_RESOLVE_BY_USERNAME_METHOD: &str = "host.users.resolveByUsername";
pub const HOST_USERS_CREATE_METHOD: &str = "host.users.create";
pub const HOST_USERS_SET_EXPIRATION_METHOD: &str = "host.users.setExpiration";
pub const HOST_USERS_SET_BAN_STATE_METHOD: &str = "host.users.setBanState";
pub const HOST_USERS_SET_GROUP_METHOD: &str = "host.users.setGroup";
pub const HOST_NOTIFICATIONS_SEND_METHOD: &str = "host.notifications.send";
pub const HOST_RUNTIME_PUBLIC_BASE_URL_METHOD: &str = "host.runtime.getPublicBaseUrl";
pub const HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD: &str = "host.organizer.getNamingConfig";
pub const HOST_P115_LIST_ACCOUNTS_METHOD: &str = "host.p115.listAccounts";
pub const HOST_P115_GET_ACCOUNT_PROFILE_METHOD: &str = "host.p115.getAccountProfile";
pub const HOST_P115_CREATE_DIR_METHOD: &str = "host.p115.createDir";
pub const HOST_P115_LIST_SHARE_RECURSIVE_METHOD: &str = "host.p115.listShareRecursive";
pub const HOST_P115_SHARE_RECEIVE_METHOD: &str = "host.p115.shareReceive";
pub const HOST_P115_SHARE_SEND_METHOD: &str = "host.p115.shareSend";
pub const HOST_P115_LIST_DIR_FILES_METHOD: &str = "host.p115.listDirFiles";
pub const HOST_P115_LIST_DIR_ENTRIES_METHOD: &str = "host.p115.listDirEntries";
pub const HOST_P115_LIST_DIR_RECURSIVE_METHOD: &str = "host.p115.listDirRecursive";
pub const HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD: &str = "host.p115.resolveDownloadUrl";
pub const HOST_P115_DELETE_FILES_METHOD: &str = "host.p115.deleteFiles";
pub const HOST_P115_CLEAN_RECYCLE_BIN_METHOD: &str = "host.p115.cleanRecycleBin";
pub const HOST_HEXPOOL_PROBE_STATUS_METHOD: &str = "host.hexpool.probeStatus";
pub const HOST_HEXPOOL_PROBE_STATS_METHOD: &str = "host.hexpool.probeStats";
pub const HOST_HEXPOOL_PROBE_LOOKUP_METHOD: &str = "host.hexpool.probeLookup";
pub const HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD: &str = "host.hexpool.probeBatchLookup";
pub const HOST_HEXPOOL_PROBE_SUBMIT_METHOD: &str = "host.hexpool.probeSubmit";
pub const QUOTA_RESERVE_METHOD: &str = "quota.reserve";
pub const QUOTA_COMMIT_METHOD: &str = "quota.commit";
pub const QUOTA_REFUND_METHOD: &str = "quota.refund";
pub const QUOTA_BALANCE_METHOD: &str = "quota.balance";
pub const SUBTITLE_SEARCH_METHOD: &str = "subtitle.search";
pub const SUBTITLE_DOWNLOAD_METHOD: &str = "subtitle.download";
pub const HOST_PERMISSION_DENIED_CODE: &str = "HOST_PERMISSION_DENIED";
pub const HOST_QUOTA_EXCEEDED_CODE: &str = "HOST_QUOTA_EXCEEDED";
pub const HOST_RPC_NOT_ENABLED_CODE: &str = "HOST_RPC_NOT_ENABLED";
pub const HOST_RPC_BUSY_CODE: &str = "HOST_RPC_BUSY";
pub const MEDIA_PROBE_CAPABILITY: &str = "media.probe";
/// Optional capability declared by a cache-backed `media_probe` plugin to receive asynchronous
/// fire-and-forget `media.probe.report` callbacks after Lux falls back to its built-in container
/// probe (ADR-062).
pub const MEDIA_PROBE_REPORT_CAPABILITY: &str = "media.probe.report";
pub const MEDIA_PROBE_REPORT_METHOD: &str = "media.probe.report";
/// Standard RPC error code returned by a `media_probe` plugin (such as a remote metadata cache
/// lookup plugin) to indicate a cache miss so Lux falls back to its built-in container probe.
pub const MEDIA_PROBE_CACHE_MISS_ERROR_CODE: &str = "MEDIA_PROBE_CACHE_MISS";
pub const IP_LOCATION_CAPABILITY: &str = "ip.location";
pub const STRM_RESOLVE_CAPABILITY: &str = "strm.resolve";
pub const CHAPTER_DETECT_CAPABILITY: &str = "chapters.detect";
pub const CHAPTER_LOOKUP_CAPABILITY: &str = "chapters.lookup";
pub const MEDIA_SOURCE_KIND_LOCAL_FILE: &str = "LOCAL_FILE";
pub const MEDIA_SOURCE_KIND_STRM_URL: &str = "STRM_URL";
pub const NOTIFICATION_SEND_CAPABILITY: &str = "notification.send";
pub const DANMAKU_MATCH_CAPABILITY: &str = "danmaku.match";
/// Optional manual-match capabilities (ADR-052 P4). A danmaku plugin either declares both or
/// neither; a plugin that only declares `danmaku.match` keeps the automatic matching contract.
pub const DANMAKU_SEARCH_CAPABILITY: &str = "danmaku.search";
pub const DANMAKU_FETCH_CAPABILITY: &str = "danmaku.fetch";
pub const LOGIN_BACKGROUND_GET_CAPABILITY: &str = "login_background.get";
pub const EMBY_MIGRATION_CAPABILITY: &str = "migration.emby";
pub const EMBY_ROUTE_CAPABILITY: &str = "emby.route";
pub const METADATA_SEARCH_CAPABILITY: &str = "metadata.search";
pub const METADATA_GET_CAPABILITY: &str = "metadata.get";
pub const METADATA_BUNDLE_CAPABILITY: &str = "metadata.bundle";
pub const METADATA_IMAGES_CAPABILITY: &str = "metadata.images";
pub const METADATA_CREDITS_CAPABILITY: &str = "metadata.credits";
pub const METADATA_EXTERNAL_IDS_CAPABILITY: &str = "metadata.externalIds";
pub const METADATA_TRAILERS_CAPABILITY: &str = "metadata.trailers";
/// The only plugin type allowed to declare a `ratings.*` capability.
pub const PLUGIN_TYPE_METADATA: &str = "metadata";
/// Rating lookup capabilities of a read-only ratings plugin.
///
/// The plugin that declares them (`org.lux.trakt-ratings`) is a `type: metadata` plugin, but it
/// deliberately does not implement `metadata.search`, so it is not a scraper.
pub const RATINGS_LOOKUP_CAPABILITY: &str = "ratings.lookup";
pub const RATINGS_BATCH_CAPABILITY: &str = "ratings.batch";
pub const RATINGS_SEARCH_CAPABILITY: &str = "ratings.search";
pub const PLUGIN_HELLO_METHOD: &str = "plugin.hello";
pub const PLUGIN_HEALTH_METHOD: &str = "plugin.health";
pub const PLUGIN_SHUTDOWN_METHOD: &str = "plugin.shutdown";
pub const STRM_RESOLVE_METHOD: &str = "strm.resolve";
pub const CHAPTER_DETECT_METHOD: &str = "chapters.detect";
pub const CHAPTER_LOOKUP_METHOD: &str = "chapters.lookup";
pub const NOTIFICATION_SEND_METHOD: &str = "notification.send";
pub const DANMAKU_MATCH_METHOD: &str = "danmaku.match";
pub const DANMAKU_SEARCH_METHOD: &str = "danmaku.search";
pub const DANMAKU_FETCH_METHOD: &str = "danmaku.fetch";
pub const LOGIN_BACKGROUND_GET_METHOD: &str = "login_background.get";
pub const UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID: &str = "org.lux.login-background";
pub const LOGIN_BACKGROUND_CUSTOM_IMAGE_PATH: &str = "/api/v1/auth/login-background/custom-image";
pub const MAX_LOGIN_BACKGROUND_RESULT_BYTES: usize = 256 * 1024;
pub const MAX_LOGIN_BACKGROUND_ITEMS: usize = 40;
pub const MAX_LOGIN_BACKGROUND_IMAGE_URL_BYTES: usize = 2048;
pub const MIGRATION_TEST_METHOD: &str = "migration.test";
pub const MIGRATION_LIST_USERS_METHOD: &str = "migration.list_users";
pub const MIGRATION_LIST_ITEMS_METHOD: &str = "migration.list_items";
pub const MIGRATION_USER_STATE_METHOD: &str = "migration.user_state";
pub const MIGRATION_PERSON_FAVORITES_METHOD: &str = "migration.person_favorites";
pub const MIGRATION_AUTHENTICATE_USER_METHOD: &str = "migration.authenticate_user";
pub const CHAPTER_FINGERPRINT_SAMPLE_RATE: u32 = 11_025;
pub const CHAPTER_FINGERPRINT_POINT_DURATION_TICKS: i64 = 1_238_095;
pub const CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES: &str = "media-libraries";
/// Manifest key of the notification target credential.
///
/// A notification plugin may declare exactly one `sensitive` password field with this key. The host
/// never forwards the value in `config` or stores it in the non-secret provider configuration: it
/// keeps the value as the target secret and passes it through the controlled RPC `secret` field.
pub const SECRET_CONFIG_FIELD_KEY: &str = "secret";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub format_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub version: String,
    pub api_version: u32,
    pub runtime: PluginRuntime,
    #[serde(rename = "type")]
    pub plugin_type: String,
    #[serde(default = "default_plugin_category")]
    pub category: String,
    #[serde(default)]
    pub provider_key: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub supported_item_types: Vec<String>,
    #[serde(default)]
    pub supported_media_source_kinds: Vec<String>,
    /// Lux editions this plugin is compatible with (`"lux"`, `"lux-hexgate"`).
    /// Empty or omitted means universal compatibility across all editions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compatible_editions: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribed_events: Vec<String>,
    #[serde(default)]
    pub emby_routes: Vec<PluginEmbyRoute>,
    #[serde(default)]
    pub config_fields: Vec<PluginConfigField>,
    #[serde(default)]
    pub scheduled_tasks: Vec<PluginScheduledTask>,
    #[serde(default)]
    pub permissions: PluginPermissions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_panel: Option<PluginUiPanelConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_mounts: Vec<PluginUiMount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_webhooks: Vec<PluginPublicWebhook>,
    #[serde(default)]
    pub files: Vec<PluginFile>,
    /// Recorded plugin signature metadata.
    ///
    /// Lux does not verify plugin signatures: the first release deliberately ships no signing
    /// authority or trust store, so a signature must not be read as a security guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<PluginSignature>,
}

impl PluginManifest {
    pub fn from_value(value: Value) -> Result<Self, PluginManifestError> {
        let manifest: Self = serde_json::from_value(value)
            .map_err(|error| PluginManifestError::Invalid(error.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The manifest field that declares the notification target credential.
    pub fn secret_config_field(&self) -> Option<&PluginConfigField> {
        self.config_fields
            .iter()
            .find(|field| field.key == SECRET_CONFIG_FIELD_KEY)
    }

    pub fn supports_edition(&self, edition: &str) -> bool {
        editions_support(&self.compatible_editions, edition)
    }

    pub fn validate(&self) -> Result<(), PluginManifestError> {
        if !matches!(
            self.format_version,
            PLUGIN_FORMAT_VERSION | PLUGIN_FORMAT_VERSION_V2
        ) {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported formatVersion {}",
                self.format_version
            )));
        }
        if !matches!(
            self.api_version,
            PLUGIN_API_VERSION | PLUGIN_API_VERSION_V2 | PLUGIN_API_VERSION_V3
        ) {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported apiVersion {}",
                self.api_version
            )));
        }
        let is_v2 = self.api_version >= PLUGIN_API_VERSION_V2;
        validate_identifier("id", &self.id, 128)?;
        validate_text("name", &self.name, 256)?;
        validate_semver(&self.version)?;
        validate_identifier("category", &self.category, 64)?;
        if let Some(provider_key) = self.provider_key.as_deref() {
            validate_identifier("providerKey", provider_key, 64)?;
        }
        if let Some(icon) = self.icon.as_deref() {
            validate_plugin_icon_path(icon)?;
        }
        if self.plugin_type != PLUGIN_TYPE_LOGIN_BACKGROUND {
            if self
                .capabilities
                .iter()
                .any(|capability| capability == LOGIN_BACKGROUND_GET_CAPABILITY)
            {
                return Err(PluginManifestError::Invalid(
                    "only login_background plugins may declare login_background.get".to_owned(),
                ));
            }
            if !self.permissions.image_hosts.is_empty() {
                return Err(PluginManifestError::Invalid(
                    "only login_background plugins may declare imageHosts".to_owned(),
                ));
            }
        }
        match self.plugin_type.as_str() {
            PLUGIN_TYPE_METADATA => {}
            PLUGIN_TYPE_LOGIN_BACKGROUND => {
                if self.category != PLUGIN_CATEGORY_UTILITY {
                    return Err(PluginManifestError::Invalid(
                        "login background plugins must use the UTILITY category".to_owned(),
                    ));
                }
                if self.capabilities.as_slice() != [LOGIN_BACKGROUND_GET_CAPABILITY] {
                    return Err(PluginManifestError::Invalid(
                        "login background plugins must declare only login_background.get"
                            .to_owned(),
                    ));
                }
                if self.permissions.image_hosts.is_empty() {
                    return Err(PluginManifestError::Invalid(
                        "login background plugins must declare imageHosts".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_MEDIA_PROBE => {
                if self.category != PLUGIN_CATEGORY_MEDIA {
                    return Err(PluginManifestError::Invalid(
                        "media probe plugins must use the MEDIA category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == MEDIA_PROBE_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "media probe plugins must declare media.probe".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_IP_LOCATION => {
                if self.category != PLUGIN_CATEGORY_NETWORK {
                    return Err(PluginManifestError::Invalid(
                        "ip location plugins must use the NETWORK category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == IP_LOCATION_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "ip location plugins must declare ip.location".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_STRM_RESOLVER => {
                if self.category != PLUGIN_CATEGORY_MEDIA {
                    return Err(PluginManifestError::Invalid(
                        "STRM resolver plugins must use the MEDIA category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == STRM_RESOLVE_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "STRM resolver plugins must declare strm.resolve".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_CHAPTER_DETECTOR => {
                if self.category != PLUGIN_CATEGORY_MEDIA {
                    return Err(PluginManifestError::Invalid(
                        "chapter detector plugins must use the MEDIA category".to_owned(),
                    ));
                }
                if !self.capabilities.iter().any(|capability| {
                    capability == CHAPTER_DETECT_CAPABILITY
                        || capability == CHAPTER_LOOKUP_CAPABILITY
                }) {
                    return Err(PluginManifestError::Invalid(
                        "chapter detector plugins must declare chapters.detect or chapters.lookup"
                            .to_owned(),
                    ));
                }
                let has_detect = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == CHAPTER_DETECT_CAPABILITY);
                let has_lookup = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == CHAPTER_LOOKUP_CAPABILITY);
                if has_detect == has_lookup {
                    return Err(PluginManifestError::Invalid(
                        "chapter detector plugins must declare exactly one chapter capability"
                            .to_owned(),
                    ));
                }
                if self.supported_media_source_kinds.is_empty() {
                    return Err(PluginManifestError::Invalid(
                        "chapter detector plugins must declare supportedMediaSourceKinds"
                            .to_owned(),
                    ));
                }
                if has_detect
                    && self
                        .supported_media_source_kinds
                        .iter()
                        .any(|source_kind| source_kind != MEDIA_SOURCE_KIND_LOCAL_FILE)
                {
                    return Err(PluginManifestError::Invalid(
                        "chapters.detect plugins currently support only LOCAL_FILE".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_NOTIFICATION => {
                if self.category != PLUGIN_CATEGORY_NOTIFICATION {
                    return Err(PluginManifestError::Invalid(
                        "notification plugins must use the NOTIFICATION category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == NOTIFICATION_SEND_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "notification plugins must declare notification.send".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_DANMAKU => {
                if self.category != PLUGIN_CATEGORY_MEDIA {
                    return Err(PluginManifestError::Invalid(
                        "danmaku plugins must use the MEDIA category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == DANMAKU_MATCH_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "danmaku plugins must declare danmaku.match".to_owned(),
                    ));
                }
                for capability in &self.capabilities {
                    if capability.starts_with("danmaku.")
                        && !matches!(
                            capability.as_str(),
                            DANMAKU_MATCH_CAPABILITY
                                | DANMAKU_SEARCH_CAPABILITY
                                | DANMAKU_FETCH_CAPABILITY
                        )
                    {
                        return Err(PluginManifestError::Invalid(format!(
                            "unsupported danmaku capability: {capability}"
                        )));
                    }
                }
                let declares_search = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == DANMAKU_SEARCH_CAPABILITY);
                let declares_fetch = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == DANMAKU_FETCH_CAPABILITY);
                if declares_search != declares_fetch {
                    return Err(PluginManifestError::Invalid(
                        "danmaku plugins must declare danmaku.search and danmaku.fetch together"
                            .to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_SUBTITLE => {
                if !is_v2 {
                    return Err(PluginManifestError::Invalid(
                        "subtitle plugins require apiVersion 2".to_owned(),
                    ));
                }
                if self.category != PLUGIN_CATEGORY_MEDIA {
                    return Err(PluginManifestError::Invalid(
                        "subtitle plugins must use the MEDIA category".to_owned(),
                    ));
                }
                let declares_search = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == SUBTITLE_SEARCH_CAPABILITY);
                let declares_download = self
                    .capabilities
                    .iter()
                    .any(|capability| capability == SUBTITLE_DOWNLOAD_CAPABILITY);
                if !declares_search || !declares_download {
                    return Err(PluginManifestError::Invalid(
                        "subtitle plugins must declare both subtitle.search and subtitle.download"
                            .to_owned(),
                    ));
                }
                for capability in &self.capabilities {
                    if capability.starts_with("subtitle.")
                        && !matches!(
                            capability.as_str(),
                            SUBTITLE_SEARCH_CAPABILITY | SUBTITLE_DOWNLOAD_CAPABILITY
                        )
                    {
                        return Err(PluginManifestError::Invalid(format!(
                            "unsupported subtitle capability: {capability}"
                        )));
                    }
                }
            }
            PLUGIN_TYPE_DATA_MIGRATION => {
                if self.category != PLUGIN_CATEGORY_MIGRATION {
                    return Err(PluginManifestError::Invalid(
                        "data migration plugins must use the MIGRATION category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == EMBY_MIGRATION_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "data migration plugins must declare migration.emby".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_GENERAL => {
                if !is_v2 {
                    return Err(PluginManifestError::Invalid(
                        "general plugins require apiVersion 2".to_owned(),
                    ));
                }
                if !matches!(
                    self.category.as_str(),
                    PLUGIN_CATEGORY_AUTOMATION
                        | PLUGIN_CATEGORY_UTILITY
                        | PLUGIN_CATEGORY_MEDIA
                        | PLUGIN_CATEGORY_INTEGRATION
                ) {
                    return Err(PluginManifestError::Invalid(
                        "general plugins must use AUTOMATION, UTILITY, MEDIA, or INTEGRATION category"
                            .to_owned(),
                    ));
                }
                if self.capabilities.is_empty() {
                    return Err(PluginManifestError::Invalid(
                        "general plugins must declare at least one capability".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_VFS_STORAGE => {
                if self.category != PLUGIN_CATEGORY_STORAGE {
                    return Err(PluginManifestError::Invalid(
                        "vfs_storage plugins must use the STORAGE category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == VFS_STORAGE_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "vfs_storage plugins must declare vfs.storage".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_VFS_SOURCE => {
                if self.category != PLUGIN_CATEGORY_SOURCE {
                    return Err(PluginManifestError::Invalid(
                        "vfs_source plugins must use the SOURCE category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == VFS_SOURCE_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "vfs_source plugins must declare vfs.source".to_owned(),
                    ));
                }
            }
            PLUGIN_TYPE_VFS_DOWNLOADER => {
                if self.category != PLUGIN_CATEGORY_DOWNLOADER {
                    return Err(PluginManifestError::Invalid(
                        "vfs_downloader plugins must use the DOWNLOADER category".to_owned(),
                    ));
                }
                if !self
                    .capabilities
                    .iter()
                    .any(|capability| capability == VFS_DOWNLOADER_CAPABILITY)
                {
                    return Err(PluginManifestError::Invalid(
                        "vfs_downloader plugins must declare vfs.downloader".to_owned(),
                    ));
                }
            }
            _ => {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported plugin type: {}",
                    self.plugin_type
                )));
            }
        }
        let declares_events = self
            .capabilities
            .iter()
            .any(|capability| capability == EVENTS_SUBSCRIBE_CAPABILITY);
        let declares_tasks = self
            .capabilities
            .iter()
            .any(|capability| capability == TASKS_RUN_CAPABILITY);
        if !is_v2 && (declares_events || declares_tasks) {
            return Err(PluginManifestError::Invalid(
                "events.subscribe and tasks.run capabilities require apiVersion 2".to_owned(),
            ));
        }
        if !is_v2 && !self.subscribed_events.is_empty() {
            return Err(PluginManifestError::Invalid(
                "subscribedEvents requires apiVersion 2".to_owned(),
            ));
        }
        if !self.subscribed_events.is_empty() && !declares_events {
            return Err(PluginManifestError::Invalid(
                "subscribedEvents requires the events.subscribe capability".to_owned(),
            ));
        }
        if declares_events && self.subscribed_events.is_empty() {
            return Err(PluginManifestError::Invalid(
                "events.subscribe requires at least one entry in subscribedEvents".to_owned(),
            ));
        }
        if self.subscribed_events.len() > ALL_SUBSCRIBABLE_EVENTS.len() {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many subscribedEvents".to_owned(),
            ));
        }
        let mut seen_events = std::collections::HashSet::new();
        for event in &self.subscribed_events {
            if !ALL_SUBSCRIBABLE_EVENTS.contains(&event.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported subscribed event: {event}"
                )));
            }
            if !seen_events.insert(event.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate subscribed event: {event}"
                )));
            }
        }
        validate_ratings_capabilities(&self.capabilities, &self.plugin_type)?;
        self.runtime.validate()?;
        let declares_ui_panel = self
            .capabilities
            .iter()
            .any(|capability| capability == UI_PANEL_CAPABILITY);
        if declares_ui_panel {
            if self.api_version < PLUGIN_API_VERSION_V3
                || !self.runtime.is_uds_http(self.api_version)
            {
                return Err(PluginManifestError::Invalid(
                    "ui.panel capability requires apiVersion 3 with uds-http transport".to_owned(),
                ));
            }
        } else if self.ui_panel.is_some() || !self.ui_mounts.is_empty() {
            return Err(PluginManifestError::Invalid(
                "uiPanel and uiMounts require the ui.panel capability".to_owned(),
            ));
        }
        if let Some(panel) = &self.ui_panel {
            panel.validate()?;
        }
        if self.ui_mounts.len() > MAX_PLUGIN_UI_MOUNTS {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many uiMounts".to_owned(),
            ));
        }
        let mut seen_mount_ids = std::collections::HashSet::new();
        let mut seen_public_slugs = std::collections::HashSet::new();
        for mount in &self.ui_mounts {
            mount.validate()?;
            if !seen_mount_ids.insert(mount.id.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate uiMount id: {}",
                    mount.id
                )));
            }
            if let Some(slug) = mount.public_slug.as_deref()
                && !seen_public_slugs.insert(slug)
            {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate uiMount publicSlug: {slug}"
                )));
            }
        }
        let declares_public_webhook = self
            .capabilities
            .iter()
            .any(|capability| capability == HTTP_PUBLIC_WEBHOOK_CAPABILITY);
        if declares_public_webhook {
            if self.api_version < PLUGIN_API_VERSION_V3
                || !self.runtime.is_uds_http(self.api_version)
            {
                return Err(PluginManifestError::Invalid(
                    "http.public_webhook capability requires apiVersion 3 with uds-http transport"
                        .to_owned(),
                ));
            }
            if self.public_webhooks.is_empty() {
                return Err(PluginManifestError::Invalid(
                    "http.public_webhook requires at least one entry in publicWebhooks".to_owned(),
                ));
            }
        } else if !self.public_webhooks.is_empty() {
            return Err(PluginManifestError::Invalid(
                "publicWebhooks require the http.public_webhook capability".to_owned(),
            ));
        }
        if self.public_webhooks.len() > MAX_PLUGIN_PUBLIC_WEBHOOKS {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many publicWebhooks".to_owned(),
            ));
        }
        let mut seen_webhook_ids = std::collections::HashSet::new();
        for webhook in &self.public_webhooks {
            webhook.validate()?;
            if !seen_webhook_ids.insert(webhook.id.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate publicWebhook id: {}",
                    webhook.id
                )));
            }
        }
        let declares_quota_hook = self
            .capabilities
            .iter()
            .any(|capability| capability == QUOTA_CHARGE_HOOK_CAPABILITY);
        if declares_quota_hook && !is_v2 {
            return Err(PluginManifestError::Invalid(
                "quota.charge_hook capability requires apiVersion 2 or higher".to_owned(),
            ));
        }
        if self.emby_routes.len() > 32 {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many Emby routes".to_owned(),
            ));
        }
        if !self.emby_routes.is_empty()
            && !self
                .capabilities
                .iter()
                .any(|capability| capability == EMBY_ROUTE_CAPABILITY)
        {
            return Err(PluginManifestError::Invalid(
                "Emby routes require emby.route".to_owned(),
            ));
        }
        let mut route_keys = std::collections::HashSet::new();
        for route in &self.emby_routes {
            route.validate()?;
            if !route_keys.insert((route.method.as_str(), route.path.as_str())) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate Emby route: {} {}",
                    route.method, route.path
                )));
            }
        }
        if self.supported_item_types.len() > 32
            || self.supported_media_source_kinds.len() > 8
            || self.compatible_editions.len() > 8
            || self.capabilities.len() > 64
            || self.aliases.len() > 16
        {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many item types, media source kinds, compatible editions, capabilities or aliases"
                    .to_owned(),
            ));
        }
        let mut seen_editions = std::collections::HashSet::new();
        for edition in &self.compatible_editions {
            if !is_valid_lux_edition(edition) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported compatible edition: {edition}"
                )));
            }
            if !seen_editions.insert(edition.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate compatible edition: {edition}"
                )));
            }
        }
        for source_kind in &self.supported_media_source_kinds {
            if !matches!(
                source_kind.as_str(),
                MEDIA_SOURCE_KIND_LOCAL_FILE | MEDIA_SOURCE_KIND_STRM_URL
            ) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported media source kind: {source_kind}"
                )));
            }
        }
        for alias in &self.aliases {
            validate_identifier("plugin alias", alias, 64)?;
        }
        for field in &self.config_fields {
            validate_identifier("config field key", &field.key, 64)?;
            validate_text("config field label", &field.label, 128)?;
            if !matches!(
                field.input_type.as_str(),
                "text" | "textarea" | "password" | "select" | "toggle" | "number" | "image"
            ) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported config field type: {}",
                    field.input_type
                )));
            }
            if field.input_type == "image"
                && (self.plugin_type != PLUGIN_TYPE_LOGIN_BACKGROUND
                    || self.id != UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID
                    || field.required
                    || field.sensitive
                    || field.default_value.is_some())
            {
                return Err(PluginManifestError::Invalid(
                    "image config fields are reserved for the optional, non-sensitive unified login background plugin"
                        .to_owned(),
                ));
            }
            if field.key == SECRET_CONFIG_FIELD_KEY {
                if self.plugin_type != PLUGIN_TYPE_NOTIFICATION {
                    return Err(PluginManifestError::Invalid(
                        "only notification plugins may declare a secret config field".to_owned(),
                    ));
                }
                if !field.sensitive || field.input_type != "password" {
                    return Err(PluginManifestError::Invalid(
                        "a secret config field must be a sensitive password field".to_owned(),
                    ));
                }
                if field.default_value.is_some() {
                    return Err(PluginManifestError::Invalid(
                        "a secret config field must not declare a defaultValue".to_owned(),
                    ));
                }
            }
            if self.plugin_type == PLUGIN_TYPE_NOTIFICATION && field.key != SECRET_CONFIG_FIELD_KEY
            {
                // A notification provider's config fields are per destination and travel in the
                // non-secret provider config, so the only credential channel is `secret`.
                if field.sensitive {
                    return Err(PluginManifestError::Invalid(
                        "notification plugins may only mark the secret config field as sensitive"
                            .to_owned(),
                    ));
                }
                if field.input_type == "password" {
                    return Err(PluginManifestError::Invalid(
                        "notification plugins may only declare the secret config field as a password field"
                            .to_owned(),
                    ));
                }
            }
            if field.input_type == "select" {
                if field.options.is_empty() == field.options_source.is_none()
                    || field.options.len() > 256
                {
                    return Err(PluginManifestError::Invalid(
                        "select config field must declare options or an optionsSource".to_owned(),
                    ));
                }
                for option in &field.options {
                    validate_identifier("config option value", &option.value, 128)?;
                    validate_text("config option label", &option.label, 128)?;
                }
                if let Some(source) = field.options_source.as_deref()
                    && source != CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES
                {
                    return Err(PluginManifestError::Invalid(
                        "unsupported config optionsSource".to_owned(),
                    ));
                }
            } else if field.multiple || !field.options.is_empty() || field.options_source.is_some()
            {
                return Err(PluginManifestError::Invalid(
                    "only select config fields may declare options, multiple or optionsSource"
                        .to_owned(),
                ));
            }
            if field.input_type == "number" {
                if field
                    .minimum
                    .is_some_and(|minimum| field.maximum.is_some_and(|maximum| minimum > maximum))
                {
                    return Err(PluginManifestError::Invalid(
                        "number config field minimum exceeds maximum".to_owned(),
                    ));
                }
                if let Some(default_value) = field.default_value.as_ref() {
                    let Some(default_value) = default_value.as_i64() else {
                        return Err(PluginManifestError::Invalid(
                            "number config field defaultValue must be an integer".to_owned(),
                        ));
                    };
                    if field.minimum.is_some_and(|minimum| default_value < minimum)
                        || field.maximum.is_some_and(|maximum| default_value > maximum)
                    {
                        return Err(PluginManifestError::Invalid(
                            "number config field defaultValue is outside its range".to_owned(),
                        ));
                    }
                }
            }
        }
        if self
            .config_fields
            .iter()
            .filter(|field| field.input_type == "image")
            .count()
            > 1
        {
            return Err(PluginManifestError::Invalid(
                "login background plugins may declare only one image config field".to_owned(),
            ));
        }
        if self
            .config_fields
            .iter()
            .filter(|field| field.key == SECRET_CONFIG_FIELD_KEY)
            .count()
            > 1
        {
            return Err(PluginManifestError::Invalid(
                "notification plugins may declare only one secret config field".to_owned(),
            ));
        }
        if self.scheduled_tasks.len() > 32 {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many scheduled tasks".to_owned(),
            ));
        }
        let config_fields = self
            .config_fields
            .iter()
            .map(|field| (field.key.as_str(), field))
            .collect::<std::collections::HashMap<_, _>>();
        let mut task_types = std::collections::HashSet::new();
        for task in &self.scheduled_tasks {
            task.validate(&config_fields, is_v2, declares_tasks)?;
            if !task_types.insert(task.task_type.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate scheduled task type: {}",
                    task.task_type
                )));
            }
        }
        if declares_tasks
            && !self
                .scheduled_tasks
                .iter()
                .any(|task| is_plugin_custom_task_type(&task.task_type))
        {
            return Err(PluginManifestError::Invalid(
                "tasks.run requires at least one PLUGIN_TASK:<slug> entry in scheduledTasks"
                    .to_owned(),
            ));
        }
        self.permissions.validate(is_v2)?;
        for file in &self.files {
            validate_relative_path("manifest file", &file.path)?;
            if !is_sha256(&file.sha256) {
                return Err(PluginManifestError::Invalid(format!(
                    "invalid SHA-256 for {}",
                    file.path.display()
                )));
            }
        }
        if let Some(signature) = &self.signature {
            signature.validate()?;
        }
        Ok(())
    }

    pub fn signing_payload(&self) -> Result<Vec<u8>, PluginManifestError> {
        let mut value = serde_json::to_value(self)
            .map_err(|error| PluginManifestError::Invalid(error.to_string()))?;
        let object = value.as_object_mut().ok_or_else(|| {
            PluginManifestError::Invalid("plugin manifest must serialize as an object".to_owned())
        })?;
        object.remove("signature");
        serde_json::to_vec(&value).map_err(|error| PluginManifestError::Invalid(error.to_string()))
    }
}

fn default_plugin_category() -> String {
    PLUGIN_CATEGORY_SCRAPER.to_owned()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRuntime {
    pub kind: String,
    pub entrypoint: String,
    /// Wire transport protocol for process plugins: `"stdio-jsonrpc"` (default for legacy v1/v2)
    /// or `"uds-http"` (`lux-uds.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

impl PluginRuntime {
    /// Returns the effective transport protocol for this runtime.
    ///
    /// Explicit `runtime.transport` always wins. When omitted, `api_version >= 3` defaults to
    /// `"uds-http"` and legacy `api_version` 1/2 defaults to `"stdio-jsonrpc"`.
    pub fn effective_transport(&self, api_version: u32) -> &str {
        if let Some(transport) = self.transport.as_deref() {
            return transport;
        }
        if api_version >= PLUGIN_API_VERSION_V3 {
            PLUGIN_TRANSPORT_UDS_HTTP
        } else {
            PLUGIN_TRANSPORT_STDIO_JSONRPC
        }
    }

    pub fn is_uds_http(&self, api_version: u32) -> bool {
        self.effective_transport(api_version) == PLUGIN_TRANSPORT_UDS_HTTP
    }
}

/// Unified `GET /v1/health` response returned by `lux-uds.v1` and `vfs.v1` plugins.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UdsHealthResponse {
    #[serde(default)]
    pub status: String,
    #[serde(default, alias = "plugin_id")]
    pub plugin_id: String,
    #[serde(default, alias = "protocol")]
    pub protocol: String,
    #[serde(default, alias = "api_version")]
    pub api_version: Value,
    #[serde(default)]
    pub version: String,
    #[serde(default, alias = "boot_id")]
    pub boot_id: String,
    #[serde(default)]
    pub instances: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Unified JSON response envelope for `POST /v1/rpc/{method}` and `POST /v1/host/{method}`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UdsRpcSuccessEnvelope {
    pub result: Value,
}

/// Unified JSON error payload returned on non-2xx responses from `lux-uds.v1` plugins and host callbacks.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UdsErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retryable: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UdsErrorEnvelope {
    pub error: UdsErrorBody,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEmbyRoute {
    pub method: String,
    pub path: String,
    pub rpc_method: String,
}

impl PluginEmbyRoute {
    fn validate(&self) -> Result<(), PluginManifestError> {
        let method = self.method.to_ascii_uppercase();
        if method != self.method
            || !matches!(
                method.as_str(),
                "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
            )
        {
            return Err(PluginManifestError::Invalid(
                "Emby route method must be an uppercase HTTP method".to_owned(),
            ));
        }
        if self.path.len() > 256
            || !self.path.starts_with('/')
            || self.path.contains('?')
            || self.path.contains('#')
            || self.path.contains('*')
            || self.path.contains("..")
        {
            return Err(PluginManifestError::Invalid(
                "Emby route path must be an exact safe path".to_owned(),
            ));
        }
        validate_identifier("Emby route RPC method", &self.rpc_method, 128)
    }
}

impl PluginRuntime {
    fn validate(&self) -> Result<(), PluginManifestError> {
        if let Some(transport) = self.transport.as_deref() {
            if !matches!(
                transport,
                PLUGIN_TRANSPORT_STDIO_JSONRPC | PLUGIN_TRANSPORT_UDS_HTTP
            ) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported runtime transport: {transport}"
                )));
            }
            if self.kind != "process" {
                return Err(PluginManifestError::Invalid(
                    "runtime transport is only valid for process plugins".to_owned(),
                ));
            }
        }
        match self.kind.as_str() {
            "process" => validate_relative_path("entrypoint", Path::new(&self.entrypoint)),
            "builtin" => {
                if self.entrypoint.trim().is_empty() {
                    return Err(PluginManifestError::Invalid(
                        "builtin entrypoint must not be empty".to_owned(),
                    ));
                }
                Ok(())
            }
            other => Err(PluginManifestError::Invalid(format!(
                "unsupported runtime kind: {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub input_type: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub multiple: bool,
    #[serde(default)]
    pub options: Vec<PluginConfigOption>,
    #[serde(default)]
    pub options_source: Option<String>,
    #[serde(default)]
    pub default_value: Option<Value>,
    #[serde(default)]
    pub minimum: Option<i64>,
    #[serde(default)]
    pub maximum: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginScheduledTask {
    pub task_type: String,
    pub owner_type: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub schedule_config_key: String,
    pub default_schedule: String,
    #[serde(default)]
    pub required_config_keys: Vec<String>,
    #[serde(default)]
    pub owner_config_key: Option<String>,
    #[serde(default = "default_resource_limit")]
    pub resource_limit: Value,
}

impl PluginScheduledTask {
    fn validate(
        &self,
        config_fields: &std::collections::HashMap<&str, &PluginConfigField>,
        is_v2: bool,
        declares_tasks_run: bool,
    ) -> Result<(), PluginManifestError> {
        let is_custom_task = self.task_type.starts_with(PLUGIN_TASK_TYPE_PREFIX);
        if is_custom_task {
            if !is_v2 || !declares_tasks_run {
                return Err(PluginManifestError::Invalid(
                    "PLUGIN_TASK:* scheduled tasks require apiVersion 2 and tasks.run capability"
                        .to_owned(),
                ));
            }
            if !is_plugin_custom_task_type(&self.task_type) {
                return Err(PluginManifestError::Invalid(format!(
                    "invalid custom scheduled task type: {}",
                    self.task_type
                )));
            }
        } else {
            validate_identifier("scheduled task type", &self.task_type, 128)?;
        }
        validate_text("scheduled task name", &self.name, 256)?;
        validate_text("scheduled task description", &self.description, 1024)?;
        if !matches!(self.owner_type.as_str(), "GLOBAL" | "LIBRARY") {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported scheduled task owner type: {}",
                self.owner_type
            )));
        }
        if !self.schedule_config_key.is_empty() || !is_custom_task {
            validate_identifier(
                "scheduled task scheduleConfigKey",
                &self.schedule_config_key,
                64,
            )?;
            let Some(schedule_field) = config_fields.get(self.schedule_config_key.as_str()) else {
                return Err(PluginManifestError::Invalid(format!(
                    "scheduled task scheduleConfigKey does not reference a config field: {}",
                    self.schedule_config_key
                )));
            };
            if schedule_field.input_type != "text" {
                return Err(PluginManifestError::Invalid(
                    "scheduled task scheduleConfigKey must reference a text config field"
                        .to_owned(),
                ));
            }
        }
        validate_cron(&self.default_schedule).map_err(|error| {
            PluginManifestError::Invalid(format!("invalid scheduled task defaultSchedule: {error}"))
        })?;
        if self.required_config_keys.len() > 32 {
            return Err(PluginManifestError::Invalid(
                "scheduled task declares too many required config keys".to_owned(),
            ));
        }
        let mut required_keys = std::collections::HashSet::new();
        for key in &self.required_config_keys {
            validate_identifier("scheduled task requiredConfigKey", key, 64)?;
            if !required_keys.insert(key.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate scheduled task required config key: {key}"
                )));
            }
            if !config_fields.contains_key(key.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "scheduled task requiredConfigKey does not reference a config field: {key}"
                )));
            }
        }
        match (&self.owner_type[..], self.owner_config_key.as_deref()) {
            ("GLOBAL", None) => {}
            ("GLOBAL", Some(_)) => {
                return Err(PluginManifestError::Invalid(
                    "global scheduled tasks cannot declare ownerConfigKey".to_owned(),
                ));
            }
            ("LIBRARY", Some(key)) => {
                validate_identifier("scheduled task ownerConfigKey", key, 64)?;
                let Some(field) = config_fields.get(key) else {
                    return Err(PluginManifestError::Invalid(format!(
                        "scheduled task ownerConfigKey does not reference a config field: {key}"
                    )));
                };
                if field.input_type != "select" || !field.multiple {
                    return Err(PluginManifestError::Invalid(
                        "scheduled task ownerConfigKey must reference a multiple select config field"
                            .to_owned(),
                    ));
                }
            }
            ("LIBRARY", None) => {
                return Err(PluginManifestError::Invalid(
                    "library scheduled tasks must declare ownerConfigKey".to_owned(),
                ));
            }
            _ => {
                return Err(PluginManifestError::Invalid(
                    "unsupported scheduled task owner type".to_owned(),
                ));
            }
        }
        let resource_limit = serde_json::to_vec(&self.resource_limit).map_err(|error| {
            PluginManifestError::Invalid(format!("invalid scheduled task resourceLimit: {error}"))
        })?;
        if !self.resource_limit.is_object() || resource_limit.len() > 4096 {
            return Err(PluginManifestError::Invalid(
                "scheduled task resourceLimit must be an object no larger than 4096 bytes"
                    .to_owned(),
            ));
        }
        if let Some(value) = self.resource_limit.get("concurrency") {
            let Some(concurrency) = value.as_i64() else {
                return Err(PluginManifestError::Invalid(
                    "scheduled task resourceLimit concurrency must be an integer".to_owned(),
                ));
            };
            if !(1..=256).contains(&concurrency) {
                return Err(PluginManifestError::Invalid(
                    "scheduled task resourceLimit concurrency must be between 1 and 256".to_owned(),
                ));
            }
        }
        if self
            .resource_limit
            .get("overwrite")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(PluginManifestError::Invalid(
                "scheduled task resourceLimit overwrite must be a boolean".to_owned(),
            ));
        }
        Ok(())
    }
}

fn default_resource_limit() -> Value {
    Value::Object(serde_json::Map::new())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPermissions {
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub image_hosts: Vec<String>,
    #[serde(default)]
    pub filesystem: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_api: Vec<String>,
}

impl PluginPermissions {
    fn validate(&self, is_v2: bool) -> Result<(), PluginManifestError> {
        if self.network.len() > 32
            || self.image_hosts.len() > 32
            || self.filesystem.len() > 16
            || self.host_api.len() > 16
        {
            return Err(PluginManifestError::Invalid(
                "manifest declares too many permissions".to_owned(),
            ));
        }
        if !is_v2 && !self.host_api.is_empty() {
            return Err(PluginManifestError::Invalid(
                "permissions.hostApi requires apiVersion 2".to_owned(),
            ));
        }
        let mut seen_host_api = std::collections::HashSet::new();
        for permission in &self.host_api {
            if !ALL_HOST_API_PERMISSIONS.contains(&permission.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported hostApi permission: {permission}"
                )));
            }
            if !seen_host_api.insert(permission.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate hostApi permission: {permission}"
                )));
            }
        }
        for host in &self.network {
            validate_text("network permission", host, 255)?;
            if host.contains('/') || host.contains(' ') || host.contains('@') {
                return Err(PluginManifestError::Invalid(format!(
                    "invalid network permission: {host}"
                )));
            }
        }
        for host in &self.image_hosts {
            normalize_login_background_image_host(host)?;
        }
        for path in &self.filesystem {
            validate_identifier("filesystem permission", path, 64)?;
        }
        Ok(())
    }
}

/// Validates a generic v2 plugin scheduled task type (`PLUGIN_TASK:<slug>`).
pub fn is_plugin_custom_task_type(task_type: &str) -> bool {
    let Some(slug) = task_type.strip_prefix(PLUGIN_TASK_TYPE_PREFIX) else {
        return false;
    };
    !slug.is_empty()
        && slug.len() <= 64
        && slug.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

/// Maps a Host RPC method name to the `permissions.hostApi` permission required to invoke it.
pub fn required_host_api_permission(method: &str) -> Option<&'static str> {
    match method {
        HOST_KV_GET_METHOD | HOST_KV_SET_METHOD | HOST_KV_DELETE_METHOD | HOST_KV_LIST_METHOD => {
            Some(HOST_API_KV_SELF)
        }
        HOST_LIBRARY_LIST_METHOD | HOST_ITEM_GET_METHOD | HOST_ITEM_LIST_METHOD => {
            Some(HOST_API_CATALOG_READ)
        }
        HOST_PLAYBACK_USER_STATE_METHOD => Some(HOST_API_PLAYBACK_READ),
        HOST_PLAYBACK_MARK_PLAYED_METHOD | HOST_PLAYBACK_UPDATE_PROGRESS_METHOD => {
            Some(HOST_API_PLAYBACK_WRITE)
        }
        HOST_SIDECAR_WRITE_SUBTITLE_METHOD => Some(HOST_API_SIDECAR_SUBTITLE_WRITE),
        HOST_SIDECAR_WRITE_DANMAKU_METHOD => Some(HOST_API_SIDECAR_DANMAKU_WRITE),
        HOST_ITEM_UPSERT_CHAPTERS_METHOD => Some(HOST_API_METADATA_CHAPTERS_WRITE),
        HOST_ITEM_UPSERT_RATINGS_METHOD => Some(HOST_API_METADATA_RATINGS_WRITE),
        HOST_TASK_REPORT_PROGRESS_METHOD => Some(HOST_API_TASK_PROGRESS),
        HOST_STRM_UPSERT_METHOD | HOST_STRM_DELETE_METHOD | HOST_STRM_TRIGGER_SCAN_METHOD => {
            Some(HOST_API_STRM_WRITE)
        }
        HOST_METADATA_SEARCH_METHOD => Some(HOST_API_METADATA_READ),
        HOST_USERS_GET_METHOD | HOST_USERS_LIST_METHOD | HOST_USERS_RESOLVE_BY_USERNAME_METHOD => {
            Some(HOST_API_USERS_READ)
        }
        HOST_USERS_CREATE_METHOD
        | HOST_USERS_SET_EXPIRATION_METHOD
        | HOST_USERS_SET_BAN_STATE_METHOD
        | HOST_USERS_SET_GROUP_METHOD => Some(HOST_API_USERS_LIFECYCLE),
        HOST_NOTIFICATIONS_SEND_METHOD => Some(HOST_API_NOTIFICATIONS_SEND),
        HOST_RUNTIME_PUBLIC_BASE_URL_METHOD => Some(HOST_API_RUNTIME_PUBLIC_URL),
        HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD => Some(HOST_API_ORGANIZER_NAMING_READ),
        HOST_P115_LIST_ACCOUNTS_METHOD
        | HOST_P115_GET_ACCOUNT_PROFILE_METHOD
        | HOST_P115_CREATE_DIR_METHOD
        | HOST_P115_LIST_SHARE_RECURSIVE_METHOD
        | HOST_P115_SHARE_RECEIVE_METHOD
        | HOST_P115_SHARE_SEND_METHOD
        | HOST_P115_LIST_DIR_FILES_METHOD
        | HOST_P115_LIST_DIR_ENTRIES_METHOD
        | HOST_P115_LIST_DIR_RECURSIVE_METHOD
        | HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD
        | HOST_P115_DELETE_FILES_METHOD
        | HOST_P115_CLEAN_RECYCLE_BIN_METHOD => Some(HOST_API_P115_PROXY),
        HOST_HEXPOOL_PROBE_STATUS_METHOD
        | HOST_HEXPOOL_PROBE_STATS_METHOD
        | HOST_HEXPOOL_PROBE_LOOKUP_METHOD
        | HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD
        | HOST_HEXPOOL_PROBE_SUBMIT_METHOD => Some(HOST_API_HEXPOOL_PROBE_PROXY),
        _ => None,
    }
}

/// Dynamic UI mount slot declared alongside `capabilities: ["ui.panel"]` (ADR-059).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiMount {
    pub id: String,
    pub placement: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub entry_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_path_prefixes: Vec<String>,
}

impl PluginUiMount {
    pub fn validate(&self) -> Result<(), PluginManifestError> {
        validate_identifier("uiMount.id", &self.id, 64)?;
        if !ALL_PLUGIN_UI_MOUNT_PLACEMENTS.contains(&self.placement.as_str()) {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported uiMount.placement: {}",
                self.placement
            )));
        }
        validate_text("uiMount.label", &self.label, 64)?;
        if let Some(icon) = self.icon.as_deref() {
            validate_identifier("uiMount.icon", icon, 32)?;
        }
        if !is_valid_plugin_ui_entry_path(&self.entry_path) {
            return Err(PluginManifestError::Invalid(format!(
                "invalid uiMount.entryPath: {}",
                self.entry_path
            )));
        }
        if self.placement == PLUGIN_UI_MOUNT_PUBLIC_PAGE {
            let Some(slug) = self.public_slug.as_deref() else {
                return Err(PluginManifestError::Invalid(
                    "public_page uiMount requires publicSlug".to_owned(),
                ));
            };
            if !is_valid_plugin_public_slug(slug) {
                return Err(PluginManifestError::Invalid(format!(
                    "invalid uiMount.publicSlug: {slug}"
                )));
            }
        } else if self.public_slug.is_some() {
            return Err(PluginManifestError::Invalid(
                "publicSlug is only valid for public_page uiMounts".to_owned(),
            ));
        }
        if self.allowed_path_prefixes.len() > 16 {
            return Err(PluginManifestError::Invalid(
                "uiMount declares too many allowedPathPrefixes".to_owned(),
            ));
        }
        for prefix in &self.allowed_path_prefixes {
            if !is_valid_plugin_ui_entry_path(prefix) {
                return Err(PluginManifestError::Invalid(format!(
                    "invalid uiMount.allowedPathPrefixes entry: {prefix}"
                )));
            }
        }
        Ok(())
    }

    /// Reports whether `sub_path` is permitted under this mount's declared path scope.
    ///
    /// Always permits `/assets/*` for bundled static assets alongside the mount's `entry_path`
    /// prefix and any explicitly listed `allowed_path_prefixes`.
    pub fn matches_sub_path(&self, sub_path: &str) -> bool {
        if !is_safe_scoped_sub_path(sub_path) {
            return false;
        }
        if path_matches_prefix(sub_path, "/assets") {
            return true;
        }
        if path_matches_prefix(sub_path, &self.entry_path) {
            return true;
        }
        self.allowed_path_prefixes
            .iter()
            .any(|prefix| path_matches_prefix(sub_path, prefix))
    }
}

/// Public webhook route declared alongside `capabilities: ["http.public_webhook"]` (ADR-059).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginPublicWebhook {
    pub id: String,
    pub path_prefix: String,
    #[serde(default)]
    pub methods: Vec<String>,
}

impl PluginPublicWebhook {
    pub fn validate(&self) -> Result<(), PluginManifestError> {
        validate_identifier("publicWebhook.id", &self.id, 64)?;
        if !is_valid_plugin_ui_entry_path(&self.path_prefix) {
            return Err(PluginManifestError::Invalid(format!(
                "invalid publicWebhook.pathPrefix: {}",
                self.path_prefix
            )));
        }
        if self.methods.is_empty() || self.methods.len() > 6 {
            return Err(PluginManifestError::Invalid(
                "publicWebhook.methods must declare 1 to 6 HTTP methods".to_owned(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for method in &self.methods {
            let upper = method.to_ascii_uppercase();
            if upper != *method
                || !matches!(
                    upper.as_str(),
                    "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
                )
            {
                return Err(PluginManifestError::Invalid(format!(
                    "unsupported publicWebhook HTTP method: {method}"
                )));
            }
            if !seen.insert(method.as_str()) {
                return Err(PluginManifestError::Invalid(format!(
                    "duplicate publicWebhook HTTP method: {method}"
                )));
            }
        }
        Ok(())
    }

    pub fn matches_request(&self, method: &str, sub_path: &str) -> bool {
        if !is_safe_scoped_sub_path(sub_path) {
            return false;
        }
        let method_ok = self
            .methods
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(method));
        method_ok && path_matches_prefix(sub_path, &self.path_prefix)
    }
}

pub fn is_valid_plugin_public_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn contains_encoded_path_traversal_chars(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'%' {
            let hi = bytes[index + 1].to_ascii_lowercase();
            let lo = bytes[index + 2].to_ascii_lowercase();
            if matches!((hi, lo), (b'2', b'e') | (b'2', b'f') | (b'5', b'c')) {
                return true;
            }
        }
        index += 1;
    }
    false
}

fn is_safe_scoped_sub_path(sub_path: &str) -> bool {
    if !sub_path.starts_with('/')
        || sub_path.contains(['\\', '?', '#'])
        || sub_path.chars().any(char::is_control)
        || contains_encoded_path_traversal_chars(sub_path)
    {
        return false;
    }
    !sub_path
        .split('/')
        .any(|segment| matches!(segment, "." | ".."))
}

pub fn path_matches_prefix(sub_path: &str, prefix: &str) -> bool {
    if !is_safe_scoped_sub_path(sub_path) {
        return false;
    }
    let normalized_prefix = if prefix == "/" {
        "/"
    } else {
        prefix.trim_end_matches('/')
    };
    if normalized_prefix == "/" {
        return sub_path.starts_with('/');
    }
    sub_path == normalized_prefix
        || sub_path
            .strip_prefix(normalized_prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Optional admin workbench panel configuration declared alongside `capabilities: ["ui.panel"]`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiPanelConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_path: Option<String>,
}

impl PluginUiPanelConfig {
    pub fn effective_entry_path(&self) -> &str {
        self.entry_path.as_deref().unwrap_or("/")
    }

    pub fn validate(&self) -> Result<(), PluginManifestError> {
        if let Some(title) = self.title.as_deref() {
            validate_text("uiPanel.title", title, 128)?;
        }
        if let Some(entry_path) = self.entry_path.as_deref()
            && !is_valid_plugin_ui_entry_path(entry_path)
        {
            return Err(PluginManifestError::Invalid(format!(
                "invalid uiPanel.entryPath: {entry_path}"
            )));
        }
        Ok(())
    }
}

/// Validates a plugin UI entry path (must start with `/`, stay ASCII, and contain no traversal).
pub fn is_valid_plugin_ui_entry_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() > 256 || !path.is_ascii() {
        return false;
    }
    if path.contains(['\\', '?', '#'])
        || path
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        || contains_encoded_path_traversal_chars(path)
    {
        return false;
    }
    !path.split('/').any(|segment| matches!(segment, "." | ".."))
}

/// Parses a plugin-scoped `.strm` target `lux-plugin://<plugin_id>/<opaque_rest>`.
///
/// Returns `Some((plugin_id, rest))` when the scheme matches case-insensitively, `<plugin_id>`
/// is a valid Lux plugin identifier, and `<opaque_rest>` is non-empty without control characters.
pub fn parse_plugin_strm_target(target: &str) -> Option<(&str, &str)> {
    let trimmed = target.trim();
    let prefix = trimmed.get(..LUX_PLUGIN_STRM_SCHEME.len())?;
    if !prefix.eq_ignore_ascii_case(LUX_PLUGIN_STRM_SCHEME) {
        return None;
    }
    let after_scheme = trimmed
        .get(LUX_PLUGIN_STRM_SCHEME.len()..)?
        .strip_prefix("://")?;
    let (plugin_id, rest) = after_scheme.split_once('/')?;
    if validate_identifier("id", plugin_id, 128).is_err() {
        return None;
    }
    if rest.is_empty()
        || rest.len() > MAX_PLUGIN_STRM_CONTENT_BYTES
        || rest.bytes().any(|byte| byte.is_ascii_control())
    {
        return None;
    }
    Some((plugin_id, rest))
}

fn normalize_login_background_image_host(host: &str) -> Result<String, PluginManifestError> {
    if host.is_empty()
        || host.len() > 253
        || host.trim() != host
        || !host.is_ascii()
        || host.contains(['/', '@', ':', '?', '#', '*'])
        || host.ends_with('.')
    {
        return Err(PluginManifestError::Invalid(
            "invalid login background image host".to_owned(),
        ));
    }

    let url = Url::parse(&format!("https://{host}")).map_err(|_| {
        PluginManifestError::Invalid("invalid login background image host".to_owned())
    })?;
    if url.port().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(PluginManifestError::Invalid(
            "invalid login background image host".to_owned(),
        ));
    }

    let Some(Host::Domain(domain)) = url.host() else {
        return Err(PluginManifestError::Invalid(
            "IP literals are not supported as login background image hosts".to_owned(),
        ));
    };
    let domain = domain.to_ascii_lowercase();
    let labels = domain.split('.').collect::<Vec<_>>();
    if domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || domain.ends_with(".internal")
        || labels.len() < 2
        || labels.iter().any(|label| {
            label.is_empty()
                || label.len() > 63
                || !label.as_bytes()[0].is_ascii_alphanumeric()
                || !label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(PluginManifestError::Invalid(
            "local image hosts are not supported".to_owned(),
        ));
    }
    Ok(domain)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginFile {
    pub path: std::path::PathBuf,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSignature {
    pub algorithm: String,
    pub key_id: String,
    pub value: String,
}

impl PluginSignature {
    fn validate(&self) -> Result<(), PluginManifestError> {
        if self.algorithm != "ed25519" {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported signature algorithm: {}",
                self.algorithm
            )));
        }
        validate_identifier("signature keyId", &self.key_id, 128)?;
        validate_text("signature value", &self.value, 4096)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRequest {
    pub id: String,
    pub method: String,
    pub params: Value,
}

impl PluginRequest {
    pub fn new(id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEmbyRouteRequest {
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body_base64: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEmbyRouteResponse {
    pub status_code: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_info_import: Option<PluginMediaInfoImport>,
}

pub const MEDIA_INFO_IMPORT_CAPABILITY: &str = "media.info.import";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginMediaInfoImport {
    pub target: PluginMediaInfoTarget,
    pub media: MediaProbeRpcResult,
    #[serde(default)]
    pub chapters: Vec<PluginMediaInfoChapter>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginMediaInfoTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginMediaInfoChapter {
    pub start_position_ticks: i64,
    pub chapter_index: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl PluginEmbyRouteResponse {
    /// Validates the operation contract. Authorization and target resolution remain host duties.
    pub fn validate_media_info_import(
        &self,
        host_capabilities: &[String],
        plugin_capabilities: &[String],
    ) -> bool {
        let Some(operation) = &self.media_info_import else {
            return true;
        };
        (200..300).contains(&self.status_code)
            && [host_capabilities, plugin_capabilities]
                .iter()
                .all(|capabilities| {
                    capabilities
                        .iter()
                        .any(|capability| capability == MEDIA_INFO_IMPORT_CAPABILITY)
                })
            && operation.is_valid()
    }
}

/// Zero-allocation [`std::io::Write`] sink that counts serialized bytes and short-circuits as
/// soon as `limit` is exceeded.
struct LimitedCountingWriter {
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl LimitedCountingWriter {
    fn new(limit: usize) -> Self {
        Self {
            written: 0,
            limit,
            exceeded: false,
        }
    }
}

impl std::io::Write for LimitedCountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(next) = self.written.checked_add(buf.len()) else {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "serialized payload exceeds byte limit",
            ));
        };
        if next > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "serialized payload exceeds byte limit",
            ));
        }
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonSizeCheckError {
    Exceeded,
    Serialize,
}

fn check_json_encoded_size<T: Serialize + ?Sized>(
    value: &T,
    limit: usize,
) -> Result<usize, JsonSizeCheckError> {
    let mut writer = LimitedCountingWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(writer.written),
        Err(_) if writer.exceeded => Err(JsonSizeCheckError::Exceeded),
        Err(_) => Err(JsonSizeCheckError::Serialize),
    }
}

/// Returns `true` if `value` serializes to valid JSON within `limit` bytes without allocating a
/// buffer for the serialized output.
pub fn json_encoded_size_within<T: Serialize + ?Sized>(value: &T, limit: usize) -> bool {
    check_json_encoded_size(value, limit).is_ok()
}

impl PluginMediaInfoImport {
    pub fn is_valid(&self) -> bool {
        let target = &self.target;
        let selectors = [&target.item_id, &target.media_source_id, &target.path];
        if selectors
            .iter()
            .filter(|selector| selector.is_some())
            .count()
            != 1
            || [&target.item_id, &target.media_source_id].iter().any(|id| {
                id.as_ref().is_some_and(|id| {
                    id.is_empty()
                        || id.len() > 128
                        || !id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
            })
            || target.path.as_ref().is_some_and(|path| {
                path.len() > 8192
                    || path.chars().any(char::is_control)
                    || !Path::new(path).is_absolute()
                    || path
                        .split(['/', '\\'])
                        .any(|component| matches!(component, "." | ".."))
            })
            || !json_encoded_size_within(self, 256 * 1024)
        {
            return false;
        }
        let media = &self.media;
        if !bounded_import_text(&media.container, 128)
            || [media.source_size, media.duration_ticks, media.bitrate]
                .iter()
                .flatten()
                .any(|value| *value < 0)
            || media.thumbnail_jpeg_base64.is_some()
            || media.streams.is_empty()
            || media.streams.len() > 128
            || self.chapters.len() > 512
        {
            return false;
        }
        let mut indexes = std::collections::HashSet::new();
        if media.streams.iter().any(|stream| {
            stream.stream_index < 0
                || !indexes.insert(stream.stream_index)
                || !bounded_import_text(&stream.codec, 256)
                || !bounded_import_text(&stream.language, 256)
                || !bounded_import_text(&stream.title, 512)
                || stream
                    .details
                    .iter()
                    .any(|(key, value)| !valid_import_detail(key, value))
        }) {
            return false;
        }
        indexes.clear();
        self.chapters.iter().all(|chapter| {
            chapter.start_position_ticks >= 0
                && chapter.chapter_index >= 0
                && indexes.insert(chapter.chapter_index)
                && bounded_import_text(&chapter.name, 512)
                && media
                    .duration_ticks
                    .is_none_or(|duration| chapter.start_position_ticks <= duration)
        })
    }
}

fn bounded_import_text(text: &Option<String>, limit: usize) -> bool {
    text.as_ref()
        .is_none_or(|text| text.len() <= limit && !text.chars().any(char::is_control))
}

fn valid_import_detail(key: &str, value: &Value) -> bool {
    match key {
        "IsInterlaced" | "IsHearingImpaired" | "IsTextSubtitleStream" => {
            valid_import_boolean(value)
        }
        "BitRate" | "BitDepth" | "RefFrames" | "Height" | "Width" | "Level" | "Channels" => {
            valid_nonnegative_integer(value)
        }
        "AverageFrameRate" | "RealFrameRate" => valid_frame_rate(value),
        "SampleRate" => valid_nonnegative_integer(value),
        "Title"
        | "DisplayLanguage"
        | "TimeBase"
        | "VideoRange"
        | "VideoRangeType"
        | "Profile"
        | "AspectRatio"
        | "PixelFormat"
        | "ChannelLayout"
        | "ColorSpace"
        | "ColorTransfer"
        | "ColorPrimaries"
        | "ExtendedVideoType"
        | "ExtendedVideoSubType"
        | "ExtendedVideoSubTypeDescription" => value
            .as_str()
            .is_some_and(|text| text.len() <= 512 && !text.chars().any(char::is_control)),
        _ => false,
    }
}

fn valid_import_boolean(value: &Value) -> bool {
    value.is_boolean()
        || value.as_i64().is_some()
        || value.as_str().is_some_and(|text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "false" | "1" | "0" | "yes" | "no"
            )
        })
}

fn valid_nonnegative_integer(value: &Value) -> bool {
    value.as_i64().is_some_and(|number| number >= 0)
        || value.as_str().is_some_and(|text| {
            text.len() <= 32
                && !text.is_empty()
                && text.parse::<i64>().is_ok_and(|number| number >= 0)
        })
}

fn valid_frame_rate(value: &Value) -> bool {
    if value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number >= 0.0)
    {
        return true;
    }
    let Some(text) = value.as_str() else {
        return false;
    };
    let Some((numerator, denominator)) = text.split_once('/') else {
        return false;
    };
    text.len() <= 32
        && !numerator.is_empty()
        && !denominator.is_empty()
        && numerator.parse::<u64>().is_ok()
        && denominator.parse::<u64>().is_ok()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LoginBackgroundContentKind {
    PosterFeed,
    HeroImage,
    SinglePoster,
    SingleImage,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginBackgroundRpcItem {
    pub image_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copyright_notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginBackgroundRpcResult {
    pub content_kind: LoginBackgroundContentKind,
    pub source_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copyright_notice: Option<String>,
    pub items: Vec<LoginBackgroundRpcItem>,
}

impl LoginBackgroundRpcResult {
    pub fn validate(
        value: Value,
        manifest: &PluginManifest,
    ) -> Result<Self, LoginBackgroundRpcValidationError> {
        if manifest.plugin_type != PLUGIN_TYPE_LOGIN_BACKGROUND
            || manifest.category != PLUGIN_CATEGORY_UTILITY
            || manifest.capabilities.as_slice() != [LOGIN_BACKGROUND_GET_CAPABILITY]
            || manifest.permissions.image_hosts.is_empty()
        {
            return Err(LoginBackgroundRpcValidationError::InvalidProvider);
        }

        match check_json_encoded_size(&value, MAX_LOGIN_BACKGROUND_RESULT_BYTES) {
            Ok(_) => {}
            Err(JsonSizeCheckError::Exceeded) => {
                return Err(LoginBackgroundRpcValidationError::ResultTooLarge);
            }
            Err(JsonSizeCheckError::Serialize) => {
                return Err(LoginBackgroundRpcValidationError::InvalidPayload);
            }
        }
        let result = serde_json::from_value::<Self>(value)
            .map_err(|_| LoginBackgroundRpcValidationError::InvalidPayload)?;
        if !is_valid_login_background_text(&result.source_name, 128)
            || result
                .copyright_notice
                .as_deref()
                .is_some_and(|notice| !is_valid_login_background_text(notice, 512))
        {
            return Err(LoginBackgroundRpcValidationError::InvalidText);
        }
        if result.items.len() > MAX_LOGIN_BACKGROUND_ITEMS {
            return Err(LoginBackgroundRpcValidationError::TooManyItems);
        }
        if matches!(
            result.content_kind,
            LoginBackgroundContentKind::HeroImage
                | LoginBackgroundContentKind::SinglePoster
                | LoginBackgroundContentKind::SingleImage
        ) && result.items.len() != 1
        {
            return Err(LoginBackgroundRpcValidationError::InvalidItemCount);
        }
        for item in &result.items {
            if item
                .title
                .as_deref()
                .is_some_and(|title| !is_valid_login_background_text(title, 256))
                || item
                    .copyright_notice
                    .as_deref()
                    .is_some_and(|notice| !is_valid_login_background_text(notice, 512))
            {
                return Err(LoginBackgroundRpcValidationError::InvalidText);
            }
            for link in [item.attribution_url.as_deref(), item.license_url.as_deref()]
                .into_iter()
                .flatten()
            {
                validate_login_background_link_url(link, manifest)?;
            }
            validate_login_background_image_url(&item.image_url, manifest)?;
        }
        Ok(result)
    }
}

fn validate_login_background_link_url(
    value: &str,
    manifest: &PluginManifest,
) -> Result<(), LoginBackgroundRpcValidationError> {
    if value.len() > MAX_LOGIN_BACKGROUND_IMAGE_URL_BYTES {
        return Err(LoginBackgroundRpcValidationError::InvalidAttributionUrl);
    }
    let url =
        Url::parse(value).map_err(|_| LoginBackgroundRpcValidationError::InvalidAttributionUrl)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some()
    {
        return Err(LoginBackgroundRpcValidationError::InvalidAttributionUrl);
    }
    let Some(Host::Domain(domain)) = url.host() else {
        return Err(LoginBackgroundRpcValidationError::InvalidAttributionUrl);
    };
    let domain = normalize_login_background_image_host(domain)
        .map_err(|_| LoginBackgroundRpcValidationError::InvalidAttributionUrl)?;
    if !manifest
        .permissions
        .network
        .iter()
        .any(|declared_host| declared_host.eq_ignore_ascii_case(&domain))
    {
        return Err(LoginBackgroundRpcValidationError::InvalidAttributionUrl);
    }
    Ok(())
}

fn is_valid_login_background_text(value: &str, max_chars: usize) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= max_chars
        && !value.chars().any(char::is_control)
}

fn validate_login_background_image_url(
    image_url: &str,
    manifest: &PluginManifest,
) -> Result<(), LoginBackgroundRpcValidationError> {
    if image_url.len() > MAX_LOGIN_BACKGROUND_IMAGE_URL_BYTES {
        return Err(LoginBackgroundRpcValidationError::InvalidImageUrl);
    }
    if image_url == LOGIN_BACKGROUND_CUSTOM_IMAGE_PATH
        && manifest.id == UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID
        && manifest
            .config_fields
            .iter()
            .any(|field| field.input_type == "image")
    {
        return Ok(());
    }
    let url =
        Url::parse(image_url).map_err(|_| LoginBackgroundRpcValidationError::InvalidImageUrl)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some()
    {
        return Err(LoginBackgroundRpcValidationError::InvalidImageUrl);
    }
    let Some(Host::Domain(domain)) = url.host() else {
        return Err(LoginBackgroundRpcValidationError::InvalidImageUrl);
    };
    let domain = normalize_login_background_image_host(domain)
        .map_err(|_| LoginBackgroundRpcValidationError::InvalidImageUrl)?;
    let is_declared = manifest
        .permissions
        .image_hosts
        .iter()
        .any(|declared_host| {
            normalize_login_background_image_host(declared_host)
                .is_ok_and(|declared_host| declared_host == domain)
        });
    if !is_declared {
        return Err(LoginBackgroundRpcValidationError::UndeclaredImageHost);
    }
    Ok(())
}

pub fn is_valid_login_background_asset_id(value: &str) -> bool {
    let Some(digest) = value.strip_prefix("sha256:") else {
        return false;
    };
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoginBackgroundRpcValidationError {
    InvalidProvider,
    InvalidPayload,
    ResultTooLarge,
    TooManyItems,
    InvalidItemCount,
    InvalidText,
    InvalidImageUrl,
    UndeclaredImageHost,
    InvalidAttributionUrl,
}

impl fmt::Display for LoginBackgroundRpcValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidProvider => "plugin is not a login background provider",
            Self::InvalidPayload => "invalid login background RPC result",
            Self::ResultTooLarge => "login background RPC result exceeds the size limit",
            Self::TooManyItems => "login background RPC result has too many items",
            Self::InvalidItemCount => "single image result must contain exactly one item",
            Self::InvalidText => "login background attribution text is invalid",
            Self::InvalidImageUrl => "login background image URL is unsafe or invalid",
            Self::UndeclaredImageHost => "login background image host is not declared",
            Self::InvalidAttributionUrl => "login background attribution URL is unsafe or invalid",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for LoginBackgroundRpcValidationError {}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginResponse {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<PluginRpcError>,
}

impl PluginResponse {
    pub fn ok(id: impl Into<String>, result: Value) -> Self {
        Self {
            id: id.into(),
            result: Some(result),
            error: None,
        }
    }

    pub fn error(
        id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            result: None,
            error: Some(PluginRpcError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

/// Discriminated stdio JSON-RPC line for bidirectional v2 framing.
///
/// Any JSON object containing a string `method` field is parsed as a [`PluginRequest`]; all other
/// JSON objects are parsed as a [`PluginResponse`].
#[derive(Clone, Debug)]
pub enum PluginWireMessage {
    Request(PluginRequest),
    Response(PluginResponse),
}

impl PluginWireMessage {
    pub fn from_slice(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice::<DecodedWireMessage>(bytes).map(|decoded| decoded.0)
    }
}

#[derive(Default)]
struct WireMethodField(Option<String>);

impl<'de> Deserialize<'de> for WireMethodField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct MethodVisitor;

        impl<'de> serde::de::Visitor<'de> for MethodVisitor {
            type Value = WireMethodField;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(WireMethodField(Some(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(WireMethodField(Some(value)))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(WireMethodField(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(WireMethodField(None))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(WireMethodField(None))
            }
        }

        deserializer.deserialize_any(MethodVisitor)
    }
}

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWireMessage {
    id: String,
    #[serde(default)]
    method: WireMethodField,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<PluginRpcError>,
}

struct DecodedWireMessage(PluginWireMessage);

impl<'de> Deserialize<'de> for DecodedWireMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawWireMessage::deserialize(deserializer)?;
        let message = match raw.method.0 {
            Some(method) => {
                let params = raw
                    .params
                    .ok_or_else(|| serde::de::Error::missing_field("params"))?;
                PluginWireMessage::Request(PluginRequest {
                    id: raw.id,
                    method,
                    params,
                })
            }
            None => PluginWireMessage::Response(PluginResponse {
                id: raw.id,
                result: raw.result,
                error: raw.error,
            }),
        };
        Ok(Self(message))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginRpcError {
    pub code: String,
    pub message: String,
}

/// `plugin.hello` request parameters sent by the host on v2 process startup (and empty `{}` on v1 probes).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHelloRpcRequest {
    pub host_version: String,
    pub protocol_version: u32,
    pub plugin_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub granted_permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_capabilities: Vec<String>,
}

/// Optional `plugin.hello` RPC response returned by a plugin when probed by the host.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHelloRpcResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inflight: Option<u32>,
    #[serde(default)]
    pub supports_config_reload: bool,
    #[serde(default)]
    pub supports_bidirectional_rpc: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigChangedRpcRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDispatchRpcRequest {
    pub event_id: String,
    pub event_type: String,
    pub occurred_at: i64,
    pub payload: Value,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDispatchRpcResult {
    #[serde(default = "default_true")]
    pub handled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRunRpcRequest {
    pub run_id: String,
    pub task_type: String,
    pub owner_type: String,
    pub owner_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub library_ids: Vec<String>,
    pub trigger: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRunRpcResult {
    #[serde(default = "default_task_completed")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed: Option<u64>,
}

fn default_task_completed() -> String {
    "COMPLETED".to_owned()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCancelRpcRequest {
    pub run_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCancelRpcResult {
    #[serde(default = "default_true")]
    pub cancelled: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostKvGetRequest {
    pub key: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKvGetResult {
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostKvSetRequest {
    pub key: String,
    pub value: Value,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKvSetResult {
    pub ok: bool,
    pub bytes: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostKvDeleteRequest {
    pub key: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKvDeleteResult {
    pub deleted: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostKvListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKvListEntry {
    pub key: String,
    pub bytes: usize,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostKvListResult {
    pub keys: Vec<HostKvListEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostLibrarySummary {
    pub id: String,
    pub name: String,
    pub library_type: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostLibraryListResult {
    pub libraries: Vec<HostLibrarySummary>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostItemGetRequest {
    pub item_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostItemSummary {
    pub id: String,
    pub library_id: String,
    pub item_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production_year: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_ticks: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_ids: BTreeMap<String, String>,
    pub added_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostItemGetResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<HostItemSummary>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostItemListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostItemListResult {
    pub items: Vec<HostItemSummary>,
    pub total: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostPlaybackUserStateRequest {
    pub user_id: String,
    pub item_ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPlaybackUserStateEntry {
    pub item_id: String,
    pub played: bool,
    pub position_ticks: i64,
    pub play_count: i64,
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPlaybackUserStateResult {
    pub user_id: String,
    pub states: Vec<HostPlaybackUserStateEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostTaskReportProgressRequest {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTaskReportProgressResult {
    pub accepted: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostPlaybackMarkPlayedRequest {
    pub user_id: String,
    pub item_id: String,
    pub played: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostPlaybackUpdateProgressRequest {
    pub user_id: String,
    pub item_id: String,
    pub position_ticks: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostPlaybackWriteResult {
    pub ok: bool,
    pub item_id: String,
    pub played: bool,
    pub position_ticks: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostSidecarWriteSubtitleRequest {
    pub item_id: String,
    pub language: String,
    pub format: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSidecarWriteSubtitleResult {
    pub ok: bool,
    pub item_id: String,
    pub media_source_id: String,
    pub language: String,
    pub format: String,
    pub bytes: usize,
    pub stream_index: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostSidecarWriteDanmakuRequest {
    pub item_id: String,
    pub xml: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSidecarWriteDanmakuResult {
    pub ok: bool,
    pub item_id: String,
    pub media_source_id: String,
    pub bytes: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostChapterMarkerInput {
    pub start_position_ticks: i64,
    pub name: String,
    pub marker_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostItemUpsertChaptersRequest {
    pub item_id: String,
    pub chapters: Vec<HostChapterMarkerInput>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostItemUpsertChaptersResult {
    pub ok: bool,
    pub item_id: String,
    pub media_source_id: String,
    pub count: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostRatingEntryInput {
    pub source: String,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub votes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<f64>,
    #[serde(default)]
    pub default: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostItemUpsertRatingsRequest {
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub votes: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ratings: Vec<HostRatingEntryInput>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostItemUpsertRatingsResult {
    pub ok: bool,
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_rating: Option<f64>,
    pub ratings_count: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostStrmUpsertRequest {
    pub library_id: String,
    pub relative_path: String,
    pub content: String,
    #[serde(default = "default_true_bool")]
    pub overwrite: bool,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStrmUpsertResult {
    pub ok: bool,
    pub library_id: String,
    pub relative_path: String,
    pub bytes: usize,
    pub created: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostStrmDeleteRequest {
    pub library_id: String,
    pub relative_path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStrmDeleteResult {
    pub ok: bool,
    pub deleted: bool,
    pub library_id: String,
    pub relative_path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostStrmTriggerScanRequest {
    pub library_id: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub deleted_paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStrmTriggerScanResult {
    pub ok: bool,
    pub library_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub queued_paths: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostMetadataSearchRequest {
    pub query: String,
    pub item_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMetadataSearchItem {
    pub provider_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    pub item_type: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMetadataSearchResult {
    pub provider_key: String,
    pub items: Vec<HostMetadataSearchItem>,
}

/// Sanitized Lux user record returned to plugins holding `users.read` or `users.lifecycle`
/// (ADR-059). Never includes password hashes, session tokens, or secrets.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostUserRecord {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub is_admin: bool,
    pub is_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersGetRequest {
    pub user_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersResolveByUsernameRequest {
    pub username: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersListRequest {
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostUsersListResult {
    pub users: Vec<HostUserRecord>,
    pub total: u64,
    pub offset: u64,
    pub limit: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersCreateRequest {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersSetExpirationRequest {
    pub user_id: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersSetBanStateRequest {
    pub user_id: String,
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostUsersSetGroupRequest {
    pub user_id: String,
    #[serde(default)]
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostUserMutationResult {
    pub user: HostUserRecord,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostNotificationsSendRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    pub title: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostNotificationsSendResult {
    pub dispatched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRuntimePublicBaseUrlResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
}

/// Host RPC DTOs for `organizer.naming.read` and `p115.proxy` (ADR-060).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostOrganizerNamingConfigResult {
    pub available: bool,
    pub movie_template: String,
    pub tv_template: String,
    pub language: String,
    pub region: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115AccountSummary {
    pub name: String,
    pub uid_masked: String,
    pub enabled: bool,
    pub is_primary: bool,
    pub is_guest: bool,
    pub vip_active: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ListAccountsResult {
    #[serde(default)]
    pub accounts: Vec<HostP115AccountSummary>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115GetAccountProfileRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115AccountProfileResult {
    pub account_name: String,
    pub user_id: String,
    pub user_name: String,
    pub is_vip: bool,
    pub space_total: u64,
    pub space_used: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115CreateDirRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub parent_cid: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115CreateDirResult {
    pub cid: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ListShareRecursiveRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub share_code: String,
    #[serde(default)]
    pub receive_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ShareFileEntry {
    pub file_id: String,
    pub name: String,
    pub rel_dir: String,
    pub size: u64,
    pub sha1: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ListShareRecursiveResult {
    pub share_title: String,
    #[serde(default)]
    pub files: Vec<HostP115ShareFileEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ShareReceiveRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub share_code: String,
    #[serde(default)]
    pub receive_code: String,
    pub dst_dir_id: String,
    pub file_ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ShareReceiveResult {
    pub ok: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ShareSendRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub file_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_duration_days: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ShareSendResult {
    pub share_code: String,
    pub receive_code: String,
    pub share_url: String,
    pub share_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ListDirFilesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub cid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115DriveFileEntry {
    pub fid: String,
    pub pick_code: String,
    pub name: String,
    pub size: u64,
    pub sha1: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ListDirFilesResult {
    #[serde(default)]
    pub files: Vec<HostP115DriveFileEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ListDirEntriesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub cid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115DirEntry {
    pub fid: String,
    pub cid: String,
    pub pick_code: String,
    pub name: String,
    pub size: u64,
    pub sha1: String,
    pub is_dir: bool,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ListDirEntriesResult {
    #[serde(default)]
    pub entries: Vec<HostP115DirEntry>,
    #[serde(default)]
    pub total: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ListDirRecursiveRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub cid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_files: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115DriveTreeFileEntry {
    pub file_id: String,
    pub parent_cid: String,
    pub pick_code: String,
    pub name: String,
    pub rel_dir: String,
    pub size: u64,
    pub sha1: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ListDirRecursiveResult {
    #[serde(default)]
    pub files: Vec<HostP115DriveTreeFileEntry>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115ResolveDownloadUrlRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub pick_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115ResolveDownloadUrlResult {
    pub url: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115DeleteFilesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    pub file_ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115DeleteFilesResult {
    pub ok: bool,
    pub deleted_count: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostP115CleanRecycleBinRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rids: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostP115CleanRecycleBinResult {
    pub ok: bool,
    pub cleaned_count: usize,
}

/// Host -> plugin RPC requests/results for `capabilities: ["quota.charge_hook"]` (ADR-059).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaReserveRpcRequest {
    pub idempotency_key: String,
    pub user_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default = "default_quota_quantity")]
    pub quantity: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

fn default_quota_quantity() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaReserveRpcResult {
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    #[serde(default)]
    pub charged_amount: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_balance: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaCommitRpcRequest {
    pub receipt_id: String,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaCommitRpcResult {
    pub committed: bool,
    pub receipt_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaRefundRpcRequest {
    pub receipt_id: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaRefundRpcResult {
    pub refunded: bool,
    pub receipt_id: String,
    #[serde(default)]
    pub refunded_amount: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_balance: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaBalanceRpcRequest {
    pub user_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaBalanceRpcResult {
    pub user_id: String,
    pub balance: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleSearchRpcRequest {
    pub item_id: String,
    pub item_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_ids: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleSearchCandidate {
    pub id: String,
    pub title: String,
    pub language: String,
    pub format: String,
    #[serde(default)]
    pub hearing_impaired: bool,
    #[serde(default)]
    pub forced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downloads: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleSearchRpcResult {
    #[serde(default)]
    pub candidates: Vec<SubtitleSearchCandidate>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleDownloadRpcRequest {
    pub candidate_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleDownloadRpcResult {
    pub format: String,
    pub language: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub hearing_impaired: bool,
}

/// Health state returned by `plugin.health`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginHealthStatus {
    Ok,
    Degraded,
    Error,
}

/// Response returned by `plugin.health`.
///
/// Accepts both the canonical `{"status": "ok"|"degraded"|"error", ...}` shape and the legacy v1
/// official-plugin `{"available": true, "configured": true}` shape.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHealthRpcResult {
    pub status: PluginHealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl PluginHealthRpcResult {
    /// Parses a `plugin.health` JSON result, normalizing legacy `{available, configured}` payloads
    /// into a canonical [`PluginHealthStatus`].
    pub fn from_rpc_value(value: Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("plugin.health result must be a JSON object".to_owned());
        };
        if object.contains_key("status") {
            return serde_json::from_value(value).map_err(|error| error.to_string());
        }
        let available = object
            .get("available")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                "plugin.health result must include 'status' or boolean 'available'".to_owned()
            })?;
        let configured = object.get("configured").and_then(Value::as_bool);
        let status = match (available, configured) {
            (false, _) => PluginHealthStatus::Error,
            (true, Some(false)) => PluginHealthStatus::Degraded,
            (true, _) => PluginHealthStatus::Ok,
        };
        let message = object
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let details = object.get("details").cloned();
        Ok(Self {
            status,
            available: Some(available),
            configured,
            message,
            details,
        })
    }
}

/// Response returned by `plugin.shutdown` before the plugin exits cleanly.
///
/// Accepts both `{"ok": true}` and legacy `{"accepted": true}`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginShutdownRpcResult {
    #[serde(default = "default_true")]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<bool>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuMatchRpcRequest {
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_file_names: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DanmakuMatchStatus {
    Matched,
    NoMatch,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuMatchRpcResult {
    pub status: DanmakuMatchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xml_base64: Option<String>,
}

/// True when a danmaku plugin declares `danmaku.match` plus both optional manual-match
/// capabilities. Only such a plugin may be asked to search or fetch by episode.
pub fn declares_danmaku_manual_match(manifest: &PluginManifest) -> bool {
    manifest.plugin_type == PLUGIN_TYPE_DANMAKU
        && manifest.category == PLUGIN_CATEGORY_MEDIA
        && [
            DANMAKU_MATCH_CAPABILITY,
            DANMAKU_SEARCH_CAPABILITY,
            DANMAKU_FETCH_CAPABILITY,
        ]
        .iter()
        .all(|required| {
            manifest
                .capabilities
                .iter()
                .any(|capability| capability == required)
        })
}

/// Longest manual search query the host forwards to a plugin, after trimming.
pub const MAX_DANMAKU_SEARCH_QUERY_CHARS: usize = 200;
/// Largest candidate count one manual search may request or return.
pub const MAX_DANMAKU_SEARCH_LIMIT: u32 = 50;
/// Largest candidate list the host keeps from one plugin response.
pub const MAX_DANMAKU_SEARCH_CANDIDATES: usize = 50;
/// Largest episode list the host keeps from one search candidate.
///
/// 50 candidates times 180 episodes with 128-character ids and 300-character titles stays inside
/// the plugin RPC line budget, so the documented "largest allowed search" is a shape a plugin can
/// actually deliver instead of a shape the transport rejects first.
pub const MAX_DANMAKU_SEARCH_EPISODES: usize = 180;
/// Largest provider anime/episode identifier the host accepts.
pub const MAX_DANMAKU_IDENTIFIER_CHARS: usize = 128;
/// Largest provider label the host accepts.
pub const MAX_DANMAKU_PROVIDER_CHARS: usize = 64;
/// Largest anime or episode title the host accepts.
pub const MAX_DANMAKU_TITLE_CHARS: usize = 300;

/// `danmaku.search` request. The host sends only the query text and the page bound; never a path,
/// an upstream address or user information.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuSearchRpcRequest {
    pub query: String,
    pub limit: u32,
}

/// `danmaku.search` result. Also the host-facing return type of `PluginService::search_danmaku`,
/// so every value a caller sees already passed the host bounds checks.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuSearchResult {
    pub candidates: Vec<DanmakuSearchCandidate>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuSearchCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub anime_id: String,
    pub anime_title: String,
    pub episodes: Vec<DanmakuSearchEpisode>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuSearchEpisode {
    pub episode_id: String,
    pub title: String,
}

/// `danmaku.fetch` request. `provider` is the opaque label a search result carried.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuFetchRpcRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub episode_id: String,
}

/// `danmaku.fetch` result. Decoding and XML validation stay with the caller so this layer never
/// touches the filesystem.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DanmakuFetchResult {
    pub xml_base64: String,
}

/// Why a host-side danmaku request or a plugin payload was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DanmakuRpcValidationError {
    /// The payload is not the documented JSON shape or an identifier is missing.
    InvalidPayload,
    /// A provider/anime/episode identifier is empty, too long or contains control characters.
    InvalidIdentifier,
    /// A title is empty, too long or contains control characters.
    InvalidText,
    /// The decoded payload is not a valid Bilibili/Dandanplay danmaku document.
    InvalidXml,
}

impl fmt::Display for DanmakuRpcValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPayload => formatter.write_str("danmaku RPC payload is invalid"),
            Self::InvalidIdentifier => formatter.write_str("danmaku RPC identifier is invalid"),
            Self::InvalidText => formatter.write_str("danmaku RPC text is invalid"),
            Self::InvalidXml => formatter.write_str("danmaku XML payload is invalid"),
        }
    }
}

impl std::error::Error for DanmakuRpcValidationError {}

impl DanmakuSearchRpcRequest {
    /// Host-side request validation. The query is trimmed; both bounds are inclusive.
    pub fn validate(self) -> Result<Self, DanmakuRpcValidationError> {
        let query = self.query.trim();
        if query.is_empty()
            || query.chars().count() > MAX_DANMAKU_SEARCH_QUERY_CHARS
            || query.chars().any(char::is_control)
        {
            return Err(DanmakuRpcValidationError::InvalidPayload);
        }
        if !(1..=MAX_DANMAKU_SEARCH_LIMIT).contains(&self.limit) {
            return Err(DanmakuRpcValidationError::InvalidPayload);
        }
        Ok(Self {
            query: query.to_owned(),
            limit: self.limit,
        })
    }
}

impl DanmakuFetchRpcRequest {
    /// Host-side request validation. An empty `provider` is treated as "not set".
    pub fn validate(self) -> Result<Self, DanmakuRpcValidationError> {
        let provider = match self.provider.as_deref() {
            // An empty or blank label carries no provider information: treat it as "not set"
            // instead of failing a fetch the caller could already serve.
            Some(provider) if !provider.trim().is_empty() => Some(
                normalized_danmaku_identifier(provider, MAX_DANMAKU_PROVIDER_CHARS)
                    .ok_or(DanmakuRpcValidationError::InvalidIdentifier)?,
            ),
            Some(_) | None => None,
        };
        let episode_id =
            normalized_danmaku_identifier(&self.episode_id, MAX_DANMAKU_IDENTIFIER_CHARS)
                .ok_or(DanmakuRpcValidationError::InvalidPayload)?;
        Ok(Self {
            provider,
            episode_id,
        })
    }
}

impl DanmakuSearchResult {
    /// Deserializes one `danmaku.search` result and applies the host contract.
    ///
    /// Candidate and episode lists above [`MAX_DANMAKU_SEARCH_CANDIDATES`],
    /// [`MAX_DANMAKU_SEARCH_EPISODES`] or the requested `limit` are trimmed, because a plugin may
    /// legitimately ignore the page bound. Identifiers and titles are validated instead of
    /// trimmed: an empty or oversized value is a broken plugin response, not extra data.
    pub fn from_value(value: Value, limit: u32) -> Result<Self, DanmakuRpcValidationError> {
        let result: Self =
            serde_json::from_value(value).map_err(|_| DanmakuRpcValidationError::InvalidPayload)?;
        let limit = limit.clamp(1, MAX_DANMAKU_SEARCH_LIMIT) as usize;
        let mut candidates = Vec::with_capacity(result.candidates.len().min(limit));
        for candidate in result.candidates.into_iter().take(limit) {
            let anime_id =
                normalized_danmaku_identifier(&candidate.anime_id, MAX_DANMAKU_IDENTIFIER_CHARS)
                    .ok_or(DanmakuRpcValidationError::InvalidIdentifier)?;
            let anime_title =
                normalized_danmaku_text(&candidate.anime_title, MAX_DANMAKU_TITLE_CHARS)
                    .ok_or(DanmakuRpcValidationError::InvalidText)?;
            let provider = match candidate.provider.as_deref() {
                Some(provider) => Some(
                    normalized_danmaku_identifier(provider, MAX_DANMAKU_PROVIDER_CHARS)
                        .ok_or(DanmakuRpcValidationError::InvalidIdentifier)?,
                ),
                None => None,
            };
            let mut episodes =
                Vec::with_capacity(candidate.episodes.len().min(MAX_DANMAKU_SEARCH_EPISODES));
            for episode in candidate
                .episodes
                .into_iter()
                .take(MAX_DANMAKU_SEARCH_EPISODES)
            {
                episodes.push(DanmakuSearchEpisode {
                    episode_id: normalized_danmaku_identifier(
                        &episode.episode_id,
                        MAX_DANMAKU_IDENTIFIER_CHARS,
                    )
                    .ok_or(DanmakuRpcValidationError::InvalidIdentifier)?,
                    title: normalized_danmaku_text(&episode.title, MAX_DANMAKU_TITLE_CHARS)
                        .ok_or(DanmakuRpcValidationError::InvalidText)?,
                });
            }
            candidates.push(DanmakuSearchCandidate {
                provider,
                anime_id,
                anime_title,
                episodes,
            });
        }
        Ok(Self { candidates })
    }
}

impl DanmakuFetchResult {
    /// Deserializes one `danmaku.fetch` result; the transport already bounded its size.
    pub fn from_value(value: Value) -> Result<Self, DanmakuRpcValidationError> {
        let result: Self =
            serde_json::from_value(value).map_err(|_| DanmakuRpcValidationError::InvalidPayload)?;
        if result.xml_base64.trim().is_empty() {
            return Err(DanmakuRpcValidationError::InvalidPayload);
        }
        Ok(result)
    }

    /// Decodes the payload and applies the host XML validation the automatic match path uses.
    ///
    /// The caller owns persistence: this helper never writes a sidecar, and callers must run it
    /// before registering a track or exposing the XML.
    pub fn decode_xml(&self) -> Result<Vec<u8>, DanmakuRpcValidationError> {
        let bytes = BASE64
            .decode(&self.xml_base64)
            .map_err(|_| DanmakuRpcValidationError::InvalidPayload)?;
        // `validate_danmaku_xml` owns the structural rules and the 50 MiB XML ceiling.
        validate_danmaku_xml(&bytes).map_err(|_| DanmakuRpcValidationError::InvalidXml)?;
        Ok(bytes)
    }
}

/// Trims an opaque provider identifier and enforces the host length and character rules.
pub fn normalized_danmaku_identifier(value: &str, max_chars: usize) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()
        && trimmed.chars().count() <= max_chars
        && !trimmed.chars().any(char::is_control))
    .then(|| trimmed.to_owned())
}

/// Trims human text and enforces the host length and character rules.
fn normalized_danmaku_text(value: &str, max_chars: usize) -> Option<String> {
    normalized_danmaku_identifier(value, max_chars)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpLocationRpcRequest {
    pub ip: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpLocationRpcResult {
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub province: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub district: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProbeRpcResult {
    pub container: Option<String>,
    pub source_size: Option<i64>,
    pub duration_ticks: Option<i64>,
    pub bitrate: Option<i64>,
    pub streams: Vec<MediaProbeRpcStream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_jpeg_base64: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterDetectRpcRequest {
    pub episodes: Vec<ChapterFingerprintRpcEpisode>,
    pub intro_window_ticks: i64,
    pub credits_window_ticks: i64,
    pub minimum_match_duration_ticks: i64,
    pub match_threshold: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterFingerprintRpcEpisode {
    pub key: String,
    pub sample_rate: u32,
    pub fingerprint_point_duration_ticks: i64,
    pub intro_fingerprint_base64: String,
    pub credits_fingerprint_base64: String,
    pub intro_window_start_ticks: i64,
    pub credits_window_start_ticks: i64,
    pub intro_window_duration_ticks: i64,
    pub credits_window_duration_ticks: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterDetectRpcResult {
    #[serde(default)]
    pub markers: Vec<ChapterDetectRpcMarker>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterLookupRpcRequest {
    pub episodes: Vec<ChapterLookupRpcEpisode>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterLookupRpcEpisode {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tvdb_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imdb_id: Option<String>,
    pub season_number: i64,
    pub episode_number: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ticks: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterLookupRpcResult {
    #[serde(default)]
    pub markers: Vec<ChapterDetectRpcMarker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprocessed_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limited_retry_after_seconds: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChapterDetectRpcMarker {
    pub key: String,
    pub marker_type: ChapterDetectMarkerType,
    pub start_position_ticks: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub confidence: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ChapterDetectMarkerType {
    IntroStart,
    IntroEnd,
    CreditsStart,
}

impl ChapterDetectMarkerType {
    pub fn name(self) -> &'static str {
        match self {
            Self::IntroStart => "INTRO_START",
            Self::IntroEnd => "INTRO_END",
            Self::CreditsStart => "CREDITS_START",
        }
    }

    pub fn index(self) -> i64 {
        match self {
            Self::IntroStart => 0,
            Self::IntroEnd => 1,
            Self::CreditsStart => 2,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrmResolveRpcRequest {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StrmResolveStatus {
    Resolved,
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrmResolveRpcResult {
    pub status: StrmResolveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// The provider-neutral request sent to an installed notification plugin.
///
/// `event` is already filtered by Lux's notification event allowlist. `config`
/// contains only non-secret target settings; the optional `secret` is supplied
/// through the RPC request and is never persisted in the event or database.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NotificationSendRpcRequest {
    pub event: Value,
    pub target: Value,
    pub config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum NotificationSendStatus {
    Delivered,
    Retryable,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NotificationSendRpcResult {
    pub status: NotificationSendStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProbeRpcStream {
    pub stream_index: i64,
    pub stream_type: MediaProbeRpcStreamType,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub details: std::collections::BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MediaProbeRpcStreamType {
    Video,
    Audio,
    Subtitle,
}

/// Asynchronous write-back payload sent by Lux to a `media_probe` plugin that declares
/// `media.probe.report` after a cache miss falls back to Lux's built-in probe (ADR-062).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaProbeReportRpcRequest {
    pub sha1: String,
    pub file_size: i64,
    pub media: MediaProbeRpcResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_by: Option<String>,
}

/// Masked HexPool FFProbe cache connectivity status returned by `host.hexpool.probeStatus`
/// (ADR-062). Never exposes node tokens or secrets.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeStatusResult {
    pub available: bool,
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_url_masked: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_status: Option<String>,
    pub can_lookup: bool,
    pub can_submit: bool,
}

/// Aggregate pool statistics returned by `host.hexpool.probeStats` (ADR-062).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeStatsResult {
    pub total_entries: i64,
    pub verified_entries: i64,
    pub total_hits: i64,
    pub unique_contributors: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeLookupRequest {
    pub sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeLookupResult {
    pub hit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaProbeRpcResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_score: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeBatchLookupItem {
    pub sha1: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeBatchLookupRequest {
    pub items: Vec<HostHexPoolProbeBatchLookupItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeBatchLookupEntry {
    pub sha1: String,
    pub hit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaProbeRpcResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_score: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_count: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeBatchLookupResult {
    pub results: Vec<HostHexPoolProbeBatchLookupEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeSubmitItem {
    pub sha1: String,
    pub file_size: i64,
    pub media: MediaProbeRpcResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_by: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeSubmitRequest {
    pub items: Vec<HostHexPoolProbeSubmitItem>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeSubmitDetail {
    pub sha1: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostHexPoolProbeSubmitResult {
    pub accepted: i64,
    pub upgraded: i64,
    pub corroborated: i64,
    pub ignored: i64,
    pub rejected: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<HostHexPoolProbeSubmitDetail>,
}
#[derive(Debug)]
pub enum PluginManifestError {
    Invalid(String),
}

impl fmt::Display for PluginManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for PluginManifestError {}

/// Rejects a `ratings.*` capability the protocol does not define, and any `ratings.*` capability on
/// a plugin type other than `metadata`.
///
/// A ratings plugin is a `type: metadata` plugin by contract, but it is read-only and out of the
/// scraper path: that is why the capability prefix, not the plugin type alone, decides where it may
/// appear. Capability names are compared after ASCII lowercasing so `Ratings.Batch` is recognised as
/// a ratings capability (and therefore rejected outside a metadata plugin) and `RATINGS.FOO` is
/// rejected as unknown instead of slipping through as some other prefix.
fn validate_ratings_capabilities(
    capabilities: &[String],
    plugin_type: &str,
) -> Result<(), PluginManifestError> {
    let mut declares_ratings = false;
    for capability in capabilities {
        let normalized = capability.to_ascii_lowercase();
        if !normalized.starts_with("ratings.") {
            continue;
        }
        if !matches!(
            normalized.as_str(),
            RATINGS_LOOKUP_CAPABILITY | RATINGS_BATCH_CAPABILITY | RATINGS_SEARCH_CAPABILITY
        ) {
            return Err(PluginManifestError::Invalid(format!(
                "unsupported ratings capability: {capability}"
            )));
        }
        declares_ratings = true;
    }
    if declares_ratings && plugin_type != PLUGIN_TYPE_METADATA {
        return Err(PluginManifestError::Invalid(
            "only metadata plugins may declare ratings capabilities".to_owned(),
        ));
    }
    Ok(())
}

fn validate_identifier(
    field: &str,
    value: &str,
    max_len: usize,
) -> Result<(), PluginManifestError> {
    if value.is_empty()
        || value.len() > max_len
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(PluginManifestError::Invalid(format!(
            "invalid {field}: {value}"
        )));
    }
    Ok(())
}

fn validate_text(field: &str, value: &str, max_len: usize) -> Result<(), PluginManifestError> {
    if value.trim().is_empty() || value.chars().count() > max_len {
        return Err(PluginManifestError::Invalid(format!("invalid {field}")));
    }
    Ok(())
}

fn validate_semver(value: &str) -> Result<(), PluginManifestError> {
    let mut parts = value.split('.');
    let valid = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }) && parts.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(PluginManifestError::Invalid(format!(
            "invalid semantic version: {value}"
        )))
    }
}

fn validate_relative_path(field: &str, path: &Path) -> Result<(), PluginManifestError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        })
    {
        return Err(PluginManifestError::Invalid(format!(
            "invalid {field} path: {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn validate_plugin_icon_path(icon: &str) -> Result<(), PluginManifestError> {
    let trimmed = icon.trim();
    if trimmed.is_empty()
        || trimmed != icon
        || icon.len() > MAX_PLUGIN_ICON_PATH_BYTES
        || icon.contains('\\')
        || icon.chars().any(char::is_control)
    {
        return Err(PluginManifestError::Invalid(format!(
            "invalid icon path: {icon}"
        )));
    }
    let path = Path::new(icon);
    validate_relative_path("icon", path)?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    if !extension
        .as_deref()
        .is_some_and(|ext| ALLOWED_PLUGIN_ICON_EXTENSIONS.contains(&ext))
    {
        return Err(PluginManifestError::Invalid(format!(
            "unsupported icon extension: {icon}"
        )));
    }
    Ok(())
}

/// Validates plugin icon image bytes by inspecting file signatures (PNG, JPEG, WebP, ICO) or
/// checking for a well-formed UTF-8 SVG root element.
pub fn detect_plugin_icon_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() || bytes.len() > MAX_PLUGIN_ICON_BYTES {
        return None;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"\x00\x00\x01\x00" {
        return Some("image/x-icon");
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim_start_matches('\u{feff}').trim_start();
        let lower = trimmed.to_ascii_lowercase();
        let starts_like_xml_or_svg =
            lower.starts_with("<svg") || lower.starts_with("<?xml") || lower.starts_with("<!--");
        if starts_like_xml_or_svg && contains_svg_open_tag(&lower) {
            return Some("image/svg+xml");
        }
    }
    None
}

fn contains_svg_open_tag(lower_xml: &str) -> bool {
    let mut rest = lower_xml;
    while let Some(idx) = rest.find("<svg") {
        let after = &rest[idx + 4..];
        if after.is_empty()
            || after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        {
            return true;
        }
        rest = after;
    }
    false
}

/// Declarative, host-enforced crop hint for scraper artwork (e.g. cropping the
/// right-side vertical cover out of a landscape jacket image).
///
/// The host executes the crop safely in its own image pipeline after validating
/// the downloaded image, so plugins never need to re-upload or proxy raw bytes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ImageCropSpec {
    /// Crops the right-side portrait cover from a landscape image (`width > height`).
    /// Portrait or square images are left untouched.
    RightHalf,
    /// Crops the left-side portrait cover from a landscape image (`width > height`).
    /// Portrait or square images are left untouched.
    LeftHalf,
    /// Crops an explicit normalized rectangle (`0.0..=1.0` coordinates).
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
}

/// Standard front-cover width-to-height aspect ratio on landscape jacket artwork
/// (e.g. 379x538 out of 800x538, roughly 2:3 portrait).
const JACKET_COVER_ASPECT_RATIO: f64 = 0.7045;
const MIN_CROP_RECT_RATIO: f64 = 0.05;
const CROP_BOUND_EPSILON: f64 = 1e-6;

impl ImageCropSpec {
    /// Validates that normalized crop coordinates stay strictly within `[0.0, 1.0]`
    /// and cover at least 5% along each axis.
    pub fn is_valid(&self) -> bool {
        match *self {
            Self::RightHalf | Self::LeftHalf => true,
            Self::Rect {
                x,
                y,
                width,
                height,
            } => {
                x.is_finite()
                    && y.is_finite()
                    && width.is_finite()
                    && height.is_finite()
                    && x >= 0.0
                    && y >= 0.0
                    && width >= MIN_CROP_RECT_RATIO
                    && height >= MIN_CROP_RECT_RATIO
                    && (x + width) <= 1.0 + CROP_BOUND_EPSILON
                    && (y + height) <= 1.0 + CROP_BOUND_EPSILON
            }
        }
    }

    /// Computes `(x, y, crop_width, crop_height)` in pixels for an image of dimensions
    /// `(width, height)`. Returns `None` when the spec is invalid, dimensions are zero,
    /// or the crop would be a no-op (such as `RightHalf` on an already-portrait image).
    pub fn compute_region(&self, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
        if width == 0 || height == 0 || !self.is_valid() {
            return None;
        }
        match *self {
            Self::RightHalf | Self::LeftHalf => {
                if width <= height {
                    return None;
                }
                let target_w = ((f64::from(height) * JACKET_COVER_ASPECT_RATIO).round() as u32)
                    .clamp(1, width);
                if target_w >= width {
                    return None;
                }
                let x = if matches!(self, Self::RightHalf) {
                    width.saturating_sub(target_w)
                } else {
                    0
                };
                Some((x, 0, target_w, height))
            }
            Self::Rect {
                x,
                y,
                width: w_ratio,
                height: h_ratio,
            } => {
                let px = ((f64::from(width) * x).floor() as u32).min(width.saturating_sub(1));
                let py = ((f64::from(height) * y).floor() as u32).min(height.saturating_sub(1));
                let max_w = width.saturating_sub(px);
                let max_h = height.saturating_sub(py);
                let cw = ((f64::from(width) * w_ratio).round() as u32).clamp(1, max_w);
                let ch = ((f64::from(height) * h_ratio).round() as u32).clamp(1, max_h);
                if px == 0 && py == 0 && cw == width && ch == height {
                    return None;
                }
                Some((px, py, cw, ch))
            }
        }
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::{
        ALL_HOST_API_PERMISSIONS, HOST_API_HEXPOOL_PROBE_PROXY, HOST_API_KV_SELF,
        HOST_API_METADATA_CHAPTERS_WRITE, HOST_API_METADATA_RATINGS_WRITE, HOST_API_PLAYBACK_WRITE,
        HOST_API_SIDECAR_DANMAKU_WRITE, HOST_API_SIDECAR_SUBTITLE_WRITE,
        HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD, HOST_HEXPOOL_PROBE_LOOKUP_METHOD,
        HOST_HEXPOOL_PROBE_STATS_METHOD, HOST_HEXPOOL_PROBE_STATUS_METHOD,
        HOST_HEXPOOL_PROBE_SUBMIT_METHOD, HOST_ITEM_UPSERT_CHAPTERS_METHOD,
        HOST_ITEM_UPSERT_RATINGS_METHOD, HOST_KV_GET_METHOD, HOST_PLAYBACK_MARK_PLAYED_METHOD,
        HOST_PLAYBACK_UPDATE_PROGRESS_METHOD, HOST_SIDECAR_WRITE_DANMAKU_METHOD,
        HOST_SIDECAR_WRITE_SUBTITLE_METHOD, HostHexPoolProbeSubmitRequest, LUX_EDITION_HEXGATE,
        LUX_EDITION_STANDARD, MediaProbeReportRpcRequest, NotificationSendRpcRequest,
        NotificationSendRpcResult, NotificationSendStatus, PLUGIN_TYPE_GENERAL,
        PLUGIN_TYPE_SUBTITLE, PluginManifest, PluginWireMessage, path_matches_prefix,
        required_host_api_permission,
    };
    use serde_json::json;

    fn notification_manifest(category: &str, capabilities: &[&str]) -> PluginManifest {
        serde_json::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.notify",
            "name": "Example notifier",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "bin/notify"},
            "type": "notification",
            "category": category,
            "capabilities": capabilities,
        }))
        .expect("notification manifest should deserialize")
    }

    /// A manifest shaped like `org.lux.trakt-ratings`: a `metadata` plugin in the scraper category
    /// that answers ratings lookups. The type and capabilities are overridable so the rejection
    /// cases stay readable.
    fn ratings_manifest(
        plugin_type: &str,
        category: &str,
        capabilities: &[&str],
    ) -> PluginManifest {
        serde_json::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.trakt-ratings",
            "name": "Trakt ratings",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "bin/ratings"},
            "type": plugin_type,
            "category": category,
            "capabilities": capabilities,
        }))
        .expect("ratings manifest should deserialize")
    }

    #[test]
    fn data_migration_manifest_requires_migration_category_and_capability() {
        let manifest: PluginManifest = serde_json::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.emby-migration",
            "name": "Emby migration",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "bin/emby-migration"},
            "type": "data_migration",
            "category": "MIGRATION",
            "capabilities": ["migration.emby"]
        }))
        .expect("migration manifest should deserialize");
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn notification_manifest_requires_notification_category_and_capability() {
        assert!(
            notification_manifest("NOTIFICATION", &["notification.send"])
                .validate()
                .is_ok()
        );
        assert!(
            notification_manifest("NETWORK", &["notification.send"])
                .validate()
                .is_err()
        );
        assert!(
            notification_manifest("NOTIFICATION", &[])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn ratings_capabilities_are_accepted_on_metadata_plugins() {
        for capabilities in [
            vec!["ratings.lookup", "ratings.batch", "ratings.search"],
            vec!["ratings.lookup"],
            vec!["ratings.batch"],
            vec!["ratings.search"],
            vec!["metadata.search", "ratings.batch"],
            vec!["Ratings.Batch"],
            vec!["RATINGS.SEARCH", "ratings.lookup"],
            Vec::new(),
        ] {
            assert!(
                ratings_manifest("metadata", "SCRAPER", &capabilities)
                    .validate()
                    .is_ok(),
                "metadata plugin should accept {capabilities:?}"
            );
        }
    }

    #[test]
    fn unknown_ratings_capabilities_are_rejected() {
        for capability in [
            "ratings.foo",
            "ratings.",
            "ratings.lookup.extra",
            "RATINGS.FOO",
            "Ratings.Unknown",
        ] {
            let error = ratings_manifest("metadata", "SCRAPER", &["ratings.lookup", capability])
                .validate()
                .expect_err("an unknown ratings capability must be rejected");
            assert!(
                error.to_string().contains(capability),
                "error should name {capability}: {error}"
            );
        }
    }

    #[test]
    fn ratings_capability_names_are_matched_case_insensitively() {
        // The prefix decides whether the capability is a ratings capability at all, so a mixed-case
        // name may not slip past the metadata-only rule.
        let error = ratings_manifest("media_probe", "MEDIA", &["media.probe", "Ratings.Batch"])
            .validate()
            .expect_err("a non-metadata plugin must not declare Ratings.Batch");
        assert!(
            error
                .to_string()
                .contains("only metadata plugins may declare ratings capabilities"),
            "unexpected error: {error}"
        );
        assert!(
            ratings_manifest("media_probe", "MEDIA", &["media.probe", "RATINGS.FOO"])
                .validate()
                .is_err(),
            "an unknown mixed-case capability must be rejected"
        );
    }

    #[test]
    fn ratings_capabilities_are_rejected_outside_metadata_plugins() {
        for (plugin_type, category, capabilities) in [
            (
                "media_probe",
                "MEDIA",
                vec!["media.probe", "ratings.lookup"],
            ),
            (
                "ip_location",
                "NETWORK",
                vec!["ip.location", "ratings.batch"],
            ),
            (
                "strm_resolver",
                "MEDIA",
                vec!["strm.resolve", "ratings.search"],
            ),
            ("danmaku", "MEDIA", vec!["danmaku.match", "ratings.batch"]),
            (
                "notification",
                "NOTIFICATION",
                vec!["notification.send", "ratings.lookup"],
            ),
            (
                "data_migration",
                "MIGRATION",
                vec!["migration.emby", "ratings.search"],
            ),
        ] {
            assert!(
                ratings_manifest(plugin_type, category, &capabilities)
                    .validate()
                    .is_err(),
                "{plugin_type} plugin must not declare ratings capabilities"
            );
        }
    }

    #[test]
    fn ratings_capabilities_do_not_change_the_existing_danmaku_rules() {
        assert!(
            ratings_manifest("danmaku", "MEDIA", &["danmaku.match", "danmaku.search"])
                .validate()
                .is_err(),
            "danmaku.search still requires danmaku.fetch"
        );
        assert!(
            ratings_manifest("danmaku", "MEDIA", &["danmaku.match"])
                .validate()
                .is_ok(),
            "a match-only danmaku plugin is still valid"
        );
        assert!(
            ratings_manifest("danmaku", "MEDIA", &["danmaku.match", "danmaku.foo"])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn notification_rpc_round_trip_keeps_secret_out_of_event() {
        let request = NotificationSendRpcRequest {
            event: json!({
                "eventId": "event-1",
                "eventType": "MEDIA_ADDED",
                "data": {"libraryId": "library-1"}
            }),
            target: json!({
                "url": "https://hooks.example.test/lux",
                "allowPrivateNetwork": false,
            }),
            config: json!({"chatId": "chat-1"}),
            secret: Some("provider-secret".to_owned()),
        };
        let encoded = serde_json::to_value(&request).expect("request should serialize");
        assert_eq!(encoded["config"]["chatId"], "chat-1");
        assert_eq!(encoded["target"]["allowPrivateNetwork"], false);
        assert_eq!(encoded["secret"], "provider-secret");
        assert!(encoded["event"].get("secret").is_none());

        let result = NotificationSendRpcResult {
            status: NotificationSendStatus::Retryable,
            provider_request_id: None,
            retry_after_seconds: Some(30),
            error_code: Some("RATE_LIMITED".to_owned()),
        };
        let decoded: NotificationSendRpcResult =
            serde_json::from_value(serde_json::to_value(result).expect("result should serialize"))
                .expect("result should deserialize");
        assert_eq!(decoded.status, NotificationSendStatus::Retryable);
        assert_eq!(decoded.retry_after_seconds, Some(30));
    }

    #[test]
    fn v2_general_manifest_validates_events_tasks_and_host_api_permissions() {
        let manifest = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.watch-sync",
            "name": "Watch Sync",
            "version": "0.1.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "bin/watch-sync" },
            "type": "general",
            "category": "AUTOMATION",
            "capabilities": ["events.subscribe", "tasks.run"],
            "subscribedEvents": ["PLAYBACK_STOPPED", "MEDIA_ADDED"],
            "scheduledTasks": [
                {
                    "taskType": "PLUGIN_TASK:sync-watch-history",
                    "ownerType": "GLOBAL",
                    "name": "Sync Watch History",
                    "description": "Synchronizes watch history with external tracker",
                    "defaultSchedule": "0 */6 * * *"
                }
            ],
            "permissions": {
                "network": ["api.trakt.tv"],
                "hostApi": ["kv.self", "catalog.read", "playback.read", "task.progress"]
            }
        }))
        .expect("v2 general manifest should validate");

        assert_eq!(manifest.api_version, 2);
        assert_eq!(manifest.plugin_type, PLUGIN_TYPE_GENERAL);
        assert_eq!(manifest.subscribed_events.len(), 2);
        assert_eq!(manifest.permissions.host_api.len(), 4);
    }

    #[test]
    fn v1_manifests_reject_v2_only_primitives() {
        let general_v1 = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.bad-general",
            "name": "Bad General",
            "version": "0.1.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/bad" },
            "type": "general",
            "category": "AUTOMATION",
            "capabilities": ["events.subscribe"]
        }));
        assert!(general_v1.is_err());

        let host_api_v1 = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.bad-host-api",
            "name": "Bad Host API",
            "version": "0.1.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/bad" },
            "type": "danmaku",
            "category": "MEDIA",
            "capabilities": ["danmaku.match"],
            "permissions": { "hostApi": ["kv.self"] }
        }));
        assert!(host_api_v1.is_err());
    }

    #[test]
    fn wire_message_discriminates_bidirectional_requests_and_responses() {
        let req_bytes = br#"{"id":"h-1","method":"host.kv.get","params":{"key":"cursor"}}"#;
        match PluginWireMessage::from_slice(req_bytes).expect("request should parse") {
            PluginWireMessage::Request(req) => {
                assert_eq!(req.id, "h-1");
                assert_eq!(req.method, HOST_KV_GET_METHOD);
                assert_eq!(req.params, json!({"key": "cursor"}));
                assert_eq!(
                    required_host_api_permission(&req.method),
                    Some(HOST_API_KV_SELF)
                );
            }
            PluginWireMessage::Response(_) => panic!("expected request frame"),
        }

        // Explicit `null` params on a request must remain valid (distinct from missing `params`).
        let null_params_req = br#"{"id":"h-2","method":"host.library.list","params":null}"#;
        match PluginWireMessage::from_slice(null_params_req).expect("null params request") {
            PluginWireMessage::Request(req) => {
                assert_eq!(req.id, "h-2");
                assert_eq!(req.method, "host.library.list");
                assert_eq!(req.params, serde_json::Value::Null);
            }
            PluginWireMessage::Response(_) => panic!("expected request frame"),
        }

        let resp_bytes = br#"{"id":"p-1","result":{"handled":true}}"#;
        match PluginWireMessage::from_slice(resp_bytes).expect("response should parse") {
            PluginWireMessage::Response(resp) => {
                assert_eq!(resp.id, "p-1");
                assert_eq!(resp.result, Some(json!({"handled": true})));
                assert!(resp.error.is_none());
            }
            PluginWireMessage::Request(_) => panic!("expected response frame"),
        }

        let err_resp_bytes =
            br#"{"id":"p-2","error":{"code":"HOST_PERMISSION_DENIED","message":"denied"}}"#;
        match PluginWireMessage::from_slice(err_resp_bytes).expect("error response should parse") {
            PluginWireMessage::Response(resp) => {
                assert_eq!(resp.id, "p-2");
                assert!(resp.result.is_none());
                let error = resp.error.expect("error payload must be present");
                assert_eq!(error.code, "HOST_PERMISSION_DENIED");
                assert_eq!(error.message, "denied");
            }
            PluginWireMessage::Request(_) => panic!("expected error response frame"),
        }

        // Non-string `method` values (number, null, bool, array, object) fall back to Response.
        for non_string_method in [
            br#"{"id":"p-3","method":123,"result":{"ok":true}}"#.as_slice(),
            br#"{"id":"p-3","method":null,"result":{"ok":true}}"#.as_slice(),
            br#"{"id":"p-3","method":true,"result":{"ok":true}}"#.as_slice(),
            br#"{"id":"p-3","method":[1,"a"],"result":{"ok":true}}"#.as_slice(),
            br#"{"id":"p-3","method":{"nested":1},"result":{"ok":true}}"#.as_slice(),
        ] {
            match PluginWireMessage::from_slice(non_string_method)
                .expect("non-string method should parse as response")
            {
                PluginWireMessage::Response(resp) => {
                    assert_eq!(resp.id, "p-3");
                    assert_eq!(resp.result, Some(json!({"ok": true})));
                    assert!(resp.error.is_none());
                }
                PluginWireMessage::Request(_) => panic!("expected response fallback"),
            }
        }

        // Missing required fields and malformed JSON must fail.
        assert!(PluginWireMessage::from_slice(br#"{"id":"h-3","method":"host.kv.get"}"#).is_err());
        assert!(PluginWireMessage::from_slice(br#"{"method":"host.kv.get","params":{}}"#).is_err());
        assert!(PluginWireMessage::from_slice(br#"{"result":{"ok":true}}"#).is_err());
        assert!(PluginWireMessage::from_slice(br#"{"id":"p-4","error":"not-an-object"}"#).is_err());
        assert!(PluginWireMessage::from_slice(br#"[1, 2, 3]"#).is_err());
        assert!(PluginWireMessage::from_slice(br#"{invalid json"#).is_err());
    }

    #[test]
    fn v2_subtitle_manifest_and_phase3_host_api_permissions_validate() {
        let subtitle_v2 = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.opensubtitles",
            "name": "Example Subtitles",
            "version": "1.0.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "bin/subtitles" },
            "type": "subtitle",
            "category": "MEDIA",
            "capabilities": ["subtitle.search", "subtitle.download"],
            "permissions": {
                "network": ["api.opensubtitles.com"],
                "hostApi": [
                    "kv.self",
                    "catalog.read",
                    "playback.write",
                    "sidecar.subtitle.write",
                    "sidecar.danmaku.write",
                    "metadata.chapters.write",
                    "metadata.ratings.write"
                ]
            }
        }))
        .expect("v2 subtitle manifest should validate");
        assert_eq!(subtitle_v2.plugin_type, PLUGIN_TYPE_SUBTITLE);

        let subtitle_v1 = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.opensubtitles-v1",
            "name": "Bad v1 Subtitles",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/subtitles" },
            "type": "subtitle",
            "category": "MEDIA",
            "capabilities": ["subtitle.search", "subtitle.download"]
        }));
        assert!(subtitle_v1.is_err());

        assert_eq!(
            required_host_api_permission(HOST_PLAYBACK_MARK_PLAYED_METHOD),
            Some(HOST_API_PLAYBACK_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_PLAYBACK_UPDATE_PROGRESS_METHOD),
            Some(HOST_API_PLAYBACK_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_SIDECAR_WRITE_SUBTITLE_METHOD),
            Some(HOST_API_SIDECAR_SUBTITLE_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_SIDECAR_WRITE_DANMAKU_METHOD),
            Some(HOST_API_SIDECAR_DANMAKU_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_ITEM_UPSERT_CHAPTERS_METHOD),
            Some(HOST_API_METADATA_CHAPTERS_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_ITEM_UPSERT_RATINGS_METHOD),
            Some(HOST_API_METADATA_RATINGS_WRITE)
        );
    }

    #[test]
    fn compatible_editions_validate_and_default_to_universal() {
        let legacy = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.legacy",
            "name": "Legacy",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "ip_location",
            "category": "NETWORK",
            "capabilities": ["ip.location"]
        }))
        .expect("legacy manifest without compatibleEditions should validate");
        assert!(legacy.compatible_editions.is_empty());
        assert!(legacy.supports_edition(LUX_EDITION_STANDARD));
        assert!(legacy.supports_edition(LUX_EDITION_HEXGATE));

        let standard_only = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.ffmpeg-only",
            "name": "FFmpeg Only",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "media_probe",
            "category": "MEDIA",
            "compatibleEditions": ["lux"],
            "capabilities": ["media.probe"]
        }))
        .expect("standard-only manifest should validate");
        assert!(standard_only.supports_edition(LUX_EDITION_STANDARD));
        assert!(!standard_only.supports_edition(LUX_EDITION_HEXGATE));

        let invalid = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.bad-edition",
            "name": "Bad Edition",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "ip_location",
            "category": "NETWORK",
            "compatibleEditions": ["unknown-edition"],
            "capabilities": ["ip.location"]
        }));
        assert!(invalid.is_err());

        let duplicate = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.dup-edition",
            "name": "Dup Edition",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "ip_location",
            "category": "NETWORK",
            "compatibleEditions": ["lux", "lux"],
            "capabilities": ["ip.location"]
        }));
        assert!(duplicate.is_err());
    }

    #[test]
    fn uds_http_transport_and_vfs_manifests_validate() {
        let lux_uds = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.tmdb",
            "name": "TMDb",
            "version": "0.2.0",
            "apiVersion": 1,
            "runtime": {
                "kind": "process",
                "transport": "uds-http",
                "entrypoint": "bin/lux-plugin-tmdb"
            },
            "type": "metadata",
            "category": "SCRAPER",
            "compatibleEditions": ["lux", "lux-hexgate"],
            "capabilities": ["metadata.search"]
        }))
        .expect("lux uds-http manifest should validate");
        assert!(lux_uds.runtime.is_uds_http(lux_uds.api_version));

        let vfs_storage = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.hexgate.webdav",
            "aliases": ["webdav"],
            "name": "WebDAV",
            "version": "0.2.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "transport": "uds-http",
                "entrypoint": "bin/hexgate-driver-webdav"
            },
            "type": "vfs_storage",
            "category": "STORAGE",
            "compatibleEditions": ["lux-hexgate"],
            "capabilities": ["vfs.storage", "vfs.stream", "vfs.upload"]
        }))
        .expect("vfs_storage v2/api3 manifest should validate");
        assert!(vfs_storage.runtime.is_uds_http(vfs_storage.api_version));

        let v3_default_uds = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.hexgate.pansou",
            "aliases": ["pansou"],
            "name": "PanSou",
            "version": "0.2.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "entrypoint": "bin/hexgate-source-pansou"
            },
            "type": "vfs_source",
            "category": "SOURCE",
            "compatibleEditions": ["lux-hexgate"],
            "capabilities": ["vfs.source"]
        }))
        .expect("apiVersion 3 without explicit transport should default to uds-http");
        assert!(
            v3_default_uds
                .runtime
                .is_uds_http(v3_default_uds.api_version)
        );

        let bad_transport = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.lux.bad-transport",
            "name": "Bad",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "transport": "grpc",
                "entrypoint": "bin/plugin"
            },
            "type": "ip_location",
            "category": "NETWORK",
            "capabilities": ["ip.location"]
        }));
        assert!(bad_transport.is_err());
    }

    #[test]
    fn image_crop_spec_validates_and_computes_regions() {
        use crate::ImageCropSpec;

        let right: ImageCropSpec = serde_json::from_value(json!({ "mode": "right_half" }))
            .expect("right_half crop should deserialize");
        assert!(right.is_valid());
        assert_eq!(right.compute_region(800, 538), Some((421, 0, 379, 538)));
        assert_eq!(right.compute_region(400, 600), None);
        assert_eq!(right.compute_region(500, 500), None);
        assert_eq!(right.compute_region(0, 500), None);

        let left: ImageCropSpec = serde_json::from_value(json!({ "mode": "left_half" }))
            .expect("left_half crop should deserialize");
        assert!(left.is_valid());
        assert_eq!(left.compute_region(800, 538), Some((0, 0, 379, 538)));
        assert_eq!(left.compute_region(400, 600), None);

        let rect: ImageCropSpec = serde_json::from_value(json!({
            "mode": "rect",
            "x": 0.5,
            "y": 0.0,
            "width": 0.5,
            "height": 1.0
        }))
        .expect("rect crop should deserialize");
        assert!(rect.is_valid());
        assert_eq!(rect.compute_region(800, 600), Some((400, 0, 400, 600)));

        let invalid_rect = ImageCropSpec::Rect {
            x: 0.7,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        };
        assert!(!invalid_rect.is_valid());
        assert_eq!(invalid_rect.compute_region(800, 600), None);

        let nan_rect = ImageCropSpec::Rect {
            x: f64::NAN,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        };
        assert!(!nan_rect.is_valid());
    }

    #[test]
    fn parse_plugin_strm_target_validates_scheme_and_plugin_id() {
        use crate::parse_plugin_strm_target;

        assert_eq!(
            parse_plugin_strm_target("lux-plugin://org.example.provider/item/abc?x=1"),
            Some(("org.example.provider", "item/abc?x=1"))
        );
        assert_eq!(
            parse_plugin_strm_target("LUX-PLUGIN://org.example.provider/v1/42"),
            Some(("org.example.provider", "v1/42"))
        );
        assert_eq!(
            parse_plugin_strm_target("lux-plugin://org.example.provider"),
            None
        );
        assert_eq!(
            parse_plugin_strm_target("lux-plugin://org.example.provider/"),
            None
        );
        assert_eq!(parse_plugin_strm_target("lux-plugin:///abc"), None);
        assert_eq!(parse_plugin_strm_target("lux-plugin://bad id/abc"), None);
        assert_eq!(
            parse_plugin_strm_target("lux-plugin://org.example.provider/a\nb"),
            None
        );
        assert_eq!(parse_plugin_strm_target("https://example.com/a.mp4"), None);
    }

    #[test]
    fn ui_panel_manifest_validation_enforces_v3_uds_and_entry_path() {
        use crate::{
            HOST_API_METADATA_READ, HOST_API_STRM_WRITE, HOST_METADATA_SEARCH_METHOD,
            HOST_STRM_DELETE_METHOD, HOST_STRM_TRIGGER_SCAN_METHOD, HOST_STRM_UPSERT_METHOD,
            StrmResolveRpcRequest, is_valid_plugin_ui_entry_path, required_host_api_permission,
        };

        assert!(is_valid_plugin_ui_entry_path("/"));
        assert!(is_valid_plugin_ui_entry_path("/index.html"));
        assert!(is_valid_plugin_ui_entry_path("/app/workbench"));
        assert!(!is_valid_plugin_ui_entry_path(""));
        assert!(!is_valid_plugin_ui_entry_path("index.html"));
        assert!(!is_valid_plugin_ui_entry_path("/../secret"));
        assert!(!is_valid_plugin_ui_entry_path("/app?x=1"));
        assert!(!is_valid_plugin_ui_entry_path("/app#hash"));
        assert!(!is_valid_plugin_ui_entry_path("/app\\x"));

        assert_eq!(
            required_host_api_permission(HOST_STRM_UPSERT_METHOD),
            Some(HOST_API_STRM_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_STRM_DELETE_METHOD),
            Some(HOST_API_STRM_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_STRM_TRIGGER_SCAN_METHOD),
            Some(HOST_API_STRM_WRITE)
        );
        assert_eq!(
            required_host_api_permission(HOST_METADATA_SEARCH_METHOD),
            Some(HOST_API_METADATA_READ)
        );

        let valid = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.example.panel",
            "name": "Example Panel",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "transport": "uds-http",
                "entrypoint": "bin/plugin"
            },
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["ui.panel", "strm.resolve"],
            "uiPanel": {
                "title": "Workbench",
                "entryPath": "/index.html"
            },
            "permissions": {
                "hostApi": ["strm.write", "metadata.read"]
            }
        }))
        .expect("v3 uds-http ui.panel manifest should validate");
        assert!(valid.ui_panel.is_some());

        // v2 stdio cannot declare ui.panel
        let v2_ui = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.panel-v2",
            "name": "Panel V2",
            "version": "1.0.0",
            "apiVersion": 2,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["ui.panel"]
        }));
        assert!(v2_ui.is_err());

        // uiPanel config without ui.panel capability is rejected
        let missing_cap = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.example.panel-nocap",
            "name": "Panel No Cap",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "general",
            "category": "UTILITY",
            "uiPanel": { "title": "Oops" }
        }));
        assert!(missing_cap.is_err());

        // StrmResolveRpcRequest remains backwards compatible without userAgent
        let legacy: StrmResolveRpcRequest =
            serde_json::from_value(json!({ "target": "smb://host/share/movie.mkv" }))
                .expect("legacy StrmResolveRpcRequest should deserialize");
        assert_eq!(legacy.target, "smb://host/share/movie.mkv");
        assert_eq!(legacy.user_agent, None);

        let with_ua: StrmResolveRpcRequest = serde_json::from_value(json!({
            "target": "lux-plugin://org.example.panel/123",
            "userAgent": "Infuse/7.7"
        }))
        .expect("StrmResolveRpcRequest with userAgent should deserialize");
        assert_eq!(with_ua.user_agent.as_deref(), Some("Infuse/7.7"));
    }

    #[test]
    fn icon_manifest_validation_and_content_type_detection() {
        use crate::detect_plugin_icon_content_type;

        let valid = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.icon-plugin",
            "name": "Icon Plugin",
            "icon": "assets/icon.svg",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
            "type": "metadata",
            "category": "SCRAPER",
            "capabilities": ["metadata.search"]
        }))
        .expect("valid relative icon path should pass");
        assert_eq!(valid.icon.as_deref(), Some("assets/icon.svg"));

        for bad_icon in [
            "",
            "../icon.svg",
            "/etc/icon.png",
            "assets\\icon.png",
            "assets/icon.html",
            "assets/icon",
            " icon.svg",
        ] {
            let err = PluginManifest::from_value(json!({
                "formatVersion": 1,
                "id": "org.example.bad-icon",
                "name": "Bad Icon",
                "icon": bad_icon,
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": { "kind": "process", "entrypoint": "bin/plugin" },
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"]
            }));
            assert!(err.is_err(), "expected rejection for icon={bad_icon:?}");
        }

        assert_eq!(
            detect_plugin_icon_content_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            Some("image/svg+xml")
        );
        assert_eq!(
            detect_plugin_icon_content_type(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"),
            Some("image/png")
        );
        assert_eq!(
            detect_plugin_icon_content_type(b"\xFF\xD8\xFF\xE0"),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_plugin_icon_content_type(b"RIFF\x24\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(
            detect_plugin_icon_content_type(b"\x00\x00\x01\x00\x01\x00"),
            Some("image/x-icon")
        );
        assert_eq!(detect_plugin_icon_content_type(b"<html></html>"), None);
        assert_eq!(detect_plugin_icon_content_type(b""), None);
    }

    #[test]
    fn adr059_ui_mounts_public_webhooks_and_host_api_permissions_validate() {
        use crate::{
            HOST_API_NOTIFICATIONS_SEND, HOST_API_RUNTIME_PUBLIC_URL, HOST_API_USERS_LIFECYCLE,
            HOST_API_USERS_READ, HOST_NOTIFICATIONS_SEND_METHOD,
            HOST_RUNTIME_PUBLIC_BASE_URL_METHOD, HOST_USERS_CREATE_METHOD, HOST_USERS_GET_METHOD,
            HOST_USERS_LIST_METHOD, HOST_USERS_RESOLVE_BY_USERNAME_METHOD,
            HOST_USERS_SET_BAN_STATE_METHOD, HOST_USERS_SET_EXPIRATION_METHOD,
            HOST_USERS_SET_GROUP_METHOD, QuotaReserveRpcRequest, required_host_api_permission,
        };

        assert_eq!(
            required_host_api_permission(HOST_USERS_GET_METHOD),
            Some(HOST_API_USERS_READ)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_LIST_METHOD),
            Some(HOST_API_USERS_READ)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_RESOLVE_BY_USERNAME_METHOD),
            Some(HOST_API_USERS_READ)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_CREATE_METHOD),
            Some(HOST_API_USERS_LIFECYCLE)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_SET_EXPIRATION_METHOD),
            Some(HOST_API_USERS_LIFECYCLE)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_SET_BAN_STATE_METHOD),
            Some(HOST_API_USERS_LIFECYCLE)
        );
        assert_eq!(
            required_host_api_permission(HOST_USERS_SET_GROUP_METHOD),
            Some(HOST_API_USERS_LIFECYCLE)
        );
        assert_eq!(
            required_host_api_permission(HOST_NOTIFICATIONS_SEND_METHOD),
            Some(HOST_API_NOTIFICATIONS_SEND)
        );
        assert_eq!(
            required_host_api_permission(HOST_RUNTIME_PUBLIC_BASE_URL_METHOD),
            Some(HOST_API_RUNTIME_PUBLIC_URL)
        );

        let manifest = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.example.ext-billing",
            "name": "External Billing",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "transport": "uds-http",
                "entrypoint": "bin/plugin"
            },
            "type": "general",
            "category": "INTEGRATION",
            "capabilities": ["ui.panel", "http.public_webhook", "quota.charge_hook"],
            "uiMounts": [
                {
                    "id": "console",
                    "placement": "admin_nav",
                    "label": "Billing",
                    "icon": "credit-card",
                    "entryPath": "/admin",
                    "order": 50
                },
                {
                    "id": "user-detail",
                    "placement": "admin_user_detail_section",
                    "label": "Membership",
                    "entryPath": "/admin/user"
                },
                {
                    "id": "portal",
                    "placement": "user_portal_nav",
                    "label": "Member Portal",
                    "icon": "sparkles",
                    "entryPath": "/portal",
                    "allowedPathPrefixes": ["/api/portal"]
                },
                {
                    "id": "checkout",
                    "placement": "public_page",
                    "label": "Checkout",
                    "publicSlug": "pay",
                    "entryPath": "/public/pay",
                    "allowedPathPrefixes": ["/api/public"]
                }
            ],
            "publicWebhooks": [
                {
                    "id": "notify",
                    "pathPrefix": "/notify",
                    "methods": ["POST", "GET"]
                }
            ],
            "permissions": {
                "hostApi": [
                    "users.read",
                    "users.lifecycle",
                    "notifications.send",
                    "runtime.public_url"
                ]
            }
        }))
        .expect("valid ADR-059 v3 manifest should pass");

        assert_eq!(manifest.ui_mounts.len(), 4);
        assert_eq!(manifest.public_webhooks.len(), 1);
        let portal_mount = &manifest.ui_mounts[2];
        assert!(portal_mount.matches_sub_path("/portal"));
        assert!(portal_mount.matches_sub_path("/portal/orders"));
        assert!(portal_mount.matches_sub_path("/api/portal/balance"));
        assert!(portal_mount.matches_sub_path("/assets/app.js"));
        assert!(!portal_mount.matches_sub_path("/admin"));
        assert!(!portal_mount.matches_sub_path("/portal-evil"));
        for bad_path in [
            "/portal/%2e%2e/admin",
            "/portal/%2E./admin",
            "/portal/.%2e/admin",
            "/portal/%2fadmin",
            "/portal/%2Fadmin",
            "/portal/%5cadmin",
            "/portal/%5Cadmin",
            "/portal/../admin",
            "/portal/./admin",
            "/portal\\admin",
            "/portal?x=1",
            "/portal#frag",
            "/portal/\x01admin",
            "/assets/%2e%2e/admin",
        ] {
            assert!(
                !portal_mount.matches_sub_path(bad_path),
                "portal_mount must reject traversal/disallowed path {bad_path}"
            );
            assert!(
                !path_matches_prefix(bad_path, "/portal"),
                "path_matches_prefix must reject {bad_path}"
            );
        }

        let webhook = &manifest.public_webhooks[0];
        assert!(webhook.matches_request("POST", "/notify"));
        assert!(webhook.matches_request("post", "/notify/provider-a"));
        assert!(!webhook.matches_request("DELETE", "/notify"));
        assert!(!webhook.matches_request("POST", "/notify-other"));
        for bad_path in [
            "/notify/%2e%2e/admin",
            "/notify/%2E./admin",
            "/notify/.%2e/admin",
            "/notify/%2fadmin",
            "/notify/%5cadmin",
            "/notify/../admin",
            "/notify/./admin",
            "/notify\\admin",
            "/notify?x=1",
            "/notify#frag",
        ] {
            assert!(
                !webhook.matches_request("POST", bad_path),
                "webhook must reject traversal/disallowed path {bad_path}"
            );
        }

        // public_page mount without publicSlug must fail
        let missing_slug = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.example.bad-mount",
            "name": "Bad Mount",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": { "kind": "process", "transport": "uds-http", "entrypoint": "bin/plugin" },
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["ui.panel"],
            "uiMounts": [{
                "id": "p",
                "placement": "public_page",
                "label": "Public",
                "entryPath": "/public"
            }]
        }));
        assert!(missing_slug.is_err());

        // public_webhook without capability or without entries must fail
        let missing_webhook_entries = PluginManifest::from_value(json!({
            "formatVersion": 2,
            "id": "org.example.bad-wh",
            "name": "Bad Webhook",
            "version": "1.0.0",
            "apiVersion": 3,
            "runtime": { "kind": "process", "transport": "uds-http", "entrypoint": "bin/plugin" },
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["http.public_webhook"]
        }));
        assert!(missing_webhook_entries.is_err());

        // quota.reserve defaults quantity to 1
        let quota_req: QuotaReserveRpcRequest = serde_json::from_value(json!({
            "idempotencyKey": "req-1",
            "userId": "u-1",
            "action": "media_request.create"
        }))
        .expect("quota reserve request should deserialize");
        assert_eq!(quota_req.quantity, 1);
    }

    #[test]
    fn adr060_organizer_naming_and_p115_proxy_permissions_and_dtos_validate() {
        use crate::{
            HOST_API_ORGANIZER_NAMING_READ, HOST_API_P115_PROXY,
            HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD, HOST_P115_CLEAN_RECYCLE_BIN_METHOD,
            HOST_P115_CREATE_DIR_METHOD, HOST_P115_DELETE_FILES_METHOD,
            HOST_P115_GET_ACCOUNT_PROFILE_METHOD, HOST_P115_LIST_ACCOUNTS_METHOD,
            HOST_P115_LIST_DIR_ENTRIES_METHOD, HOST_P115_LIST_DIR_FILES_METHOD,
            HOST_P115_LIST_DIR_RECURSIVE_METHOD, HOST_P115_LIST_SHARE_RECURSIVE_METHOD,
            HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD, HOST_P115_SHARE_RECEIVE_METHOD,
            HOST_P115_SHARE_SEND_METHOD, HostP115ListDirEntriesRequest,
            HostP115ListDirRecursiveRequest, HostP115ShareSendRequest,
            required_host_api_permission,
        };

        assert_eq!(
            required_host_api_permission(HOST_ORGANIZER_GET_NAMING_CONFIG_METHOD),
            Some(HOST_API_ORGANIZER_NAMING_READ)
        );
        for method in [
            HOST_P115_LIST_ACCOUNTS_METHOD,
            HOST_P115_GET_ACCOUNT_PROFILE_METHOD,
            HOST_P115_CREATE_DIR_METHOD,
            HOST_P115_LIST_SHARE_RECURSIVE_METHOD,
            HOST_P115_SHARE_RECEIVE_METHOD,
            HOST_P115_SHARE_SEND_METHOD,
            HOST_P115_LIST_DIR_FILES_METHOD,
            HOST_P115_LIST_DIR_ENTRIES_METHOD,
            HOST_P115_LIST_DIR_RECURSIVE_METHOD,
            HOST_P115_RESOLVE_DOWNLOAD_URL_METHOD,
            HOST_P115_DELETE_FILES_METHOD,
            HOST_P115_CLEAN_RECYCLE_BIN_METHOD,
        ] {
            assert_eq!(
                required_host_api_permission(method),
                Some(HOST_API_P115_PROXY)
            );
        }

        let manifest = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.p115-void",
            "name": "115 虚空库工作台",
            "version": "0.2.0",
            "apiVersion": 3,
            "runtime": { "kind": "process", "transport": "uds-http", "entrypoint": "bin/plugin" },
            "type": "general",
            "category": "INTEGRATION",
            "compatibleEditions": ["lux", "lux-hexgate"],
            "capabilities": ["strm.resolve", "ui.panel"],
            "permissions": {
                "hostApi": [
                    "catalog.read",
                    "metadata.read",
                    "strm.write",
                    "organizer.naming.read",
                    "p115.proxy"
                ]
            }
        }))
        .expect("ADR-060 manifest with organizer.naming.read and p115.proxy should validate");
        assert!(
            manifest
                .permissions
                .host_api
                .contains(&HOST_API_ORGANIZER_NAMING_READ.to_owned())
        );
        assert!(
            manifest
                .permissions
                .host_api
                .contains(&HOST_API_P115_PROXY.to_owned())
        );

        let send_req: HostP115ShareSendRequest = serde_json::from_value(json!({
            "accountName": "main",
            "fileIds": ["1001", "1002"],
            "shareDurationDays": -1
        }))
        .expect("shareSend request should deserialize");
        assert_eq!(send_req.file_ids.len(), 2);
        assert_eq!(send_req.share_duration_days, Some(-1));

        let dir_req: HostP115ListDirEntriesRequest = serde_json::from_value(json!({
            "accountName": "main",
            "cid": "0",
            "offset": 0,
            "limit": 100
        }))
        .expect("listDirEntries request should deserialize");
        assert_eq!(dir_req.cid, "0");
        assert_eq!(dir_req.limit, Some(100));

        let tree_req: HostP115ListDirRecursiveRequest = serde_json::from_value(json!({
            "cid": "288811",
            "maxDepth": 4,
            "maxFiles": 2000
        }))
        .expect("listDirRecursive request should deserialize");
        assert_eq!(tree_req.cid, "288811");
        assert_eq!(tree_req.max_depth, Some(4));
        assert_eq!(tree_req.max_files, Some(2000));
    }

    #[test]
    fn adr062_hexpool_probe_proxy_permissions_and_dtos_validate() {
        assert_eq!(
            required_host_api_permission(HOST_HEXPOOL_PROBE_STATUS_METHOD),
            Some(HOST_API_HEXPOOL_PROBE_PROXY)
        );
        assert_eq!(
            required_host_api_permission(HOST_HEXPOOL_PROBE_STATS_METHOD),
            Some(HOST_API_HEXPOOL_PROBE_PROXY)
        );
        assert_eq!(
            required_host_api_permission(HOST_HEXPOOL_PROBE_LOOKUP_METHOD),
            Some(HOST_API_HEXPOOL_PROBE_PROXY)
        );
        assert_eq!(
            required_host_api_permission(HOST_HEXPOOL_PROBE_BATCH_LOOKUP_METHOD),
            Some(HOST_API_HEXPOOL_PROBE_PROXY)
        );
        assert_eq!(
            required_host_api_permission(HOST_HEXPOOL_PROBE_SUBMIT_METHOD),
            Some(HOST_API_HEXPOOL_PROBE_PROXY)
        );
        assert!(ALL_HOST_API_PERMISSIONS.contains(&HOST_API_HEXPOOL_PROBE_PROXY));

        let manifest: PluginManifest = serde_json::from_value(json!({
            "formatVersion": 1,
            "apiVersion": 3,
            "id": "org.lux.sha1-probe-cache",
            "name": "SHA1 Probe Cache",
            "version": "0.1.0",
            "type": "media_probe",
            "category": "MEDIA",
            "compatibleEditions": ["lux", "lux-hexgate"],
            "capabilities": ["media.probe", "media.probe.report", "ui.panel"],
            "runtime": {
                "kind": "process",
                "entrypoint": "bin/lux-plugin-sha1-probe-cache",
                "transport": "uds-http"
            },
            "uiPanel": {
                "title": "SHA1 Cache",
                "entryPath": "/"
            },
            "permissions": {
                "network": ["*"],
                "filesystem": [],
                "hostApi": ["kv.self", "catalog.read", "hexpool.probe.proxy"]
            }
        }))
        .expect("manifest should deserialize");
        manifest
            .validate()
            .expect("media_probe v3 manifest with media.probe.report and hexpool.probe.proxy should validate");

        let report_req: MediaProbeReportRpcRequest = serde_json::from_value(json!({
            "sha1": "0123456789abcdef0123456789abcdef01234567",
            "fileSize": 1024,
            "media": {
                "container": "matroska",
                "sourceSize": 1024,
                "durationTicks": 10_000_000,
                "bitrate": 8000,
                "streams": [{
                    "streamIndex": 0,
                    "streamType": "VIDEO",
                    "codec": "hevc",
                    "language": null,
                    "title": null,
                    "isDefault": true,
                    "isForced": false,
                    "details": {}
                }]
            },
            "probedBy": "lux-container-probe/1"
        }))
        .expect("MediaProbeReportRpcRequest should deserialize");
        assert_eq!(report_req.file_size, 1024);
        assert_eq!(report_req.media.streams.len(), 1);

        let submit_req: HostHexPoolProbeSubmitRequest = serde_json::from_value(json!({
            "items": [{
                "sha1": "0123456789ABCDEF0123456789ABCDEF01234567",
                "fileSize": 2048,
                "media": {
                    "container": "mp4",
                    "sourceSize": 2048,
                    "durationTicks": 5_000_000,
                    "bitrate": 4000,
                    "streams": []
                }
            }]
        }))
        .expect("HostHexPoolProbeSubmitRequest should deserialize");
        assert_eq!(submit_req.items.len(), 1);
    }

    #[test]
    fn limited_counting_writer_checks_json_size_without_allocating_buffer() {
        let small = json!({"k": "value"});
        let encoded_len = serde_json::to_vec(&small).expect("encode").len();
        assert!(super::json_encoded_size_within(&small, encoded_len));
        assert!(!super::json_encoded_size_within(&small, encoded_len - 1));
        assert_eq!(
            super::check_json_encoded_size(&small, encoded_len),
            Ok(encoded_len)
        );
        assert_eq!(
            super::check_json_encoded_size(&small, encoded_len - 1),
            Err(super::JsonSizeCheckError::Exceeded)
        );
    }
}
