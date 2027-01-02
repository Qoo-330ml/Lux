use super::*;

impl PluginService {
    pub async fn call(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        self.supervisor
            .call(&plugin_id, method, params)
            .await
            .map_err(PluginServiceError::Runtime)
    }

    /// Calls a plugin with a request-sized deadline instead of the background default.
    pub async fn call_with_timeout(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> Result<Value, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        self.supervisor
            .call_with_timeout(&plugin_id, method, params, timeout)
            .await
            .map_err(PluginServiceError::Runtime)
    }

    pub async fn emby_route_target(
        &self,
        method: &str,
        path: &str,
    ) -> Result<Option<PluginEmbyRouteTarget>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut target = None;
        for plugin in &catalog.plugins {
            for route in &plugin.manifest.emby_routes {
                if route.method != method || route.path != path {
                    continue;
                }
                let (installed, enabled) = self.plugin_state(&plugin.manifest.id).await?;
                if !installed || !enabled {
                    continue;
                }
                let candidate = PluginEmbyRouteTarget {
                    plugin_id: plugin.manifest.id.clone(),
                    rpc_method: route.rpc_method.clone(),
                    capabilities: plugin.manifest.capabilities.clone(),
                };
                if target.is_some() {
                    return Err(PluginServiceError::InvalidConfig);
                }
                target = Some(candidate);
            }
        }
        Ok(target)
    }

    pub async fn call_emby_route(
        &self,
        target: &PluginEmbyRouteTarget,
        request: PluginEmbyRouteRequest,
    ) -> Result<PluginEmbyRouteResponse, PluginServiceError> {
        let value = self
            .call_with_timeout(
                &target.plugin_id,
                &target.rpc_method,
                serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?,
                EMBY_ROUTE_REQUEST_TIMEOUT,
            )
            .await?;
        let response: PluginEmbyRouteResponse =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        if !(100..=599).contains(&response.status_code)
            || response.headers.len() > 16
            || response
                .headers
                .iter()
                .any(|(key, value)| key.len() > 128 || value.len() > 4096)
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        let body = BASE64
            .decode(&response.body_base64)
            .map_err(|_| PluginServiceError::InvalidResponse)?;
        if body.len() > 256 * 1024 {
            return Err(PluginServiceError::InvalidResponse);
        }
        Ok(response)
    }

    pub async fn call_notification(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<NotificationSendRpcResult, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_notification_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let value = self
            .supervisor
            .call_without_config_access(&plugin_id, NOTIFICATION_SEND_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        if !json_encoded_size_within(&value, 256 * 1024) {
            return Err(PluginServiceError::InvalidResponse);
        }
        serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)
    }

    pub async fn recent_logs(
        &self,
        plugin_id: &str,
        limit: usize,
    ) -> Result<(String, Vec<PluginLogEntry>), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        if catalog
            .get(&plugin_id)
            .is_some_and(DiscoveredPlugin::is_builtin)
        {
            let logs = self.builtin_logs.recent(&plugin_id, limit).await;
            return Ok((plugin_id, logs));
        }
        let logs = self.supervisor.recent_logs(&plugin_id, limit).await;
        Ok((plugin_id, logs))
    }

    pub async fn plugin_health(
        &self,
        plugin_id: &str,
    ) -> Result<PluginHealthReport, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        if let Some(plugin) = catalog.get(&plugin_id)
            && plugin.is_builtin()
        {
            return Ok(builtin::builtin_health_report(plugin, enabled));
        }
        if !installed || !enabled {
            let status = self.supervisor.status(&plugin_id).await;
            return Ok(PluginHealthReport {
                plugin_id,
                running: status.running,
                last_error: status.last_error,
                hello_supported: false,
                hello: None,
                health_supported: false,
                health: None,
            });
        }
        self.supervisor
            .inspect_health(&plugin_id)
            .await
            .map_err(PluginServiceError::Runtime)
    }

    pub async fn is_media_probe_plugin(&self, plugin_id: &str) -> bool {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        catalog.get(&plugin_id).is_some_and(is_media_probe_plugin)
    }

    /// Notifies a live v2 plugin supporting `plugin.config_changed`; falls back to restarting the
    /// plugin process for v1 plugins or plugins without hot config reload.
    pub async fn reload_or_restart(&self, plugin_id: &str) {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let revision = self.scraper_client_revision();
        if self
            .supervisor
            .notify_config_changed(&plugin_id, revision)
            .await
        {
            self.provider_cache.clear_provider(&plugin_id).await;
            return;
        }
        self.restart(&plugin_id).await;
    }

    /// Dispatches a Lux domain event asynchronously to all installed & enabled v2 plugins that
    /// declare `events.subscribe` and include `event_type` in `subscribedEvents`.
    ///
    /// Delivery never blocks the caller (playback / scan hot paths); transient errors retry with
    /// bounded exponential backoff and short timeouts.
    pub fn dispatch_event_async(
        &self,
        event_type: &'static str,
        event_id: String,
        occurred_at: i64,
        payload: Value,
    ) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            let _ = service
                .dispatch_event_now(event_type, &event_id, occurred_at, payload)
                .await;
        });
    }

    /// Awaits event delivery to all matching enabled v2 plugins. Returns the number of plugins
    /// that successfully acknowledged `event.dispatch`.
    pub async fn dispatch_event_now(
        &self,
        event_type: &str,
        event_id: &str,
        occurred_at: i64,
        payload: Value,
    ) -> usize {
        let catalog = self.catalog_snapshot().await;
        let subscribed_ids = catalog.event_subscriber_ids(event_type);
        if subscribed_ids.is_empty() {
            return 0;
        }
        let statuses = match self.cached_installation_statuses(subscribed_ids).await {
            Ok(statuses) => statuses,
            Err(_) => return 0,
        };
        let enabled_ids: Vec<String> = subscribed_ids
            .iter()
            .filter(|plugin_id| statuses.get(*plugin_id).copied() == Some(true))
            .cloned()
            .collect();
        if enabled_ids.is_empty() {
            return 0;
        }
        let sanitized_payload = host_api::sanitize_event_payload(payload);
        let request_params = match serde_json::to_value(EventDispatchRpcRequest {
            event_id: event_id.to_owned(),
            event_type: event_type.to_owned(),
            occurred_at,
            payload: sanitized_payload,
        }) {
            Ok(params) => Arc::new(params),
            Err(_) => return 0,
        };
        let event_type_shared: Arc<str> = Arc::from(event_type);
        let mut join_set = tokio::task::JoinSet::new();
        for plugin_id in enabled_ids {
            let supervisor = self.supervisor.clone();
            let semaphore = Arc::clone(&self.event_dispatch_semaphore);
            let request_params = Arc::clone(&request_params);
            let event_type = Arc::clone(&event_type_shared);
            join_set.spawn(async move {
                for attempt in 0..3u32 {
                    let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                        tracing::warn!(
                            plugin_id = %plugin_id,
                            event_type = %event_type,
                            attempt,
                            "dropping plugin event dispatch because concurrency queue is full"
                        );
                        return false;
                    };
                    let result = supervisor
                        .call_with_timeout(
                            &plugin_id,
                            EVENT_DISPATCH_METHOD,
                            (*request_params).clone(),
                            Duration::from_secs(5),
                        )
                        .await;
                    drop(permit);
                    match result {
                        Ok(_) => return true,
                        Err(error) => {
                            if attempt < 2 {
                                let backoff_ms = 200u64 << attempt;
                                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                            } else {
                                tracing::warn!(
                                    plugin_id = %plugin_id,
                                    event_type = %event_type,
                                    %error,
                                    "v2 plugin event.dispatch failed after retries"
                                );
                            }
                        }
                    }
                }
                false
            });
        }
        let mut delivered = 0usize;
        while let Some(joined) = join_set.join_next().await {
            if matches!(joined, Ok(true)) {
                delivered += 1;
            }
        }
        delivered
    }

    /// Starts one generic v2 plugin scheduled task (`PLUGIN_TASK:<slug>`) asynchronously via
    /// `task.run` and tracks active concurrency and progress reports.
    pub async fn start_plugin_task(
        &self,
        plugin_id: &str,
        task_type: &str,
        owner_type: &str,
        owner_id: &str,
        trigger: &str,
    ) -> Result<PluginTaskRunHandle, PluginTaskStartError> {
        if !is_plugin_custom_task_type(task_type) {
            return Err(PluginTaskStartError::Unsupported);
        }
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let Some(plugin) = catalog.get(&plugin_id) else {
            return Err(PluginTaskStartError::Unavailable);
        };
        if plugin.manifest.api_version < PLUGIN_API_VERSION_V2
            || !plugin
                .manifest
                .capabilities
                .iter()
                .any(|cap| cap == TASKS_RUN_CAPABILITY)
            || !plugin
                .manifest
                .scheduled_tasks
                .iter()
                .any(|task| task.task_type == task_type && task.owner_type == owner_type)
        {
            return Err(PluginTaskStartError::Unsupported);
        }
        let (installed, enabled) =
            self.plugin_state(&plugin_id)
                .await
                .map_err(|error| match error {
                    PluginServiceError::Storage(storage) => PluginTaskStartError::Storage(storage),
                    _ => PluginTaskStartError::Unavailable,
                })?;
        if !installed || !enabled {
            return Err(PluginTaskStartError::Unavailable);
        }
        let run_id = Uuid::now_v7().to_string();
        if !self
            .task_tracker
            .try_start(&plugin_id, task_type, owner_id, &run_id)
            .await
        {
            return Err(PluginTaskStartError::AlreadyActive);
        }
        let library_ids = if owner_type == "LIBRARY" {
            vec![owner_id.to_owned()]
        } else {
            Vec::new()
        };
        let params = serde_json::to_value(TaskRunRpcRequest {
            run_id: run_id.clone(),
            task_type: task_type.to_owned(),
            owner_type: owner_type.to_owned(),
            owner_id: owner_id.to_owned(),
            library_ids,
            trigger: trigger.to_owned(),
        })
        .unwrap_or_else(|_| json!({}));

        let supervisor = self.supervisor.clone();
        let tracker = self.task_tracker.clone();
        let bg_plugin_id = plugin_id.clone();
        let bg_task_type = task_type.to_owned();
        let bg_owner_id = owner_id.to_owned();
        let bg_run_id = run_id.clone();
        tokio::spawn(async move {
            let result = supervisor
                .call_with_timeout(
                    &bg_plugin_id,
                    TASK_RUN_METHOD,
                    params,
                    Duration::from_secs(300),
                )
                .await;
            tracker
                .finish(&bg_plugin_id, &bg_task_type, &bg_owner_id, &bg_run_id)
                .await;
            if let Err(error) = result {
                tracing::warn!(
                    plugin_id = %bg_plugin_id,
                    task_type = %bg_task_type,
                    run_id = %bg_run_id,
                    %error,
                    "v2 plugin task.run failed"
                );
            }
        });
        Ok(PluginTaskRunHandle {
            run_id,
            plugin_id,
            task_type: task_type.to_owned(),
            owner_id: owner_id.to_owned(),
        })
    }

    pub async fn cancel_plugin_task(
        &self,
        plugin_id: &str,
        run_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let params = serde_json::to_value(TaskCancelRpcRequest {
            run_id: run_id.to_owned(),
        })
        .map_err(|_| PluginServiceError::InvalidRequest("invalid task cancel params"))?;
        let value = self
            .call_with_timeout(
                plugin_id,
                TASK_CANCEL_METHOD,
                params,
                Duration::from_secs(5),
            )
            .await?;
        let result: TaskCancelRpcResult =
            serde_json::from_value(value).unwrap_or(TaskCancelRpcResult { cancelled: true });
        Ok(result.cancelled)
    }

    pub async fn plugin_task_progress(&self, run_id: &str) -> Option<PluginTaskProgressSnapshot> {
        self.task_tracker.snapshot(run_id).await
    }

    pub(super) async fn resolve_capability_candidate<F>(
        &self,
        catalog: &PluginCatalog,
        preferred_id: &str,
        predicate: F,
    ) -> Result<Option<(DiscoveredPlugin, bool, bool)>, PluginServiceError>
    where
        F: Fn(&DiscoveredPlugin) -> bool,
    {
        let candidates = catalog
            .plugins
            .iter()
            .filter(|plugin| predicate(plugin))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Ok(None);
        }
        let candidate_ids = candidates
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let statuses = self.cached_installation_statuses(&candidate_ids).await?;

        let select_from_tier =
            |want_installed: bool, want_enabled: bool| -> Option<DiscoveredPlugin> {
                let mut first_external: Option<&DiscoveredPlugin> = None;
                let mut preferred_builtin: Option<&DiscoveredPlugin> = None;
                let mut first_builtin: Option<&DiscoveredPlugin> = None;
                for plugin in &candidates {
                    let status = statuses.get(&plugin.manifest.id).copied();
                    let (installed, enabled) =
                        effective_plugin_installation_state(plugin.is_builtin(), status);
                    if installed == want_installed && enabled == want_enabled {
                        if !plugin.is_builtin() {
                            if plugin.manifest.id == preferred_id {
                                return Some((*plugin).clone());
                            }
                            if first_external.is_none() {
                                first_external = Some(*plugin);
                            }
                        } else if plugin.manifest.id == preferred_id {
                            preferred_builtin = Some(*plugin);
                        } else if first_builtin.is_none() {
                            first_builtin = Some(*plugin);
                        }
                    }
                }
                first_external
                    .or(preferred_builtin)
                    .or(first_builtin)
                    .cloned()
            };

        if let Some(plugin) = select_from_tier(true, true) {
            return Ok(Some((plugin, true, true)));
        }
        if let Some(plugin) = select_from_tier(true, false) {
            return Ok(Some((plugin, true, false)));
        }
        if let Some(plugin) = select_from_tier(false, false) {
            return Ok(Some((plugin, false, false)));
        }
        Ok(None)
    }

    pub(super) async fn resolve_danmaku_manual_match_candidate(
        &self,
        catalog: &PluginCatalog,
    ) -> Result<Option<(DiscoveredPlugin, bool, bool)>, PluginServiceError> {
        if let Some((plugin, installed, enabled)) = self
            .resolve_capability_candidate(catalog, DANMAKU_PLUGIN_ID, |plugin| {
                is_danmaku_plugin(plugin) && declares_danmaku_manual_match(&plugin.manifest)
            })
            .await?
            && installed
            && enabled
        {
            return Ok(Some((plugin, installed, enabled)));
        }
        self.resolve_capability_candidate(catalog, DANMAKU_PLUGIN_ID, is_danmaku_plugin)
            .await
    }

    pub async fn active_data_migration_config_values(
        &self,
    ) -> Result<Map<String, Value>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, _, _) = self
            .resolve_capability_candidate(
                &catalog,
                EMBY_MIGRATION_PLUGIN_ID,
                is_data_migration_plugin,
            )
            .await?
            .ok_or_else(|| {
                PluginServiceError::UnknownPlugin(EMBY_MIGRATION_PLUGIN_ID.to_owned())
            })?;
        self.plugin_config_values(&plugin.manifest.id).await
    }

    pub async fn call_migration(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, installed, enabled) = self
            .resolve_capability_candidate(
                &catalog,
                EMBY_MIGRATION_PLUGIN_ID,
                is_data_migration_plugin,
            )
            .await?
            .ok_or_else(|| {
                PluginServiceError::UnknownPlugin(EMBY_MIGRATION_PLUGIN_ID.to_owned())
            })?;
        let plugin_id = &plugin.manifest.id;
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id.clone()));
        }
        let value = self
            .supervisor
            .call_without_config_access(plugin_id, method, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        if !json_encoded_size_within(&value, 4 * 1024 * 1024) {
            return Err(PluginServiceError::InvalidResponse);
        }
        Ok(value)
    }

    /// Whether a notification provider declares a per-destination credential.
    ///
    /// A provider that declares the `secret` config field receives the target credential from the
    /// administrator; the host stores it as the destination secret instead of inventing a value.
    pub async fn notification_provider_declares_secret(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_notification_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        Ok(plugin.manifest.secret_config_field().is_some())
    }

    /// The per-destination config fields a notification provider declares.
    ///
    /// A notification plugin's `configFields` describe one destination instead of the plugin
    /// installation. The `secret` field is excluded: the host stores that credential as the target
    /// secret and never forwards it through the non-secret provider config.
    pub async fn notification_provider_config_fields(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<PluginConfigField>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_notification_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        Ok(plugin
            .manifest
            .config_fields
            .iter()
            .filter(|field| field.key != SECRET_CONFIG_FIELD_KEY)
            .cloned()
            .collect())
    }

    pub async fn validate_notification_provider(
        &self,
        plugin_id: &str,
    ) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_notification_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod event_dispatch_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn dispatch_event_releases_semaphore_permit_during_retry_sleep()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.example.v2-event-retry";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        let binaries_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&binaries_dir).await?;
        let attempt_log = root.path().join("attempts.log");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.hello"'*)
      printf '{"id":"%s","result":{"protocolVersion":2,"supportsBidirectionalRpc":false,"supportsConfigReload":false}}\n' "$id"
      ;;
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
    *'"event.dispatch"'*)
      printf 'attempt\n' >> "__ATTEMPT_LOG__"
      count=$(wc -l < "__ATTEMPT_LOG__" | tr -d ' ')
      if [ "$count" -eq 1 ]; then
        printf '{"id":"%s","error":{"code":"PLUGIN_INTERNAL_ERROR","message":"transient"}}\n' "$id"
      else
        printf '{"id":"%s","result":{"ok":true}}\n' "$id"
      fi
      ;;
    *)
      printf '{"id":"%s","result":{}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__ATTEMPT_LOG__",
            attempt_log.to_str().ok_or("utf8 attempt log path")?,
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Event Retry Test",
                "version": "1.0.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "general",
                "category": "AUTOMATION",
                "capabilities": ["events.subscribe"],
                "subscribedEvents": ["PLAYBACK_STOPPED"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PLUGIN_ID).await?;
        let initial_permits = service.event_dispatch_semaphore.available_permits();

        let dispatch_service = service.clone();
        let dispatch_task = tokio::spawn(async move {
            dispatch_service
                .dispatch_event_now("PLAYBACK_STOPPED", "evt-1", 100, json!({"ok": true}))
                .await
        });

        // Wait until attempt 1 has failed and entered the 200ms retry sleep.
        let started = Instant::now();
        loop {
            let attempts = tokio::fs::read_to_string(&attempt_log)
                .await
                .map(|contents| contents.lines().count())
                .unwrap_or(0);
            if attempts >= 1 {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "timed out waiting for first event.dispatch attempt"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            service.event_dispatch_semaphore.available_permits(),
            initial_permits,
            "semaphore permit must be released during retry backoff sleep"
        );

        let delivered = dispatch_task.await?;
        assert_eq!(delivered, 1);
        assert_eq!(
            service.event_dispatch_semaphore.available_permits(),
            initial_permits
        );

        service.stop_all().await;
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_event_now_fans_out_concurrently_across_subscribers()
    -> Result<(), Box<dyn std::error::Error>> {
        const SLOW_ID: &str = "org.example.v2-event-slow";
        const FAST_ID: &str = "org.example.v2-event-fast";
        let root = tempfile::tempdir()?;
        let config_dir = root.path().join("config");
        let fast_done = root.path().join("fast.done");

        for (plugin_id, sleep_cmd) in [
            (SLOW_ID, "sleep 0.35"),
            (
                FAST_ID,
                &format!(
                    "printf 'done\\n' > '{}'",
                    fast_done.to_str().ok_or("utf8 fast_done path")?
                ),
            ),
        ] {
            let plugin_dir = config_dir.join(format!("plugins/{plugin_id}"));
            let binaries_dir = plugin_dir.join("binaries");
            tokio::fs::create_dir_all(&binaries_dir).await?;
            let entrypoint = binaries_dir.join("plugin");
            let script = format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.hello"'*)
      printf '{{"id":"%s","result":{{"protocolVersion":2,"supportsBidirectionalRpc":false,"supportsConfigReload":false}}}}\n' "$id"
      ;;
    *'"plugin.shutdown"'*)
      printf '{{"id":"%s","result":{{}}}}\n' "$id"
      exit 0
      ;;
    *'"event.dispatch"'*)
      {sleep_cmd}
      printf '{{"id":"%s","result":{{"ok":true}}}}\n' "$id"
      ;;
    *)
      printf '{{"id":"%s","result":{{}}}}\n' "$id"
      ;;
  esac
done
"#
            );
            tokio::fs::write(&entrypoint, script).await?;
            std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
            tokio::fs::write(
                plugin_dir.join("manifest.json"),
                serde_json::to_vec_pretty(&json!({
                    "formatVersion": 1,
                    "id": plugin_id,
                    "name": plugin_id,
                    "version": "1.0.0",
                    "apiVersion": 2,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "general",
                    "category": "AUTOMATION",
                    "capabilities": ["events.subscribe"],
                    "subscribedEvents": ["PLAYBACK_STOPPED"],
                    "permissions": {"network": [], "filesystem": []},
                    "files": []
                }))?,
            )
            .await?;
        }

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(SLOW_ID).await?;
        service.install(FAST_ID).await?;

        // Warm up both processes so process-spawn latency isn't part of the dispatch check.
        let _ = service.call(SLOW_ID, "plugin.health", json!({})).await;
        let _ = service.call(FAST_ID, "plugin.health", json!({})).await;

        let started = Instant::now();
        let dispatch_service = service.clone();
        let dispatch_task = tokio::spawn(async move {
            dispatch_service
                .dispatch_event_now("PLAYBACK_STOPPED", "evt-fanout", 100, json!({"ok": true}))
                .await
        });

        // Fast subscriber must complete well before the 350ms slow subscriber finishes.
        let wait_start = Instant::now();
        while !fast_done.exists() {
            assert!(
                wait_start.elapsed() < Duration::from_secs(3),
                "fast subscriber should complete without waiting behind slow subscriber"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let fast_elapsed = started.elapsed();
        let delivered = dispatch_task.await?;
        assert_eq!(delivered, 2);
        assert!(
            fast_elapsed < Duration::from_millis(300),
            "expected fast subscriber to finish concurrently before slow subscriber (fast_elapsed={fast_elapsed:?})"
        );

        service.stop_all().await;
        database.close().await;
        Ok(())
    }
}
