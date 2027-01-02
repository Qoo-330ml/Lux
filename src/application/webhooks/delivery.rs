use super::*;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::{ImageFormat, ImageReader, codecs::jpeg::JpegEncoder, imageops::FilterType};
use std::io::Cursor;

const MAX_INLINE_IMAGE_SOURCE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_INLINE_IMAGE_DIRECT_BYTES: usize = 450 * 1024;
const MAX_INLINE_IMAGE_DIRECT_EDGE: u32 = 2_000;
const MAX_INLINE_IMAGE_TELEGRAM_SUM_DIM: u32 = 10_000;
const MAX_INLINE_IMAGE_ENCODED_BYTES: usize = 512 * 1024;
const INLINE_IMAGE_RESIZE_EDGE: u32 = 1_280;
const INLINE_IMAGE_FALLBACK_EDGE: u32 = 960;

#[derive(Clone, Default)]
pub(super) struct WebhookHttpClients {
    pub(super) inner: Arc<StdMutex<WebhookHttpClientPool>>,
}

pub(super) struct WebhookHttpClientPool {
    pub(super) literal_client: Option<Client>,
    pub(super) pinned: crate::network::PinnedClientCache<(String, Vec<SocketAddr>)>,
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
    pub(super) fn client_for(&self, target: &WebhookTarget) -> Result<Client, WebhookError> {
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

    pub(super) fn get_pinned(&self, key: &(String, Vec<SocketAddr>)) -> Option<Client> {
        self.lock().pinned.get(key)
    }

    pub(super) fn insert_pinned(&self, key: (String, Vec<SocketAddr>), client: Client) {
        self.lock().pinned.insert(key, client);
    }

    pub(super) fn lock(&self) -> StdMutexGuard<'_, WebhookHttpClientPool> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(super) fn pinned_len(&self) -> usize {
        self.lock().pinned.len()
    }
}

pub(super) fn webhook_client_builder() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(DELIVERY_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(60))
        .redirect(Policy::none())
}

pub(super) async fn run_webhook_delivery_worker(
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
        if crate::application::background_loop::wait_for_wake_or_shutdown(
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
    /// Starts the delivery worker once and records its stop handle.
    pub async fn spawn_worker(&self) {
        let service = self.clone();
        self.worker
            .spawn_if_idle("webhook_delivery", move |shutdown| {
                let service = service.clone();
                async move { run_webhook_delivery_worker(service, shutdown).await }
            });
    }

    /// Stops the delivery worker and waits for its current iteration.
    pub async fn shutdown(&self) {
        self.worker.shutdown().await;
    }

    pub(super) async fn prune_history(&self) {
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
        let secrets = self.read_secrets().await?;
        // Share enrichment across all destinations of the same `event_id` in this batch so DB
        // lookups, TMDB metadata hydration, and template rendering run once per event instead of
        // once per destination.
        let mut enriched_by_event: HashMap<String, Arc<tokio::sync::OnceCell<Arc<String>>>> =
            HashMap::with_capacity(deliveries.len());
        for delivery in &deliveries {
            enriched_by_event
                .entry(delivery.event_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()));
        }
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
            let enriched_cell = enriched_by_event
                .get(&delivery.event_id)
                .cloned()
                .unwrap_or_else(|| Arc::new(tokio::sync::OnceCell::new()));
            workers.spawn(async move {
                service
                    .process_delivery(delivery, secrets, enriched_cell)
                    .await
            });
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
                let enriched_cell = enriched_by_event
                    .get(&delivery.event_id)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(tokio::sync::OnceCell::new()));
                workers.spawn(async move {
                    service
                        .process_delivery(delivery, secrets, enriched_cell)
                        .await
                });
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(processed)
    }

    pub(super) async fn process_delivery(
        &self,
        delivery: StoredNotificationDelivery,
        secrets: Arc<BTreeMap<String, String>>,
        enriched_cell: Arc<tokio::sync::OnceCell<Arc<String>>>,
    ) -> Result<(), WebhookError> {
        let secret = secrets.get(&delivery.destination_id).cloned();
        let effective_payload = enriched_cell
            .get_or_init(|| async {
                let enriched = self
                    .enrich_delivery_payload_if_needed(&delivery.event_type, &delivery.payload_json)
                    .await;
                Arc::new(enriched.into_owned())
            })
            .await;
        let result = if delivery.provider_plugin_id == BUILTIN_WEBHOOK_PROVIDER_ID {
            match secret.as_deref() {
                Some(secret) => {
                    self.send_http(
                        &delivery.destination_url,
                        delivery.allow_private_network,
                        secret,
                        &delivery.event_id,
                        &delivery.event_type,
                        effective_payload.as_bytes(),
                    )
                    .await
                }
                None => Err(WebhookError::SecretUnavailable),
            }
        } else {
            self.send_plugin(&delivery, effective_payload.as_str(), secret.as_ref())
                .await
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

    /// Enriches a queued Lux-format media/playback delivery payload in the background delivery
    /// worker using Lux's local image index (for missing/non-public artwork and detail links,
    /// strictly resolving episodes/seasons from their parent series) and, when attached, embedded
    /// Hexgate's TMDB client (filling remaining missing/non-public cover artwork, year, rating,
    /// overview, and detail URL) without blocking user HTTP requests or mutating Emby-format
    /// payloads.
    pub(super) async fn enrich_delivery_payload_if_needed<'a>(
        &self,
        event_type: &str,
        payload_json: &'a str,
    ) -> std::borrow::Cow<'a, str> {
        if !matches!(
            event_type,
            "MEDIA_ADDED"
                | "METADATA_UPDATED"
                | "PLAYBACK_STARTED"
                | "PLAYBACK_PAUSED"
                | "PLAYBACK_PROGRESS"
                | "PLAYBACK_STOPPED"
        ) {
            return std::borrow::Cow::Borrowed(payload_json);
        }
        let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(payload_json) else {
            return std::borrow::Cow::Borrowed(payload_json);
        };
        if payload.get("eventType").and_then(Value::as_str) != Some(event_type) {
            return std::borrow::Cow::Borrowed(payload_json);
        }
        let Some(occurred_at) = payload.get("occurredAt").and_then(Value::as_i64) else {
            return std::borrow::Cow::Borrowed(payload_json);
        };

        let hexgate = self.hexgate.read().ok().and_then(|guard| guard.clone());
        let existing_image = payload
            .get("imageUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let needs_image_from_db =
            existing_image.is_empty() || !is_public_notification_url(&existing_image);
        let needs_detail_from_db = payload
            .get("detailUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty);

        if hexgate.is_none() && !needs_image_from_db && !needs_detail_from_db {
            return std::borrow::Cow::Borrowed(payload_json);
        }

        let before_image = payload.get("imageUrl").cloned();
        let before_detail = payload.get("detailUrl").cloned();
        let before_year = payload.get("productionYear").cloned();
        let before_rating = payload.get("rating").cloned();
        let before_overview = payload.get("overview").cloned();

        // Normalize decimal Emby item IDs (emitted by playback webhooks) back to internal UUIDs
        // before querying Lux's database.
        let internal_item_id = payload
            .get("itemId")
            .and_then(Value::as_str)
            .map(normalize_lux_item_id)
            .filter(|value| !value.is_empty());
        let mut resolved_series_id = payload
            .get("seriesId")
            .and_then(Value::as_str)
            .map(normalize_lux_item_id)
            .filter(|value| !value.is_empty());
        let mut resolved_item_type = payload
            .get("itemType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        // Transiently hydrate local provider IDs and series linkage from the database so Lux
        // artwork resolution and TMDB lookup resolve accurately, then strip transient provider IDs
        // before re-rendering/serializing so outbound Lux payloads keep their allow-list contract.
        if let Some(item_id) = internal_item_id.as_deref()
            && (hexgate.is_some() || resolved_series_id.is_none() || resolved_item_type.is_none())
            && let Ok(Some((meta, _))) = self
                .database
                .find_media_item_metadata_with_active_state(item_id)
                .await
        {
            if hexgate.is_some()
                && let Some(provider_ids) = meta
                    .provider_ids_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Map<String, Value>>(raw).ok())
                    .filter(|map| !map.is_empty())
            {
                payload.insert("providerIds".to_owned(), Value::Object(provider_ids));
            }
            if resolved_series_id.is_none() {
                resolved_series_id = meta.series_item_id;
            }
            if resolved_item_type.is_none() && !meta.item_type.trim().is_empty() {
                resolved_item_type = Some(meta.item_type);
            }
        }

        let public_base_url = self.public_base_url().await;
        if needs_image_from_db || needs_detail_from_db {
            let is_episode_or_season = resolved_item_type.as_deref().is_some_and(|kind| {
                kind.eq_ignore_ascii_case("EPISODE") || kind.eq_ignore_ascii_case("SEASON")
            });
            let artwork_item_id = if resolved_series_id.is_some() || is_episode_or_season {
                ""
            } else {
                internal_item_id.as_deref().unwrap_or("")
            };
            let detail_item_id = internal_item_id
                .as_deref()
                .or(resolved_series_id.as_deref())
                .unwrap_or("");
            let (db_image, db_detail) = resolve_notification_media_urls(
                &self.database,
                public_base_url.as_deref(),
                artwork_item_id,
                resolved_series_id.as_deref(),
                detail_item_id,
            )
            .await;
            if let Some(resolved_image) = db_image
                && (existing_image.is_empty()
                    || (!is_public_notification_url(&existing_image)
                        && is_public_notification_url(&resolved_image)))
            {
                payload.insert("imageUrl".to_owned(), json!(resolved_image));
            }
            if needs_detail_from_db && let Some(resolved_detail) = db_detail {
                payload.insert("detailUrl".to_owned(), json!(resolved_detail));
            }
        }

        if let Some(hexgate) = hexgate {
            if let Some(series_id) = resolved_series_id.as_deref()
                && let Ok(Some(raw)) = self
                    .database
                    .find_media_item_provider_ids_json(series_id)
                    .await
                && let Ok(provider_ids) = serde_json::from_str::<Map<String, Value>>(&raw)
                && !provider_ids.is_empty()
            {
                payload.insert("seriesProviderIds".to_owned(), Value::Object(provider_ids));
            }

            hexgate
                .state()
                .enrich_lux_notification_data(event_type, &mut payload)
                .await;
        }
        payload.remove("providerIds");
        payload.remove("seriesProviderIds");

        let detail_missing = payload
            .get("detailUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty);
        if detail_missing && let Some(public_base_url) = public_base_url {
            payload.insert("detailUrl".to_owned(), json!(public_base_url));
        }

        let changed = payload.get("imageUrl") != before_image.as_ref()
            || payload.get("detailUrl") != before_detail.as_ref()
            || payload.get("productionYear") != before_year.as_ref()
            || payload.get("rating") != before_rating.as_ref()
            || payload.get("overview") != before_overview.as_ref();
        if !changed {
            return std::borrow::Cow::Borrowed(payload_json);
        }

        let display_fields = notification_template::render(event_type, occurred_at, &payload);
        payload.extend(display_fields);
        match serde_json::to_string(&Value::Object(payload)) {
            Ok(serialized) if serialized.len() <= MAX_EVENT_PAYLOAD_BYTES => {
                std::borrow::Cow::Owned(serialized)
            }
            _ => std::borrow::Cow::Borrowed(payload_json),
        }
    }

    pub(super) async fn send_plugin(
        &self,
        delivery: &StoredNotificationDelivery,
        payload_json: &str,
        secret: Option<&String>,
    ) -> Result<u16, WebhookError> {
        self.send_plugin_payload(
            &delivery.provider_plugin_id,
            &delivery.destination_url,
            delivery.allow_private_network,
            &delivery.provider_config_json,
            payload_json,
            secret,
        )
        .await
    }

    pub(super) async fn send_plugin_payload(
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
        if provider_plugin_id != WEBHOOK_PLUGIN_PROVIDER_ID
            && let Some(data) = event.get_mut("data").and_then(Value::as_object_mut)
        {
            data.remove("emby");
        }
        let config: Value = serde_json::from_str(provider_config_json)
            .map_err(|error| WebhookError::Serialization(error.to_string()))?;
        let mut target = json!({
            "url": destination_url,
            "allowPrivateNetwork": allow_private_network,
        });
        if let Some(inline_image) = self
            .resolve_inline_image_for_plugin(provider_plugin_id, &event)
            .await
            && let Some(target_object) = target.as_object_mut()
        {
            target_object.insert("inlineImage".to_owned(), inline_image);
        }
        let request = NotificationSendRpcRequest {
            event,
            target,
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

    pub(super) async fn send_http(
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

    pub(super) fn client_for_target(&self, target: &WebhookTarget) -> Result<Client, WebhookError> {
        self.http_clients.client_for(target)
    }

    /// Loads and encodes a bounded local artwork image into `target.inlineImage` for notification
    /// plugins that support direct binary upload (currently Telegram) when the event has no
    /// publicly reachable `imageUrl`.
    ///
    /// Security & compatibility boundaries:
    /// - Never exposes `local_path` to plugins and requires zero filesystem permissions on plugins.
    /// - Canonicalizes and enforces containment inside the configured library root or metadata
    ///   root before reading.
    /// - Runs all file IO and image decoding/resizing off Tokio core workers via `spawn_blocking`.
    /// - Keeps encoded bytes ≤ 512 KiB so the base64 payload fits safely inside both stdio (1 MiB)
    ///   and UDS HTTP (16 MiB) RPC framing.
    pub(super) async fn resolve_inline_image_for_plugin(
        &self,
        provider_plugin_id: &str,
        event: &Value,
    ) -> Option<Value> {
        if provider_plugin_id != TELEGRAM_NOTIFIER_PROVIDER_ID {
            return None;
        }
        let data = event.get("data")?.as_object()?;
        if data
            .get("image")
            .or_else(|| data.get("imageUrl"))
            .and_then(Value::as_str)
            .is_some_and(is_public_notification_url)
        {
            return None;
        }

        let internal_item_id = data
            .get("itemId")
            .and_then(Value::as_str)
            .map(normalize_lux_item_id)
            .filter(|value| !value.is_empty());
        let mut resolved_series_id = data
            .get("seriesId")
            .and_then(Value::as_str)
            .map(normalize_lux_item_id)
            .filter(|value| !value.is_empty());
        let mut resolved_item_type = data
            .get("itemType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        if let Some(item_id) = internal_item_id.as_deref()
            && (resolved_series_id.is_none() || resolved_item_type.is_none())
            && let Ok(Some((meta, _))) = self
                .database
                .find_media_item_metadata_with_active_state(item_id)
                .await
        {
            if resolved_series_id.is_none() {
                resolved_series_id = meta.series_item_id;
            }
            if resolved_item_type.is_none() && !meta.item_type.trim().is_empty() {
                resolved_item_type = Some(meta.item_type);
            }
        }

        let is_episode_or_season = resolved_item_type.as_deref().is_some_and(|kind| {
            kind.eq_ignore_ascii_case("EPISODE") || kind.eq_ignore_ascii_case("SEASON")
        });
        let artwork_item_id = if is_episode_or_season {
            resolved_series_id.as_deref()?
        } else {
            resolved_series_id
                .as_deref()
                .or(internal_item_id.as_deref())?
        };

        let images_by_item = self
            .database
            .list_item_images_with_metadata_by_ids(&[artwork_item_id.to_owned()])
            .await
            .ok()?;
        let rows = images_by_item.get(artwork_item_id)?;

        const PRIORITY_GROUPS: &[&[&str]] =
            &[&["FANART", "BACKDROP"], &["POSTER", "PRIMARY"], &["THUMB"]];
        let mut prioritized = Vec::new();
        for group in PRIORITY_GROUPS {
            for (img, _, _, _, _) in rows {
                if !img.local_path.trim().is_empty()
                    && group
                        .iter()
                        .any(|kind| img.image_type.eq_ignore_ascii_case(kind))
                {
                    prioritized.push((img.image_type.clone(), img.image_index));
                }
            }
        }
        if prioritized.is_empty() {
            return None;
        }

        let metadata_dir = crate::application::metadata_paths::metadata_root(&self.config_dir);
        let canonical_metadata_root = fs::canonicalize(&metadata_dir).await.ok();
        let mut canonical_roots = HashMap::<PathBuf, Option<PathBuf>>::new();

        for (image_type, image_index) in prioritized {
            let candidates = self
                .database
                .list_item_image_candidates(artwork_item_id, &image_type, image_index)
                .await
                .ok()?;
            for candidate in candidates {
                let candidate_path = PathBuf::from(&candidate.local_path);
                let Ok(canonical_path) = fs::canonicalize(&candidate_path).await else {
                    continue;
                };
                let root_path = PathBuf::from(&candidate.root_path);
                let canonical_root = match canonical_roots.get(&root_path) {
                    Some(cached) => cached.clone(),
                    None => {
                        let resolved = fs::canonicalize(&root_path).await.ok();
                        canonical_roots.insert(root_path, resolved.clone());
                        resolved
                    }
                };
                let in_media_root = canonical_root.as_ref().is_some_and(|root| {
                    canonical_path.starts_with(root) && canonical_path != *root
                });
                let in_metadata_root = !in_media_root
                    && canonical_metadata_root.as_ref().is_some_and(|root| {
                        canonical_path.starts_with(root) && canonical_path != *root
                    });
                if !in_media_root && !in_metadata_root {
                    continue;
                }

                let load_path = canonical_path.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    load_and_encode_inline_notification_image(&load_path)
                })
                .await
                .ok()
                .flatten();
                if let Some((mime_type, filename, encoded_bytes)) = prepared {
                    return Some(json!({
                        "mimeType": mime_type,
                        "filename": filename,
                        "dataBase64": BASE64_STANDARD.encode(encoded_bytes),
                    }));
                }
            }
        }

        None
    }

    #[cfg(test)]
    pub(super) fn cached_pinned_client_count(&self) -> usize {
        self.http_clients.pinned_len()
    }
}

fn load_and_encode_inline_notification_image(
    canonical_path: &Path,
) -> Option<(&'static str, &'static str, Vec<u8>)> {
    use std::io::Read as _;

    let file = std::fs::File::open(canonical_path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_INLINE_IMAGE_SOURCE_BYTES
    {
        return None;
    }
    let mut raw = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0).min(1_048_576));
    let mut limited = file.take(MAX_INLINE_IMAGE_SOURCE_BYTES.saturating_add(1));
    limited.read_to_end(&mut raw).ok()?;
    if raw.is_empty() || (raw.len() as u64) > MAX_INLINE_IMAGE_SOURCE_BYTES {
        return None;
    }
    encode_inline_notification_image(&raw)
}

fn encode_inline_notification_image(raw: &[u8]) -> Option<(&'static str, &'static str, Vec<u8>)> {
    let format = image::guess_format(raw).ok()?;
    let (direct_mime, direct_name) = match format {
        ImageFormat::Jpeg => ("image/jpeg", "cover.jpg"),
        ImageFormat::Png => ("image/png", "cover.png"),
        ImageFormat::WebP => ("image/webp", "cover.webp"),
        _ => return None,
    };

    if raw.len() <= MAX_INLINE_IMAGE_DIRECT_BYTES
        && let Ok((width, height)) =
            ImageReader::with_format(Cursor::new(raw), format).into_dimensions()
        && width > 0
        && height > 0
        && width.max(height) <= MAX_INLINE_IMAGE_DIRECT_EDGE
        && width.saturating_add(height) <= MAX_INLINE_IMAGE_TELEGRAM_SUM_DIM
    {
        return Some((direct_mime, direct_name, raw.to_vec()));
    }

    let decoded = ImageReader::with_format(Cursor::new(raw), format)
        .decode()
        .ok()?;
    for (max_edge, quality) in [
        (INLINE_IMAGE_RESIZE_EDGE, 82_u8),
        (INLINE_IMAGE_FALLBACK_EDGE, 70_u8),
    ] {
        let resized = if decoded.width().max(decoded.height()) > max_edge {
            decoded.resize(max_edge, max_edge, FilterType::Triangle)
        } else {
            decoded.clone()
        };
        let rgb = resized.into_rgb8();
        let mut out = Vec::with_capacity(64 * 1024);
        let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
        if encoder.encode_image(&rgb).is_ok()
            && !out.is_empty()
            && out.len() <= MAX_INLINE_IMAGE_ENCODED_BYTES
        {
            return Some(("image/jpeg", "cover.jpg", out));
        }
    }
    None
}

/// Converts a 128-bit decimal Emby item ID back to Lux's canonical UUID string; leaves UUIDs and
/// non-numeric identifiers unchanged.
fn normalize_lux_item_id(id: &str) -> String {
    let trimmed = id.trim();
    if !trimmed.is_empty()
        && trimmed.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(value) = trimmed.parse::<u128>()
    {
        return uuid::Uuid::from_u128(value).to_string();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::hexgate::{EmbeddedHexgateConfig, EmbeddedHexgateHandle};

    #[tokio::test]
    async fn delivery_enrichment_fills_detail_link_rerenders_lux_payload_and_skips_emby()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let database = crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let service = WebhookService::new(database, config_dir)?;

        let lux_payload = payloads::external_event_payload(
            "server-1",
            "evt-1",
            WebhookEventType::MediaAdded,
            1_700_000_000,
            json!({
                "libraryName": "每日更新",
                "addedCount": 1,
                "itemId": "ep-1",
                "itemType": "EPISODE",
                "itemTitle": "第5集",
                "seriesTitle": "雪中悍刀行",
                "seasonNumber": 1,
                "episodeNumber": 5,
                "qualitySummary": "2160P · SDR · HEVC",
                "container": "STRM",
                "size": 221,
            }),
        )?;
        let lux_json = serde_json::to_string(&lux_payload)?;

        // Without embedded Hexgate attached, delivery enrichment is a zero-allocation no-op.
        let untouched = service
            .enrich_delivery_payload_if_needed("MEDIA_ADDED", &lux_json)
            .await;
        assert!(matches!(untouched, std::borrow::Cow::Borrowed(_)));

        // Prepare embedded Hexgate with public_host set and empty TMDB API key (no network I/O).
        let hexgate_dir = temp_dir.path().join("hexgate");
        std::fs::create_dir_all(&hexgate_dir)?;
        let hexgate = EmbeddedHexgateHandle::prepare(EmbeddedHexgateConfig {
            config_path: hexgate_dir.join("config.yaml"),
            db_path: hexgate_dir.join("hexgate.db"),
            playback_listen_addr: None,
        })
        .await
        .map_err(std::io::Error::other)?;
        {
            let mut cfg = hexgate.state().config.write();
            cfg.organizer.tmdb_api_key.clear();
            cfg.system.public_host = "https://lux.example.com/".to_owned();
        }
        service.set_hexgate(Some(hexgate));

        // Enriched Lux payload picks up public_host as detailUrl & re-rendered link, keeps emby
        // envelope intact, and never leaks providerIds.
        let enriched = service
            .enrich_delivery_payload_if_needed("MEDIA_ADDED", &lux_json)
            .await;
        assert!(matches!(enriched, std::borrow::Cow::Owned(_)));
        let parsed: Value = serde_json::from_str(&enriched)?;
        assert_eq!(parsed["detailUrl"], "https://lux.example.com");
        assert_eq!(parsed["link"], "https://lux.example.com");
        assert!(parsed.get("providerIds").is_none());
        assert!(parsed.get("seriesProviderIds").is_none());
        assert_eq!(parsed["emby"]["Event"], "library.new");

        // Emby-format payload (no `eventType`) is skipped verbatim.
        let emby_payload = payloads::build_event_payload_for_format(
            "server-1",
            "evt-2",
            WebhookEventType::MediaAdded,
            1_700_000_000,
            WebhookPayloadFormat::Emby,
            json!({
                "libraryName": "每日更新",
                "addedCount": 1,
                "itemId": "ep-1",
                "itemType": "EPISODE",
                "itemTitle": "第5集",
            }),
        )?;
        let emby_json = serde_json::to_string(&emby_payload)?;
        let emby_out = service
            .enrich_delivery_payload_if_needed("MEDIA_ADDED", &emby_json)
            .await;
        assert!(matches!(emby_out, std::borrow::Cow::Borrowed(_)));

        // Non-media events are skipped verbatim.
        let scan_payload = payloads::build_event_payload(
            "server-1",
            "evt-3",
            WebhookEventType::ScanCompleted,
            1_700_000_000,
            json!({ "libraryName": "每日更新", "status": "COMPLETED" }),
        )?;
        let scan_json = serde_json::to_string(&scan_payload)?;
        let scan_out = service
            .enrich_delivery_payload_if_needed("SCAN_COMPLETED", &scan_json)
            .await;
        assert!(matches!(scan_out, std::borrow::Cow::Borrowed(_)));

        Ok(())
    }

    async fn seed_test_library_and_items(
        database: &Database,
    ) -> Result<(String, String, String), Box<dyn std::error::Error>> {
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Shows", crate::library::LibraryKind::Series, false)
            .await?;
        let library_id = library.id.to_string();
        let series_id = uuid::Uuid::now_v7().to_string();
        let episode_id = uuid::Uuid::now_v7().to_string();
        let movie_id = uuid::Uuid::now_v7().to_string();
        for (id, item_type, title, series_id_col) in [
            (&series_id, "SERIES", "三体", None),
            (&episode_id, "EPISODE", "第 1 集", Some(series_id.as_str())),
            (&movie_id, "MOVIE", "盗梦空间", None),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, series_id,
                    identification_status
                 ) VALUES (?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(&library_id)
            .bind(item_type)
            .bind(title)
            .bind(title)
            .bind(series_id_col)
            .execute(database.pool())
            .await?;
        }
        Ok((series_id, episode_id, movie_id))
    }

    async fn insert_test_image(
        database: &Database,
        image_id: &str,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        local_path: &str,
        source_url: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO item_images (
                id, item_id, image_type, image_index, local_path, file_size,
                content_tag, source, source_url, updated_at
             ) VALUES (?, ?, ?, ?, ?, 128, 'tag', 'TMDB', ?, 1700000000)",
        )
        .bind(image_id)
        .bind(item_id)
        .bind(image_type)
        .bind(image_index)
        .bind(local_path)
        .bind(source_url)
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn resolve_notification_media_urls_uses_series_only_artwork_with_tags_and_source_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let database = crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir,
        })
        .await?;
        let (series_id, episode_id, movie_id) = seed_test_library_and_items(&database).await?;

        // Episode has its own FANART still, while series has no artwork yet -> must NOT use
        // episode still ("剧集统一用剧的图片").
        insert_test_image(
            &database,
            "img-ep-fanart",
            &episode_id,
            "FANART",
            0,
            "/media/ep_still.jpg",
            Some("https://image.tmdb.org/t/p/original/ep_still.jpg"),
        )
        .await?;
        let (image, detail) = resolve_notification_media_urls(
            &database,
            Some("https://lux.example.com/"),
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(image, None);
        assert_eq!(
            detail.as_deref(),
            Some(format!("https://lux.example.com/item/{episode_id}").as_str())
        );

        // Once series has a POSTER, episode uses series POSTER (never episode FANART).
        insert_test_image(
            &database,
            "img-series-poster",
            &series_id,
            "POSTER",
            0,
            "/media/series_poster.jpg",
            Some("https://image.tmdb.org/t/p/original/series_poster.jpg"),
        )
        .await?;
        let (image, _) = resolve_notification_media_urls(
            &database,
            Some("https://lux.example.com"),
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(
            image.as_deref(),
            Some(
                format!(
                    "https://lux.example.com/emby/Items/{series_id}/Images/Primary?tag=img-series-poster&maxWidth=720"
                )
                .as_str()
            )
        );

        // When public_base_url is unset or LAN-only, prefer public source_url (downsizing TMDB
        // original -> w500 for POSTER, w780 for FANART).
        let (lan_poster, lan_detail) = resolve_notification_media_urls(
            &database,
            Some("http://192.168.1.10:8096"),
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(
            lan_poster.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/series_poster.jpg")
        );
        assert_eq!(
            lan_detail.as_deref(),
            Some(format!("http://192.168.1.10:8096/item/{episode_id}").as_str())
        );
        let (no_base_poster, no_base_detail) = resolve_notification_media_urls(
            &database,
            None,
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(
            no_base_poster.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/series_poster.jpg")
        );
        assert_eq!(no_base_detail, None);

        // Series FANART takes priority over series POSTER and includes non-zero image_index when needed.
        insert_test_image(
            &database,
            "img-series-fanart-2",
            &series_id,
            "FANART",
            2,
            "/media/series_backdrop_2.jpg",
            Some("https://image.tmdb.org/t/p/original/series_bg.jpg"),
        )
        .await?;
        let (public_fanart, _) = resolve_notification_media_urls(
            &database,
            Some("https://lux.example.com"),
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(
            public_fanart.as_deref(),
            Some(
                format!(
                    "https://lux.example.com/emby/Items/{series_id}/Images/Backdrop/2?tag=img-series-fanart-2&maxWidth=960"
                )
                .as_str()
            )
        );
        let (lan_fanart, _) = resolve_notification_media_urls(
            &database,
            Some("http://192.168.1.10:8096"),
            &episode_id,
            Some(&series_id),
            &episode_id,
        )
        .await;
        assert_eq!(
            lan_fanart.as_deref(),
            Some("https://image.tmdb.org/t/p/w780/series_bg.jpg")
        );

        // Movie without source_url falls back to tagged LAN URL when LAN base is set.
        insert_test_image(
            &database,
            "img-movie-thumb",
            &movie_id,
            "THUMB",
            0,
            "/media/movie_thumb.jpg",
            None,
        )
        .await?;
        let (movie_lan, _) = resolve_notification_media_urls(
            &database,
            Some("http://192.168.1.10:8096"),
            &movie_id,
            None,
            &movie_id,
        )
        .await;
        assert_eq!(
            movie_lan.as_deref(),
            Some(
                format!(
                    "http://192.168.1.10:8096/emby/Items/{movie_id}/Images/Thumb?tag=img-movie-thumb&maxWidth=960"
                )
                .as_str()
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn delivery_enrichment_hydrates_series_image_without_hexgate_for_decimal_playback_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let database = crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let (series_id, episode_id, _) = seed_test_library_and_items(&database).await?;
        database
            .set_public_base_url(Some("https://lux.example.com"))
            .await?;
        insert_test_image(
            &database,
            "img-series-bg",
            &series_id,
            "FANART",
            0,
            "/media/series_bg.jpg",
            None,
        )
        .await?;
        insert_test_image(
            &database,
            "img-ep-still",
            &episode_id,
            "FANART",
            0,
            "/media/ep_still.jpg",
            None,
        )
        .await?;

        let service = WebhookService::new(database, config_dir)?;
        let decimal_episode_id = episode_id.parse::<uuid::Uuid>()?.as_u128().to_string();
        let playback_payload = payloads::external_event_payload(
            "server-1",
            "evt-play-1",
            WebhookEventType::PlaybackStarted,
            1_700_000_000,
            json!({
                "itemId": decimal_episode_id,
                "itemType": "EPISODE",
                "itemTitle": "第 1 集",
                "seriesTitle": "三体",
                "seasonNumber": 1,
                "episodeNumber": 1,
                "userName": "Admin",
                "playMethod": "DirectPlay",
            }),
        )?;
        let playback_json = serde_json::to_string(&playback_payload)?;

        // Even without Hexgate attached, delivery enrichment resolves decimal Emby itemId -> UUID
        // -> parent series_item_id -> tagged series Backdrop URL and re-renders `image` / `link`.
        let enriched = service
            .enrich_delivery_payload_if_needed("PLAYBACK_STARTED", &playback_json)
            .await;
        assert!(matches!(enriched, std::borrow::Cow::Owned(_)));
        let parsed: Value = serde_json::from_str(&enriched)?;
        let expected_image = format!(
            "https://lux.example.com/emby/Items/{series_id}/Images/Backdrop?tag=img-series-bg&maxWidth=960"
        );
        let expected_detail = format!("https://lux.example.com/item/{episode_id}");
        assert_eq!(parsed["imageUrl"], expected_image);
        assert_eq!(parsed["image"], expected_image);
        assert_eq!(parsed["detailUrl"], expected_detail);
        assert_eq!(parsed["link"], expected_detail);
        Ok(())
    }

    #[tokio::test]
    async fn secret_cache_reuses_arc_until_file_changes() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let database = crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let service = WebhookService::new(database, config_dir)?;

        service.set_secret("dest-1", Some("secret-v1")).await?;
        let first = service.read_secrets().await?;
        let second = service.read_secrets().await?;
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged secret file must reuse cached Arc without re-parsing disk"
        );
        assert_eq!(first.get("dest-1").map(String::as_str), Some("secret-v1"));

        service.set_secret("dest-1", Some("secret-v2")).await?;
        let third = service.read_secrets().await?;
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(third.get("dest-1").map(String::as_str), Some("secret-v2"));
        Ok(())
    }

    #[tokio::test]
    async fn resolve_inline_image_loads_local_series_artwork_and_enforces_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let media_root = temp_dir.path().join("media");
        let outside_dir = temp_dir.path().join("outside");
        std::fs::create_dir_all(&media_root)?;
        std::fs::create_dir_all(&outside_dir)?;

        let database = crate::storage::Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let library_service = crate::application::libraries::LibraryService::new(database.clone());
        let library = library_service
            .create_library("Shows", crate::library::LibraryKind::Series, false)
            .await?;
        library_service
            .add_root(
                library.id.clone(),
                media_root.to_str().ok_or("utf8 media root")?,
            )
            .await?;

        let series_id = uuid::Uuid::now_v7().to_string();
        let episode_id = uuid::Uuid::now_v7().to_string();
        let outside_movie_id = uuid::Uuid::now_v7().to_string();
        for (id, item_type, title, series_id_col) in [
            (&series_id, "SERIES", "三体", None),
            (&episode_id, "EPISODE", "第 1 集", Some(series_id.as_str())),
            (&outside_movie_id, "MOVIE", "越界测试", None),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, series_id,
                    identification_status
                 ) VALUES (?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(library.id.to_string())
            .bind(item_type)
            .bind(title)
            .bind(title)
            .bind(series_id_col)
            .execute(database.pool())
            .await?;
        }

        // Write a real local PNG for the series (oversized dimension so resize/JPEG path runs).
        let series_fanart_path = media_root.join("fanart.png");
        let large_img = image::RgbImage::from_fn(2_400, 1_350, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 96])
        });
        large_img.save_with_format(&series_fanart_path, ImageFormat::Png)?;

        // Write a real local JPEG outside the media root and metadata root.
        let outside_poster_path = outside_dir.join("secret.jpg");
        let small_img = image::RgbImage::from_pixel(64, 64, image::Rgb([10, 20, 30]));
        small_img.save_with_format(&outside_poster_path, ImageFormat::Jpeg)?;

        insert_test_image(
            &database,
            "img-series-local",
            &series_id,
            "FANART",
            0,
            series_fanart_path.to_str().ok_or("utf8 fanart")?,
            None,
        )
        .await?;
        insert_test_image(
            &database,
            "img-outside-local",
            &outside_movie_id,
            "POSTER",
            0,
            outside_poster_path.to_str().ok_or("utf8 outside")?,
            None,
        )
        .await?;

        let service = WebhookService::new(database, config_dir)?;
        let episode_event = json!({
            "id": "evt-1",
            "type": "MEDIA_ADDED",
            "data": {
                "itemId": episode_id,
                "itemType": "EPISODE",
                "seriesId": series_id,
                "title": "🎬 新剧入库 · 三体"
            }
        });

        // Telegram receives resized JPEG inlineImage resolved from parent series local artwork.
        let inline = service
            .resolve_inline_image_for_plugin(TELEGRAM_NOTIFIER_PROVIDER_ID, &episode_event)
            .await
            .ok_or("expected inline image for Telegram")?;
        assert_eq!(inline["mimeType"], "image/jpeg");
        assert_eq!(inline["filename"], "cover.jpg");
        let decoded_bytes = BASE64_STANDARD.decode(
            inline["dataBase64"]
                .as_str()
                .ok_or("dataBase64 must be string")?,
        )?;
        assert!(decoded_bytes.len() <= MAX_INLINE_IMAGE_ENCODED_BYTES);
        let dims = ImageReader::with_format(Cursor::new(&decoded_bytes), ImageFormat::Jpeg)
            .into_dimensions()?;
        assert!(dims.0 <= INLINE_IMAGE_RESIZE_EDGE && dims.1 <= INLINE_IMAGE_RESIZE_EDGE);

        // Non-Telegram providers never receive inline image bytes.
        assert!(
            service
                .resolve_inline_image_for_plugin("org.lux.notifier.bark", &episode_event)
                .await
                .is_none()
        );

        // Events that already carry a public imageUrl skip local disk loading.
        let public_event = json!({
            "id": "evt-2",
            "type": "MEDIA_ADDED",
            "data": {
                "itemId": episode_id,
                "itemType": "EPISODE",
                "seriesId": series_id,
                "imageUrl": "https://image.tmdb.org/t/p/w780/poster.jpg"
            }
        });
        assert!(
            service
                .resolve_inline_image_for_plugin(TELEGRAM_NOTIFIER_PROVIDER_ID, &public_event)
                .await
                .is_none()
        );

        // Local image outside library root and metadata root is strictly rejected.
        let outside_event = json!({
            "id": "evt-3",
            "type": "MEDIA_ADDED",
            "data": {
                "itemId": outside_movie_id,
                "itemType": "MOVIE"
            }
        });
        assert!(
            service
                .resolve_inline_image_for_plugin(TELEGRAM_NOTIFIER_PROVIDER_ID, &outside_event)
                .await
                .is_none()
        );

        Ok(())
    }
}
