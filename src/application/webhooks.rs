use std::{
    collections::BTreeMap,
    fmt, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use reqwest::{Client, ClientBuilder, StatusCode, redirect::Policy};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{fs, sync::Mutex, task::JoinSet};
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

impl fmt::Display for WebhookError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "webhook storage error: {error}"),
            Self::Io(error) => write!(formatter, "webhook secret storage error: {error}"),
            Self::Serialization(error) => write!(formatter, "webhook serialization error: {error}"),
            Self::Invalid(error) => write!(formatter, "invalid webhook configuration: {error}"),
            Self::HttpResponse { status, .. } => {
                write!(formatter, "webhook endpoint returned HTTP {status}")
            }
            Self::PluginRetryable { message, .. } => {
                write!(
                    formatter,
                    "notification provider is temporarily unavailable: {message}"
                )
            }
            Self::PluginFailed(message) => {
                write!(formatter, "notification provider rejected event: {message}")
            }
            Self::NotFound => formatter.write_str("webhook destination not found"),
            Self::SecretUnavailable => formatter.write_str("webhook secret is unavailable"),
            Self::RequestSetup(error) => write!(formatter, "webhook request setup failed: {error}"),
            Self::Plugin(error) => write!(formatter, "notification provider failed: {error}"),
        }
    }
}

impl std::error::Error for WebhookError {}

impl From<StorageError> for WebhookError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<io::Error> for WebhookError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone)]
pub struct WebhookService {
    database: Database,
    config_dir: PathBuf,
    secret_lock: Arc<Mutex<()>>,
    server_id: String,
    plugins: Option<PluginService>,
    worker: Arc<tokio::sync::Mutex<Option<super::background_loop::BackgroundLoop>>>,
    /// Wakes the delivery worker as soon as [`Self::publish`] commits a delivery row.
    delivery_notify: Arc<tokio::sync::Notify>,
    /// Shared literal client + bounded LRU of DNS-pinned delivery clients.
    http_clients: WebhookHttpClients,
}

#[derive(Clone, Default)]
struct WebhookHttpClients {
    inner: Arc<StdMutex<WebhookHttpClientPool>>,
}

struct WebhookHttpClientPool {
    literal_client: Option<Client>,
    pinned: crate::network::PinnedClientCache<(String, Vec<SocketAddr>)>,
}

impl Default for WebhookHttpClientPool {
    fn default() -> Self {
        Self {
            literal_client: None,
            pinned: crate::network::PinnedClientCache::new(WEBHOOK_PINNED_CLIENT_CACHE_CAPACITY),
        }
    }
}

impl WebhookHttpClients {
    fn client_for(&self, target: &WebhookTarget) -> Result<Client, WebhookError> {
        if target.addresses.is_empty() {
            if let Some(client) = self.lock().literal_client.clone() {
                return Ok(client);
            }
            let built = webhook_client_builder()
                .build()
                .map_err(|error| WebhookError::RequestSetup(error.to_string()))?;
            let mut pool = self.lock();
            return Ok(pool.literal_client.get_or_insert(built).clone());
        }

        let mut key_addresses = target.addresses.clone();
        key_addresses.sort_unstable();
        key_addresses.dedup();
        let key = (target.host.clone(), key_addresses);
        if let Some(client) = self.get_pinned(&key) {
            return Ok(client);
        }

        let built =
            pin_resolved_addresses(webhook_client_builder(), &target.host, &target.addresses)
                .build()
                .map_err(|error| WebhookError::RequestSetup(error.to_string()))?;
        self.insert_pinned(key, built.clone());
        Ok(built)
    }

    fn get_pinned(&self, key: &(String, Vec<SocketAddr>)) -> Option<Client> {
        self.lock().pinned.get(key)
    }

    fn insert_pinned(&self, key: (String, Vec<SocketAddr>), client: Client) {
        self.lock().pinned.insert(key, client);
    }

    fn lock(&self) -> StdMutexGuard<'_, WebhookHttpClientPool> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn pinned_len(&self) -> usize {
        self.lock().pinned.len()
    }
}

fn webhook_client_builder() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(DELIVERY_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(60))
        .redirect(Policy::none())
}

async fn run_webhook_delivery_worker(
    service: WebhookService,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut last_retention_sweep: Option<Instant> = None;
    // Set after a pass that attempted deliveries: a requeued delivery is due seconds later, so the
    // worker keeps the old short cadence for one window instead of sleeping through it.
    let mut retry_window_until: Option<Instant> = None;
    loop {
        if *shutdown.borrow() {
            return;
        }
        if last_retention_sweep.is_none_or(|last| last.elapsed() >= HISTORY_RETENTION_INTERVAL) {
            service.prune_history().await;
            last_retention_sweep = Some(Instant::now());
        }
        let wait = match service.process_ready_deliveries().await {
            Ok(0) => {
                let waiting_for_retry =
                    retry_window_until.is_some_and(|until| Instant::now() < until);
                if !waiting_for_retry {
                    retry_window_until = None;
                }
                if waiting_for_retry {
                    DELIVERY_RETRY_INTERVAL
                } else {
                    DELIVERY_POLL_INTERVAL
                }
            }
            // A non-empty ready queue is drained without waiting, exactly like before.
            Ok(_) => {
                retry_window_until = Some(Instant::now() + DELIVERY_RETRY_WINDOW);
                continue;
            }
            Err(error) => {
                tracing::error!(%error, "webhook delivery worker iteration failed");
                DELIVERY_RETRY_INTERVAL
            }
        };
        if super::background_loop::wait_for_wake_or_shutdown(
            &mut shutdown,
            &service.delivery_notify,
            wait,
        )
        .await
        {
            return;
        }
    }
}

impl WebhookService {
    pub fn new(database: Database, config_dir: PathBuf) -> Result<Self, WebhookError> {
        let server_id = database.server_id().to_owned();
        Ok(Self {
            database,
            config_dir,
            secret_lock: Arc::new(Mutex::new(())),
            server_id,
            plugins: None,
            worker: Arc::new(tokio::sync::Mutex::new(None)),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            http_clients: WebhookHttpClients::default(),
        })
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
        let destinations = self
            .database
            .notifications()
            .list_enabled_notification_destinations()
            .await?;
        // Keyed by payload format and whether the target is an external plugin: plugins receive
        // the Lux envelope with the host-built Emby object, which native targets must not see.
        let mut destination_groups = BTreeMap::<(WebhookPayloadFormat, bool), Vec<String>>::new();
        for destination in destinations {
            let selected = event_types_from_json(&destination.event_types_json)
                .ok()
                .is_some_and(|event_types| {
                    event_types.is_empty()
                        || event_types.iter().any(|value| value == event_type.as_str())
                });
            if !selected {
                continue;
            }
            let external = destination.provider_plugin_id != BUILTIN_WEBHOOK_PROVIDER_ID;
            let payload_format = if external {
                // External providers receive the provider-neutral Lux event.
                WebhookPayloadFormat::Lux
            } else {
                WebhookPayloadFormat::from_wire_name(&destination.payload_format).ok_or_else(
                    || WebhookError::Invalid("unknown webhook payload format".to_owned()),
                )?
            };
            destination_groups
                .entry((payload_format, external))
                .or_default()
                .push(destination.id);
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
                        event_type: event_type.as_str(),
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
        if any_inserted || destination_groups_was_empty {
            if let Some(plugins) = self.plugins.as_ref() {
                plugins.dispatch_event_async(
                    event_type.as_str(),
                    first_event_id
                        .clone()
                        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
                    occurred_at,
                    data,
                );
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

    /// Starts the delivery worker once and records its stop handle.
    pub async fn spawn_worker(&self) {
        let mut worker = self.worker.lock().await;
        if worker.is_some() {
            return;
        }
        let service = self.clone();
        *worker = Some(super::background_loop::BackgroundLoop::spawn(
            "webhook_delivery",
            move |shutdown| {
                let service = service.clone();
                async move { run_webhook_delivery_worker(service, shutdown).await }
            },
        ));
    }

    /// Stops the delivery worker and waits for its current iteration.
    pub async fn shutdown(&self) {
        let worker = self.worker.lock().await.take();
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
    }

    async fn prune_history(&self) {
        let cutoff = unix_now().saturating_sub(HISTORY_RETENTION_SECONDS);
        let mut deliveries = 0_u64;
        let mut events = 0_u64;
        for _ in 0..10 {
            match self
                .database
                .notifications()
                .prune_notification_history(cutoff, HISTORY_RETENTION_BATCH_SIZE)
                .await
            {
                Ok((deleted_deliveries, deleted_events)) => {
                    deliveries = deliveries.saturating_add(deleted_deliveries);
                    events = events.saturating_add(deleted_events);
                    if deleted_deliveries < u64::try_from(HISTORY_RETENTION_BATCH_SIZE).unwrap_or(0)
                        && deleted_events < u64::try_from(HISTORY_RETENTION_BATCH_SIZE).unwrap_or(0)
                    {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "webhook history retention sweep failed");
                    break;
                }
            }
        }
        if deliveries > 0 || events > 0 {
            tracing::info!(
                deliveries,
                events,
                "pruned expired webhook notification history"
            );
        }
    }

    pub async fn process_ready_deliveries(&self) -> Result<usize, WebhookError> {
        let deliveries = self
            .database
            .notifications()
            .list_ready_notification_deliveries(10)
            .await?;
        if deliveries.is_empty() {
            return Ok(0);
        }
        let secrets = Arc::new(self.read_secrets().await?);
        let mut pending = deliveries.into_iter();
        let mut processed = 0usize;
        let mut workers = JoinSet::new();
        // Claim lazily only when a worker slot is free so slow deliveries never let queued
        // deliveries' leases expire before they even start.
        while workers.len() < DELIVERY_CONCURRENCY {
            let Some(mut delivery) = pending.next() else {
                break;
            };
            if !self
                .database
                .notifications()
                .claim_notification_delivery(&delivery.id, DELIVERY_LEASE_SECONDS)
                .await?
            {
                continue;
            }
            delivery.attempt_count = delivery.attempt_count.saturating_add(1);
            processed += 1;
            let service = self.clone();
            let secrets = Arc::clone(&secrets);
            workers.spawn(async move { service.process_delivery(delivery, secrets).await });
        }
        let mut first_error = None;
        while let Some(result) = workers.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) if first_error.is_none() => first_error = Some(error),
                Ok(Err(_)) => {}
                Err(error) if first_error.is_none() => {
                    first_error = Some(WebhookError::RequestSetup(format!(
                        "delivery worker stopped: {error}"
                    )))
                }
                Err(_) => {}
            }
            while workers.len() < DELIVERY_CONCURRENCY {
                let Some(mut delivery) = pending.next() else {
                    break;
                };
                if !self
                    .database
                    .notifications()
                    .claim_notification_delivery(&delivery.id, DELIVERY_LEASE_SECONDS)
                    .await?
                {
                    continue;
                }
                delivery.attempt_count = delivery.attempt_count.saturating_add(1);
                processed += 1;
                let service = self.clone();
                let secrets = Arc::clone(&secrets);
                workers.spawn(async move { service.process_delivery(delivery, secrets).await });
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(processed)
    }

    async fn process_delivery(
        &self,
        delivery: StoredNotificationDelivery,
        secrets: Arc<BTreeMap<String, String>>,
    ) -> Result<(), WebhookError> {
        let secret = secrets.get(&delivery.destination_id).cloned();
        let result = if delivery.provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID {
            match secret.as_deref() {
                Some(secret) => {
                    self.send_http(
                        &delivery.destination_url,
                        delivery.allow_private_network,
                        secret,
                        &delivery.event_id,
                        &delivery.event_type,
                        delivery.payload_json.as_bytes(),
                    )
                    .await
                }
                None => Err(WebhookError::SecretUnavailable),
            }
        } else {
            self.send_plugin(&delivery, secret.as_ref()).await
        };
        match result {
            Ok(status) => {
                self.database
                    .notifications()
                    .mark_notification_delivered(&delivery.id, i64::from(status))
                    .await?
            }
            Err(error) => {
                let (retryable, http_status, retry_after_seconds) = match &error {
                    WebhookError::RequestSetup(_) => (true, None, None),
                    WebhookError::HttpResponse {
                        status,
                        retry_after_seconds,
                    } => (
                        is_retryable_http_status(*status),
                        Some(i64::from(status.as_u16())),
                        *retry_after_seconds,
                    ),
                    WebhookError::PluginRetryable {
                        retry_after_seconds,
                        ..
                    } => (true, None, *retry_after_seconds),
                    WebhookError::PluginFailed(_) => (false, None, None),
                    WebhookError::Plugin(_) => (true, None, None),
                    _ => (false, None, None),
                };
                let status = if delivery.attempt_count >= MAX_DELIVERY_ATTEMPTS || !retryable {
                    "FAILED"
                } else {
                    "PENDING"
                };
                let delay = retry_after_seconds
                    .unwrap_or_default()
                    .max(retry_delay(delivery.attempt_count));
                self.database
                    .notifications()
                    .mark_notification_retry(
                        &delivery.id,
                        status,
                        http_status,
                        &public_error_message(&error),
                        unix_now().saturating_add(delay),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn send_plugin(
        &self,
        delivery: &StoredNotificationDelivery,
        secret: Option<&String>,
    ) -> Result<u16, WebhookError> {
        self.send_plugin_payload(
            &delivery.provider_plugin_id,
            &delivery.destination_url,
            delivery.allow_private_network,
            &delivery.provider_config_json,
            &delivery.payload_json,
            secret,
        )
        .await
    }

    async fn send_plugin_payload(
        &self,
        provider_plugin_id: &str,
        destination_url: &str,
        allow_private_network: bool,
        provider_config_json: &str,
        payload_json: &str,
        secret: Option<&String>,
    ) -> Result<u16, WebhookError> {
        let plugins = self.plugins.as_ref().ok_or_else(|| {
            WebhookError::Plugin("notification plugin service is unavailable".to_owned())
        })?;
        let mut event = plugin_event_from_payload(payload_json)?;
        // Only the Emby-compatible webhook plugin consumes `data.emby` (which carries Emby-format
        // fields such as `Item.Path` and `MediaStreams`). Strip it before sending to text/channel
        // notifier plugins so local paths, client endpoints, and bloated stream arrays never leak.
        if provider_plugin_id != "org.lux.webhook"
            && let Some(data) = event.get_mut("data").and_then(Value::as_object_mut)
        {
            data.remove("emby");
        }
        let config: Value = serde_json::from_str(provider_config_json)
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        let request = NotificationSendRpcRequest {
            event,
            target: json!({
                "url": destination_url,
                "allowPrivateNetwork": allow_private_network,
            }),
            config,
            secret: secret.cloned(),
        };
        let params = serde_json::to_value(request)
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        let result = plugins
            .call_notification(provider_plugin_id, params)
            .await
            .map_err(|error| WebhookError::Plugin(error.to_string()))?;
        match result.status {
            NotificationSendStatus::Delivered => {
                if let Some(request_id) = result.provider_request_id.as_deref() {
                    tracing::debug!(
                        provider_plugin_id,
                        provider_request_id = request_id,
                        "notification delivered by plugin"
                    );
                }
                Ok(200)
            }
            NotificationSendStatus::Retryable => Err(WebhookError::PluginRetryable {
                message: result
                    .error_code
                    .unwrap_or_else(|| "provider requested retry".to_owned()),
                retry_after_seconds: result
                    .retry_after_seconds
                    .map(|value| value.clamp(0, MAX_RETRY_DELAY_SECONDS)),
            }),
            NotificationSendStatus::Failed => Err(WebhookError::PluginFailed(
                result
                    .error_code
                    .unwrap_or_else(|| "provider rejected event".to_owned()),
            )),
        }
    }

    async fn send_http(
        &self,
        raw_url: &str,
        allow_private_network: bool,
        secret: &str,
        event_id: &str,
        event_type: &str,
        body: &[u8],
    ) -> Result<u16, WebhookError> {
        let url = validate_destination(raw_url, allow_private_network)?;
        let target = resolve_webhook_address(&url, allow_private_network).await?;
        let client = self.client_for_target(&target)?;
        let timestamp = unix_now().to_string();
        let mut response = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("X-Lux-Event-Id", event_id)
            .header("X-Lux-Event-Type", event_type)
            .header("X-Lux-Timestamp", &timestamp)
            .header(
                "X-Lux-Signature",
                canonical_signature(secret, &timestamp, body),
            )
            .body(body.to_vec())
            .send()
            .await
            .map_err(|_| WebhookError::RequestSetup("network request failed".to_owned()))?;
        let status = response.status();
        let retry_after_seconds = parse_retry_after(
            response
                .headers()
                .get("Retry-After")
                .and_then(|value| value.to_str().ok()),
            SystemTime::now(),
        );
        // Drain a small response body so HTTP/1.1 keep-alive connections can return to the pool.
        let mut drained = 0usize;
        while drained < 4096 {
            match response.chunk().await {
                Ok(Some(chunk)) => drained = drained.saturating_add(chunk.len()),
                Ok(None) | Err(_) => break,
            }
        }
        if status.is_success() {
            return Ok(status.as_u16());
        }
        Err(WebhookError::HttpResponse {
            status,
            retry_after_seconds,
        })
    }

    fn client_for_target(&self, target: &WebhookTarget) -> Result<Client, WebhookError> {
        self.http_clients.client_for(target)
    }

    #[cfg(test)]
    fn cached_pinned_client_count(&self) -> usize {
        self.http_clients.pinned_len()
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

#[derive(Debug, Eq, PartialEq)]
pub enum WebhookUrlError {
    Invalid,
    Scheme,
    Credentials,
    QueryOrFragment,
    MissingHost,
    PrivateNetwork,
    DangerousAddress,
}

impl fmt::Display for WebhookUrlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Invalid => "webhook URL is invalid",
            Self::Scheme => "webhook URL must use http or https",
            Self::Credentials => "webhook URL must not contain credentials",
            Self::QueryOrFragment => "webhook URL must not contain a query or fragment",
            Self::MissingHost => "webhook URL host is missing",
            Self::PrivateNetwork => "webhook URL targets a private network",
            Self::DangerousAddress => "webhook URL targets a dangerous reserved address",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for WebhookUrlError {}

pub fn validate_webhook_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Url, WebhookUrlError> {
    validate_webhook_url_with_query_policy(value, allow_private_network, false, true)
}

fn validate_provider_target_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Url, WebhookUrlError> {
    validate_webhook_url_with_query_policy(value, allow_private_network, true, false)
}

fn validate_webhook_url_with_query_policy(
    value: &str,
    allow_private_network: bool,
    allow_query: bool,
    strict_metadata: bool,
) -> Result<Url, WebhookUrlError> {
    let url = Url::parse(value.trim()).map_err(|_| WebhookUrlError::Invalid)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(WebhookUrlError::Scheme);
    }
    if strict_metadata && (url.username() != "" || url.password().is_some()) {
        return Err(WebhookUrlError::Credentials);
    }
    if strict_metadata
        && (url.fragment().is_some()
            || (!allow_query && url.query().is_some())
            || url.query_pairs().any(|(key, _)| {
                ["secret", "token", "password", "apikey", "api_key"]
                    .iter()
                    .any(|sensitive| key.to_ascii_lowercase().contains(sensitive))
            }))
    {
        return Err(WebhookUrlError::QueryOrFragment);
    }
    let host = OutboundHost::from_url(&url).ok_or(WebhookUrlError::MissingHost)?;
    match &host {
        OutboundHost::Ipv4(address) => {
            validate_webhook_literal(IpAddr::V4(*address), allow_private_network)?;
        }
        OutboundHost::Ipv6(address) => {
            validate_webhook_literal(IpAddr::V6(*address), allow_private_network)?;
        }
        OutboundHost::Domain { normalized, .. } => {
            // The shared host type already folded ASCII case and the trailing root dot, so
            // `router.local.` cannot pass as a public name any more.
            if !allow_private_network && domain_matches_any(normalized, &LOCAL_HOST_SUFFIXES) {
                return Err(WebhookUrlError::PrivateNetwork);
            }
        }
    }

    Ok(url)
}

/// The literal half of the webhook URL policy: a dangerous reserved address is never a destination,
/// and a private one needs the explicit administrator approval.
fn validate_webhook_literal(
    address: IpAddr,
    allow_private_network: bool,
) -> Result<(), WebhookUrlError> {
    if is_dangerous_address(address) {
        return Err(WebhookUrlError::DangerousAddress);
    }
    if !allow_private_network && is_private_address(address) {
        return Err(WebhookUrlError::PrivateNetwork);
    }
    Ok(())
}

pub fn canonical_signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut message = Vec::with_capacity(timestamp.len() + 1 + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    let digest = hmac_sha256(secret.as_bytes(), &message);
    let mut encoded = String::with_capacity(7 + digest.len() * 2);
    encoded.push_str("sha256=");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut normalized_key = [0_u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        normalized_key[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        normalized_key[..key.len()].copy_from_slice(key);
    }

    let mut inner_pad = [0x36_u8; BLOCK_SIZE];
    let mut outer_pad = [0x5c_u8; BLOCK_SIZE];
    for index in 0..BLOCK_SIZE {
        inner_pad[index] ^= normalized_key[index];
        outer_pad[index] ^= normalized_key[index];
    }

    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut output = [0_u8; 32];
    output.copy_from_slice(&digest);
    output
}

/// Whether an address must never be a webhook destination, even when the administrator approved the
/// private network: unspecified, link-local (cloud metadata), multicast and broadcast ranges.
///
/// Shared with the notifier plugin SDK destination guard so both keep one classification.
pub(crate) fn is_dangerous_address(address: IpAddr) -> bool {
    match canonical_ip(address) {
        IpAddr::V4(value) => {
            let [first, second, third, _] = value.octets();
            value.is_unspecified()
                || value.is_link_local()
                || value.is_multicast()
                || ipv4_is_this_network(value)
                // Alibaba Cloud metadata service (inside 100.64/10 CGNAT).
                || value.octets() == [100, 100, 100, 200]
                // Documentation, 6to4 relay anycast, 240/4 reserved & limited broadcast.
                || matches!(
                    (first, second, third),
                    (192, 0, 2) | (192, 88, 99) | (198, 51, 100) | (203, 0, 113)
                )
                || first >= 240
        }
        IpAddr::V6(value) => {
            let segments = value.segments();
            let is_tunnel = segments[0] == 0x2002
                || (segments[0] == 0x2001 && segments[1] == 0)
                || (segments[0] == 0x0064 && segments[1] == 0xff9b);
            let is_documentation = (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] & 0xfff0) == 0x3ff0;
            let is_discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
            let is_deprecated_site_local = (segments[0] & 0xffc0) == 0xfec0;
            let is_aws_imds_v6 = segments == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            value.is_unspecified()
                || value.is_multicast()
                || value.is_unicast_link_local()
                || is_tunnel
                || is_documentation
                || is_discard
                || is_deprecated_site_local
                || is_aws_imds_v6
        }
    }
}

/// Whether an address is a loopback, private or link-local destination that the host only permits
/// after an explicit private-network approval.
///
/// Shared with the notifier plugin SDK destination guard so both keep one classification.
pub(crate) fn is_private_address(address: IpAddr) -> bool {
    match canonical_ip(address) {
        IpAddr::V4(value) => {
            value.is_private()
                || value.is_loopback()
                || value.is_link_local()
                || ipv4_is_carrier_grade_nat(value)
                || ipv4_is_benchmark(value)
                || ipv4_is_ietf_protocol_assignment(value)
        }
        IpAddr::V6(value) => {
            value.is_loopback() || value.is_unicast_link_local() || value.is_unique_local()
        }
    }
}

fn validate_name(value: &str) -> Result<&str, WebhookError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_NAME_LENGTH {
        return Err(WebhookError::Invalid(
            "webhook name must be between 1 and 128 characters".to_owned(),
        ));
    }
    Ok(value)
}

fn validate_destination(value: &str, allow_private_network: bool) -> Result<Url, WebhookError> {
    if value.trim().len() > MAX_URL_LENGTH {
        return Err(WebhookError::Invalid("webhook URL is too long".to_owned()));
    }
    validate_webhook_url(value, allow_private_network)
        .map_err(|error| WebhookError::Invalid(error.to_string()))
}

fn normalize_event_types(values: &[String]) -> Result<Vec<String>, WebhookError> {
    let mut result = values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| {
            WebhookEventType::from_wire_name(value)
                .map(|event_type| event_type.as_str().to_owned())
                .ok_or_else(|| WebhookError::Invalid("unknown webhook event type".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    result.sort();
    result.dedup();
    Ok(result)
}

fn normalize_payload_format(value: &str) -> Result<WebhookPayloadFormat, WebhookError> {
    WebhookPayloadFormat::from_wire_name(value)
        .ok_or_else(|| WebhookError::Invalid("unknown webhook payload format".to_owned()))
}

fn event_types_from_json(value: &str) -> Result<Vec<String>, WebhookError> {
    let values = serde_json::from_str::<Vec<String>>(value)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    normalize_event_types(&values)
}

fn normalize_or_generate_secret(value: Option<&str>) -> Result<String, WebhookError> {
    let value = value.map(str::trim).filter(|value| !value.is_empty());
    if let Some(value) = value {
        if !(16..=256).contains(&value.len()) {
            return Err(WebhookError::Invalid(
                "webhook secret must be between 16 and 256 bytes".to_owned(),
            ));
        }
        return Ok(value.to_owned());
    }
    generate_secret()
}

/// Normalizes a third-party credential submitted by an administrator.
///
/// Channel credentials (Bark device keys, WeCom corp secrets, bot webhook keys, SMTP passwords) are
/// issued by the provider, so the host must not impose the webhook HMAC length rule; it only
/// rejects values that cannot be forwarded safely.
fn normalize_provider_credential(value: &str) -> Result<String, WebhookError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(WebhookError::Invalid(
            "notification provider credential is required".to_owned(),
        ));
    }
    if value.chars().count() > MAX_PROVIDER_CREDENTIAL_CHARS {
        return Err(WebhookError::Invalid(
            "notification provider credential is too long".to_owned(),
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(WebhookError::Invalid(
            "notification provider credential must not contain control characters".to_owned(),
        ));
    }
    Ok(value.to_owned())
}

fn generate_secret() -> Result<String, WebhookError> {
    let mut bytes = [0_u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| WebhookError::RequestSetup(error.to_string()))?;
    Ok(format!("lux_wh_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn build_event_payload(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    data: Value,
) -> Result<Value, WebhookError> {
    let Value::Object(data) = data else {
        return Err(WebhookError::Invalid(
            "webhook event data must be a JSON object".to_owned(),
        ));
    };
    let mut data = data
        .into_iter()
        .filter(|(key, _)| event_field_allowed(event_type, key))
        .collect::<Map<_, _>>();
    data.insert("schemaVersion".to_owned(), json!(1));
    data.insert("eventId".to_owned(), json!(event_id));
    data.insert("eventType".to_owned(), json!(event_type.as_str()));
    data.insert("occurredAt".to_owned(), json!(occurred_at));
    data.insert("serverId".to_owned(), json!(server_id));
    let display_fields = notification_template::render(event_type.as_str(), occurred_at, &data);
    data.extend(display_fields);
    Ok(Value::Object(data))
}

/// External notifier plugins receive the Lux envelope plus the host-built Emby object under `emby`.
/// Plugins forward `emby` as-is, so the host stays the only place that builds payload text.
fn external_event_payload(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    data: Value,
) -> Result<Value, WebhookError> {
    let mut payload = build_event_payload_for_format(
        server_id,
        event_id,
        event_type,
        occurred_at,
        WebhookPayloadFormat::Lux,
        data.clone(),
    )?;
    let emby = build_event_payload_for_format(
        server_id,
        event_id,
        event_type,
        occurred_at,
        WebhookPayloadFormat::Emby,
        data,
    )?;
    if let Value::Object(object) = &mut payload {
        object.insert("emby".to_owned(), emby);
    }
    Ok(payload)
}

fn build_event_payload_for_format(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    payload_format: WebhookPayloadFormat,
    data: Value,
) -> Result<Value, WebhookError> {
    // Keep the publisher's raw fields so the Emby adapter can read Emby-only fields. The Lux-native
    // payload above still applies its allow-list, so native output does not change.
    let raw = match &data {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let lux_payload = build_event_payload(server_id, event_id, event_type, occurred_at, data)?;
    if payload_format == WebhookPayloadFormat::Lux {
        return Ok(lux_payload);
    }
    let mut source = lux_payload.as_object().cloned().unwrap_or_default();
    for (key, value) in raw {
        source.entry(key).or_insert(value);
    }
    let lux_payload = Value::Object(source);
    let text = |key: &str| {
        lux_payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let item_id = text("itemId");
    let play_session_id = text("playSessionId");
    let server_name = text("serverName")
        .or_else(|| text("libraryName"))
        .unwrap_or(server_id);
    let user_name = text("userName");
    let device_name = text("deviceName");
    let item_name = text("itemTitle").or_else(|| text("itemName"));
    let media_source = lux_payload
        .get("mediaSource")
        .filter(|value| value.is_object());
    let mut payload = json!({
        "Event": emby_event_name(event_type),
        "EventId": event_id,
        "Timestamp": occurred_at,
        "Date": emby_date(occurred_at),
        "Severity": "Info",
        "Server": { "Id": server_id, "Name": server_name, "Version": env!("CARGO_PKG_VERSION") },
        "ServerID": server_id,
        "ServerName": server_name,
        "TimeStamp": OffsetDateTime::from_unix_timestamp(occurred_at)
            .ok()
            .and_then(|value| value.format(&Rfc3339).ok())
            .unwrap_or_else(|| occurred_at.to_string()),
    });
    payload["Title"] = match (event_type, user_name, device_name, item_name) {
        (WebhookEventType::PlaybackStarted, Some(user), Some(device), Some(item)) => {
            json!(format!("{user} 在 {device} 上开始播放 {item}"))
        }
        (WebhookEventType::PlaybackPaused, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已暂停播放 {item}"))
        }
        (WebhookEventType::PlaybackStopped, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已停止播放 {item}"))
        }
        _ => json!(text("title")),
    };
    // Emby sends a null description for pause and an empty one for start and stop.
    payload["Description"] = match event_type {
        WebhookEventType::PlaybackPaused => Value::Null,
        event_type if event_type.is_playback() => json!(""),
        _ => json!(text("content").unwrap_or("")),
    };
    if let Some(item_id) = item_id {
        payload["Item"] = json!({ "Id": item_id });
        payload["ItemID"] = json!(item_id);
    }
    let item_fields = [
        ("itemType", "ItemType"),
        ("itemName", "ItemName"),
        ("itemNameParent", "ItemNameParent"),
        ("itemNameGrandparent", "ItemNameGrandparent"),
        ("indexNumber", "ItemIndex"),
        ("parentIndexNumber", "ItemParentIndex"),
    ];
    for (source, target) in item_fields {
        if let Some(value) = lux_payload.get(source) {
            payload[target] = value.clone();
            if let Some(item) = payload.get_mut("Item").and_then(Value::as_object_mut) {
                let item_key = match source {
                    "itemType" => "Type",
                    "itemName" => "Name",
                    "indexNumber" => "IndexNumber",
                    "parentIndexNumber" => "ParentIndexNumber",
                    _ => continue,
                };
                item.insert(item_key.to_owned(), value.clone());
            }
        }
    }
    if let Some(item) = payload.get_mut("Item").and_then(Value::as_object_mut) {
        item.insert(
            "Type".to_owned(),
            json!(text("itemType").map(emby_item_type).unwrap_or_default()),
        );
        item.insert("Name".to_owned(), json!(item_name));
        item.insert("MediaType".to_owned(), json!("Video"));
        item.insert("Overview".to_owned(), json!(text("overview")));
        item.insert(
            "ProductionYear".to_owned(),
            json!(lux_payload.get("productionYear")),
        );
        item.insert(
            "RunTimeTicks".to_owned(),
            json!(lux_payload.get("runtimeTicks")),
        );
        item.insert(
            "ProviderIds".to_owned(),
            json!(lux_payload.get("providerIds")),
        );
        item.insert("Path".to_owned(), json!(text("itemPath")));
        item.insert(
            "MediaStreams".to_owned(),
            json!(media_source.and_then(|source| source.get("MediaStreams"))),
        );
        item.insert("FileName".to_owned(), json!(text("fileName")));
    }
    if let Some(play_session_id) = play_session_id {
        payload["PlaySessionId"] = json!(play_session_id);
    }
    payload["User"] = json!({ "Name": user_name, "Id": text("userId") });
    payload["Session"] = json!({
        "Client": text("client"),
        "DeviceName": device_name,
        "ApplicationVersion": text("clientVersion"),
        "RemoteEndPoint": text("remoteIp"),
    });
    payload["PlaybackInfo"] = json!({
        "PositionTicks": lux_payload.get("positionTicks"),
        "PlaySessionId": play_session_id,
    });
    if let Some(media_source) = media_source {
        let mut media_source = media_source.clone();
        if let Some(object) = media_source.as_object_mut() {
            object.insert("Path".to_owned(), json!(text("itemPath")));
        }
        payload["PlaybackInfo"]["MediaSource"] = media_source;
    }
    let mappings = [
        ("mediaSourceId", "MediaSourceId"),
        ("positionTicks", "PositionTicks"),
        ("durationTicks", "RunTimeTicks"),
        ("isPaused", "IsPaused"),
        ("client", "Client"),
        ("deviceName", "DeviceName"),
        ("deviceType", "DeviceType"),
        ("clientVersion", "ApplicationVersion"),
        ("state", "PlaybackState"),
        ("libraryId", "LibraryId"),
        ("jobId", "JobId"),
        ("status", "Status"),
        ("errorCode", "ErrorCode"),
    ];
    for (source, target) in mappings {
        if let Some(value) = lux_payload.get(source) {
            payload[target] = value.clone();
        }
    }
    Ok(payload)
}

fn emby_date(occurred_at: i64) -> String {
    OffsetDateTime::from_unix_timestamp(occurred_at)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
        .map(|value| value.replace('Z', ".0000000Z"))
        .unwrap_or_else(|| occurred_at.to_string())
}

fn emby_item_type(value: &str) -> &str {
    match value {
        "MOVIE" => "Movie",
        "EPISODE" => "Episode",
        "SERIES" => "Series",
        "SEASON" => "Season",
        "AUDIO" => "Audio",
        "MUSIC_ALBUM" => "MusicAlbum",
        "PERSON" => "Person",
        _ => value,
    }
}

fn plugin_event_from_payload(payload_json: &str) -> Result<Value, WebhookError> {
    let Value::Object(mut payload) = serde_json::from_str(payload_json)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?
    else {
        return Err(WebhookError::Serialization(
            "notification payload must be an object".to_owned(),
        ));
    };
    let schema_version = payload.remove("schemaVersion").ok_or_else(|| {
        WebhookError::Serialization("notification schemaVersion is missing".to_owned())
    })?;
    let event_id = payload
        .remove("eventId")
        .ok_or_else(|| WebhookError::Serialization("notification eventId is missing".to_owned()))?;
    let event_type = payload.remove("eventType").ok_or_else(|| {
        WebhookError::Serialization("notification eventType is missing".to_owned())
    })?;
    let occurred_at = payload.remove("occurredAt").ok_or_else(|| {
        WebhookError::Serialization("notification occurredAt is missing".to_owned())
    })?;
    let server_id = payload.remove("serverId").ok_or_else(|| {
        WebhookError::Serialization("notification serverId is missing".to_owned())
    })?;
    Ok(json!({
        "schemaVersion": schema_version,
        "eventId": event_id,
        "eventType": event_type,
        "occurredAt": occurred_at,
        "serverId": server_id,
        "data": Value::Object(payload),
    }))
}

fn emby_event_name(event_type: WebhookEventType) -> &'static str {
    match event_type {
        WebhookEventType::MediaAdded => "library.new",
        WebhookEventType::MediaRemoved => "library.deleted",
        WebhookEventType::ScanCompleted | WebhookEventType::ScanFailed => "system.notification",
        WebhookEventType::MetadataUpdated => "item.updated",
        WebhookEventType::JobFailed => "system.notification",
        WebhookEventType::PlaybackStarted => "playback.start",
        WebhookEventType::PlaybackPaused => "playback.pause",
        WebhookEventType::PlaybackProgress => "playback.progress",
        WebhookEventType::PlaybackStopped => "playback.stop",
    }
}

fn event_field_allowed(event_type: WebhookEventType, key: &str) -> bool {
    match key {
        "jobId" | "libraryId" | "libraryName" | "jobType" | "status" | "processedCount"
        | "totalCount" | "durationSeconds" | "errorCode" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::ScanCompleted
                | WebhookEventType::ScanFailed
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::JobFailed
        ),
        "addedCount" => matches!(event_type, WebhookEventType::MediaAdded),
        "removedCount" => matches!(event_type, WebhookEventType::MediaRemoved),
        "sourceId" | "deletedFileCount" => {
            matches!(event_type, WebhookEventType::MediaRemoved)
        }
        "itemId"
        | "itemType"
        | "itemName"
        | "itemNameParent"
        | "itemNameGrandparent"
        | "indexNumber"
        | "parentIndexNumber" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "mode" | "candidateCount" => {
            matches!(
                event_type,
                WebhookEventType::MetadataUpdated | WebhookEventType::JobFailed
            )
        }
        "test" => matches!(event_type, WebhookEventType::JobFailed),
        "itemTitle" => matches!(
            event_type,
            WebhookEventType::MediaRemoved
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "userName" | "container" | "size" | "bitrate" | "overview" | "playMethod" | "resumed"
        | "mediaSourceId" | "playSessionId" | "state" | "positionTicks" | "durationTicks"
        | "isPaused" | "client" | "deviceName" | "deviceType" | "clientVersion" => matches!(
            event_type,
            WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "seriesTitle" | "seasonNumber" | "seriesSeasonCount" => matches!(
            event_type,
            WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "remoteIp" => matches!(event_type, WebhookEventType::PlaybackStopped),
        _ => false,
    }
}

/// A webhook destination whose URL and resolver answer both passed the policy.
struct WebhookTarget {
    /// The authority as the request carries it, which is also the resolver-override key.
    host: String,
    /// The checked address set the delivery client must be pinned to. Empty for an IP literal,
    /// which DNS cannot redirect.
    addresses: Vec<SocketAddr>,
}

/// Resolves a webhook destination and checks the whole answer.
///
/// One dangerous address rejects the answer even when the administrator approved private networks;
/// a private address needs that approval. The checked addresses are what the delivery connects to,
/// so a second DNS answer can never redirect it.
async fn resolve_webhook_address(
    url: &Url,
    allow_private_network: bool,
) -> Result<WebhookTarget, WebhookError> {
    let host = OutboundHost::from_url(url)
        .ok_or_else(|| WebhookError::Invalid("webhook URL host is missing".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| WebhookError::Invalid("webhook URL port is missing".to_owned()))?;
    let Some(request_host) = host.request_host() else {
        // `validate_destination` already classified the literal; there is nothing to resolve.
        return Ok(WebhookTarget {
            host: url.host_str().unwrap_or_default().to_owned(),
            addresses: Vec::new(),
        });
    };
    let addresses = resolve_checked_addresses(&SystemHostResolver, request_host, port, |address| {
        !is_dangerous_address(address)
    })
    .await
    .map_err(webhook_resolution_error)?;
    if !allow_private_network
        && addresses
            .iter()
            .any(|address| is_private_address(address.ip()))
    {
        return Err(WebhookError::Invalid(
            "webhook host resolves to a private address".to_owned(),
        ));
    }
    Ok(WebhookTarget {
        host: request_host.to_owned(),
        addresses,
    })
}

fn webhook_resolution_error(error: HostResolutionError) -> WebhookError {
    match error {
        HostResolutionError::Lookup(_) => {
            WebhookError::RequestSetup("webhook host could not be resolved".to_owned())
        }
        HostResolutionError::Check(AddressCheckError::Empty) => {
            WebhookError::RequestSetup("webhook host has no resolved address".to_owned())
        }
        HostResolutionError::Check(AddressCheckError::Rejected) => {
            WebhookError::Invalid("webhook host resolves to a reserved address".to_owned())
        }
    }
}

fn destination_view(
    destination: StoredNotificationDestination,
    secret_configured: bool,
) -> Result<WebhookDestinationView, WebhookError> {
    let provider_config = serde_json::from_str(&destination.provider_config_json)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    Ok(WebhookDestinationView {
        id: destination.id,
        name: destination.name,
        url: destination.url,
        enabled: destination.enabled,
        allow_private_network: destination.allow_private_network,
        event_types: event_types_from_json(&destination.event_types_json)?,
        payload_format: normalize_payload_format(&destination.payload_format)?
            .as_str()
            .to_owned(),
        provider_plugin_id: destination.provider_plugin_id,
        provider_config,
        secret_configured,
        created_at: destination.created_at,
        updated_at: destination.updated_at,
    })
}

fn validate_provider_id(value: &str) -> Result<&str, WebhookError> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(WebhookError::Invalid(
            "notification provider ID is invalid".to_owned(),
        ));
    }
    Ok(value)
}

fn provider_config_json(value: &Value) -> Result<String, WebhookError> {
    let Some(object) = value.as_object() else {
        return Err(WebhookError::Invalid(
            "notification provider config must be an object".to_owned(),
        ));
    };
    if object.keys().any(|key| {
        let key = key.to_ascii_lowercase();
        ["secret", "token", "password", "apikey", "api_key"]
            .iter()
            .any(|sensitive| key.contains(sensitive))
    }) || value_contains_secret_key(value)
    {
        return Err(WebhookError::Invalid(
            "provider secrets must be sent through the secret field".to_owned(),
        ));
    }
    let encoded = serde_json::to_string(value)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    if encoded.len() > 64 * 1024 {
        return Err(WebhookError::Invalid(
            "notification provider config is too large".to_owned(),
        ));
    }
    Ok(encoded)
}

fn value_contains_secret_key(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            (["secret", "token", "password", "apikey", "api_key"])
                .iter()
                .any(|sensitive| key.contains(sensitive))
                || value_contains_secret_key(value)
        }),
        Value::Array(values) => values.iter().any(value_contains_secret_key),
        _ => false,
    }
}

fn validate_optional_provider_url(
    value: &str,
    allow_private_network: bool,
) -> Result<Option<Url>, WebhookError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() > MAX_URL_LENGTH {
        return Err(WebhookError::Invalid("webhook URL is too long".to_owned()));
    }
    validate_provider_target_url(value, allow_private_network)
        .map(Some)
        .map_err(|error| WebhookError::Invalid(error.to_string()))
}

async fn validate_provider(
    service: &WebhookService,
    provider_plugin_id: &str,
    config: &Value,
    validate_values: bool,
) -> Result<(), WebhookError> {
    provider_config_json(config)?;
    if provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID {
        return Ok(());
    }
    let plugins = service.plugins.as_ref().ok_or_else(|| {
        WebhookError::Plugin("notification plugin service is unavailable".to_owned())
    })?;
    plugins
        .validate_notification_provider(provider_plugin_id)
        .await
        .map_err(|error| WebhookError::Plugin(error.to_string()))?;
    if !validate_values {
        return Ok(());
    }
    let fields = plugins
        .notification_provider_config_fields(provider_plugin_id)
        .await
        .map_err(|error| WebhookError::Plugin(error.to_string()))?;
    validate_provider_config_values(&fields, config)
}

/// Validates a notification target config against the fields the provider declared.
///
/// The config reaches the plugin verbatim, so a value the manifest does not describe (an unknown
/// key, a wrong type, an invalid option, a missing required field) is rejected here instead of
/// being silently forwarded.
fn validate_provider_config_values(
    fields: &[PluginConfigField],
    config: &Value,
) -> Result<(), WebhookError> {
    let Some(object) = config.as_object() else {
        return Err(WebhookError::Invalid(
            "notification provider config must be an object".to_owned(),
        ));
    };
    if let Some(unknown) = object
        .keys()
        .find(|key| !fields.iter().any(|field| field.key == **key))
    {
        return Err(WebhookError::Invalid(format!(
            "unknown notification provider config field: {unknown}"
        )));
    }
    for field in fields {
        match object.get(&field.key) {
            None | Some(Value::Null) => {
                if field.required {
                    return Err(WebhookError::Invalid(format!(
                        "notification provider config field is required: {}",
                        field.key
                    )));
                }
            }
            Some(value) => validate_provider_config_value(field, value)?,
        }
    }
    Ok(())
}

fn validate_provider_config_value(
    field: &PluginConfigField,
    value: &Value,
) -> Result<(), WebhookError> {
    let invalid = || {
        WebhookError::Invalid(format!(
            "notification provider config field is invalid: {}",
            field.key
        ))
    };
    match field.input_type.as_str() {
        "text" | "textarea" | "password" => {
            let Some(text) = value.as_str() else {
                return Err(invalid());
            };
            if text.chars().count() > 4096 || (field.required && text.trim().is_empty()) {
                return Err(invalid());
            }
        }
        "toggle" => {
            if !value.is_boolean() {
                return Err(invalid());
            }
        }
        "number" => {
            let Some(number) = value.as_i64() else {
                return Err(invalid());
            };
            if field.minimum.is_some_and(|minimum| number < minimum)
                || field.maximum.is_some_and(|maximum| number > maximum)
            {
                return Err(invalid());
            }
        }
        "select" => {
            if field.multiple {
                let Some(values) = value.as_array() else {
                    return Err(invalid());
                };
                if field.required && values.is_empty() {
                    return Err(invalid());
                }
                if values
                    .iter()
                    .any(|value| !provider_config_option_is_valid(field, value))
                {
                    return Err(invalid());
                }
            } else if !provider_config_option_is_valid(field, value) {
                return Err(invalid());
            }
        }
        // Notification providers cannot declare image fields, and an unknown type is already
        // rejected when the manifest is validated.
        _ => return Err(invalid()),
    }
    Ok(())
}

fn provider_config_option_is_valid(field: &PluginConfigField, value: &Value) -> bool {
    let Some(candidate) = value.as_str() else {
        return false;
    };
    // Dynamic options (for example media library IDs) cannot be resolved for a notification
    // target here, so the value is only checked for shape.
    field.options_source.is_some() || field.options.iter().any(|option| option.value == candidate)
}

fn delivery_view(delivery: StoredNotificationDelivery) -> WebhookDeliveryView {
    let (title, content) = delivery_display_fields(&delivery.payload_json);
    WebhookDeliveryView {
        id: delivery.id,
        event_id: delivery.event_id,
        destination_id: delivery.destination_id,
        destination_name: delivery.destination_name,
        event_type: delivery.event_type,
        title,
        content,
        status: delivery.status,
        attempt_count: delivery.attempt_count,
        next_attempt_at: delivery.next_attempt_at,
        last_http_status: delivery.last_http_status,
        last_error: delivery.last_error,
        delivered_at: delivery.delivered_at,
        created_at: delivery.created_at,
        updated_at: delivery.updated_at,
    }
}

fn delivery_display_fields(payload_json: &str) -> (Option<String>, Option<String>) {
    let Ok(Value::Object(payload)) = serde_json::from_str(payload_json) else {
        return (None, None);
    };
    (
        bounded_display_string(payload.get("title")),
        bounded_display_string(payload.get("content")),
    )
}

fn bounded_display_string(value: Option<&Value>) -> Option<String> {
    let value = value.and_then(Value::as_str)?.trim();
    (!value.is_empty()).then(|| value.chars().take(4096).collect())
}

async fn read_secret_map(path: &Path) -> Result<BTreeMap<String, String>, WebhookError> {
    let contents = match fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(WebhookError::Io(error)),
    };
    serde_json::from_str(&contents).map_err(|error| WebhookError::Serialization(error.to_string()))
}

async fn write_secret_map(
    path: &Path,
    secrets: &BTreeMap<String, String>,
) -> Result<(), WebhookError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let contents = serde_json::to_vec_pretty(secrets)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?;
    let path = path.to_owned();
    let temporary = path.with_file_name(format!(
        ".{WEBHOOK_SECRET_FILE}.{}.tmp",
        uuid::Uuid::now_v7()
    ));
    tokio::task::spawn_blocking(move || {
        use std::{fs::OpenOptions, io::Write};
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        std::fs::set_permissions(
            &temporary,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )?;
        let write_result = file.write_all(&contents).and_then(|()| file.sync_all());
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        drop(file);
        if let Err(error) = std::fs::rename(&temporary, &path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        #[cfg(unix)]
        if let Some(parent) = path.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })
    .await
    .map_err(|error| WebhookError::Io(io::Error::other(error.to_string())))?
    .map_err(WebhookError::Io)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

fn retry_delay(attempt_count: i64) -> i64 {
    match attempt_count {
        0 | 1 => 1,
        2 => 10,
        3 => 60,
        4 => 300,
        5 => 1_800,
        _ => 7_200,
    }
}

fn is_retryable_http_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error()
}

fn parse_retry_after(value: Option<&str>, now: SystemTime) -> Option<i64> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        let seconds = match i64::try_from(seconds) {
            Ok(seconds) => seconds,
            Err(_) => MAX_RETRY_DELAY_SECONDS,
        };
        return Some(seconds.min(MAX_RETRY_DELAY_SECONDS));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    let seconds = retry_at
        .duration_since(now)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0);
    Some(seconds.min(MAX_RETRY_DELAY_SECONDS))
}

fn public_error_message(error: &WebhookError) -> String {
    error
        .to_string()
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(512)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        WebhookEventType, WebhookPayloadFormat, build_event_payload,
        build_event_payload_for_format, external_event_payload, is_retryable_http_status,
        parse_retry_after, plugin_event_from_payload, provider_config_json, retry_delay,
        validate_optional_provider_url,
    };
    use reqwest::StatusCode;
    use serde_json::json;
    use std::time::{Duration, SystemTime};
    use url::Url;

    /// The idle fallback must stay well above the old 5 s poll: the worker is woken by `publish`,
    /// so the periodic wake only exists for a row no in-process publisher announced.
    #[test]
    fn the_idle_delivery_fallback_stays_at_least_thirty_seconds() {
        assert!(
            super::DELIVERY_POLL_INTERVAL >= Duration::from_secs(30),
            "the idle delivery fallback must be at least 30 s"
        );
        assert!(
            super::DELIVERY_RETRY_INTERVAL <= Duration::from_secs(5),
            "a failing endpoint must keep the old retry cadence"
        );
    }

    fn test_config_dir(temp_dir: &tempfile::TempDir) -> std::path::PathBuf {
        temp_dir.path().join("config")
    }

    async fn test_database(
        temp_dir: &tempfile::TempDir,
    ) -> Result<crate::storage::Database, Box<dyn std::error::Error>> {
        Ok(crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: test_config_dir(temp_dir),
        })
        .await?)
    }

    /// A published event must reach the worker immediately: waiting for the idle fallback would
    /// leave a notification unsent for up to 30 s, which is worse than the old 5 s poll.
    #[tokio::test]
    async fn publishing_an_event_wakes_the_delivery_worker()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = test_database(&temp_dir).await?;
        let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
        // A closed local port keeps the delivery attempt short: the worker records the failed
        // attempt, which is what the test observes.
        service
            .create_destination("wake", "http://127.0.0.1:1/webhook", true, true, &[], None)
            .await?;
        service.spawn_worker().await;
        let published = service
            .publish(
                WebhookEventType::JobFailed,
                "wake-test",
                super::unix_now(),
                json!({"test": true}),
            )
            .await?;
        assert!(published.is_some(), "the event must be recorded");

        let started = std::time::Instant::now();
        loop {
            let attempted = service
                .list_deliveries(0, 10, None, None)
                .await?
                .0
                .iter()
                .any(|delivery| delivery.attempt_count >= 1);
            if attempted {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the worker must be woken by the enqueue, not by the idle fallback"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        service.shutdown().await;
        Ok(())
    }

    /// A delivery that failed is requeued one second later: the worker must keep the old short
    /// cadence for that window instead of sleeping through it on the idle fallback.
    #[tokio::test]
    async fn a_failed_delivery_is_retried_on_the_short_cadence()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = test_database(&temp_dir).await?;
        let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
        service
            .create_destination("retry", "http://127.0.0.1:1/webhook", true, true, &[], None)
            .await?;
        service.spawn_worker().await;
        service
            .publish(
                WebhookEventType::JobFailed,
                "retry-test",
                super::unix_now(),
                json!({"test": true}),
            )
            .await?;

        let started = std::time::Instant::now();
        loop {
            let attempts = service
                .list_deliveries(0, 10, None, None)
                .await?
                .0
                .iter()
                .map(|delivery| delivery.attempt_count)
                .max()
                .unwrap_or(0);
            if attempts >= 2 {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "a requeued delivery must be retried on the short cadence, not the idle fallback"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        service.shutdown().await;
        Ok(())
    }

    /// Shutdown must not wait for the idle fallback.
    #[tokio::test]
    async fn shutdown_stops_the_delivery_worker_within_the_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = test_database(&temp_dir).await?;
        let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
        service.spawn_worker().await;
        tokio::time::timeout(Duration::from_secs(2), service.shutdown())
            .await
            .expect("shutdown must stop an idle delivery worker");
        Ok(())
    }

    #[test]
    fn retry_after_accepts_seconds_and_caps_long_delays() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        assert_eq!(parse_retry_after(Some("120"), now), Some(120));
        assert_eq!(parse_retry_after(Some("999999"), now), Some(7_200));
        assert_eq!(parse_retry_after(Some("-1"), now), None);
        assert_eq!(parse_retry_after(Some("not-a-delay"), now), None);
    }

    #[test]
    fn retry_after_accepts_http_dates_relative_to_now() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let retry_at = now + Duration::from_secs(45);
        let header = httpdate::fmt_http_date(retry_at);

        assert_eq!(parse_retry_after(Some(&header), now), Some(45));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT"), now),
            Some(0)
        );
    }

    #[test]
    fn retryable_http_statuses_are_limited_to_transient_responses() {
        assert!(is_retryable_http_status(StatusCode::REQUEST_TIMEOUT));
        assert!(is_retryable_http_status(StatusCode::TOO_EARLY));
        assert!(is_retryable_http_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_http_status(StatusCode::BAD_GATEWAY));
        assert!(!is_retryable_http_status(StatusCode::TEMPORARY_REDIRECT));
        assert!(!is_retryable_http_status(StatusCode::BAD_REQUEST));
        assert!(!is_retryable_http_status(StatusCode::UNAUTHORIZED));
        assert_eq!(retry_delay(1), 1);
    }

    #[tokio::test]
    async fn dns_resolution_rejects_reserved_localhost_targets() {
        let url = Url::parse("http://localhost:8097/hook").expect("test URL should parse");
        let result = super::resolve_webhook_address(&url, false).await;
        assert!(matches!(result, Err(super::WebhookError::Invalid(_))));
    }

    #[test]
    fn url_checks_fold_the_trailing_root_dot_before_the_private_name_gate() {
        for value in [
            "http://localhost./hooks",
            "http://Router.Local./hooks",
            "http://nas.internal./hooks",
            "http://box.home.arpa./hooks",
        ] {
            assert!(
                matches!(
                    super::validate_webhook_url(value, false),
                    Err(super::WebhookUrlError::PrivateNetwork)
                ),
                "{value} must require explicit private-network approval"
            );
        }
        // The approval keeps local receivers usable, and a public name with a root dot is still a
        // public name.
        assert!(super::validate_webhook_url("http://nas.internal./hooks", true).is_ok());
        assert!(super::validate_webhook_url("https://hooks.example.com./hook", false).is_ok());
    }

    #[test]
    fn event_payload_keeps_only_fields_allowed_for_its_event_type() {
        let payload = build_event_payload(
            "server-1",
            "event-1",
            WebhookEventType::MediaAdded,
            1_700_000_000,
            json!({
                "libraryId": "library-1",
                "path": "/srv/media/movie.mkv",
                "token": "secret-token",
                "strmUrl": "https://user:password@example.test/movie"
            }),
        )
        .expect("object payload should be accepted");
        assert_eq!(payload["libraryId"], "library-1");
        assert!(payload.get("path").is_none());
        assert!(payload.get("token").is_none());
        assert!(payload.get("strmUrl").is_none());
    }

    #[test]
    fn playback_events_use_stable_names_and_safe_fields() {
        assert_eq!(
            WebhookEventType::PlaybackStarted.as_str(),
            "PLAYBACK_STARTED"
        );
        assert_eq!(WebhookEventType::PlaybackPaused.as_str(), "PLAYBACK_PAUSED");
        assert_eq!(
            WebhookEventType::PlaybackProgress.as_str(),
            "PLAYBACK_PROGRESS"
        );
        assert_eq!(
            WebhookEventType::PlaybackStopped.as_str(),
            "PLAYBACK_STOPPED"
        );
        let payload = build_event_payload(
            "server-1",
            "event-playback",
            WebhookEventType::PlaybackProgress,
            1_700_000_000,
            json!({
                "itemId": "item-1",
                "mediaSourceId": "source-1",
                "positionTicks": 123,
                "durationTicks": 456,
                "client": "VidHub",
                "deviceName": "Living Room",
                "userId": "private-user-id",
                "path": "/private/movie.mkv"
            }),
        )
        .expect("playback payload should be accepted");
        assert_eq!(payload["itemId"], "item-1");
        assert_eq!(payload["positionTicks"], 123);
        assert_eq!(payload["durationTicks"], 456);
        assert_eq!(payload["client"], "VidHub");
        assert!(payload.get("userId").is_none());
        assert!(payload.get("path").is_none());
    }

    #[test]
    fn playback_display_fields_are_whitelisted_without_exposing_paths() {
        let payload = build_event_payload(
            "server-1",
            "event-playback-display",
            WebhookEventType::PlaybackStopped,
            1_700_000_000,
            json!({
                "itemId": "item-1",
                "itemTitle": "第二集",
                "seriesTitle": "示例剧集",
                "seasonNumber": 2,
                "seriesSeasonCount": 2,
                "userName": "alice",
                "positionTicks": 4_000,
                "durationTicks": 10_000,
                "container": "mkv",
                "size": 7_690_000_000_i64,
                "bitrate": 4_980_000_i64,
                "playMethod": "DirectStream",
                "overview": "Amid nerves, crushes and big reveals.",
                "remoteIp": "122.96.10.20",
                "resumed": true,
                "path": "/private/movie.mkv",
                "externalUrl": "https://user:password@example.test/movie"
            }),
        )
        .expect("playback display payload should be accepted");
        assert_eq!(payload["itemTitle"], "第二集");
        assert_eq!(payload["seriesTitle"], "示例剧集");
        assert_eq!(payload["seasonNumber"], 2);
        assert_eq!(payload["seriesSeasonCount"], 2);
        assert_eq!(payload["userName"], "alice");
        assert_eq!(payload["container"], "mkv");
        assert_eq!(payload["size"], 7_690_000_000_i64);
        assert_eq!(payload["bitrate"], 4_980_000_i64);
        assert_eq!(payload["playMethod"], "DirectStream");
        assert_eq!(payload["overview"], "Amid nerves, crushes and big reveals.");
        assert_eq!(payload["remoteIp"], "122.96.10.20");
        assert_eq!(payload["resumed"], true);
        assert_eq!(payload["source"], "lux");
        assert_eq!(payload["title"], "alice停止播放 示例剧集 · 第2季 · 第二集");
        assert_eq!(
            payload["content"],
            "●●●●●●●●○○○○○○○○○○○○40.00%\nMKV · 直接串流\n大小：7.69GB · 4.98Mbps\nIP：122.96.10.20\n简介：Amid nerves, crushes and big reveals."
        );
        assert_eq!(payload["body"], payload["content"]);
        assert_eq!(payload["timestamp"], "2023-11-14T22:13:20Z");
        assert!(payload.get("path").is_none());
        assert!(payload.get("externalUrl").is_none());
    }

    #[test]
    fn scan_display_fields_include_human_readable_summary_and_duration() {
        let payload = build_event_payload(
            "server-1",
            "event-scan-display",
            WebhookEventType::ScanCompleted,
            1_700_000_000,
            json!({
                "libraryId": "library-1",
                "libraryName": "电影库",
                "jobType": "RECONCILE_LIBRARY",
                "status": "COMPLETED",
                "processedCount": 12_480,
                "totalCount": 12_480,
                "durationSeconds": 3_661,
            }),
        )
        .expect("scan display payload should be accepted");
        assert_eq!(payload["title"], "电影库扫描完成");
        assert_eq!(
            payload["content"],
            "扫描已完成\n媒体库：电影库\n任务：全量校验\n处理：12,480 / 12,480 项\n状态：已完成\n总耗时：1小时1分1秒"
        );
        assert_eq!(payload["body"], payload["content"]);
        assert_eq!(payload["libraryName"], "电影库");
        assert_eq!(payload["durationSeconds"], 3_661);
    }

    #[test]
    fn media_added_display_fields_include_scan_context() {
        let payload = build_event_payload(
            "server-1",
            "event-media-added-display",
            WebhookEventType::MediaAdded,
            1_700_000_000,
            json!({
                "libraryName": "电影库",
                "jobType": "RECONCILE_LIBRARY",
                "status": "COMPLETED",
                "addedCount": 3,
                "processedCount": 12_480,
                "totalCount": 12_480,
                "durationSeconds": 3_661,
            }),
        )
        .expect("media added payload should be accepted");
        assert_eq!(payload["title"], "电影库新增媒体");
        assert_eq!(
            payload["content"],
            "新增媒体：3 个\n媒体库：电影库\n任务：全量校验\n处理：12,480 / 12,480 项\n状态：已完成\n总耗时：1小时1分1秒"
        );
        assert_eq!(payload["body"], payload["content"]);
    }

    #[test]
    fn media_removed_display_fields_identify_item_and_file_count() {
        let payload = build_event_payload(
            "server-1",
            "event-media-removed-display",
            WebhookEventType::MediaRemoved,
            1_700_000_000,
            json!({
                "itemId": "item-1",
                "itemTitle": "示例电影",
                "libraryName": "电影库",
                "removedCount": 1,
                "deletedFileCount": 3,
            }),
        )
        .expect("media removed payload should be accepted");
        assert_eq!(payload["title"], "示例电影已移除");
        assert_eq!(
            payload["content"],
            "媒体已移除\n媒体库：电影库\n移除媒体：1 个\n删除文件：3 个"
        );
        assert_eq!(payload["body"], payload["content"]);
    }

    #[test]
    fn metadata_updated_display_fields_include_item_and_refresh_mode() {
        let payload = build_event_payload(
            "server-1",
            "event-metadata-updated-display",
            WebhookEventType::MetadataUpdated,
            1_700_000_000,
            json!({
                "itemId": "item-1",
                "itemTitle": "示例电影",
                "libraryName": "电影库",
                "mode": "FILL_MISSING",
                "status": "COMPLETED",
                "candidateCount": 1,
            }),
        )
        .expect("metadata updated payload should be accepted");
        assert_eq!(payload["title"], "示例电影元数据已更新");
        assert_eq!(
            payload["content"],
            "元数据已更新\n媒体库：电影库\n模式：补全缺失\n状态：已完成\n候选：1 个"
        );
        assert_eq!(payload["body"], payload["content"]);
    }

    #[test]
    fn job_failed_display_fields_translate_task_error_and_progress() {
        let payload = build_event_payload(
            "server-1",
            "event-job-failed-display",
            WebhookEventType::JobFailed,
            1_700_000_000,
            json!({
                "libraryName": "电影库",
                "jobType": "METADATA_REIDENTIFY",
                "mode": "FULL_REFRESH",
                "status": "FAILED",
                "processedCount": 8,
                "totalCount": 12,
                "durationSeconds": 125,
                "errorCode": "ITEM_FAILED",
            }),
        )
        .expect("job failed payload should be accepted");
        assert_eq!(payload["title"], "电影库元数据刷新失败");
        assert_eq!(
            payload["content"],
            "任务执行失败\n媒体库：电影库\n任务：元数据刷新\n模式：刷新全部\n处理：8 / 12 项\n状态：失败\n总耗时：2分5秒\n错误：媒体项目处理失败（ITEM_FAILED）"
        );
        assert_eq!(payload["body"], payload["content"]);
    }

    #[test]
    fn job_test_notification_has_a_meaningful_display() {
        let payload = build_event_payload(
            "server-1",
            "event-job-test",
            WebhookEventType::JobFailed,
            1_700_000_000,
            json!({"test": true}),
        )
        .expect("test notification payload should be accepted");
        assert_eq!(payload["title"], "通知测试成功");
        assert_eq!(
            payload["content"],
            "通知测试成功\n这是 Lux 核心模板测试通知"
        );
        assert_eq!(payload["body"], payload["content"]);
    }

    #[test]
    fn playback_remote_ip_is_only_allowed_for_stop_events() {
        let payload = build_event_payload(
            "server-1",
            "event-playback-start",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            json!({"itemId": "item-1", "remoteIp": "122.96.10.20"}),
        )
        .expect("playback payload should be accepted");
        assert!(payload.get("remoteIp").is_none());
    }

    #[test]
    fn emby_payload_adapter_keeps_a_separate_stable_contract() {
        assert_eq!(
            WebhookPayloadFormat::from_wire_name("emby"),
            Some(WebhookPayloadFormat::Emby)
        );
        let payload = build_event_payload_for_format(
            "server-1",
            "event-emby",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            json!({
                "itemId": "item-1",
                "itemType": "Episode",
                "itemName": "第二集",
                "itemNameParent": "第二季",
                "itemNameGrandparent": "示例剧集",
                "indexNumber": 2,
                "parentIndexNumber": 2,
                "playSessionId": "session-1",
                "positionTicks": 42,
                "itemTitle": "第二集",
                "seriesTitle": "示例剧集",
                "seasonNumber": 2,
                "seriesSeasonCount": 2,
                "path": "/private/movie.mkv"
            }),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(payload["Event"], "playback.start");
        assert_eq!(payload["Item"]["Id"], "item-1");
        assert_eq!(payload["ItemID"], "item-1");
        assert_eq!(payload["ItemType"], "Episode");
        assert_eq!(payload["ItemName"], "第二集");
        assert_eq!(payload["ItemNameParent"], "第二季");
        assert_eq!(payload["ItemNameGrandparent"], "示例剧集");
        assert_eq!(payload["ItemIndex"], 2);
        assert_eq!(payload["ItemParentIndex"], 2);
        assert_eq!(payload["ServerID"], "server-1");
        assert_eq!(payload["PlaySessionId"], "session-1");
        assert_eq!(payload["PositionTicks"], 42);
        assert!(payload.get("seriesTitle").is_none());
        assert!(payload.get("seasonNumber").is_none());
        assert!(payload.get("path").is_none());
        assert!(payload.get("userId").is_none());
    }

    #[test]
    fn emby_playback_payload_matches_emby_envelope_and_text() {
        let payload = build_event_payload_for_format(
            "server-1",
            "event-emby-start",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            json!({
                "itemId": "item-1",
                "itemType": "MOVIE",
                "itemName": "示例电影",
                "itemTitle": "示例电影",
                "productionYear": 2024,
                "runtimeTicks": 72_000_000_000_i64,
                "providerIds": {"Imdb": "tt1", "Tmdb": "2"},
                "overview": "简介",
                "userId": "1234",
                "userName": "alice",
                "serverName": "Lux 服务器",
                "playSessionId": "session-1",
                "positionTicks": 42,
                "client": "Lux",
                "deviceName": "Chrome",
                "clientVersion": "1.2.3",
                "remoteIp": "192.0.2.10"
            }),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(payload["Event"], "playback.start");
        assert_eq!(payload["Title"], "alice 在 Chrome 上开始播放 示例电影");
        assert_eq!(payload["Severity"], "Info");
        assert_eq!(payload["Date"], "2023-11-14T22:13:20.0000000Z");
        assert_eq!(payload["Server"]["Name"], "Lux 服务器");
        assert_eq!(payload["User"]["Name"], "alice");
        assert_eq!(payload["User"]["Id"], "1234");
        assert_eq!(payload["Session"]["Client"], "Lux");
        assert_eq!(payload["Session"]["DeviceName"], "Chrome");
        assert_eq!(payload["Session"]["ApplicationVersion"], "1.2.3");
        assert_eq!(payload["Session"]["RemoteEndPoint"], "192.0.2.10");
        assert_eq!(payload["Item"]["Type"], "Movie");
        assert_eq!(payload["Item"]["MediaType"], "Video");
        assert_eq!(payload["Item"]["ProductionYear"], 2024);
        assert_eq!(payload["Item"]["RunTimeTicks"], 72_000_000_000_i64);
        assert_eq!(payload["Item"]["ProviderIds"]["Imdb"], "tt1");
        assert_eq!(payload["PlaybackInfo"]["PositionTicks"], 42);
        assert_eq!(payload["PlaybackInfo"]["PlaySessionId"], "session-1");
        assert!(payload.get("path").is_none());
        assert!(payload["Item"]["Path"].is_null());
    }

    #[test]
    fn emby_playback_payload_includes_local_path_and_file_name_only_for_emby() {
        let data = json!({
            "itemId": "item-1",
            "itemType": "MOVIE",
            "itemTitle": "示例电影",
            "userName": "alice",
            "deviceName": "Chrome",
            "playSessionId": "session-1",
            "itemPath": "/media/movies/示例电影.mkv",
            "fileName": "示例电影.mkv",
            "remoteIp": "192.0.2.10"
        });
        let emby = build_event_payload_for_format(
            "server-1",
            "event-emby-path",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            data.clone(),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(emby["Item"]["Path"], "/media/movies/示例电影.mkv");
        assert_eq!(emby["Item"]["FileName"], "示例电影.mkv");

        let native = build_event_payload_for_format(
            "server-1",
            "event-native-path",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Lux,
            data,
        )
        .expect("native payload should be accepted");
        assert!(native.get("itemPath").is_none());
        assert!(native.get("fileName").is_none());
    }

    #[test]
    fn emby_playback_payload_carries_media_source_and_streams() {
        let data = json!({
            "itemId": "item-1",
            "itemType": "MOVIE",
            "itemTitle": "示例电影",
            "playSessionId": "session-1",
            "itemPath": "/media/movies/示例电影.mkv",
            "mediaSource": {
                "Id": "item-1",
                "Container": "mkv",
                "Size": 1234,
                "MediaStreams": [
                    {"Type": "Video", "Codec": "hevc", "Index": 0},
                    {"Type": "Audio", "Codec": "aac", "Index": 1}
                ]
            }
        });
        let emby = build_event_payload_for_format(
            "server-1",
            "event-emby-source",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            data.clone(),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(emby["Item"]["MediaStreams"][0]["Type"], "Video");
        assert_eq!(emby["Item"]["MediaStreams"][1]["Codec"], "aac");
        assert_eq!(emby["PlaybackInfo"]["MediaSource"]["Container"], "mkv");
        assert_eq!(emby["PlaybackInfo"]["MediaSource"]["Size"], 1234);
        assert_eq!(
            emby["PlaybackInfo"]["MediaSource"]["Path"],
            "/media/movies/示例电影.mkv"
        );

        let native = build_event_payload_for_format(
            "server-1",
            "event-native-source",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Lux,
            data,
        )
        .expect("native payload should be accepted");
        assert!(native.get("mediaSource").is_none());
    }

    #[test]
    fn emby_playback_pause_uses_the_server_pause_wording() {
        let payload = build_event_payload_for_format(
            "server-1",
            "event-emby-pause",
            WebhookEventType::PlaybackPaused,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            json!({
                "itemId": "item-1",
                "itemTitle": "示例电影",
                "userName": "alice",
                "deviceName": "Chrome",
                "playSessionId": "session-1",
                "positionTicks": 42,
                "remoteIp": "192.0.2.10"
            }),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(payload["Event"], "playback.pause");
        assert_eq!(payload["Title"], "Chrome 上 alice 已暂停播放 示例电影");
        assert!(payload["Description"].is_null());
    }

    #[test]
    fn external_plugin_payload_carries_the_host_built_emby_object_only_for_plugins() {
        let data = json!({
            "itemId": "item-1",
            "itemType": "MOVIE",
            "itemTitle": "示例电影",
            "userName": "alice",
            "deviceName": "Chrome",
            "playSessionId": "session-1",
            "itemPath": "/media/movies/示例电影.mkv",
            "fileName": "示例电影.mkv",
            "remoteIp": "192.0.2.10"
        });
        let plugin = external_event_payload(
            "server-1",
            "event-plugin",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            data.clone(),
        )
        .expect("plugin payload should be accepted");
        assert_eq!(plugin["emby"]["Event"], "playback.start");
        assert_eq!(
            plugin["emby"]["Title"],
            "alice 在 Chrome 上开始播放 示例电影"
        );
        assert_eq!(plugin["emby"]["Item"]["Path"], "/media/movies/示例电影.mkv");
        assert!(plugin.get("itemPath").is_none());

        let native = build_event_payload_for_format(
            "server-1",
            "event-native",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            WebhookPayloadFormat::Lux,
            data,
        )
        .expect("native payload should be accepted");
        assert!(native.get("emby").is_none());
    }

    #[test]
    fn emby_playback_stop_title_follows_emby_wording() {
        let payload = build_event_payload_for_format(
            "server-1",
            "event-emby-stop",
            WebhookEventType::PlaybackStopped,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            json!({
                "itemId": "item-1",
                "itemType": "EPISODE",
                "itemName": "第一集",
                "seriesTitle": "示例剧",
                "userName": "alice",
                "serverName": "Lux 服务器",
                "playSessionId": "session-1",
                "positionTicks": 42,
                "deviceName": "Chrome",
                "remoteIp": "192.0.2.10"
            }),
        )
        .expect("Emby payload should be accepted");
        assert_eq!(payload["Event"], "playback.stop");
        assert_eq!(payload["Title"], "Chrome 上 alice 已停止播放 第一集");
        assert_eq!(payload["Item"]["Type"], "Episode");
    }

    #[test]
    fn external_provider_receives_an_envelope_with_data_separated() {
        let payload = build_event_payload(
            "server-1",
            "event-1",
            WebhookEventType::MediaAdded,
            1_700_000_000,
            json!({"libraryId": "library-1", "addedCount": 2}),
        )
        .expect("payload should be accepted");
        let envelope = plugin_event_from_payload(
            &serde_json::to_string(&payload).expect("payload should serialize"),
        )
        .expect("plugin envelope should be accepted");
        assert_eq!(envelope["eventType"], "MEDIA_ADDED");
        assert_eq!(envelope["data"]["libraryId"], "library-1");
        assert_eq!(envelope["data"]["addedCount"], 2);
        assert_eq!(envelope["data"]["source"], "lux");
        assert_eq!(envelope["data"]["title"], "新增媒体");
        assert_eq!(
            envelope["data"]["content"],
            "新增媒体：2 个\n媒体库：library-1"
        );
        assert_eq!(envelope["data"]["body"], envelope["data"]["content"]);
        assert!(envelope["data"].get("eventId").is_none());
    }

    #[test]
    fn provider_config_rejects_secret_like_keys() {
        assert!(provider_config_json(&json!({"chatId": "chat-1"})).is_ok());
        assert!(provider_config_json(&json!({"botToken": "secret"})).is_err());
        assert!(provider_config_json(&json!(["not-an-object"])).is_err());
    }

    #[test]
    fn external_provider_target_accepts_safe_query_parameters() {
        let url = validate_optional_provider_url(
            "http://192.168.10.50:5401/api/service/notify?route_id=route_of0j&title={title}&content={content}",
            true,
        )
        .expect("provider target URL should validate")
        .expect("non-empty provider target URL should be retained");
        assert_eq!(url.host_str(), Some("192.168.10.50"));
        assert!(url.query().is_some());

        let unrestricted_url = validate_optional_provider_url(
            "http://user:pass@192.168.10.50:5401/notify?token=secret#fragment",
            true,
        )
        .expect("provider target URL metadata should be accepted")
        .expect("non-empty provider target URL should be retained");
        assert_eq!(unrestricted_url.username(), "user");
        assert_eq!(unrestricted_url.password(), Some("pass"));
        assert_eq!(unrestricted_url.fragment(), Some("fragment"));
        assert!(
            validate_optional_provider_url("http://192.168.10.50:5401/notify", false,).is_err()
        );
    }

    /// Seeds notification providers; `true` declares a per-destination credential.
    async fn notification_provider_service_with(
        temp_dir: &tempfile::TempDir,
        providers: &[(&str, bool)],
    ) -> Result<super::WebhookService, Box<dyn std::error::Error>> {
        let config_dir = test_config_dir(temp_dir);
        let database = test_database(temp_dir).await?;
        for (plugin_id, declares_secret) in providers {
            seed_notification_provider(&config_dir, plugin_id, *declares_secret).await?;
            database.install_plugin(plugin_id).await?;
        }
        let plugins = crate::application::plugins::PluginService::
            new_without_login_background_worker_for_test(database.clone(), config_dir.clone());
        let service = super::WebhookService::new(database, config_dir)?.with_plugins(plugins);
        Ok(service)
    }

    /// Seeds one notification provider that may declare a per-destination credential.
    async fn notification_provider_service(
        temp_dir: &tempfile::TempDir,
        declares_secret: bool,
    ) -> Result<super::WebhookService, Box<dyn std::error::Error>> {
        notification_provider_service_with(temp_dir, &[("org.lux.test-notifier", declares_secret)])
            .await
    }

    async fn seed_notification_provider(
        config_dir: &std::path::Path,
        plugin_id: &str,
        declares_secret: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let plugin_dir = config_dir.join(format!("plugins/{plugin_id}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        let mut config_fields = vec![
            json!({
                "key": "serverUrl",
                "label": "服务地址",
                "type": "text",
                "required": true
            }),
            json!({
                "key": "sound",
                "label": "铃声",
                "type": "select",
                "required": false,
                "options": [
                    {"value": "default", "label": "默认"},
                    {"value": "alarm", "label": "警报"}
                ]
            }),
            json!({
                "key": "volume",
                "label": "音量",
                "type": "number",
                "required": false,
                "minimum": 1,
                "maximum": 15
            }),
        ];
        if declares_secret {
            config_fields.push(json!({
                "key": "secret",
                "label": "设备密钥",
                "type": "password",
                "required": true,
                "sensitive": true
            }));
        }
        tokio::fs::write(
            config_dir.join(format!("plugins/{plugin_id}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": plugin_id,
                "name": format!("Test notifier {plugin_id}"),
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "notification",
                "category": "NOTIFICATION",
                "capabilities": ["notification.send"],
                "configFields": config_fields,
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;
        Ok(())
    }

    async fn stored_secret(
        service: &super::WebhookService,
        destination_id: &str,
    ) -> Option<String> {
        super::read_secret_map(&service.secret_path())
            .await
            .expect("the secret store must be readable")
            .get(destination_id)
            .cloned()
    }

    /// A notifier that declares `secret` keeps the administrator's credential as the target
    /// secret: it never reaches `providerConfig`, the destination view or the delivery payload.
    #[tokio::test]
    async fn a_declared_secret_field_is_stored_outside_the_provider_config()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;

        let (destination, secret) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        assert_eq!(secret, "device-key-1");
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-1")
        );
        assert!(
            destination.provider_config.get("secret").is_none(),
            "the credential must not enter the provider config"
        );
        assert!(destination.secret_configured);

        let listed = service.list_destinations(0, 10).await?;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].secret_configured);
        let serialized = serde_json::to_string(&listed)?;
        assert!(
            !serialized.contains("device-key-1"),
            "no destination response may contain the credential"
        );

        let stored_config = service
            .database
            .notifications()
            .find_notification_destination(&destination.id)
            .await?
            .expect("the destination must exist")
            .provider_config_json;
        assert!(!stored_config.contains("device-key-1"));
        Ok(())
    }

    /// Updating with an empty credential keeps the stored one; a new value replaces it.
    #[tokio::test]
    async fn updating_a_declared_secret_only_changes_it_when_a_value_is_submitted()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        service
            .update_destination_with_provider(
                &destination.id,
                Some("bark renamed"),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&json!({"serverUrl": "https://bark.example.invalid"})),
                Some(""),
            )
            .await?;
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-1"),
            "an empty update must keep the stored credential"
        );

        service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("device-key-2"),
            )
            .await?;
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-2")
        );
        Ok(())
    }

    /// A channel credential must be submitted: the host must not invent one for a third party.
    #[tokio::test]
    async fn creating_a_declared_secret_provider_requires_the_credential()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let config = json!({"serverUrl": "https://bark.example.invalid"});

        for secret in [None, Some(""), Some("   ")] {
            let result = service
                .create_destination_with_provider(
                    "bark",
                    "",
                    true,
                    false,
                    &[],
                    secret,
                    "LUX",
                    PLUGIN_ID,
                    &config,
                )
                .await;
            assert!(
                matches!(result, Err(super::WebhookError::Invalid(_))),
                "creating a declared-secret provider without a credential must fail"
            );
        }
        assert!(service.list_destinations(0, 10).await?.is_empty());
        Ok(())
    }

    /// Rotating a declared-secret provider overwrites it with the submitted value.
    #[tokio::test]
    async fn rotating_a_declared_secret_provider_overwrites_it()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        assert!(
            matches!(
                service.rotate_secret(&destination.id, None).await,
                Err(super::WebhookError::Invalid(_))
            ),
            "a declared-secret provider must not rotate to a generated value"
        );
        assert_eq!(
            service
                .rotate_secret(&destination.id, Some("device-key-3"))
                .await?,
            "device-key-3"
        );
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-3")
        );
        Ok(())
    }

    /// A provider declares its per-destination settings, so the host rejects a config the plugin
    /// cannot receive: a missing required value, an unknown key, a wrong type or an invalid option.
    #[tokio::test]
    async fn provider_config_is_validated_against_the_provider_manifest()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;

        let rejected = [
            json!({}),
            json!({"serverUrl": "   "}),
            json!({"serverUrl": "https://bark.example.invalid", "unknownKey": 1}),
            json!({"serverUrl": 42}),
            json!({"serverUrl": "https://bark.example.invalid", "sound": "airhorn"}),
            json!({"serverUrl": "https://bark.example.invalid", "volume": 99}),
            json!({"serverUrl": "https://bark.example.invalid", "volume": "loud"}),
        ];
        for config in rejected {
            let result = service
                .create_destination_with_provider(
                    "bark",
                    "",
                    true,
                    false,
                    &[],
                    Some("device-key-1"),
                    "LUX",
                    PLUGIN_ID,
                    &config,
                )
                .await;
            assert!(
                matches!(result, Err(super::WebhookError::Invalid(_))),
                "provider config {config} should be rejected"
            );
        }
        assert!(service.list_destinations(0, 10).await?.is_empty());

        service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({
                    "serverUrl": "https://bark.example.invalid",
                    "sound": "alarm",
                    "volume": 8
                }),
            )
            .await?;
        Ok(())
    }

    /// The same field contract applies when an administrator edits a destination.
    #[tokio::test]
    async fn updating_a_destination_validates_the_submitted_provider_config()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        for config in [
            json!({}),
            json!({"serverUrl": "https://bark.example.invalid", "volume": 0}),
        ] {
            let result = service
                .update_destination_with_provider(
                    &destination.id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(&config),
                    None,
                )
                .await;
            assert!(
                matches!(result, Err(super::WebhookError::Invalid(_))),
                "provider config {config} should be rejected on update"
            );
        }

        let updated = service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&json!({
                    "serverUrl": "https://bark.example.invalid",
                    "volume": 15
                })),
                None,
            )
            .await?;
        assert_eq!(updated.provider_config["volume"], 15);
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-1"),
            "a config-only update must keep the credential"
        );
        Ok(())
    }

    /// A credential belongs to exactly one provider: switching the provider never reuses the
    /// stored value, because the new provider would silently receive another service's secret.
    #[tokio::test]
    async fn switching_to_a_secret_provider_requires_a_new_credential()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, generated) = service
            .create_destination(
                "local",
                "http://127.0.0.1:8787/hooks",
                true,
                true,
                &[],
                None,
            )
            .await?;
        assert!(generated.starts_with("lux_wh_"));
        let config = json!({"serverUrl": "https://bark.example.invalid"});

        let rejected = service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(PLUGIN_ID),
                Some(&config),
                None,
            )
            .await;
        assert!(
            matches!(rejected, Err(super::WebhookError::Invalid(_))),
            "switching providers must not reuse the previous credential"
        );
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some(generated.as_str()),
            "a rejected provider change must keep the old destination unchanged"
        );

        let updated = service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(PLUGIN_ID),
                Some(&config),
                Some("device-key-9"),
            )
            .await?;
        assert_eq!(updated.provider_plugin_id, PLUGIN_ID);
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-9")
        );
        Ok(())
    }

    /// Switching back to the built-in webhook host generates a fresh HMAC secret instead of
    /// keeping the previous provider's credential.
    #[tokio::test]
    async fn switching_to_the_builtin_webhook_regenerates_the_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        let updated = service
            .update_destination_with_provider(
                &destination.id,
                None,
                Some("http://127.0.0.1:8787/hooks"),
                None,
                Some(true),
                None,
                None,
                Some(super::BUILTIN_WEBHOOK_PROVIDER_ID),
                Some(&json!({})),
                None,
            )
            .await?;
        assert_eq!(
            updated.provider_plugin_id,
            super::BUILTIN_WEBHOOK_PROVIDER_ID
        );
        let secret = stored_secret(&service, &destination.id)
            .await
            .expect("the built-in provider must always own a secret");
        assert!(secret.starts_with("lux_wh_"), "unexpected secret {secret}");
        assert_ne!(secret, "device-key-1");
        Ok(())
    }

    /// A provider without a declared credential cannot use the previous provider's secret, so the
    /// stored value is dropped instead of being forwarded to it.
    #[tokio::test]
    async fn switching_to_a_provider_without_a_credential_clears_the_old_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        const SECRET_PLUGIN_ID: &str = "org.lux.test-notifier";
        const PLAIN_PLUGIN_ID: &str = "org.lux.test-plain-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service_with(
            &temp_dir,
            &[(SECRET_PLUGIN_ID, true), (PLAIN_PLUGIN_ID, false)],
        )
        .await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                SECRET_PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        let updated = service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(PLAIN_PLUGIN_ID),
                Some(&json!({"serverUrl": "https://plain.example.invalid"})),
                None,
            )
            .await?;
        assert_eq!(updated.provider_plugin_id, PLAIN_PLUGIN_ID);
        assert!(!updated.secret_configured);
        assert!(
            stored_secret(&service, &destination.id).await.is_none(),
            "the previous provider's credential must not survive the switch"
        );
        Ok(())
    }

    /// The destination row and its credential live in two stores: when the row write fails, the
    /// credential change is rolled back so the destination stays consistent with its provider.
    #[tokio::test]
    async fn a_failed_destination_write_restores_the_previous_credential()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier";
        let temp_dir = tempfile::tempdir()?;
        let service = notification_provider_service(&temp_dir, true).await?;
        let (destination, _) = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &json!({"serverUrl": "https://bark.example.invalid"}),
            )
            .await?;

        for change in [
            super::SecretChange::Set("device-key-2".to_owned()),
            super::SecretChange::Clear,
        ] {
            let result = service
                .write_destination_with_secret(
                    &destination.id,
                    Some("device-key-1".to_owned()),
                    Some(change.clone()),
                    async {
                        Err(super::WebhookError::Storage(
                            crate::storage::StorageError::Conflict(
                                "forced destination write failure".to_owned(),
                            ),
                        ))
                    },
                )
                .await;
            assert!(result.is_err(), "the helper must surface the write failure");
            assert_eq!(
                stored_secret(&service, &destination.id).await.as_deref(),
                Some("device-key-1"),
                "{change:?} must be rolled back after a failed write"
            );
        }
        Ok(())
    }

    /// The built-in webhook provider keeps generating its own HMAC secret.
    #[tokio::test]
    async fn the_builtin_webhook_provider_still_generates_and_rotates_its_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = test_database(&temp_dir).await?;
        let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
        let (destination, secret) = service
            .create_destination(
                "local",
                "http://127.0.0.1:8787/hooks",
                true,
                true,
                &[],
                None,
            )
            .await?;
        assert!(secret.starts_with("lux_wh_"), "unexpected secret {secret}");

        let rotated = service.rotate_secret(&destination.id, None).await?;
        assert!(rotated.starts_with("lux_wh_"));
        assert_ne!(rotated, secret);
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some(rotated.as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn webhook_http_clients_pool_pinned_and_literal_targets_and_stay_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::net::SocketAddr;

        let temp_dir = tempfile::tempdir()?;
        let database = test_database(&temp_dir).await?;
        let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;

        let literal = super::WebhookTarget {
            host: "127.0.0.1".to_owned(),
            addresses: Vec::new(),
        };
        let _ = service.client_for_target(&literal)?;
        let _ = service.client_for_target(&literal)?;
        assert_eq!(
            service.cached_pinned_client_count(),
            0,
            "IP literals must share the literal client without using pinned cache slots"
        );

        let ip_a = SocketAddr::from(([93, 184, 216, 34], 443));
        let ip_b = SocketAddr::from(([93, 184, 216, 35], 443));
        let ip_c = SocketAddr::from(([93, 184, 216, 36], 443));
        let target_ab = super::WebhookTarget {
            host: "hooks.example.test".to_owned(),
            addresses: vec![ip_a, ip_b],
        };
        let target_ba = super::WebhookTarget {
            host: "hooks.example.test".to_owned(),
            addresses: vec![ip_b, ip_a],
        };
        let target_changed = super::WebhookTarget {
            host: "hooks.example.test".to_owned(),
            addresses: vec![ip_c],
        };

        let _ = service.client_for_target(&target_ab)?;
        let _ = service.client_for_target(&target_ba)?;
        assert_eq!(
            service.cached_pinned_client_count(),
            1,
            "rotated DNS answer order must reuse the same pinned client"
        );

        let _ = service.client_for_target(&target_changed)?;
        assert_eq!(
            service.cached_pinned_client_count(),
            2,
            "a changed DNS address set must never reuse the previous pinned client"
        );

        for index in 0..40_u8 {
            let target = super::WebhookTarget {
                host: format!("hook-{index}.example.test"),
                addresses: vec![SocketAddr::from(([93, 184, 217, index + 1], 443))],
            };
            let _ = service.client_for_target(&target)?;
        }
        assert_eq!(
            service.cached_pinned_client_count(),
            super::WEBHOOK_PINNED_CLIENT_CACHE_CAPACITY,
            "pinned webhook client cache must stay bounded"
        );
        Ok(())
    }
}
