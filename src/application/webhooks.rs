use std::{
    collections::{BTreeMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use reqwest::{Client, ClientBuilder, StatusCode, redirect::Policy};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    fs,
    sync::{Mutex, RwLock},
    task::JoinSet,
};
use url::Url;

use crate::application::{
    notification_template,
    plugin_protocol::{NotificationSendRpcRequest, NotificationSendStatus, PluginConfigField},
    plugins::PluginService,
    remote_url_policy::{
        AddressCheckError, HostResolutionError, LOCAL_HOST_SUFFIXES, OutboundHost,
        SystemHostResolver, canonical_ip, domain_matches_any, ipv4_is_benchmark,
        ipv4_is_carrier_grade_nat, ipv4_is_ietf_protocol_assignment, ipv4_is_this_network,
        pin_resolved_addresses, resolve_checked_addresses,
    },
};
use crate::storage::{
    Database, NewNotificationDestination, NewNotificationEvent, StorageError,
    StoredNotificationDelivery, StoredNotificationDestination, UpdateNotificationDestination,
};

pub const BUILTIN_WEBHOOK_PROVIDER_ID: &str = "builtin.webhook";
pub const WEBHOOK_PLUGIN_PROVIDER_ID: &str = "org.lux.webhook";

pub const WEBHOOK_SECRET_FILE: &str = "lux_webhook_secrets.json";
const MAX_NAME_LENGTH: usize = 128;
const MAX_URL_LENGTH: usize = 2048;
const MAX_EVENT_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_PROVIDER_CREDENTIAL_CHARS: usize = 4_096;
const MAX_DELIVERY_ATTEMPTS: i64 = 8;
const MAX_RETRY_DELAY_SECONDS: i64 = 7_200;
const DELIVERY_LEASE_SECONDS: i64 = 60;
/// Idle fallback for the delivery worker. Every in-process producer wakes it through
/// [`WebhookService::delivery_notify`] as soon as a delivery row is committed, so this only covers a
/// row written by a path that cannot notify (there is none today) and it can be slow.
const DELIVERY_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Retry cadence while a batch is still settling. A failed attempt schedules the next one seconds
/// later, so the worker keeps the old 5 s cadence for this long after it last attempted a delivery
/// instead of stretching every retry to the idle fallback.
const DELIVERY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const DELIVERY_RETRY_WINDOW: Duration = Duration::from_secs(60);
const HISTORY_RETENTION_INTERVAL: Duration = Duration::from_secs(60 * 60);
const HISTORY_RETENTION_SECONDS: i64 = 30 * 86_400;
const HISTORY_RETENTION_BATCH_SIZE: i64 = 500;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);
const DELIVERY_CONCURRENCY: usize = 4;
/// Upper bound for DNS-pinned webhook delivery clients kept for TCP/TLS connection reuse.
const WEBHOOK_PINNED_CLIENT_CACHE_CAPACITY: usize = 32;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookDestinationView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub allow_private_network: bool,
    pub event_types: Vec<String>,
    pub payload_format: String,
    pub provider_plugin_id: String,
    pub provider_config: Value,
    pub secret_configured: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookDeliveryView {
    pub id: String,
    pub event_id: String,
    pub destination_id: String,
    pub destination_name: String,
    pub event_type: String,
    pub title: Option<String>,
    pub content: Option<String>,
    pub status: String,
    pub attempt_count: i64,
    pub next_attempt_at: i64,
    pub last_http_status: Option<i64>,
    pub last_error: Option<String>,
    pub delivered_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug)]
pub enum WebhookError {
    Storage(StorageError),
    Io(io::Error),
    Serialization(String),
    Invalid(String),
    HttpResponse {
        status: StatusCode,
        retry_after_seconds: Option<i64>,
    },
    PluginRetryable {
        message: String,
        retry_after_seconds: Option<i64>,
    },
    PluginFailed(String),
    NotFound,
    SecretUnavailable,
    RequestSetup(String),
    Plugin(String),
}

impl_display_error! {
    WebhookError {
        Self::Storage(error) => "webhook storage error: {error}";
        Self::Io(error) => "webhook secret storage error: {error}";
        Self::Serialization(error) => "webhook serialization error: {error}";
        Self::Invalid(error) => "invalid webhook configuration: {error}";
        Self::HttpResponse { status, .. } => "webhook endpoint returned HTTP {status}";
        Self::PluginRetryable { message, .. } => "notification provider is temporarily unavailable: {message}";
        Self::PluginFailed(message) => "notification provider rejected event: {message}";
        Self::NotFound => "webhook destination not found";
        Self::SecretUnavailable => "webhook secret is unavailable";
        Self::RequestSetup(error) => "webhook request setup failed: {error}";
        Self::Plugin(error) => "notification provider failed: {error}";
    }
    from {
        StorageError => Storage,
        io::Error => Io,
    }
}

#[derive(Clone, Debug)]
struct CachedEnabledDestination {
    id: String,
    event_types: Option<Vec<String>>,
    external: bool,
    payload_format: Option<WebhookPayloadFormat>,
    emby_format: bool,
}

impl CachedEnabledDestination {
    fn matches(&self, event_type: &str) -> bool {
        self.event_types.as_ref().is_some_and(|event_types| {
            event_types.is_empty() || event_types.iter().any(|value| value == event_type)
        })
    }

    fn matches_audience(&self, audience: WebhookDeliveryAudience) -> bool {
        match audience {
            WebhookDeliveryAudience::All => true,
            WebhookDeliveryAudience::EmbyOnly => self.emby_format,
            WebhookDeliveryAudience::NonEmbyOnly => !self.emby_format,
        }
    }
}

fn provider_config_uses_emby_format(provider_config_json: &str) -> bool {
    serde_json::from_str::<Value>(provider_config_json)
        .ok()
        .and_then(|value| {
            value
                .get("payloadFormat")
                .and_then(Value::as_str)
                .and_then(WebhookPayloadFormat::from_wire_name)
        })
        == Some(WebhookPayloadFormat::Emby)
}

#[derive(Clone, Debug, Default)]
struct CachedEnabledDestinations {
    destinations: Vec<CachedEnabledDestination>,
    has_wildcard: bool,
    subscribed_events: HashSet<String>,
}

impl CachedEnabledDestinations {
    fn from_rows(rows: Vec<StoredNotificationDestination>) -> Self {
        let mut destinations = Vec::with_capacity(rows.len());
        let mut has_wildcard = false;
        let mut subscribed_events = HashSet::new();
        for destination in rows {
            let event_types = event_types_from_json(&destination.event_types_json).ok();
            if let Some(ref selected) = event_types {
                if selected.is_empty() {
                    has_wildcard = true;
                } else {
                    for event in selected {
                        subscribed_events.insert(event.clone());
                    }
                }
            }
            let external = destination.provider_plugin_id != BUILTIN_WEBHOOK_PROVIDER_ID;
            let payload_format = if external {
                // External providers receive the provider-neutral Lux event.
                Some(WebhookPayloadFormat::Lux)
            } else {
                WebhookPayloadFormat::from_wire_name(&destination.payload_format)
            };
            let emby_format = if external {
                destination.provider_plugin_id == WEBHOOK_PLUGIN_PROVIDER_ID
                    && provider_config_uses_emby_format(&destination.provider_config_json)
            } else {
                payload_format == Some(WebhookPayloadFormat::Emby)
            };
            destinations.push(CachedEnabledDestination {
                id: destination.id,
                event_types,
                external,
                payload_format,
                emby_format,
            });
        }
        Self {
            destinations,
            has_wildcard,
            subscribed_events,
        }
    }

    fn matches_any(&self, event_type: &str) -> bool {
        self.has_wildcard || self.subscribed_events.contains(event_type)
    }

    fn matches_audience(&self, event_type: &str, audience: WebhookDeliveryAudience) -> bool {
        self.matches_any(event_type)
            && self.destinations.iter().any(|destination| {
                destination.matches_audience(audience) && destination.matches(event_type)
            })
    }
}

#[derive(Default)]
struct EnabledDestinationsCache {
    generation: u64,
    snapshot: Option<Arc<CachedEnabledDestinations>>,
}

#[derive(Clone)]
pub struct WebhookService {
    database: Database,
    config_dir: PathBuf,
    secret_lock: Arc<Mutex<()>>,
    server_id: String,
    plugins: Option<PluginService>,
    hexgate: Arc<std::sync::RwLock<Option<crate::application::hexgate::EmbeddedHexgateHandle>>>,
    worker: super::background_loop::BackgroundLoopHandle,
    /// Wakes the delivery worker as soon as [`Self::publish`] commits a delivery row.
    delivery_notify: Arc<tokio::sync::Notify>,
    /// Shared literal client + bounded LRU of DNS-pinned delivery clients.
    http_clients: WebhookHttpClients,
    /// Cached snapshot of enabled destinations, synchronously invalidated on destination mutations.
    enabled_destinations_cache: Arc<RwLock<EnabledDestinationsCache>>,
}

mod delivery;
mod payloads;
#[cfg(test)]
#[path = "webhooks/webhooks_tests.rs"]
mod tests;
mod validation;

use delivery::WebhookHttpClients;
#[cfg(test)]
use payloads::build_event_payload;
use payloads::{build_event_payload_for_format, external_event_payload, plugin_event_from_payload};
use validation::{
    WebhookTarget, delivery_view, destination_view, event_types_from_json, generate_secret,
    is_retryable_http_status, normalize_event_types, normalize_or_generate_secret,
    normalize_payload_format, normalize_provider_credential, parse_retry_after,
    provider_config_json, public_error_message, read_secret_map, resolve_webhook_address,
    retry_delay, unix_now, validate_destination, validate_name, validate_optional_provider_url,
    validate_provider, validate_provider_id, write_secret_map,
};
pub use validation::{WebhookUrlError, canonical_signature, validate_webhook_url};

impl WebhookService {
    pub fn new(database: Database, config_dir: PathBuf) -> Result<Self, WebhookError> {
        let server_id = database.server_id().to_owned();
        Ok(Self {
            database,
            config_dir,
            secret_lock: Arc::new(Mutex::new(())),
            server_id,
            plugins: None,
            hexgate: Arc::new(std::sync::RwLock::new(None)),
            worker: super::background_loop::BackgroundLoopHandle::empty(),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            http_clients: WebhookHttpClients::default(),
            enabled_destinations_cache: Arc::new(RwLock::new(EnabledDestinationsCache::default())),
        })
    }

    pub(crate) fn set_hexgate(
        &self,
        hexgate: Option<crate::application::hexgate::EmbeddedHexgateHandle>,
    ) {
        if let Ok(mut guard) = self.hexgate.write() {
            *guard = hexgate;
        }
    }

    async fn invalidate_enabled_destinations_cache(&self) {
        let mut cache = self.enabled_destinations_cache.write().await;
        cache.generation = cache.generation.wrapping_add(1);
        cache.snapshot = None;
    }

    async fn enabled_destinations_snapshot(
        &self,
    ) -> Result<Arc<CachedEnabledDestinations>, WebhookError> {
        let observed_generation = {
            let cache = self.enabled_destinations_cache.read().await;
            if let Some(snapshot) = cache.snapshot.as_ref() {
                return Ok(Arc::clone(snapshot));
            }
            cache.generation
        };
        let rows = self
            .database
            .notifications()
            .list_enabled_notification_destinations()
            .await?;
        let snapshot = Arc::new(CachedEnabledDestinations::from_rows(rows));
        let mut cache = self.enabled_destinations_cache.write().await;
        if cache.generation == observed_generation {
            cache.snapshot = Some(Arc::clone(&snapshot));
        }
        Ok(snapshot)
    }

    /// Resolves cover image URL (preferring series/item Backdrop, then Primary) and item detail URL
    /// for notification payloads.
    pub(crate) async fn resolve_item_media_urls(
        &self,
        item_id: &str,
        series_id: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        let public_base_url =
            crate::application::settings::read_public_base_url(&self.database, None).await;
        resolve_notification_media_urls(
            &self.database,
            public_base_url.as_deref(),
            item_id,
            series_id,
            item_id,
        )
        .await
    }

    fn has_hexgate_subscribers(&self, event_type: &str) -> bool {
        let Some(hexgate) = self.hexgate.read().ok().and_then(|guard| guard.clone()) else {
            return false;
        };
        let state = hexgate.state();
        let cfg = state.config.read();
        if cfg.notification.enabled
            && hexgate_server::hexgate_services::is_notification_event_enabled(
                &cfg.notification,
                event_type,
            )
        {
            return true;
        }
        cfg.notifications.enabled && cfg.notifications.channels.iter().any(|c| c.enabled)
    }

    /// Returns `true` if at least one enabled notification destination, enabled v2 plugin, or
    /// embedded Hexgate notification channel subscribes to `event_type`.
    ///
    /// Callers on hot paths (playback, metadata refresh, scanner) check this before hydrating
    /// database metadata and allocating JSON payloads.
    pub(crate) async fn has_subscribers(&self, event_type: &str) -> bool {
        match self.enabled_destinations_snapshot().await {
            Ok(snapshot) if snapshot.matches_any(event_type) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
        if let Some(plugins) = self.plugins.as_ref()
            && plugins.has_event_subscribers(event_type).await
        {
            return true;
        }
        self.has_hexgate_subscribers(event_type)
    }

    /// Returns `true` if at least one enabled Emby-formatted destination (either `builtin.webhook`
    /// with `payloadFormat = EMBY` or `org.lux.webhook` with `providerConfig.payloadFormat = EMBY`)
    /// subscribes to `event_type`.
    pub(crate) async fn has_emby_subscribers(&self, event_type: &str) -> bool {
        match self.enabled_destinations_snapshot().await {
            Ok(snapshot) => {
                snapshot.matches_audience(event_type, WebhookDeliveryAudience::EmbyOnly)
            }
            Err(_) => false,
        }
    }

    /// Returns `true` if at least one enabled non-Emby notification destination, enabled v2
    /// event-subscribing plugin, or embedded Hexgate notification channel subscribes to
    /// `event_type`.
    pub(crate) async fn has_non_emby_subscribers(&self, event_type: &str) -> bool {
        match self.enabled_destinations_snapshot().await {
            Ok(snapshot)
                if snapshot.matches_audience(event_type, WebhookDeliveryAudience::NonEmbyOnly) =>
            {
                return true;
            }
            Ok(_) => {}
            Err(_) => return true,
        }
        if let Some(plugins) = self.plugins.as_ref()
            && plugins.has_event_subscribers(event_type).await
        {
            return true;
        }
        self.has_hexgate_subscribers(event_type)
    }

    pub fn with_plugins(mut self, plugins: PluginService) -> Self {
        self.plugins = Some(plugins);
        self
    }

    pub async fn create_destination(
        &self,
        name: &str,
        url: &str,
        enabled: bool,
        allow_private_network: bool,
        event_types: &[String],
        secret: Option<&str>,
    ) -> Result<(WebhookDestinationView, String), WebhookError> {
        self.create_destination_with_format(
            name,
            url,
            enabled,
            allow_private_network,
            event_types,
            secret,
            WebhookPayloadFormat::Lux.as_str(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_destination_with_format(
        &self,
        name: &str,
        url: &str,
        enabled: bool,
        allow_private_network: bool,
        event_types: &[String],
        secret: Option<&str>,
        payload_format: &str,
    ) -> Result<(WebhookDestinationView, String), WebhookError> {
        self.create_destination_with_provider(
            name,
            url,
            enabled,
            allow_private_network,
            event_types,
            secret,
            payload_format,
            BUILTIN_WEBHOOK_PROVIDER_ID,
            &Value::Object(Map::new()),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_destination_with_provider(
        &self,
        name: &str,
        url: &str,
        enabled: bool,
        allow_private_network: bool,
        event_types: &[String],
        secret: Option<&str>,
        payload_format: &str,
        provider_plugin_id: &str,
        provider_config: &Value,
    ) -> Result<(WebhookDestinationView, String), WebhookError> {
        let name = validate_name(name)?;
        let provider_plugin_id = validate_provider_id(provider_plugin_id)?;
        validate_provider(self, provider_plugin_id, provider_config, true).await?;
        let url = if provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID {
            validate_destination(url, allow_private_network).map(Some)?
        } else {
            validate_optional_provider_url(url, allow_private_network)?
        };
        let event_types = normalize_event_types(event_types)?;
        let payload_format = normalize_payload_format(payload_format)?;
        let provider_config_json = provider_config_json(provider_config)?;
        let secret = if self.provider_declares_secret(provider_plugin_id).await? {
            normalize_provider_credential(secret.ok_or_else(|| {
                WebhookError::Invalid("notification provider credential is required".to_owned())
            })?)?
        } else {
            normalize_or_generate_secret(secret)?
        };
        let id = uuid::Uuid::now_v7().to_string();
        self.set_secret(&id, Some(&secret)).await?;
        let event_types_json = serde_json::to_string(&event_types)
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        if let Err(error) = self
            .database
            .notifications()
            .create_notification_destination(NewNotificationDestination {
                id: &id,
                name,
                url: url.as_ref().map(Url::as_str).unwrap_or_default(),
                enabled,
                allow_private_network,
                event_types_json: &event_types_json,
                payload_format: payload_format.as_str(),
                provider_plugin_id,
                provider_config_json: &provider_config_json,
            })
            .await
        {
            let _ = self.set_secret(&id, None).await;
            return Err(error.into());
        }
        self.invalidate_enabled_destinations_cache().await;
        let destination = self.view_by_id(&id).await?.ok_or(WebhookError::NotFound)?;
        Ok((destination, secret))
    }

    pub async fn list_destinations(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<WebhookDestinationView>, WebhookError> {
        let destinations = self
            .database
            .notifications()
            .list_notification_destinations(offset, limit)
            .await?;
        let secrets = self.read_secrets().await?;
        destinations
            .into_iter()
            .map(|destination| {
                let secret_configured = secrets.contains_key(&destination.id);
                destination_view(destination, secret_configured)
            })
            .collect()
    }

    pub async fn get_destination(
        &self,
        id: &str,
    ) -> Result<Option<WebhookDestinationView>, WebhookError> {
        self.view_by_id(id).await
    }

    pub async fn list_deliveries(
        &self,
        offset: i64,
        limit: i64,
        status: Option<&str>,
        destination_id: Option<&str>,
    ) -> Result<(Vec<WebhookDeliveryView>, i64), WebhookError> {
        let notifications = self.database.notifications();
        let total = notifications
            .count_notification_deliveries(status, destination_id)
            .await?;
        let deliveries = notifications
            .list_notification_deliveries(offset, limit, status, destination_id)
            .await?
            .into_iter()
            .map(delivery_view)
            .collect();
        Ok((deliveries, total))
    }

    pub async fn retry_delivery(&self, id: &str) -> Result<(), WebhookError> {
        if !self
            .database
            .notifications()
            .retry_notification_delivery(id)
            .await?
        {
            return Err(WebhookError::NotFound);
        }
        self.delivery_notify.notify_one();
        Ok(())
    }

    pub async fn update_destination(
        &self,
        id: &str,
        name: Option<&str>,
        url: Option<&str>,
        enabled: Option<bool>,
        allow_private_network: Option<bool>,
        event_types: Option<&[String]>,
    ) -> Result<WebhookDestinationView, WebhookError> {
        self.update_destination_with_format(
            id,
            name,
            url,
            enabled,
            allow_private_network,
            event_types,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_destination_with_format(
        &self,
        id: &str,
        name: Option<&str>,
        url: Option<&str>,
        enabled: Option<bool>,
        allow_private_network: Option<bool>,
        event_types: Option<&[String]>,
        payload_format: Option<&str>,
    ) -> Result<WebhookDestinationView, WebhookError> {
        self.update_destination_with_provider(
            id,
            name,
            url,
            enabled,
            allow_private_network,
            event_types,
            payload_format,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_destination_with_provider(
        &self,
        id: &str,
        name: Option<&str>,
        url: Option<&str>,
        enabled: Option<bool>,
        allow_private_network: Option<bool>,
        event_types: Option<&[String]>,
        payload_format: Option<&str>,
        provider_plugin_id: Option<&str>,
        provider_config: Option<&Value>,
        secret: Option<&str>,
    ) -> Result<WebhookDestinationView, WebhookError> {
        let current = self
            .database
            .notifications()
            .find_notification_destination(id)
            .await?
            .ok_or(WebhookError::NotFound)?;
        let next_allow_private_network =
            allow_private_network.unwrap_or(current.allow_private_network);
        let validated_name = name.map(validate_name).transpose()?;
        let next_provider_id = provider_plugin_id.unwrap_or(&current.provider_plugin_id);
        let next_provider_id = validate_provider_id(next_provider_id)?;
        let current_provider_config = if provider_config.is_none() {
            serde_json::from_str(&current.provider_config_json)
                .map_err(|error| WebhookError::Serialization(error.to_string()))?
        } else {
            Value::Null
        };
        let next_provider_config = provider_config.unwrap_or(&current_provider_config);
        let provider_changed = next_provider_id != current.provider_plugin_id;
        validate_provider(
            self,
            next_provider_id,
            next_provider_config,
            provider_config.is_some() || provider_changed,
        )
        .await?;
        let validated_url = url
            .map(|value| {
                if next_provider_id == BUILTIN_WEBHOOK_PROVIDER_ID {
                    validate_destination(value, next_allow_private_network).map(Some)
                } else {
                    validate_optional_provider_url(value, next_allow_private_network)
                }
            })
            .transpose()?;
        if next_provider_id == BUILTIN_WEBHOOK_PROVIDER_ID && validated_url.is_none() {
            validate_destination(&current.url, next_allow_private_network)?;
        } else if next_provider_id != BUILTIN_WEBHOOK_PROVIDER_ID
            && validated_url.is_none()
            && !current.url.trim().is_empty()
        {
            validate_optional_provider_url(&current.url, next_allow_private_network)?;
        }
        let normalized_event_types = event_types.map(normalize_event_types).transpose()?;
        let event_types_json = normalized_event_types
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        let normalized_payload_format = payload_format.map(normalize_payload_format).transpose()?;
        let provider_config_json = provider_config.map(provider_config_json).transpose()?;
        let submitted_secret = secret.map(str::trim).filter(|value| !value.is_empty());
        let secret_change = if provider_changed {
            if self.secret_is_generated(next_provider_id) {
                // The host owns the built-in HMAC secret, so a browser switch can regenerate it.
                Some(SecretChange::Set(match submitted_secret {
                    Some(value) => normalize_or_generate_secret(Some(value))?,
                    None => generate_secret()?,
                }))
            } else if self.provider_declares_secret(next_provider_id).await? {
                let value = submitted_secret.ok_or_else(|| {
                    WebhookError::Invalid(
                        "changing the notification provider requires its credential".to_owned(),
                    )
                })?;
                Some(SecretChange::Set(normalize_provider_credential(value)?))
            } else {
                // The new provider never declared this credential, so it must not receive it.
                Some(SecretChange::Clear)
            }
        } else {
            submitted_secret
                .map(|value| {
                    if self.secret_is_generated(next_provider_id) {
                        normalize_or_generate_secret(Some(value))
                    } else {
                        normalize_provider_credential(value)
                    }
                    .map(SecretChange::Set)
                })
                .transpose()?
        };
        let previous_secret = self.secret_value(id).await?;
        self.write_destination_with_secret(id, previous_secret, secret_change, async {
            let updated = self
                .database
                .notifications()
                .update_notification_destination(
                    id,
                    UpdateNotificationDestination {
                        name: validated_name,
                        url: validated_url
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map(Url::as_str),
                        enabled,
                        allow_private_network,
                        event_types_json: event_types_json.as_deref(),
                        payload_format: normalized_payload_format.map(WebhookPayloadFormat::as_str),
                        provider_plugin_id,
                        provider_config_json: provider_config_json.as_deref(),
                    },
                )
                .await?;
            if !updated {
                return Err(WebhookError::NotFound);
            }
            Ok(())
        })
        .await?;
        self.invalidate_enabled_destinations_cache().await;
        self.view_by_id(id).await?.ok_or(WebhookError::NotFound)
    }

    pub async fn delete_destination(&self, id: &str) -> Result<(), WebhookError> {
        if !self
            .database
            .notifications()
            .delete_notification_destination(id)
            .await?
        {
            return Err(WebhookError::NotFound);
        }
        self.invalidate_enabled_destinations_cache().await;
        self.set_secret(id, None).await
    }

    /// Rotates the target secret.
    ///
    /// The built-in webhook provider generates a fresh HMAC secret. A provider that declares a
    /// `secret` config field receives its credential from the administrator, so rotating it means
    /// overwriting the stored value with the submitted one.
    pub async fn rotate_secret(
        &self,
        id: &str,
        new_secret: Option<&str>,
    ) -> Result<String, WebhookError> {
        let destination = self
            .database
            .notifications()
            .find_notification_destination(id)
            .await?
            .ok_or(WebhookError::NotFound)?;
        if !self
            .provider_declares_secret(&destination.provider_plugin_id)
            .await?
        {
            let secret = generate_secret()?;
            self.set_secret(id, Some(&secret)).await?;
            return Ok(secret);
        }
        let submitted = new_secret
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                WebhookError::Invalid("notification provider credential is required".to_owned())
            })?;
        let secret = normalize_provider_credential(submitted)?;
        self.set_secret(id, Some(&secret)).await?;
        Ok(secret)
    }

    pub async fn publish(
        &self,
        event_type: WebhookEventType,
        dedupe_key: &str,
        occurred_at: i64,
        data: Value,
    ) -> Result<Option<String>, WebhookError> {
        self.publish_to_audience(
            event_type,
            dedupe_key,
            occurred_at,
            data,
            WebhookDeliveryAudience::All,
        )
        .await
    }

    pub(crate) async fn publish_to_audience(
        &self,
        event_type: WebhookEventType,
        dedupe_key: &str,
        occurred_at: i64,
        data: Value,
        audience: WebhookDeliveryAudience,
    ) -> Result<Option<String>, WebhookError> {
        let destinations = self.enabled_destinations_snapshot().await?;
        let event_name = event_type.as_str();
        // Keyed by payload format and whether the target is an external plugin: plugins receive
        // the Lux envelope with the host-built Emby object, which native targets must not see.
        let mut destination_groups = BTreeMap::<(WebhookPayloadFormat, bool), Vec<String>>::new();
        if destinations.matches_any(event_name) {
            for destination in &destinations.destinations {
                if !destination.matches_audience(audience) || !destination.matches(event_name) {
                    continue;
                }
                let payload_format = destination.payload_format.ok_or_else(|| {
                    WebhookError::Invalid("unknown webhook payload format".to_owned())
                })?;
                destination_groups
                    .entry((payload_format, destination.external))
                    .or_default()
                    .push(destination.id.clone());
            }
        }
        let destination_groups_was_empty = destination_groups.is_empty();
        let mut first_event_id = None;
        let mut any_inserted = false;
        for ((payload_format, external), destination_ids) in destination_groups {
            let event_id = uuid::Uuid::now_v7().to_string();
            let payload = if external {
                let with_emby = external_event_payload(
                    &self.server_id,
                    &event_id,
                    event_type,
                    occurred_at,
                    data.clone(),
                )?;
                let encoded_len = serde_json::to_vec(&with_emby)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX);
                if encoded_len > MAX_EVENT_PAYLOAD_BYTES {
                    build_event_payload_for_format(
                        &self.server_id,
                        &event_id,
                        event_type,
                        occurred_at,
                        WebhookPayloadFormat::Lux,
                        data.clone(),
                    )?
                } else {
                    with_emby
                }
            } else {
                build_event_payload_for_format(
                    &self.server_id,
                    &event_id,
                    event_type,
                    occurred_at,
                    payload_format,
                    data.clone(),
                )?
            };
            let payload_json = serde_json::to_vec(&payload)
                .map_err(|error| WebhookError::Serialization(error.to_string()))?;
            if payload_json.len() > MAX_EVENT_PAYLOAD_BYTES {
                return Err(WebhookError::Invalid(
                    "event payload is too large".to_owned(),
                ));
            }
            let payload_json = String::from_utf8(payload_json)
                .map_err(|error| WebhookError::Serialization(error.to_string()))?;
            let event_dedupe_key = match (payload_format, external) {
                (_, true) => format!("{dedupe_key}:PLUGIN"),
                (WebhookPayloadFormat::Lux, false) => dedupe_key.to_owned(),
                (WebhookPayloadFormat::Emby, false) => format!("{dedupe_key}:EMBY"),
            };
            let inserted = self
                .database
                .notifications()
                .insert_notification_event_with_deliveries(
                    NewNotificationEvent {
                        id: &event_id,
                        event_type: event_name,
                        schema_version: 1,
                        occurred_at,
                        dedupe_key: &event_dedupe_key,
                        payload_json: &payload_json,
                    },
                    &destination_ids,
                )
                .await?;
            if inserted {
                any_inserted = true;
                // Wake the delivery worker now instead of waiting for the idle fallback.
                self.delivery_notify.notify_one();
                if first_event_id.is_none() {
                    first_event_id = Some(event_id);
                }
            }
        }
        if matches!(
            audience,
            WebhookDeliveryAudience::All | WebhookDeliveryAudience::NonEmbyOnly
        ) && (any_inserted || destination_groups_was_empty)
        {
            let dispatch_event_id = first_event_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
            if let Some(hexgate) = self.hexgate.read().ok().and_then(|guard| guard.clone())
                && let Ok(rendered) = payloads::build_event_payload(
                    &self.server_id,
                    &dispatch_event_id,
                    event_type,
                    occurred_at,
                    data.clone(),
                )
            {
                let title = rendered
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(event_name)
                    .to_owned();
                let content = rendered
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(event_name)
                    .to_owned();
                let image_url = rendered
                    .get("image")
                    .and_then(Value::as_str)
                    .or_else(|| rendered.get("imageUrl").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let mut detail_url = rendered
                    .get("link")
                    .and_then(Value::as_str)
                    .or_else(|| rendered.get("detailUrl").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if detail_url.is_none() {
                    detail_url =
                        crate::application::settings::read_public_base_url(&self.database, None)
                            .await
                            .map(|url| url.trim().trim_end_matches('/').to_owned())
                            .filter(|url| !url.is_empty());
                }
                let event_type_owned = event_name.to_owned();
                tokio::spawn(async move {
                    let mut payload =
                        hexgate_server::hexgate_services::RichNotificationPayload::new(
                            title, content,
                        )
                        .with_event_type(event_type_owned);
                    if let Some(url) = image_url {
                        payload = payload.with_image_url(url);
                    }
                    if let Some(url) = detail_url {
                        payload = payload.with_detail_url(url);
                    }
                    if let Err(err) = hexgate
                        .state()
                        .services
                        .notifications
                        .send_rich_notification(&payload)
                        .await
                    {
                        tracing::debug!(
                            error = %err,
                            "forwarding Lux notification event to Hexgate NotificationService failed"
                        );
                    }
                });
            }
            if let Some(plugins) = self.plugins.as_ref()
                && plugins.has_event_subscribers(event_name).await
            {
                plugins.dispatch_event_async(event_name, dispatch_event_id, occurred_at, data);
            }
        }
        Ok(first_event_id)
    }

    pub async fn test_destination(&self, id: &str) -> Result<u16, WebhookError> {
        let destination = self
            .database
            .notifications()
            .find_notification_destination(id)
            .await?
            .ok_or(WebhookError::NotFound)?;
        let secret = self.read_secrets().await?.remove(id);
        let is_builtin = destination.provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID;
        let requires_secret = is_builtin
            || self
                .provider_declares_secret(&destination.provider_plugin_id)
                .await?;
        if requires_secret && secret.is_none() {
            return Err(WebhookError::SecretUnavailable);
        }
        let event_id = uuid::Uuid::now_v7().to_string();
        let payload = if is_builtin {
            let payload_format = WebhookPayloadFormat::from_wire_name(&destination.payload_format)
                .ok_or_else(|| {
                    WebhookError::Invalid("unknown webhook payload format".to_owned())
                })?;
            build_event_payload_for_format(
                &self.server_id,
                &event_id,
                WebhookEventType::JobFailed,
                unix_now(),
                payload_format,
                json!({"test": true}),
            )?
        } else {
            external_event_payload(
                &self.server_id,
                &event_id,
                WebhookEventType::JobFailed,
                unix_now(),
                json!({"test": true}),
            )?
        };
        let payload = serde_json::to_vec(&payload)
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        if is_builtin {
            let secret = secret.ok_or(WebhookError::SecretUnavailable)?;
            self.send_http(
                &destination.url,
                destination.allow_private_network,
                &secret,
                &event_id,
                WebhookEventType::JobFailed.as_str(),
                &payload,
            )
            .await
        } else {
            self.send_plugin_payload(
                &destination.provider_plugin_id,
                &destination.url,
                destination.allow_private_network,
                &destination.provider_config_json,
                &String::from_utf8(payload)
                    .map_err(|error| WebhookError::Serialization(error.to_string()))?,
                secret.as_ref(),
            )
            .await
        }
    }

    async fn view_by_id(&self, id: &str) -> Result<Option<WebhookDestinationView>, WebhookError> {
        let Some(destination) = self
            .database
            .notifications()
            .find_notification_destination(id)
            .await?
        else {
            return Ok(None);
        };
        let secrets = self.read_secrets().await?;
        Ok(Some(destination_view(
            destination,
            secrets.contains_key(id),
        )?))
    }

    /// Whether the built-in webhook provider owns the generated HMAC secret.
    fn secret_is_generated(&self, provider_plugin_id: &str) -> bool {
        provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID
    }

    /// Whether the provider declared a per-destination credential in its manifest.
    async fn provider_declares_secret(
        &self,
        provider_plugin_id: &str,
    ) -> Result<bool, WebhookError> {
        if self.secret_is_generated(provider_plugin_id) {
            return Ok(false);
        }
        let plugins = self.plugins.as_ref().ok_or_else(|| {
            WebhookError::Plugin("notification plugin service is unavailable".to_owned())
        })?;
        plugins
            .notification_provider_declares_secret(provider_plugin_id)
            .await
            .map_err(|error| WebhookError::Plugin(error.to_string()))
    }

    async fn secret_value(&self, id: &str) -> Result<Option<String>, WebhookError> {
        Ok(self.read_secrets().await?.get(id).cloned())
    }

    /// Applies a pending secret change and rolls it back when the database write fails.
    ///
    /// A destination is a database row plus a credential in the secret store. Writing the secret
    /// first and restoring the previous value on failure keeps the two in step: no update can leave
    /// a destination holding a credential for a provider it no longer points at.
    async fn write_destination_with_secret<F>(
        &self,
        id: &str,
        previous_secret: Option<String>,
        change: Option<SecretChange>,
        write: F,
    ) -> Result<(), WebhookError>
    where
        F: std::future::Future<Output = Result<(), WebhookError>>,
    {
        let Some(change) = change else {
            return write.await;
        };
        let (written_secret, actual_previous) = {
            let _guard = self.secret_lock.lock().await;
            let mut secrets = read_secret_map(&self.secret_path()).await?;
            let actual_previous = secrets.get(id).cloned();
            let written = match &change {
                SecretChange::Set(secret) => {
                    secrets.insert(id.to_owned(), secret.clone());
                    Some(secret.clone())
                }
                SecretChange::Clear => {
                    secrets.remove(id);
                    None
                }
            };
            write_secret_map(&self.secret_path(), &secrets).await?;
            (written, actual_previous.or(previous_secret))
        };
        match write.await {
            Ok(()) => Ok(()),
            Err(error) => {
                // Compare-and-swap rollback: only restore `actual_previous` if no concurrent
                // secret rotation overwrote our entry while the DB transaction was running.
                let _guard = self.secret_lock.lock().await;
                if let Ok(mut secrets) = read_secret_map(&self.secret_path()).await
                    && secrets.get(id).cloned() == written_secret
                {
                    match actual_previous {
                        Some(prev) => {
                            secrets.insert(id.to_owned(), prev);
                        }
                        None => {
                            secrets.remove(id);
                        }
                    }
                    let _ = write_secret_map(&self.secret_path(), &secrets).await;
                }
                Err(error)
            }
        }
    }

    async fn read_secrets(&self) -> Result<BTreeMap<String, String>, WebhookError> {
        read_secret_map(&self.secret_path()).await
    }

    async fn set_secret(&self, id: &str, secret: Option<&str>) -> Result<(), WebhookError> {
        let _guard = self.secret_lock.lock().await;
        let mut secrets = read_secret_map(&self.secret_path()).await?;
        match secret {
            Some(value) => {
                secrets.insert(id.to_owned(), value.to_owned());
            }
            None => {
                secrets.remove(id);
            }
        }
        write_secret_map(&self.secret_path(), &secrets).await
    }

    fn secret_path(&self) -> PathBuf {
        self.config_dir.join(WEBHOOK_SECRET_FILE)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WebhookDeliveryAudience {
    All,
    EmbyOnly,
    NonEmbyOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebhookEventType {
    MediaAdded,
    MediaRemoved,
    ScanCompleted,
    ScanFailed,
    MetadataUpdated,
    JobFailed,
    PlaybackStarted,
    PlaybackPaused,
    PlaybackProgress,
    PlaybackStopped,
}

/// A pending change of the destination secret.
///
/// A credential belongs to exactly one provider, so switching providers either replaces or drops
/// the stored value instead of reusing it for the new provider.
#[derive(Clone, Debug, Eq, PartialEq)]
enum SecretChange {
    Set(String),
    Clear,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WebhookPayloadFormat {
    Lux,
    Emby,
}

impl WebhookPayloadFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lux => "LUX",
            Self::Emby => "EMBY",
        }
    }

    pub fn from_wire_name(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "LUX" => Some(Self::Lux),
            "EMBY" => Some(Self::Emby),
            _ => None,
        }
    }
}

impl WebhookEventType {
    const fn is_playback(self) -> bool {
        matches!(
            self,
            Self::PlaybackStarted
                | Self::PlaybackPaused
                | Self::PlaybackProgress
                | Self::PlaybackStopped
        )
    }

    pub const ALL: [Self; 10] = [
        Self::MediaAdded,
        Self::MediaRemoved,
        Self::ScanCompleted,
        Self::ScanFailed,
        Self::MetadataUpdated,
        Self::JobFailed,
        Self::PlaybackStarted,
        Self::PlaybackPaused,
        Self::PlaybackProgress,
        Self::PlaybackStopped,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MediaAdded => "MEDIA_ADDED",
            Self::MediaRemoved => "MEDIA_REMOVED",
            Self::ScanCompleted => "SCAN_COMPLETED",
            Self::ScanFailed => "SCAN_FAILED",
            Self::MetadataUpdated => "METADATA_UPDATED",
            Self::JobFailed => "JOB_FAILED",
            Self::PlaybackStarted => "PLAYBACK_STARTED",
            Self::PlaybackPaused => "PLAYBACK_PAUSED",
            Self::PlaybackProgress => "PLAYBACK_PROGRESS",
            Self::PlaybackStopped => "PLAYBACK_STOPPED",
        }
    }

    pub fn from_wire_name(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|event_type| event_type.as_str() == value)
    }
}

/// Resolves the best cover image URL (preferring series/item Backdrop, then Primary) and
/// clickable item detail URL for Lux notification payloads.
pub(crate) async fn resolve_notification_media_urls(
    database: &Database,
    public_base_url: Option<&str>,
    item_id: &str,
    series_id: Option<&str>,
    detail_item_id: &str,
) -> (Option<String>, Option<String>) {
    let Some(base) = public_base_url
        .map(str::trim)
        .map(|value| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty())
    else {
        return (None, None);
    };
    let detail_url = Some(format!("{base}/item/{detail_item_id}"));
    let mut lookup_ids = Vec::with_capacity(2);
    if let Some(series_id) = series_id.filter(|id| !id.trim().is_empty()) {
        lookup_ids.push(series_id.to_owned());
    }
    if !item_id.trim().is_empty() && !lookup_ids.iter().any(|existing| existing == item_id) {
        lookup_ids.push(item_id.to_owned());
    }
    let images_by_item = if lookup_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        database
            .list_item_images_by_ids(&lookup_ids)
            .await
            .unwrap_or_default()
    };
    let has_image = |id: &str, kind: &str| {
        images_by_item.get(id).is_some_and(|rows| {
            rows.iter()
                .any(|row| row.image_type.eq_ignore_ascii_case(kind))
        })
    };
    let image_url = series_id
        .filter(|id| has_image(id, "BACKDROP"))
        .map(|id| format!("{base}/emby/Items/{id}/Images/Backdrop?maxWidth=960"))
        .or_else(|| {
            has_image(item_id, "BACKDROP")
                .then(|| format!("{base}/emby/Items/{item_id}/Images/Backdrop?maxWidth=960"))
        })
        .or_else(|| {
            series_id
                .filter(|id| has_image(id, "PRIMARY"))
                .map(|id| format!("{base}/emby/Items/{id}/Images/Primary?maxWidth=720"))
        })
        .or_else(|| {
            has_image(item_id, "PRIMARY")
                .then(|| format!("{base}/emby/Items/{item_id}/Images/Primary?maxWidth=720"))
        });
    (image_url, detail_url)
}

#[cfg(test)]
mod subscriber_cache_tests {
    use serde_json::json;

    use super::{WebhookEventType, WebhookService};
    use crate::{application::plugins::PluginService, config::Config, storage::Database};

    #[tokio::test]
    async fn has_subscribers_caches_destinations_and_invalidates_on_mutations()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = WebhookService::new(database.clone(), config_dir)?;

        // Cold cache performs 1 query; warm cache performs 0 queries on both check and publish.
        database.reset_query_count();
        assert!(
            !service
                .has_subscribers(WebhookEventType::PlaybackStopped.as_str())
                .await
        );
        assert_eq!(database.query_count(), 1);

        database.reset_query_count();
        assert!(
            !service
                .has_subscribers(WebhookEventType::PlaybackStopped.as_str())
                .await
        );
        assert!(
            service
                .publish(
                    WebhookEventType::PlaybackStopped,
                    "zero-sub-1",
                    1_700_000_000,
                    json!({"itemId": "item-1"}),
                )
                .await?
                .is_none()
        );
        assert_eq!(database.query_count(), 0);

        // Creating a destination synchronously invalidates the cache.
        let (destination, _) = service
            .create_destination(
                "Playback hook",
                "http://127.0.0.1:8787/hook",
                true,
                true,
                &["PLAYBACK_STOPPED".to_owned()],
                None,
            )
            .await?;
        database.reset_query_count();
        assert!(
            service
                .has_subscribers(WebhookEventType::PlaybackStopped.as_str())
                .await
        );
        assert!(
            !service
                .has_subscribers(WebhookEventType::ScanCompleted.as_str())
                .await
        );
        assert_eq!(database.query_count(), 1);

        // Disabling synchronously invalidates the cache.
        service
            .update_destination(&destination.id, None, None, Some(false), None, None)
            .await?;
        assert!(
            !service
                .has_subscribers(WebhookEventType::PlaybackStopped.as_str())
                .await
        );

        // Re-enabling with wildcard (empty event list) subscribes to all events.
        service
            .update_destination(&destination.id, None, None, Some(true), None, Some(&[]))
            .await?;
        assert!(
            service
                .has_subscribers(WebhookEventType::ScanCompleted.as_str())
                .await
        );

        // Deleting synchronously invalidates the cache.
        service.delete_destination(&destination.id).await?;
        assert!(
            !service
                .has_subscribers(WebhookEventType::ScanCompleted.as_str())
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn has_subscribers_accounts_for_enabled_v2_event_plugins()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.example.webhook-event-sub";
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Webhook Event Sub",
                "version": "1.0.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "general",
                "category": "AUTOMATION",
                "capabilities": ["events.subscribe"],
                "subscribedEvents": ["METADATA_UPDATED"],
                "permissions": {"network": [], "filesystem": [], "hostApi": ["kv.self"]},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
        plugins.install(PLUGIN_ID).await?;
        let service =
            WebhookService::new(database.clone(), config_dir)?.with_plugins(plugins.clone());

        // Installed but disabled (pending hostApi approval): no subscriber.
        assert!(
            !service
                .has_subscribers(WebhookEventType::MetadataUpdated.as_str())
                .await
        );
        database.reset_query_count();
        assert!(
            !service
                .has_subscribers(WebhookEventType::ScanCompleted.as_str())
                .await
        );
        assert_eq!(database.query_count(), 0);

        // Once approved and enabled, has_subscribers returns true for subscribed event only.
        plugins
            .set_enabled_with_approval(PLUGIN_ID, true, Some(&["kv.self".to_owned()]))
            .await?;
        assert!(
            service
                .has_subscribers(WebhookEventType::MetadataUpdated.as_str())
                .await
        );
        assert!(
            !service
                .has_subscribers(WebhookEventType::ScanCompleted.as_str())
                .await
        );

        plugins.set_enabled(PLUGIN_ID, false).await?;
        assert!(
            !service
                .has_subscribers(WebhookEventType::MetadataUpdated.as_str())
                .await
        );
        Ok(())
    }
}
