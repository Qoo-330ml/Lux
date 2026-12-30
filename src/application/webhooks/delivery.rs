use super::*;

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

    pub(super) async fn process_delivery(
        &self,
        delivery: StoredNotificationDelivery,
        secrets: Arc<BTreeMap<String, String>>,
    ) -> Result<(), WebhookError> {
        let secret = secrets.get(&delivery.destination_id).cloned();
        let effective_payload = self
            .enrich_delivery_payload_if_needed(&delivery.event_type, &delivery.payload_json)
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
            self.send_plugin(&delivery, &effective_payload, secret.as_ref())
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
    /// worker via embedded Hexgate's TMDB client (filling missing/non-public cover artwork,
    /// year, rating, overview, and detail URL) without blocking user HTTP requests or mutating
    /// Emby-format payloads.
    pub(super) async fn enrich_delivery_payload_if_needed<'a>(
        &self,
        event_type: &str,
        payload_json: &'a str,
    ) -> std::borrow::Cow<'a, str> {
        let Some(hexgate) = self.hexgate.read().ok().and_then(|guard| guard.clone()) else {
            return std::borrow::Cow::Borrowed(payload_json);
        };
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

        let before_image = payload.get("imageUrl").cloned();
        let before_detail = payload.get("detailUrl").cloned();
        let before_year = payload.get("productionYear").cloned();
        let before_rating = payload.get("rating").cloned();
        let before_overview = payload.get("overview").cloned();

        // Transiently hydrate local provider IDs from the database so TMDB lookup resolves by
        // exact ID when available, then strip them before re-rendering/serializing so outbound
        // Lux webhook payloads keep their existing allow-list contract.
        let mut resolved_series_id = payload
            .get("seriesId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Some(item_id) = payload
            .get("itemId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && let Ok(Some((meta, _))) = self
                .database
                .find_media_item_metadata_with_active_state(item_id)
                .await
        {
            if let Some(provider_ids) = meta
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
        }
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
        payload.remove("providerIds");
        payload.remove("seriesProviderIds");

        let detail_missing = payload
            .get("detailUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty);
        if detail_missing
            && let Some(public_base_url) =
                crate::application::settings::read_public_base_url(&self.database, None)
                    .await
                    .map(|url| url.trim().trim_end_matches('/').to_owned())
                    .filter(|url| !url.is_empty())
        {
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

    #[cfg(test)]
    pub(super) fn cached_pinned_client_count(&self) -> usize {
        self.http_clients.pinned_len()
    }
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
}
