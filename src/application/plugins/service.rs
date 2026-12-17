use super::*;

impl PluginService {
    pub fn new(database: Database, config_dir: PathBuf) -> Self {
        Self::new_with_proxy(database, config_dir, None)
    }

    pub fn new_with_proxy(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
    ) -> Self {
        let service = Self::build_with_proxy(database, config_dir, proxy_url);
        service.start_login_background_refresh_worker();
        service
    }

    #[cfg(test)]
    pub(crate) fn new_without_login_background_worker_for_test(
        database: Database,
        config_dir: PathBuf,
    ) -> Self {
        // Query-count fixtures isolate the requested operation from the
        // periodic worker's unrelated initial login-background SELECT.
        Self::build_with_proxy(database, config_dir, None)
    }

    /// Overrides the deadline used for danmaku plugin RPCs.
    ///
    /// Production keeps the supervisor default (the same deadline `danmaku.match` always used).
    /// A shorter deadline lets tests cover the timeout path without sleeping for 30 s.
    pub fn with_danmaku_call_timeout(mut self, timeout: Duration) -> Self {
        self.danmaku_call_timeout = timeout;
        self
    }

    pub(super) fn build_with_proxy(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
    ) -> Self {
        let catalog = Arc::new(RwLock::new(PluginCatalog::discover(
            &config_dir.join("plugins"),
        )));
        let task_tracker = Arc::new(host_api::PluginTaskTracker::default());
        let host_api_handler = Arc::new(host_api::PluginHostApiHandler::new(
            database.clone(),
            catalog.clone(),
            task_tracker.clone(),
        ));
        let proxy_bypass = crate::application::settings::read_plugin_proxy_bypass(&config_dir);
        let supervisor = PluginSupervisor::new_with_shared_catalog(catalog.clone())
            .with_config_dir(config_dir.clone())
            .with_network_proxy_url(proxy_url.clone())
            .with_proxy_bypass(proxy_bypass)
            .with_host_rpc_handler(host_api_handler);
        let danmaku_call_timeout = Duration::from_secs(60).max(supervisor.call_timeout());
        let store = PluginStore::new(config_dir.clone(), proxy_url).ok();
        Self {
            database,
            config_dir: config_dir.clone(),
            catalog,
            catalog_refresh_lock: Arc::new(Mutex::new(())),
            scraper_client_revision: Arc::new(AtomicU64::new(0)),
            dynamic_plugin_config_update_lock: Arc::new(Mutex::new(())),
            supervisor,
            store,
            provider_cache: ProviderResponseCache::new(Some(
                config_dir.join("metadata/provider-responses.json"),
            )),
            login_background_refresh_notify: Arc::new(Notify::new()),
            login_background_refresh_worker_started: Arc::new(AtomicBool::new(false)),
            login_background_refresh_worker: Arc::new(std::sync::Mutex::new(None)),
            login_background_refresh_failures: Arc::new(Mutex::new(HashMap::new())),
            login_background_asset_upload_lock: Arc::new(Mutex::new(())),
            danmaku_call_timeout,
            task_tracker,
            event_dispatch_semaphore: Arc::new(Semaphore::new(8)),
        }
    }

    pub(crate) fn provider_cache(&self) -> ProviderResponseCache {
        self.provider_cache.clone()
    }

    pub(crate) fn scraper_client_revision(&self) -> u64 {
        self.scraper_client_revision.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate_scraper_client_cache(&self) {
        self.scraper_client_revision.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn start_login_background_refresh_worker(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self
            .login_background_refresh_worker_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }

        let service = self.clone();
        let worker = crate::application::background_loop::BackgroundLoop::spawn(
            "login_background_refresh",
            move |mut shutdown| {
                let service = service.clone();
                async move {
                    // The observable interval used to tick immediately, which is what keeps the
                    // cached artwork of the selected plugin fresh after a restart.
                    service.refresh_selected_login_background(false).await;
                    loop {
                        if *shutdown.borrow() {
                            return;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(LOGIN_BACKGROUND_REFRESH_INTERVAL) => {}
                            _ = service.login_background_refresh_notify.notified() => {
                                service.refresh_selected_login_background(true).await;
                                continue;
                            }
                            changed = shutdown.changed() => {
                                if changed.is_err() || *shutdown.borrow() {
                                    return;
                                }
                                continue;
                            }
                        }
                        service.refresh_selected_login_background(false).await;
                    }
                }
            },
        );
        if let Ok(mut slot) = self.login_background_refresh_worker.lock() {
            *slot = Some(worker);
        }
    }

    /// Stops the login-background refresh loop and gracefully shuts down all running plugin
    /// processes so shutdown / online restart never leaves orphan child processes mid-request.
    pub(crate) async fn shutdown(&self) {
        let worker = self
            .login_background_refresh_worker
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
        self.supervisor.stop_all().await;
    }

    pub(crate) fn request_login_background_refresh(&self) {
        self.login_background_refresh_notify.notify_one();
    }

    pub async fn validate_login_background_provider(
        &self,
        plugin_id: &str,
    ) -> Result<(), PluginServiceError> {
        self.login_background_plugin(plugin_id)
            .await
            .map(|_| ())
            .map_err(|_| PluginServiceError::Unavailable(plugin_id.to_owned()))
    }

    pub async fn cached_login_background_result(
        &self,
        plugin_id: &str,
    ) -> Result<Option<LoginBackgroundRpcResult>, PluginServiceError> {
        let selected_source = self
            .database
            .login_background_source()
            .await?
            .unwrap_or_default();
        if login_background_plugin_id(&selected_source) != Some(plugin_id) {
            return Ok(None);
        }
        let plugin = match self.login_background_plugin(plugin_id).await {
            Ok(plugin) => plugin,
            Err(_) => return Ok(None),
        };
        let Some((payload_json, refreshed_at)) = self
            .database
            .login_background_plugin_cache(plugin_id)
            .await?
        else {
            return Ok(None);
        };
        let now = current_epoch_seconds();
        if refreshed_at > now || now.saturating_sub(refreshed_at) > LOGIN_BACKGROUND_CACHE_MAX_AGE {
            return Ok(None);
        }
        let value = match serde_json::from_str(&payload_json) {
            Ok(value) => value,
            Err(_) => return Ok(None),
        };
        let result = match LoginBackgroundRpcResult::validate(value, &plugin.manifest) {
            Ok(result) if !result.items.is_empty() => result,
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    async fn clear_login_background_cache(&self, plugin_id: &str) {
        let _ = self
            .database
            .delete_login_background_plugin_cache(plugin_id)
            .await;
        self.login_background_refresh_failures
            .lock()
            .await
            .remove(plugin_id);
    }

    pub async fn selected_custom_login_background_asset_id(
        &self,
    ) -> Result<Option<String>, PluginServiceError> {
        let plugin_id = crate::application::plugin_protocol::UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID;
        let source = format!("PLUGIN:{plugin_id}");
        if self.database.login_background_source().await?.as_deref() != Some(source.as_str()) {
            return Ok(None);
        }
        let Some(result) = self.cached_login_background_result(plugin_id).await? else {
            return Ok(None);
        };
        if result.content_kind
            != crate::application::plugin_protocol::LoginBackgroundContentKind::HeroImage
            || result.items.len() != 1
            || result.items[0].image_url
                != crate::application::plugin_protocol::LOGIN_BACKGROUND_CUSTOM_IMAGE_PATH
        {
            return Ok(None);
        }
        let values = self.plugin_config_values(plugin_id).await?;
        if values.get("source").and_then(Value::as_str) != Some("CUSTOM_IMAGE")
            || values
                .get("customImageRightsConfirmed")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Ok(None);
        }
        Ok(values
            .get("customImage")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    pub async fn load_custom_login_background_asset(
        &self,
        asset_id: &str,
    ) -> Result<
        Option<crate::application::login_background_assets::LoadedLoginBackgroundAsset>,
        PluginServiceError,
    > {
        LoginBackgroundAssetStore::new(self.config_dir.clone())
            .load(asset_id)
            .await
            .map_err(login_background_asset_plugin_error)
    }

    pub async fn selected_custom_login_background_asset(
        &self,
    ) -> Result<
        Option<crate::application::login_background_assets::LoadedLoginBackgroundAsset>,
        PluginServiceError,
    > {
        let Some(asset_id) = self.selected_custom_login_background_asset_id().await? else {
            return Ok(None);
        };
        self.load_custom_login_background_asset(&asset_id).await
    }

    pub async fn login_background_source_status(&self, source: &str) -> String {
        let Some(plugin_id) = login_background_plugin_id(source) else {
            return "READY".to_owned();
        };
        if let Err(code) = self.login_background_plugin(plugin_id).await {
            return code.to_owned();
        }
        let has_valid_cache = self
            .cached_login_background_result(plugin_id)
            .await
            .is_ok_and(|result| result.is_some());
        let failures = self.login_background_refresh_failures.lock().await;
        if let Some(failure) = failures.get(plugin_id) {
            return if has_valid_cache {
                "REFRESH_FAILED_USING_CACHE".to_owned()
            } else {
                failure.code.to_owned()
            };
        }
        if has_valid_cache {
            "READY".to_owned()
        } else {
            "REFRESHING".to_owned()
        }
    }

    pub(super) async fn login_background_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<DiscoveredPlugin, &'static str> {
        let catalog = self.catalog_snapshot().await;
        let Some(plugin) = catalog.get(plugin_id) else {
            return Err("PLUGIN_UNAVAILABLE");
        };
        if !is_login_background_plugin(plugin) {
            return Err("PLUGIN_UNAVAILABLE");
        }
        let (installed, enabled) = self
            .plugin_state(plugin_id)
            .await
            .map_err(|_| "PLUGIN_UNAVAILABLE")?;
        if !installed {
            return Err("PLUGIN_NOT_INSTALLED");
        }
        if !enabled {
            return Err("PLUGIN_DISABLED");
        }
        let view = self
            .dynamic_view(plugin, installed, enabled)
            .await
            .map_err(|_| "PLUGIN_UNAVAILABLE")?;
        if !view.available {
            return Err("PLUGIN_UNAVAILABLE");
        }
        Ok(plugin.clone())
    }

    pub(super) async fn refresh_selected_login_background(&self, force: bool) {
        let source = match self.database.login_background_source().await {
            Ok(Some(source)) => source,
            Ok(None) | Err(_) => return,
        };
        let Some(plugin_id) = login_background_plugin_id(&source) else {
            return;
        };
        let now = current_epoch_seconds();
        if !force {
            let failures = self.login_background_refresh_failures.lock().await;
            if failures
                .get(plugin_id)
                .is_some_and(|failure| failure.retry_at > now)
            {
                return;
            }
            drop(failures);
            if let Ok(Some((_, refreshed_at))) =
                self.database.login_background_plugin_cache(plugin_id).await
                && refreshed_at <= now
                && now.saturating_sub(refreshed_at) < LOGIN_BACKGROUND_REFRESH_AFTER
            {
                return;
            }
        }

        let failure_code = self
            .refresh_login_background_plugin(plugin_id, now)
            .await
            .err();
        let mut failures = self.login_background_refresh_failures.lock().await;
        if let Some(code) = failure_code {
            let failure =
                failures
                    .entry(plugin_id.to_owned())
                    .or_insert(LoginBackgroundRefreshFailure {
                        attempts: 0,
                        retry_at: now,
                        code,
                    });
            failure.attempts = failure.attempts.saturating_add(1).min(16);
            failure.code = code;
            let multiplier = 1_i64 << failure.attempts.saturating_sub(1).min(9);
            let delay = LOGIN_BACKGROUND_RETRY_BASE
                .saturating_mul(multiplier)
                .min(LOGIN_BACKGROUND_RETRY_MAX);
            failure.retry_at = now.saturating_add(delay);
            tracing::warn!(
                plugin_id,
                error_code = code,
                "login background plugin refresh failed"
            );
        } else {
            failures.remove(plugin_id);
        }
    }

    pub(super) async fn refresh_login_background_plugin(
        &self,
        plugin_id: &str,
        refreshed_at: i64,
    ) -> Result<(), &'static str> {
        let plugin = self.login_background_plugin(plugin_id).await?;
        let value = self
            .supervisor
            .call_isolated(plugin_id, LOGIN_BACKGROUND_GET_METHOD, json!({}))
            .await
            .map_err(|_| "PLUGIN_EXECUTION_FAILED")?;
        let result = LoginBackgroundRpcResult::validate(value, &plugin.manifest)
            .map_err(|_| "INVALID_PLUGIN_RESPONSE")?;
        if result.items.is_empty() {
            return Err("EMPTY_PLUGIN_RESPONSE");
        }
        let payload_json = serde_json::to_string(&result).map_err(|_| "INVALID_PLUGIN_RESPONSE")?;
        self.database
            .upsert_login_background_plugin_cache(plugin_id, &payload_json, refreshed_at)
            .await
            .map_err(|_| "CACHE_WRITE_FAILED")
    }

    pub async fn list(&self, offset: i64, limit: i64) -> Result<PluginPage, PluginServiceError> {
        self.list_filtered(offset, limit, false).await
    }

    pub async fn list_installed(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<PluginPage, PluginServiceError> {
        self.list_filtered(offset, limit, true).await
    }

    pub async fn list_notification_plugins(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<PluginPage, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let notification_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_notification_plugin(plugin))
            .collect::<Vec<_>>();
        let plugin_ids = notification_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&plugin_ids)
            .await?;
        let mut library_options = None;
        let mut views = Vec::new();
        for plugin in notification_plugins {
            let status = installation_statuses.get(&plugin.manifest.id).copied();
            let installed = status.is_some();
            let enabled = status == Some(true);
            views.push(
                self.dynamic_view_with_library_options(
                    plugin,
                    installed,
                    enabled,
                    &mut library_options,
                )
                .await?,
            );
        }
        views.sort_by(|left, right| left.id.cmp(&right.id));
        let total = i64::try_from(views.len()).unwrap_or(i64::MAX);
        let start = offset.max(0).min(total) as usize;
        let end = offset.max(0).saturating_add(limit.max(0)).min(total) as usize;
        Ok(PluginPage {
            plugins: views[start..end].to_vec(),
            total,
            offset,
            limit,
        })
    }

    pub(super) async fn list_filtered(
        &self,
        offset: i64,
        limit: i64,
        installed_only: bool,
    ) -> Result<PluginPage, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let store_index = self.store_index().await;
        let mut views = Vec::with_capacity(catalog.plugins.len() + store_index.plugins.len() + 1);
        let mut status_ids = Vec::with_capacity(catalog.plugins.len() + store_index.plugins.len());
        let mut status_id_set = HashSet::new();
        for entry in &store_index.plugins {
            if status_id_set.insert(entry.id.clone()) {
                status_ids.push(entry.id.clone());
            }
        }
        for plugin in &catalog.plugins {
            if status_id_set.insert(plugin.manifest.id.clone()) {
                status_ids.push(plugin.manifest.id.clone());
            }
        }
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&status_ids)
            .await?;
        let mut library_options = None;
        let mut listed_ids = HashSet::new();
        for entry in &store_index.plugins {
            let local_plugin = catalog.get(&entry.id);
            let status = installation_statuses.get(&entry.id).copied();
            let installed = local_plugin.is_some() && status.is_some();
            let enabled = installed && status == Some(true);
            if installed_only && !installed {
                continue;
            }
            if let Some(plugin) = local_plugin {
                let mut view = self
                    .dynamic_view_with_library_options(
                        plugin,
                        installed,
                        enabled,
                        &mut library_options,
                    )
                    .await?;
                view.latest_version = Some(entry.version.clone());
                view.update_available =
                    installed && is_newer_version(&entry.version, &plugin.manifest.version);
                views.push(view);
            } else {
                views.push(remote_plugin_view(entry, installed, enabled));
            }
            listed_ids.insert(entry.id.clone());
        }
        for plugin in &catalog.plugins {
            if listed_ids.contains(&plugin.manifest.id) {
                continue;
            }
            let status = installation_statuses.get(&plugin.manifest.id).copied();
            let installed = status.is_some();
            let enabled = status == Some(true);
            if !installed_only || installed {
                views.push(
                    self.dynamic_view_with_library_options(
                        plugin,
                        installed,
                        enabled,
                        &mut library_options,
                    )
                    .await?,
                );
            }
        }
        let total = i64::try_from(views.len()).unwrap_or(i64::MAX);
        let start = offset.max(0).min(total) as usize;
        let end = (offset.max(0).saturating_add(limit.max(0))).min(total) as usize;
        Ok(PluginPage {
            plugins: views[start..end].to_vec(),
            total,
            offset,
            limit,
        })
    }

    pub async fn install(&self, plugin_id: &str) -> Result<PluginInstall, PluginServiceError> {
        let requested_id = plugin_id.trim().to_owned();
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(&requested_id, &catalog);
        let plugin_id = if catalog.get(&plugin_id).is_none() {
            self.store_index()
                .await
                .plugins
                .iter()
                .find(|entry| {
                    entry.id == plugin_id
                        || entry
                            .aliases
                            .iter()
                            .any(|alias| alias.eq_ignore_ascii_case(&plugin_id))
                })
                .map(|entry| entry.id.clone())
                .unwrap_or(plugin_id)
        } else {
            plugin_id
        };
        let was_installed = self.database.has_plugin_installation(&plugin_id).await?;
        if catalog.get(&plugin_id).is_none() {
            let entry = self
                .store_index()
                .await
                .plugins
                .into_iter()
                .find(|entry| entry.id == plugin_id)
                .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
            self.install_remote_package(&entry, false).await?;
        }
        let current_catalog = self.catalog_snapshot().await;
        let requires_host_api_approval = current_catalog
            .get(&plugin_id)
            .is_some_and(|plugin| !plugin.manifest.permissions.host_api.is_empty());
        let initial_enabled = if requires_host_api_approval {
            self.database
                .install_plugin_with_enabled(&plugin_id, false)
                .await?;
            false
        } else {
            self.database.install_plugin(&plugin_id).await?;
            true
        };
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(&plugin_id).await;
        if initial_enabled
            && current_catalog
                .get(&plugin_id)
                .is_some_and(is_login_background_plugin)
        {
            self.request_login_background_refresh();
        }
        if current_catalog
            .get(&plugin_id)
            .is_some_and(is_media_probe_plugin)
        {
            self.sync_media_info_scheduled_task().await?;
        } else if current_catalog
            .get(&plugin_id)
            .is_some_and(is_chapter_detector_plugin)
        {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let plugin = self.view_for_id(&plugin_id, true, initial_enabled).await?;
        Ok(PluginInstall {
            plugin,
            was_installed,
        })
    }

    pub async fn uninstall(&self, plugin_id: &str) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !self.database.has_plugin_installation(&plugin_id).await? {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }

        remove_plugin_config(&self.config_dir, &plugin_id)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(&plugin_id).await;
        let _catalog_refresh_guard = self.catalog_refresh_lock.lock().await;
        self.supervisor.stop(&plugin_id).await;
        self.supervisor.clear_logs(&plugin_id).await;
        // The process may have answered one last request while it was stopping; drop those
        // responses too, now that no process can still be running with the removed config.
        self.provider_cache.clear_provider(&plugin_id).await;
        remove_plugin_files(plugin)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        self.database.delete_all_plugin_kv(&plugin_id).await?;
        if is_login_background_plugin(plugin) {
            self.clear_login_background_cache(&plugin_id).await;
        }
        self.database.uninstall_plugin(&plugin_id).await?;
        self.invalidate_scraper_client_cache();
        if is_media_probe_plugin(plugin) {
            self.sync_media_info_scheduled_task().await?;
        } else if is_chapter_detector_plugin(plugin) {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let catalog = discover_plugin_catalog(self.config_dir.join("plugins"), None).await?;
        *self.catalog.write().await = catalog;
        self.invalidate_scraper_client_cache();
        Ok(())
    }

    pub async fn prune_media_info_library_ids(&self) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut target_ids = catalog
            .plugins
            .iter()
            .filter(|plugin| is_media_probe_plugin(plugin))
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        if !target_ids.iter().any(|id| id == MEDIA_INFO_PLUGIN_ID) {
            target_ids.push(MEDIA_INFO_PLUGIN_ID.to_owned());
        }
        let valid_library_ids = self
            .database
            .list_libraries()
            .await?
            .into_iter()
            .filter(|library| library.is_enabled)
            .map(|library| library.id)
            .collect::<HashSet<_>>();
        let mut changed = false;
        for plugin_id in target_ids {
            let mut values = self.read_plugin_config(&plugin_id).await?;
            let Some(library_ids) = values.get_mut("libraryIds").and_then(Value::as_array_mut)
            else {
                continue;
            };
            let before = library_ids.len();
            library_ids.retain(|value| {
                value
                    .as_str()
                    .is_some_and(|library_id| valid_library_ids.contains(library_id))
            });
            if library_ids.len() != before {
                self.write_plugin_config(&plugin_id, &values).await?;
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        self.sync_media_info_scheduled_task().await
    }

    pub async fn prune_danmaku_library_ids(&self) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut target_ids = catalog
            .plugins
            .iter()
            .filter(|plugin| is_danmaku_plugin(plugin))
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        if !target_ids.iter().any(|id| id == DANMAKU_PLUGIN_ID) {
            target_ids.push(DANMAKU_PLUGIN_ID.to_owned());
        }
        let valid_library_ids = self
            .database
            .list_libraries()
            .await?
            .into_iter()
            .filter(|library| library.is_enabled)
            .map(|library| library.id)
            .collect::<HashSet<_>>();
        let mut changed = false;
        for plugin_id in target_ids {
            let mut values = self.read_plugin_config(&plugin_id).await?;
            let Some(library_ids) = values.get_mut("libraryIds").and_then(Value::as_array_mut)
            else {
                continue;
            };
            let before = library_ids.len();
            library_ids.retain(|value| {
                value
                    .as_str()
                    .is_some_and(|library_id| valid_library_ids.contains(library_id))
            });
            if library_ids.len() != before {
                self.write_plugin_config(&plugin_id, &values).await?;
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        self.sync_manifest_scheduled_tasks().await
    }

    pub async fn update(&self, plugin_id: &str) -> Result<PluginView, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        if !self.database.has_plugin_installation(&plugin_id).await? {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let entry = self
            .store_index()
            .await
            .plugins
            .into_iter()
            .find(|entry| entry.id == plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_newer_version(&entry.version, &plugin.manifest.version) {
            return Err(PluginServiceError::NoUpdate);
        }
        self.install_remote_package(&entry, true).await?;
        let current_catalog = self.catalog_snapshot().await;
        if let Some(updated_plugin) = current_catalog.get(&plugin_id)
            && !updated_plugin.manifest.permissions.host_api.is_empty()
        {
            let granted = self.database.plugin_granted_host_api(&plugin_id).await?;
            let missing = updated_plugin
                .manifest
                .permissions
                .host_api
                .iter()
                .any(|permission| !granted.iter().any(|entry| entry == permission));
            if missing {
                self.database.set_plugin_enabled(&plugin_id, false).await?;
                self.supervisor.stop(&plugin_id).await;
            }
        }
        if current_catalog
            .get(&plugin_id)
            .is_some_and(is_media_probe_plugin)
        {
            self.sync_media_info_scheduled_task().await?;
        } else if current_catalog
            .get(&plugin_id)
            .is_some_and(is_chapter_detector_plugin)
        {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let enabled = self
            .database
            .plugin_installation_status(&plugin_id)
            .await?
            .unwrap_or(false);
        self.view_for_id(&plugin_id, true, enabled).await
    }

    pub async fn set_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<PluginView, PluginServiceError> {
        self.set_enabled_with_approval(plugin_id, enabled, None)
            .await
    }

    /// Enables or disables an installed plugin, enforcing explicit admin confirmation whenever
    /// the plugin declares `permissions.hostApi` not yet granted.
    pub async fn set_enabled_with_approval(
        &self,
        plugin_id: &str,
        enabled: bool,
        approved_host_api: Option<&[String]>,
    ) -> Result<PluginView, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        if !self.database.has_plugin_installation(&plugin_id).await? {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let declared_host_api = catalog
            .get(&plugin_id)
            .map(|plugin| plugin.manifest.permissions.host_api.clone())
            .unwrap_or_default();
        let grants_to_persist = if enabled && !declared_host_api.is_empty() {
            let existing = self.database.plugin_granted_host_api(&plugin_id).await?;
            let already_approved = declared_host_api
                .iter()
                .all(|permission| existing.iter().any(|entry| entry == permission));
            match approved_host_api {
                Some(approved) => {
                    let approved_all = declared_host_api
                        .iter()
                        .all(|permission| approved.iter().any(|entry| entry == permission));
                    if !approved_all {
                        return Err(PluginServiceError::PermissionApprovalRequired(
                            declared_host_api,
                        ));
                    }
                    Some(declared_host_api)
                }
                None if already_approved => None,
                None => {
                    return Err(PluginServiceError::PermissionApprovalRequired(
                        declared_host_api,
                    ));
                }
            }
        } else {
            None
        };
        self.database
            .set_plugin_enabled_with_grants(&plugin_id, enabled, grants_to_persist.as_deref())
            .await?;
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(&plugin_id).await;
        if !enabled {
            self.supervisor.stop(&plugin_id).await;
            self.provider_cache.clear_provider(&plugin_id).await;
            if catalog
                .get(&plugin_id)
                .is_some_and(is_login_background_plugin)
            {
                self.clear_login_background_cache(&plugin_id).await;
            }
        } else if catalog
            .get(&plugin_id)
            .is_some_and(is_login_background_plugin)
        {
            self.request_login_background_refresh();
        }
        if catalog.get(&plugin_id).is_some_and(is_media_probe_plugin) {
            self.sync_media_info_scheduled_task().await?;
        } else if catalog
            .get(&plugin_id)
            .is_some_and(is_chapter_detector_plugin)
        {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        self.view_for_id(&plugin_id, installed, enabled).await
    }

    pub async fn validate_selection(
        &self,
        scraper_id: Option<&str>,
    ) -> Result<(), PluginServiceError> {
        let Some(scraper_id) = scraper_id.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        let catalog = self.catalog_snapshot().await;
        let scraper_id = self.canonical_plugin_id(scraper_id, &catalog);
        self.ensure_known_plugin(&scraper_id, &catalog)?;
        if !self.database.is_plugin_installed(&scraper_id).await? {
            return Err(PluginServiceError::Unavailable(scraper_id));
        }
        let view = self.view_for_id(&scraper_id, true, true).await?;
        if view.category != PLUGIN_CATEGORY_SCRAPER || !view.available {
            return Err(PluginServiceError::Unavailable(scraper_id));
        }
        // A `type: metadata` plugin without `metadata.search` cannot answer a single scraper call.
        // The ratings plugin is exactly that: read-only, in the SCRAPER category, and never a
        // metadata source for a library.
        if !crate::application::scraper::declares_metadata_search(&view.capabilities) {
            return Err(PluginServiceError::Unsupported(METADATA_SEARCH_CAPABILITY));
        }
        Ok(())
    }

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
        if serde_json::to_vec(&value)
            .ok()
            .is_none_or(|bytes| bytes.len() > 256 * 1024)
        {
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
        let subscribed_ids = catalog
            .plugins
            .iter()
            .filter(|plugin| {
                plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
                    && plugin
                        .manifest
                        .capabilities
                        .iter()
                        .any(|cap| cap == EVENTS_SUBSCRIBE_CAPABILITY)
                    && plugin
                        .manifest
                        .subscribed_events
                        .iter()
                        .any(|ev| ev == event_type)
            })
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        if subscribed_ids.is_empty() {
            return 0;
        }
        let statuses = match self
            .database
            .list_plugin_installation_statuses_by_ids(&subscribed_ids)
            .await
        {
            Ok(statuses) => statuses,
            Err(_) => return 0,
        };
        let sanitized_payload = host_api::sanitize_event_payload(payload);
        let request_params = match serde_json::to_value(EventDispatchRpcRequest {
            event_id: event_id.to_owned(),
            event_type: event_type.to_owned(),
            occurred_at,
            payload: sanitized_payload,
        }) {
            Ok(params) => params,
            Err(_) => return 0,
        };
        let mut delivered = 0usize;
        for plugin_id in subscribed_ids {
            if statuses.get(&plugin_id).copied() != Some(true) {
                continue;
            }
            let Ok(_permit) = Arc::clone(&self.event_dispatch_semaphore).try_acquire_owned() else {
                tracing::warn!(
                    plugin_id = %plugin_id,
                    event_type = %event_type,
                    "dropping plugin event dispatch because concurrency queue is full"
                );
                continue;
            };
            let mut ok = false;
            for attempt in 0..3u32 {
                match self
                    .supervisor
                    .call_with_timeout(
                        &plugin_id,
                        EVENT_DISPATCH_METHOD,
                        request_params.clone(),
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(_) => {
                        ok = true;
                        break;
                    }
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
            if ok {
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

    async fn resolve_capability_candidate<F>(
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
        let statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&candidate_ids)
            .await?;

        let select_from_tier =
            |want_installed: bool, want_enabled: bool| -> Option<DiscoveredPlugin> {
                let mut first_match: Option<&DiscoveredPlugin> = None;
                for plugin in &candidates {
                    let status = statuses.get(&plugin.manifest.id).copied();
                    let installed = status.is_some();
                    let enabled = status == Some(true);
                    if installed == want_installed && enabled == want_enabled {
                        if plugin.manifest.id == preferred_id {
                            return Some((*plugin).clone());
                        }
                        if first_match.is_none() {
                            first_match = Some(*plugin);
                        }
                    }
                }
                first_match.cloned()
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

    async fn resolve_danmaku_manual_match_candidate(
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
        if serde_json::to_vec(&value)
            .ok()
            .is_none_or(|bytes| bytes.len() > 4 * 1024 * 1024)
        {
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

    pub async fn lookup_ip_location(
        &self,
        ip: IpAddr,
    ) -> Result<IpLocationRpcResult, PluginServiceError> {
        let ip = crate::network::canonical_ip(ip);
        if !is_public_address(ip) {
            return Err(PluginServiceError::Unavailable("ip_location".to_owned()));
        }
        let query_ip = ip.to_string();
        let mut plugin_ids = self.installed_other_ip_location_plugins().await?;
        if plugin_ids.is_empty()
            && self
                .database
                .plugin_installation_status(IP138_PLUGIN_ID)
                .await?
                != Some(false)
        {
            plugin_ids.push(IP138_PLUGIN_ID.to_owned());
        }
        let catalog = self.catalog_snapshot().await;
        for plugin_id in plugin_ids {
            let Some(plugin) = catalog.get(&plugin_id) else {
                continue;
            };
            if !is_ip_location_plugin(plugin) {
                continue;
            }
            let value = match self
                .supervisor
                .call_without_config_access(
                    &plugin_id,
                    "ip.location",
                    serde_json::to_value(IpLocationRpcRequest {
                        ip: query_ip.clone(),
                    })
                    .map_err(|_| PluginServiceError::InvalidResponse)?,
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    tracing::debug!(
                        plugin_id = %plugin_id,
                        %error,
                        "ip location lookup failed in plugin"
                    );
                    continue;
                }
            };
            if serde_json::to_vec(&value)
                .ok()
                .is_none_or(|bytes| bytes.len() > 64 * 1024)
            {
                continue;
            }
            let Ok(result) = serde_json::from_value::<IpLocationRpcResult>(value) else {
                continue;
            };
            if let Some(result) = normalize_ip_location_result(result, ip) {
                return Ok(result);
            }
        }
        Err(PluginServiceError::Unavailable("ip_location".to_owned()))
    }

    /// Calls a scraper by its persisted ID. The method is intentionally
    /// provider-neutral; a plugin selected by a library owns the upstream
    /// request details and the Lux process only speaks the scraper RPC.
    pub async fn call_scraper(
        &self,
        scraper_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginServiceError> {
        self.call(scraper_id, method, params).await
    }

    pub async fn match_danmaku(
        &self,
        file_name: &str,
    ) -> Result<DanmakuMatchRpcResult, PluginServiceError> {
        self.match_danmaku_with_candidates(file_name, &[]).await
    }

    pub async fn match_danmaku_with_candidates(
        &self,
        file_name: &str,
        alternate_file_names: &[String],
    ) -> Result<DanmakuMatchRpcResult, PluginServiceError> {
        if file_name.trim().is_empty()
            || file_name.chars().count() > 1024
            || file_name.chars().any(char::is_control)
            || file_name.contains(['/', '\\'])
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        if alternate_file_names.len() > 8
            || alternate_file_names.iter().any(|candidate| {
                candidate.trim().is_empty()
                    || candidate.chars().count() > 1024
                    || candidate.chars().any(char::is_control)
                    || candidate.contains(['/', '\\'])
            })
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        let catalog = self.catalog_snapshot().await;
        let (plugin, installed, enabled) = self
            .resolve_capability_candidate(&catalog, DANMAKU_PLUGIN_ID, is_danmaku_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(DANMAKU_PLUGIN_ID.to_owned()))?;
        let plugin_id = plugin.manifest.id.clone();
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let view = self.dynamic_view(&plugin, installed, enabled).await?;
        if !view.available {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let value = self
            .call_danmaku_rpc(
                &plugin_id,
                DANMAKU_MATCH_METHOD,
                serde_json::to_value(DanmakuMatchRpcRequest {
                    file_name: file_name.to_owned(),
                    alternate_file_names: alternate_file_names.to_vec(),
                })
                .map_err(|_| PluginServiceError::InvalidResponse)?,
            )
            .await?;
        let result: DanmakuMatchRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        match result.status {
            DanmakuMatchStatus::Matched
                if result.episode_id.is_some() && result.xml_base64.is_some() =>
            {
                Ok(result)
            }
            DanmakuMatchStatus::NoMatch
                if result.episode_id.is_none() && result.xml_base64.is_none() =>
            {
                Ok(result)
            }
            _ => Err(PluginServiceError::InvalidResponse),
        }
    }

    pub async fn has_available_danmaku(&self) -> Result<bool, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let Some((plugin, installed, enabled)) = self
            .resolve_capability_candidate(&catalog, DANMAKU_PLUGIN_ID, is_danmaku_plugin)
            .await?
        else {
            return Ok(false);
        };
        if !installed || !enabled {
            return Ok(false);
        }
        Ok(self
            .dynamic_view(&plugin, installed, enabled)
            .await?
            .available)
    }

    pub async fn has_available_strm_resolver(&self) -> Result<bool, PluginServiceError> {
        Ok(!self.available_strm_resolver_ids().await?.is_empty())
    }

    /// Whether the enabled danmaku plugin can be used for manual matching (ADR-052 P4).
    ///
    /// A plugin that only declares `danmaku.match` keeps automatic matching; callers hide manual
    /// search and episode selection for it. Any probe failure reports `false` instead of an error,
    /// because the answer only decides whether an optional interface is exposed.
    pub async fn danmaku_manual_match_supported(&self) -> bool {
        let catalog = self.catalog_snapshot().await;
        let Ok(Some((plugin, installed, enabled))) =
            self.resolve_danmaku_manual_match_candidate(&catalog).await
        else {
            return false;
        };
        if !declares_danmaku_manual_match(&plugin.manifest) || !installed || !enabled {
            return false;
        }
        matches!(
            self.dynamic_view(&plugin, installed, enabled).await,
            Ok(view) if view.available
        )
    }

    /// Searches danmaku candidates through the enabled plugin (ADR-052 P4).
    ///
    /// The host validates the query and page bound before the plugin is called, then validates
    /// and trims the returned candidates. Only the query text and the bound reach the plugin; no
    /// path, upstream address or user information is forwarded.
    pub async fn search_danmaku(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<DanmakuSearchResult, PluginServiceError> {
        let request = DanmakuSearchRpcRequest {
            query: query.to_owned(),
            limit,
        }
        .validate()
        .map_err(|_| {
            PluginServiceError::InvalidRequest(
                "danmaku search needs a 1-200 character query and a 1-50 limit",
            )
        })?;
        let plugin_id = self.require_danmaku_manual_match_plugin().await?;
        let params =
            serde_json::to_value(&request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .call_danmaku_rpc(&plugin_id, DANMAKU_SEARCH_METHOD, params)
            .await?;
        DanmakuSearchResult::from_value(value, request.limit)
            .map_err(|_| PluginServiceError::InvalidResponse)
    }

    /// Fetches the danmaku XML of one episode through the enabled plugin (ADR-052 P4).
    ///
    /// The same byte budget and structural XML rules as `danmaku.match` apply, and nothing is
    /// written here: the plugin payload is decoded and validated with `validate_danmaku_xml`
    /// before it is returned, and callers still own persistence.
    pub async fn fetch_danmaku(
        &self,
        provider: Option<&str>,
        episode_id: &str,
    ) -> Result<DanmakuFetchResult, PluginServiceError> {
        let request = DanmakuFetchRpcRequest {
            provider: provider.map(str::to_owned),
            episode_id: episode_id.to_owned(),
        }
        .validate()
        .map_err(|_| {
            PluginServiceError::InvalidRequest(
                "danmaku fetch needs a 1-64 character provider label and a 1-128 character episode id",
            )
        })?;
        let plugin_id = self.require_danmaku_manual_match_plugin().await?;
        let params =
            serde_json::to_value(&request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .call_danmaku_rpc(&plugin_id, DANMAKU_FETCH_METHOD, params)
            .await?;
        let result = DanmakuFetchResult::from_value(value)
            .map_err(|_| PluginServiceError::InvalidResponse)?;
        result
            .decode_xml()
            .map_err(|_| PluginServiceError::InvalidResponse)?;
        Ok(result)
    }

    /// Resolves the enabled danmaku plugin and proves it may serve a manual-match RPC.
    ///
    /// Missing installation, a disabled plugin or an unfinished configuration each keep their own
    /// error variant so callers do not have to guess from a generic failure. Exposed to the danmaku
    /// application service, which must not report an unconfigured plugin as "not supported".
    pub(crate) async fn require_danmaku_manual_match_plugin(
        &self,
    ) -> Result<String, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, installed, enabled) = self
            .resolve_danmaku_manual_match_candidate(&catalog)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(DANMAKU_PLUGIN_ID.to_owned()))?;
        let plugin_id = plugin.manifest.id.clone();
        for capability in [DANMAKU_SEARCH_CAPABILITY, DANMAKU_FETCH_CAPABILITY] {
            if !plugin
                .manifest
                .capabilities
                .iter()
                .any(|declared| declared == capability)
            {
                return Err(PluginServiceError::Unsupported(capability));
            }
        }
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let view = self.dynamic_view(&plugin, installed, enabled).await?;
        if !view.configured {
            return Err(PluginServiceError::InvalidConfig);
        }
        if !view.available {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        Ok(plugin_id)
    }

    /// One danmaku RPC with the host deadline applied.
    ///
    /// A response line above `plugin_runtime::MAX_PLUGIN_RESPONSE_BYTES` means the plugin answered
    /// with something unusable, not that the process is broken, so it surfaces as
    /// `InvalidResponse` (`PLUGIN_INVALID_RESPONSE`) instead of the unavailable/runtime bucket.
    pub(super) async fn call_danmaku_rpc(
        &self,
        plugin_id: &str,
        method: &'static str,
        params: Value,
    ) -> Result<Value, PluginServiceError> {
        self.supervisor
            .call_with_timeout(plugin_id, method, params, self.danmaku_call_timeout)
            .await
            .map_err(|error| {
                if error.is_oversized_response() {
                    PluginServiceError::InvalidResponse
                } else {
                    PluginServiceError::Runtime(error)
                }
            })
    }

    pub async fn list_subtitle_plugins(&self) -> Result<Vec<PluginView>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let subtitle_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_subtitle_plugin(plugin))
            .collect::<Vec<_>>();
        let plugin_ids = subtitle_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let states = self
            .database
            .list_plugin_installation_statuses_by_ids(&plugin_ids)
            .await?;
        let mut views = Vec::new();
        for plugin in subtitle_plugins {
            if states.get(&plugin.manifest.id).copied() != Some(true) {
                continue;
            }
            views.push(self.dynamic_view(plugin, true, true).await?);
        }
        Ok(views)
    }

    pub async fn resolve_subtitle_plugin_id(
        &self,
        plugin_id: Option<&str>,
    ) -> Result<String, PluginServiceError> {
        if let Some(plugin_id) = plugin_id.map(str::trim).filter(|value| !value.is_empty()) {
            let plugin = self.require_enabled_subtitle_plugin(plugin_id).await?;
            return Ok(plugin.manifest.id);
        }
        let plugins = self.list_subtitle_plugins().await?;
        plugins
            .into_iter()
            .next()
            .map(|plugin| plugin.id)
            .ok_or_else(|| PluginServiceError::Unavailable("no enabled subtitle plugin".to_owned()))
    }

    pub async fn search_subtitles(
        &self,
        plugin_id: &str,
        request: SubtitleSearchRpcRequest,
    ) -> Result<SubtitleSearchRpcResult, PluginServiceError> {
        let plugin = self.require_enabled_subtitle_plugin(plugin_id).await?;
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidConfig)?;
        let result = self
            .supervisor
            .call(&plugin.manifest.id, SUBTITLE_SEARCH_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let parsed: SubtitleSearchRpcResult =
            serde_json::from_value(result).map_err(|_| PluginServiceError::InvalidResponse)?;
        if parsed.candidates.len() > 200 {
            return Err(PluginServiceError::InvalidResponse);
        }
        Ok(parsed)
    }

    pub async fn download_subtitle(
        &self,
        plugin_id: &str,
        request: SubtitleDownloadRpcRequest,
    ) -> Result<SubtitleDownloadRpcResult, PluginServiceError> {
        let plugin = self.require_enabled_subtitle_plugin(plugin_id).await?;
        if request.candidate_id.trim().is_empty() || request.candidate_id.len() > 256 {
            return Err(PluginServiceError::InvalidRequest(
                "invalid subtitle candidateId",
            ));
        }
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidConfig)?;
        let result = self
            .supervisor
            .call(&plugin.manifest.id, SUBTITLE_DOWNLOAD_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let mut parsed: SubtitleDownloadRpcResult =
            serde_json::from_value(result).map_err(|_| PluginServiceError::InvalidResponse)?;
        let normalized_format = parsed
            .format
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if !ALLOWED_SUBTITLE_FORMATS.contains(&normalized_format.as_str())
            || parsed.content.is_empty()
            || parsed.content.len() > MAX_SUBTITLE_BYTES
            || parsed.content.as_bytes().contains(&0)
            || parsed.language.trim().is_empty()
            || parsed.language.len() > 16
        {
            return Err(PluginServiceError::InvalidResponse);
        }
        parsed.format = normalized_format;
        parsed.language = parsed.language.trim().to_ascii_lowercase();
        Ok(parsed)
    }

    async fn require_enabled_subtitle_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<DiscoveredPlugin, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin = catalog
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.to_owned()))?;
        if !is_subtitle_plugin(&plugin) {
            return Err(PluginServiceError::Unsupported(SUBTITLE_SEARCH_CAPABILITY));
        }
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        Ok(plugin)
    }

    pub async fn has_available_chapter_detector(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let Some(plugin) = catalog.get(plugin_id) else {
            return Ok(false);
        };
        if !is_chapter_detector_plugin(plugin) {
            return Ok(false);
        }
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        if !installed || !enabled {
            return Ok(false);
        }
        Ok(self
            .dynamic_view(plugin, installed, enabled)
            .await?
            .available)
    }

    pub async fn list_chapter_sources(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<ChapterSourcePage, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let detector_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_chapter_detector_plugin(plugin))
            .collect::<Vec<_>>();
        let detector_plugin_ids = detector_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&detector_plugin_ids)
            .await?;
        let mut library_options = None;
        let mut sources = Vec::new();
        for plugin in detector_plugins {
            if installation_statuses.get(&plugin.manifest.id) != Some(&true) {
                continue;
            }
            let view = self
                .dynamic_view_with_library_options(plugin, true, true, &mut library_options)
                .await?;
            if view.available {
                sources.push(ChapterSourceView {
                    id: view.id,
                    name: view.name,
                    description: view.description,
                    version: view.version,
                    capabilities: view.capabilities,
                    lookup: is_chapter_lookup_plugin(plugin),
                    supported_media_source_kinds: plugin
                        .manifest
                        .supported_media_source_kinds
                        .clone(),
                });
            }
        }
        sources.sort_by(|left, right| left.id.cmp(&right.id));
        let total = i64::try_from(sources.len()).unwrap_or(i64::MAX);
        let start = offset.max(0).min(total) as usize;
        let end = (offset.max(0).saturating_add(limit.max(0))).min(total) as usize;
        Ok(ChapterSourcePage {
            sources: sources[start..end].to_vec(),
            total,
            offset,
            limit,
        })
    }

    pub async fn has_available_chapter_source(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        self.has_available_chapter_detector(plugin_id).await
    }

    pub async fn is_chapter_lookup_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        Ok(catalog.get(plugin_id).is_some_and(is_chapter_lookup_plugin))
    }

    pub async fn chapter_source_media_source_kinds(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<String>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin = catalog
            .get(plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.to_owned()))?;
        if !is_chapter_detector_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        Ok(plugin.manifest.supported_media_source_kinds.clone())
    }

    pub async fn resolve_strm_target(
        &self,
        target: &str,
    ) -> Result<Option<String>, PluginServiceError> {
        if !matches!(
            classify_strm_target(target).kind,
            StrmTargetKind::Smb | StrmTargetKind::Ftp
        ) {
            return Ok(None);
        }
        let mut first_error = None;
        for plugin_id in self.available_strm_resolver_ids().await? {
            let request = StrmResolveRpcRequest {
                target: target.to_owned(),
            };
            let params =
                serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
            let value = match self
                .supervisor
                .call_isolated(&plugin_id, STRM_RESOLVE_METHOD, params)
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(PluginServiceError::Runtime(error));
                    }
                    continue;
                }
            };
            let result: StrmResolveRpcResult = match serde_json::from_value(value) {
                Ok(result) => result,
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(PluginServiceError::InvalidResponse);
                    }
                    continue;
                }
            };
            match result.status {
                StrmResolveStatus::Unsupported if result.url.is_none() => {}
                StrmResolveStatus::Resolved => {
                    let Some(url) = result.url else {
                        if first_error.is_none() {
                            first_error = Some(PluginServiceError::InvalidResponse);
                        }
                        continue;
                    };
                    if validate_strm_resolver_url(&url) {
                        return Ok(Some(url));
                    }
                    if first_error.is_none() {
                        first_error = Some(PluginServiceError::InvalidResponse);
                    }
                }
                StrmResolveStatus::Unsupported => {
                    if first_error.is_none() {
                        first_error = Some(PluginServiceError::InvalidResponse);
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    pub(super) async fn available_strm_resolver_ids(
        &self,
    ) -> Result<Vec<String>, PluginServiceError> {
        let mut plugin_ids = Vec::new();
        let catalog = self.catalog_snapshot().await;
        let resolver_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_strm_resolver_plugin(plugin))
            .collect::<Vec<_>>();
        let resolver_ids = resolver_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&resolver_ids)
            .await?;
        for plugin in resolver_plugins {
            if installation_statuses.get(&plugin.manifest.id) != Some(&true) {
                continue;
            }
            let view = self.dynamic_view(plugin, true, true).await?;
            if view.available {
                plugin_ids.push(plugin.manifest.id.clone());
            }
        }
        Ok(plugin_ids)
    }

    pub async fn update_dynamic_config(
        &self,
        plugin_id: &str,
        values: Map<String, Value>,
    ) -> Result<PluginView, PluginServiceError> {
        let _config_guard = self.dynamic_plugin_config_update_lock.lock().await;
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let fields = self.config_fields_for_plugin(plugin).await?;
        reject_direct_image_config_values(&fields, &values)?;
        let mut stored_values = self.read_plugin_config(&plugin_id).await?;
        stored_values.extend(values);
        let values = merge_default_config_values(&fields, stored_values);
        let mut values = normalize_plugin_config_for_fields(plugin, &fields, values);
        if is_chapter_detector_plugin(plugin) {
            values.remove("libraryIds");
        }
        let values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(plugin, &values)?;
        if is_media_probe_plugin(plugin) {
            media_info_schedule(&values)?;
        } else if is_danmaku_plugin(plugin) {
            danmaku_schedule(&values)?;
        } else if is_chapter_detector_plugin(plugin) {
            chapter_detector_settings_from_values(plugin, &fields, &values)?;
        }
        for task in &plugin.manifest.scheduled_tasks {
            let schedule = values
                .get(&task.schedule_config_key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(task.default_schedule.as_str());
            validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
        }
        self.write_plugin_config(&plugin_id, &values).await?;
        if is_login_background_plugin(plugin) {
            self.clear_login_background_cache(&plugin_id).await;
            self.request_login_background_refresh();
        }
        if is_media_probe_plugin(plugin) {
            self.sync_media_info_scheduled_task().await?;
        } else if is_chapter_detector_plugin(plugin) {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        self.view_for_id(&plugin_id, installed, enabled).await
    }

    pub async fn upload_login_background_image(
        &self,
        plugin_id: &str,
        field_key: &str,
        bytes: &[u8],
    ) -> Result<StoredLoginBackgroundAsset, PluginServiceError> {
        let _upload_guard = self.login_background_asset_upload_lock.lock().await;
        let _config_guard = self.dynamic_plugin_config_update_lock.lock().await;
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        if plugin_id != crate::application::plugin_protocol::UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID {
            return Err(PluginServiceError::InvalidConfig);
        }
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_login_background_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let fields = self.config_fields_for_plugin(plugin).await?;
        let image_fields = fields
            .iter()
            .filter(|field| field.input_type == "image")
            .collect::<Vec<_>>();
        if image_fields.len() != 1 || image_fields[0].key != field_key {
            return Err(PluginServiceError::InvalidConfig);
        }
        let (installed, _) = self.plugin_state(&plugin_id).await?;
        if !installed {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }

        let mut values =
            merge_default_config_values(&fields, self.read_plugin_config(&plugin_id).await?);
        values = normalize_plugin_config_for_fields(plugin, &fields, values);
        values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(plugin, &values)?;

        let assets = LoginBackgroundAssetStore::new(self.config_dir.clone());
        let uploaded = assets
            .store(bytes)
            .await
            .map_err(PluginServiceError::ImageAsset)?;
        values.insert(
            field_key.to_owned(),
            Value::String(uploaded.asset_id.clone()),
        );
        let values = match validate_config_values(&fields, &values).and_then(|values| {
            validate_dynamic_plugin_config(plugin, &values)?;
            Ok(values)
        }) {
            Ok(values) => values,
            Err(error) => {
                remove_unreferenced_login_background_asset(&assets, &uploaded).await;
                return Err(error);
            }
        };

        if let Err(error) = self.write_plugin_config(&plugin_id, &values).await {
            remove_unreferenced_login_background_asset(&assets, &uploaded).await;
            return Err(error);
        }
        self.supervisor.stop(&plugin_id).await;
        self.provider_cache.clear_provider(&plugin_id).await;
        self.clear_login_background_cache(&plugin_id).await;
        self.request_login_background_refresh();
        if let Err(error) = assets.prune_except(&uploaded.asset_id).await {
            return Err(PluginServiceError::ImageAsset(error));
        }
        Ok(uploaded)
    }

    pub async fn plugin_config_values(
        &self,
        plugin_id: &str,
    ) -> Result<Map<String, Value>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let fields = self.config_fields_for_plugin(plugin).await?;
        let values = normalize_plugin_config_for_fields(
            plugin,
            &fields,
            merge_default_config_values(&fields, self.read_plugin_config(&plugin_id).await?),
        );
        let values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(plugin, &values)?;
        Ok(values)
    }

    pub async fn danmaku_settings(&self) -> Result<DanmakuSettings, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, _, _) = self
            .resolve_capability_candidate(&catalog, DANMAKU_PLUGIN_ID, is_danmaku_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(DANMAKU_PLUGIN_ID.to_owned()))?;
        let plugin_id = &plugin.manifest.id;
        let fields = self.config_fields_for_plugin(&plugin).await?;
        let values = normalize_plugin_config_for_fields(
            &plugin,
            &fields,
            merge_default_config_values(&fields, self.read_plugin_config(plugin_id).await?),
        );
        let values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(&plugin, &values)?;
        let declares_library_ids = fields.iter().any(|field| field.key == "libraryIds");
        let library_ids = match values.get("libraryIds").and_then(Value::as_array) {
            Some(ids) => ids
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            None if !declares_library_ids => Vec::new(),
            None => return Err(PluginServiceError::InvalidConfig),
        };
        Ok(DanmakuSettings {
            library_ids,
            match_original_filename: values
                .get("matchOriginalFilename")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            match_simplified_traditional_titles: values
                .get("matchSimplifiedTraditionalTitles")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            match_english_title: values
                .get("matchEnglishTitle")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            concurrency: values
                .get("concurrency")
                .and_then(Value::as_i64)
                .unwrap_or(crate::application::danmaku::DEFAULT_DANMAKU_CONCURRENCY),
            overwrite: values
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            schedule: danmaku_schedule(&values)?,
        })
    }

    pub async fn update_danmaku_schedule(&self, schedule: &str) -> Result<(), PluginServiceError> {
        let schedule = schedule.trim();
        validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
        let catalog = self.catalog_snapshot().await;
        let (plugin, _, _) = self
            .resolve_capability_candidate(&catalog, DANMAKU_PLUGIN_ID, is_danmaku_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(DANMAKU_PLUGIN_ID.to_owned()))?;
        let plugin_id = &plugin.manifest.id;
        let fields = self.config_fields_for_plugin(&plugin).await?;
        let mut values = merge_default_config_values(
            &fields,
            normalize_plugin_config(plugin_id, self.read_plugin_config(plugin_id).await?),
        );
        values.insert("schedule".to_owned(), Value::String(schedule.to_owned()));
        let values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(&plugin, &values)?;
        danmaku_schedule(&values)?;
        self.write_plugin_config(plugin_id, &values).await?;
        self.sync_manifest_scheduled_tasks().await
    }

    pub async fn update_media_info_schedule(
        &self,
        schedule: &str,
    ) -> Result<(), PluginServiceError> {
        let schedule = schedule.trim();
        validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
        let catalog = self.catalog_snapshot().await;
        let (plugin, _, _) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(MEDIA_INFO_PLUGIN_ID.to_owned()))?;
        let plugin_id = &plugin.manifest.id;
        let fields = self.config_fields_for_plugin(&plugin).await?;
        let mut values = merge_default_config_values(
            &fields,
            normalize_plugin_config(plugin_id, self.read_plugin_config(plugin_id).await?),
        );
        values.insert("schedule".to_owned(), Value::String(schedule.to_owned()));
        let values = validate_config_values(&fields, &values)?;
        media_info_schedule(&values)?;
        self.write_plugin_config(plugin_id, &values).await?;
        self.sync_media_info_scheduled_task().await
    }

    pub async fn update_chapter_detector_schedule(
        &self,
        plugin_id: &str,
        schedule: &str,
    ) -> Result<(), PluginServiceError> {
        let schedule = schedule.trim();
        validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_chapter_detector_plugin(plugin) {
            return Err(PluginServiceError::InvalidConfig);
        }
        let fields = self.config_fields_for_plugin(plugin).await?;
        let mut values = merge_default_config_values(
            &fields,
            normalize_plugin_config(&plugin_id, self.read_plugin_config(&plugin_id).await?),
        );
        values.insert("schedule".to_owned(), Value::String(schedule.to_owned()));
        let values = validate_config_values(&fields, &values)?;
        chapter_detector_settings_from_values(plugin, &fields, &values)?;
        self.write_plugin_config(&plugin_id, &values).await?;
        self.sync_chapter_detection_scheduled_tasks().await
    }

    /// Rewrites the schedule of the library-scoped `RATINGS_SYNC` task the plugin declares.
    ///
    /// The schedule lives in the plugin configuration (`scheduleConfigKey`) exactly like the other
    /// manifest tasks, so the task page edits the same value the plugin settings page shows and a
    /// manifest sync afterwards keeps both in step.
    pub async fn update_ratings_sync_schedule(
        &self,
        plugin_id: &str,
        schedule: &str,
    ) -> Result<(), PluginServiceError> {
        let schedule = schedule.trim();
        validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let Some(task) =
            plugin.manifest.scheduled_tasks.iter().find(|task| {
                task.task_type == RATINGS_SYNC_TASK_TYPE && task.owner_type == "LIBRARY"
            })
        else {
            return Err(PluginServiceError::InvalidConfig);
        };
        let schedule_key = task.schedule_config_key.clone();
        let fields = self.config_fields_for_plugin(plugin).await?;
        let mut values = merge_default_config_values(
            &fields,
            normalize_plugin_config(&plugin_id, self.read_plugin_config(&plugin_id).await?),
        );
        values.insert(schedule_key, Value::String(schedule.to_owned()));
        let values = validate_config_values(&fields, &values)?;
        validate_dynamic_plugin_config(plugin, &values)?;
        self.write_plugin_config(&plugin_id, &values).await?;
        self.sync_manifest_scheduled_tasks().await
    }

    pub async fn media_info_settings(&self) -> Result<MediaInfoSettings, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, _, _) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(MEDIA_INFO_PLUGIN_ID.to_owned()))?;
        self.media_info_settings_for_plugin(&plugin).await
    }

    async fn media_info_settings_for_plugin(
        &self,
        plugin: &DiscoveredPlugin,
    ) -> Result<MediaInfoSettings, PluginServiceError> {
        let fields = self.config_fields_for_plugin(plugin).await?;
        let values = merge_default_config_values(
            &fields,
            self.read_plugin_config(&plugin.manifest.id).await?,
        );
        let values = validate_config_values(&fields, &values)?;
        let declares_field = |key: &str| fields.iter().any(|field| field.key == key);
        let library_ids = match values.get("libraryIds").and_then(Value::as_array) {
            Some(ids) => ids
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .ok_or(PluginServiceError::InvalidConfig)
                        .and_then(|value| {
                            value
                                .parse::<LibraryId>()
                                .map_err(|_| PluginServiceError::InvalidConfig)
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
            None if !declares_field("libraryIds") => Vec::new(),
            None => return Err(PluginServiceError::InvalidConfig),
        };
        let include_ready = match values
            .get(MEDIA_INFO_EXISTING_INFO_POLICY_KEY)
            .and_then(Value::as_str)
        {
            Some(MEDIA_INFO_EXISTING_INFO_POLICY_SKIP) => false,
            Some(MEDIA_INFO_EXISTING_INFO_POLICY_OVERWRITE) => true,
            None if !declares_field(MEDIA_INFO_EXISTING_INFO_POLICY_KEY) => false,
            _ => return Err(PluginServiceError::InvalidConfig),
        };
        let concurrency = match values.get("concurrency").and_then(Value::as_i64) {
            Some(concurrency) => concurrency,
            None if !declares_field("concurrency") => 2,
            None => return Err(PluginServiceError::InvalidConfig),
        };
        let write_sidecars = match values.get("writeSidecars").and_then(Value::as_bool) {
            Some(write_sidecars) => write_sidecars,
            None if !declares_field("writeSidecars") => true,
            None => return Err(PluginServiceError::InvalidConfig),
        };
        let schedule = media_info_schedule(&values)?;
        Ok(MediaInfoSettings {
            library_ids,
            concurrency,
            include_ready,
            write_sidecars,
            media_info_enabled: optional_bool_config(&values, "mediaInfoEnabled", true)?,
            thumbnail_enabled: optional_bool_config(&values, "thumbnailEnabled", false)?,
            thumbnail_position_percent: optional_i64_config(
                &values,
                "thumbnailPositionPercent",
                DEFAULT_STRM_THUMBNAIL_POSITION_PERCENT,
                MIN_STRM_THUMBNAIL_POSITION_PERCENT,
                MAX_STRM_THUMBNAIL_POSITION_PERCENT,
            )?,
            schedule,
        })
    }

    pub async fn enabled_media_info_settings(
        &self,
    ) -> Result<Option<MediaInfoSettings>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let Some((plugin, installed, enabled)) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
        else {
            return Ok(None);
        };
        if !installed || !enabled {
            return Ok(None);
        }
        self.media_info_settings_for_plugin(&plugin).await.map(Some)
    }

    pub async fn chapter_detector_settings(
        &self,
        plugin_id: &str,
    ) -> Result<ChapterDetectorSettings, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin = catalog
            .get(plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.to_owned()))?;
        if !is_chapter_detector_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        let fields = self.config_fields_for_plugin(plugin).await?;
        let mut stored_values = self.read_plugin_config(plugin_id).await?;
        stored_values.remove("libraryIds");
        let values =
            merge_default_config_values(&fields, normalize_plugin_config(plugin_id, stored_values));
        chapter_detector_settings_from_values(plugin, &fields, &values)
    }

    pub async fn enabled_chapter_detector_settings(
        &self,
        plugin_id: &str,
    ) -> Result<Option<ChapterDetectorSettings>, PluginServiceError> {
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        if !installed || !enabled {
            return Ok(None);
        }
        self.chapter_detector_settings(plugin_id).await.map(Some)
    }

    pub async fn sync_chapter_detection_scheduled_tasks(&self) -> Result<(), PluginServiceError> {
        self.migrate_legacy_chapter_source_selections().await?;
        self.database.disable_chapter_detection_tasks().await?;
        let catalog = self.catalog_snapshot().await;
        let detector_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_chapter_detector_plugin(plugin))
            .collect::<Vec<_>>();
        let detector_plugin_ids = detector_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&detector_plugin_ids)
            .await?;
        let mut selected = std::collections::HashMap::<String, String>::new();
        let mut settings_by_plugin = HashMap::new();
        let mut libraries = None;
        for plugin in detector_plugins {
            if installation_statuses.get(&plugin.manifest.id) != Some(&true) {
                continue;
            }
            let settings = match self.chapter_detector_settings(&plugin.manifest.id).await {
                Ok(settings) => settings,
                Err(PluginServiceError::InvalidConfig) => continue,
                Err(error) => return Err(error),
            };
            if libraries.is_none() {
                libraries = Some(self.database.list_libraries().await?);
            }
            let Some(libraries) = libraries.as_ref() else {
                continue;
            };
            for library in libraries {
                if !library.is_enabled
                    || library.kind == "MOVIE"
                    || library.chapter_source_id.as_deref() != Some(plugin.manifest.id.as_str())
                {
                    continue;
                }
                selected.insert(library.id.clone(), plugin.manifest.id.clone());
            }
            settings_by_plugin.insert(plugin.manifest.id.clone(), settings);
        }
        for (library_id, plugin_id) in selected {
            let settings = settings_by_plugin
                .get(&plugin_id)
                .ok_or_else(|| PluginServiceError::InvalidConfig)?;
            self.database
                .upsert_chapter_detection_task(
                    &library_id,
                    &plugin_id,
                    &settings.schedule,
                    true,
                    settings.concurrency,
                    settings.intro_window_seconds,
                    settings.credits_window_seconds,
                    settings.match_threshold,
                )
                .await?;
        }
        Ok(())
    }

    pub(super) async fn migrate_legacy_chapter_source_selections(
        &self,
    ) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_chapter_detector_plugin(plugin))
            .collect::<Vec<_>>();
        plugins.sort_by(|left, right| {
            let left_priority = left.manifest.id != CHAPTER_DETECTOR_PLUGIN_ID;
            let right_priority = right.manifest.id != CHAPTER_DETECTOR_PLUGIN_ID;
            left_priority
                .cmp(&right_priority)
                .then_with(|| left.manifest.id.cmp(&right.manifest.id))
        });
        for plugin in plugins {
            let (installed, enabled) = self.plugin_state(&plugin.manifest.id).await?;
            if !installed || !enabled {
                continue;
            }
            let values = self.read_plugin_config(&plugin.manifest.id).await?;
            let Some(library_ids) = values.get("libraryIds").and_then(Value::as_array) else {
                continue;
            };
            let mut library_ids = library_ids
                .iter()
                .filter_map(Value::as_str)
                .filter(|library_id| !library_id.trim().is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            library_ids.sort_unstable();
            library_ids.dedup();
            self.database
                .assign_chapter_source_to_unassigned_libraries(&plugin.manifest.id, &library_ids)
                .await?;
        }
        Ok(())
    }

    pub async fn sync_media_info_scheduled_task(&self) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let Some((plugin, installed, enabled)) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
        else {
            self.database.disable_strm_media_info_task().await?;
            return Ok(());
        };
        if !installed {
            self.database.disable_strm_media_info_task().await?;
            return Ok(());
        }
        let plugin_id = &plugin.manifest.id;
        let fields = self.config_fields_for_plugin(&plugin).await?;
        let values = merge_default_config_values(
            &fields,
            normalize_plugin_config(plugin_id, self.read_plugin_config(plugin_id).await?),
        );
        let schedule = media_info_schedule(&values)
            .unwrap_or_else(|_| DEFAULT_STRM_MEDIA_INFO_SCHEDULE.to_owned());
        let configured = validate_config_values(&fields, &values).is_ok()
            && self.media_info_settings_for_plugin(&plugin).await.is_ok();
        self.database
            .upsert_strm_media_info_task(plugin_id, &schedule, enabled && configured)
            .await?;
        Ok(())
    }

    pub async fn sync_manifest_scheduled_tasks(&self) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let scheduled_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| !plugin.manifest.scheduled_tasks.is_empty())
            .collect::<Vec<_>>();
        let scheduled_plugin_ids = scheduled_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&scheduled_plugin_ids)
            .await?;
        let mut library_options = None;
        for plugin in scheduled_plugins {
            let plugin_id = &plugin.manifest.id;
            let task_types = plugin
                .manifest
                .scheduled_tasks
                .iter()
                .map(|task| task.task_type.clone())
                .collect::<Vec<_>>();
            let status = installation_statuses.get(plugin_id).copied();
            let installed = status.is_some();
            let enabled = status == Some(true);
            if !installed {
                self.database
                    .disable_plugin_scheduled_tasks(plugin_id, &task_types)
                    .await?;
                continue;
            }
            let fields = if plugin_uses_library_options(plugin) {
                if library_options.is_none() {
                    library_options = Some(self.database.list_libraries().await?);
                }
                self.config_fields_for_plugin_with_libraries(plugin, library_options.as_deref())
                    .await?
            } else {
                self.config_fields_for_plugin(plugin).await?
            };
            let values = merge_default_config_values(
                &fields,
                normalize_plugin_config(plugin_id, self.read_plugin_config(plugin_id).await?),
            );
            let config_valid = validate_config_values(&fields, &values).is_ok()
                && validate_dynamic_plugin_config(plugin, &values).is_ok();
            self.database
                .disable_plugin_scheduled_tasks(plugin_id, &task_types)
                .await?;
            for task in &plugin.manifest.scheduled_tasks {
                let schedule = (!task.schedule_config_key.is_empty())
                    .then(|| {
                        values
                            .get(&task.schedule_config_key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|schedule| validate_cron(schedule).is_ok())
                    })
                    .flatten()
                    .unwrap_or(task.default_schedule.as_str());
                let resource_limit_json = serde_json::to_string(&task.resource_limit)
                    .map_err(|_| PluginServiceError::InvalidConfig)?;
                let required_values_present = task
                    .required_config_keys
                    .iter()
                    .all(|key| config_value_is_present(values.get(key)));
                let task_enabled = enabled && config_valid && required_values_present;
                let owner_ids = match task.owner_type.as_str() {
                    "GLOBAL" => vec!["global".to_owned()],
                    "LIBRARY" => task
                        .owner_config_key
                        .as_deref()
                        .and_then(|key| values.get(key))
                        .and_then(Value::as_array)
                        .map(|owners| {
                            owners
                                .iter()
                                .filter_map(Value::as_str)
                                .filter(|owner_id| !owner_id.trim().is_empty())
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                if task.owner_type == "LIBRARY" {
                    self.database
                        .register_plugin_library_scheduled_tasks(
                            &owner_ids,
                            &task.task_type,
                            &task.name,
                            &task.description,
                            plugin_id,
                            schedule,
                            task_enabled,
                            &resource_limit_json,
                        )
                        .await?;
                } else {
                    for owner_id in owner_ids {
                        self.database
                            .register_plugin_scheduled_task(
                                &task.owner_type,
                                &owner_id,
                                &task.task_type,
                                &task.name,
                                &task.description,
                                plugin_id,
                                schedule,
                                task_enabled,
                                &resource_limit_json,
                            )
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn config_fields_for_plugin(
        &self,
        plugin: &DiscoveredPlugin,
    ) -> Result<Vec<PluginConfigField>, PluginServiceError> {
        self.config_fields_for_plugin_with_libraries(plugin, None)
            .await
    }

    pub(super) async fn config_fields_for_plugin_with_libraries(
        &self,
        plugin: &DiscoveredPlugin,
        libraries: Option<&[StoredLibrary]>,
    ) -> Result<Vec<PluginConfigField>, PluginServiceError> {
        let mut fields = plugin.manifest.config_fields.clone();
        if is_media_probe_plugin(plugin) && !fields.iter().any(|field| field.key == "schedule") {
            // Older STRM media-info manifests predate host-managed scheduling. Keep their
            // persisted configuration editable from the task page and migrate the schedule
            // into the same plugin config file when it is first changed.
            fields.push(PluginConfigField {
                key: "schedule".to_owned(),
                label: "执行计划".to_owned(),
                input_type: "text".to_owned(),
                required: true,
                sensitive: false,
                description: None,
                multiple: false,
                options: Vec::new(),
                options_source: None,
                default_value: Some(Value::String(DEFAULT_STRM_MEDIA_INFO_SCHEDULE.to_owned())),
                minimum: None,
                maximum: None,
            });
        }
        if is_chapter_detector_plugin(plugin) {
            fields.retain(|field| field.key != "libraryIds");
        }
        if is_notification_plugin(plugin) {
            // The notification target credential is not plugin-level configuration: the host keeps
            // it per destination and hands it to the plugin through the controlled RPC `secret`
            // field, so it must not appear in the plugin config form or its completion check.
            fields.retain(|field| field.key != SECRET_CONFIG_FIELD_KEY);
        }
        if fields.iter().any(|field| {
            field.options_source.as_deref() == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES)
        }) {
            let loaded_libraries;
            let libraries = match libraries {
                Some(libraries) => libraries,
                None => {
                    loaded_libraries = self.database.list_libraries().await?;
                    &loaded_libraries
                }
            };
            let options = libraries
                .iter()
                .filter(|library| {
                    library.is_enabled
                        && (!is_chapter_detector_plugin(plugin) || library.kind != "MOVIE")
                })
                .map(|library| PluginConfigOption {
                    value: library.id.clone(),
                    label: library.name.clone(),
                })
                .collect::<Vec<_>>();
            for field in &mut fields {
                if field.options_source.as_deref() == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES) {
                    field.options = options.clone();
                }
            }
        }
        Ok(fields)
    }

    pub(super) async fn read_plugin_config(
        &self,
        plugin_id: &str,
    ) -> Result<Map<String, Value>, PluginServiceError> {
        let path = plugin_config_path(&self.config_dir, plugin_id);
        let (contents, should_migrate) = match fs::read_to_string(&path).await {
            Ok(contents) => (Some(contents), false),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && plugin_id == MEDIA_INFO_PLUGIN_ID =>
            {
                match fs::read_to_string(plugin_config_path(
                    &self.config_dir,
                    MEDIA_INFO_LEGACY_PLUGIN_ID,
                ))
                .await
                {
                    Ok(contents) => (Some(contents), true),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (None, false),
                    Err(error) => return Err(PluginServiceError::ConfigIo(error)),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (None, false),
            Err(error) => return Err(PluginServiceError::ConfigIo(error)),
        };
        let Some(contents) = contents else {
            return Ok(Map::new());
        };
        let values =
            serde_json::from_str(&contents).map_err(|_| PluginServiceError::InvalidConfig)?;
        let values = normalize_plugin_config(plugin_id, values);
        if should_migrate {
            self.write_plugin_config(plugin_id, &values).await?;
        }
        Ok(values)
    }

    pub(super) async fn write_plugin_config(
        &self,
        plugin_id: &str,
        values: &Map<String, Value>,
    ) -> Result<(), PluginServiceError> {
        let directory = self.config_dir.join(PLUGIN_CONFIG_DIR);
        fs::create_dir_all(&directory)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        let path = plugin_config_path(&self.config_dir, plugin_id);
        let temporary = directory.join(format!(".{plugin_id}.{}.tmp", Uuid::now_v7()));
        let contents =
            serde_json::to_vec_pretty(values).map_err(|_| PluginServiceError::InvalidConfig)?;
        let mut file = fs::File::create(&temporary)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = file
                .metadata()
                .await
                .map_err(PluginServiceError::ConfigIo)?
                .permissions();
            permissions.set_mode(0o600);
            fs::set_permissions(&temporary, permissions)
                .await
                .map_err(PluginServiceError::ConfigIo)?;
        }
        file.write_all(&contents)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        file.sync_all()
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        drop(file);
        fs::rename(&temporary, &path)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        self.invalidate_scraper_client_cache();
        // The response cache key carries the plugin id but not its configuration, so a saved
        // config would otherwise keep serving the previous plugin output until the TTL expires.
        self.provider_cache.clear_provider(plugin_id).await;
        Ok(())
    }

    pub async fn probe_media(&self, url: &str) -> Result<MediaProbeResult, PluginServiceError> {
        self.probe_media_with_options(
            url,
            true,
            false,
            DEFAULT_STRM_THUMBNAIL_POSITION_PERCENT,
            None,
        )
        .await
        .map(|output| output.media)
    }

    /// Probes one media URL through the media-info plugin.
    ///
    /// `user_agent` is the exact User-Agent the client used to obtain the target, when the probe
    /// was triggered by a user's playback. Some providers bind a short-lived link to the requesting
    /// UA, so the plugin must reuse the same bytes; a normalization or a fallback would break the
    /// binding. Bulk probes pass `None` and let the plugin use its default UA.
    pub async fn probe_media_with_options(
        &self,
        url: &str,
        include_media_info: bool,
        include_thumbnail: bool,
        thumbnail_position_percent: i64,
        user_agent: Option<&str>,
    ) -> Result<MediaProbeOutput, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let (plugin, installed, enabled) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
            .ok_or_else(|| PluginServiceError::UnknownPlugin(MEDIA_INFO_PLUGIN_ID.to_owned()))?;
        let plugin_id = &plugin.manifest.id;
        if !installed || !enabled {
            return Err(PluginServiceError::Unavailable(plugin_id.clone()));
        }
        let value = self
            .supervisor
            .call_with_timeout(
                plugin_id,
                "media.probe",
                media_probe_params(
                    url,
                    include_media_info,
                    include_thumbnail,
                    thumbnail_position_percent,
                    user_agent,
                ),
                MEDIA_PROBE_CALL_TIMEOUT,
            )
            .await
            .map_err(PluginServiceError::Runtime)?;
        let response: MediaProbeRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        media_probe_output(response).ok_or(PluginServiceError::InvalidResponse)
    }

    pub async fn detect_chapters(
        &self,
        plugin_id: &str,
        request: ChapterDetectRpcRequest,
    ) -> Result<ChapterDetectRpcResult, PluginServiceError> {
        validate_chapter_detect_request(&request)?;
        let catalog = self.catalog_snapshot().await;
        let plugin = catalog
            .get(plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.to_owned()))?;
        if !is_chapter_detector_plugin(plugin)
            || !plugin
                .manifest
                .capabilities
                .iter()
                .any(|capability| capability == CHAPTER_DETECT_CAPABILITY)
        {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        if !self
            .dynamic_view(plugin, installed, enabled)
            .await?
            .available
        {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        let params =
            serde_json::to_value(&request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .supervisor
            .call_isolated(plugin_id, CHAPTER_DETECT_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let result: ChapterDetectRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        validate_chapter_detect_result(&request, &result)?;
        Ok(result)
    }

    pub async fn lookup_chapters(
        &self,
        plugin_id: &str,
        request: ChapterLookupRpcRequest,
    ) -> Result<ChapterLookupRpcResult, PluginServiceError> {
        validate_chapter_lookup_request(&request)?;
        let catalog = self.catalog_snapshot().await;
        let plugin = catalog
            .get(plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.to_owned()))?;
        if !is_chapter_lookup_plugin(plugin) {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        if !self
            .dynamic_view(plugin, installed, enabled)
            .await?
            .available
        {
            return Err(PluginServiceError::Unavailable(plugin_id.to_owned()));
        }
        let params =
            serde_json::to_value(&request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let timeout = Duration::from_secs(60).max(self.supervisor.call_timeout());
        let value = self
            .supervisor
            .call_with_timeout(plugin_id, CHAPTER_LOOKUP_METHOD, params, timeout)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let result: ChapterLookupRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        validate_chapter_lookup_result(&request, &result)?;
        Ok(result)
    }

    pub async fn scraper_client(
        &self,
        scraper_id: &str,
    ) -> Result<crate::application::scraper::ScraperPluginClient, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(scraper_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        let view = self.view_for_id(&plugin_id, installed, enabled).await?;
        if view.category != PLUGIN_CATEGORY_SCRAPER || !view.available {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let provider_key = catalog
            .get(&plugin_id)
            .and_then(|plugin| plugin.manifest.provider_key.clone())
            .unwrap_or_else(|| {
                crate::application::scraper::provider_key_from_plugin_id(&plugin_id)
            });
        let capabilities = catalog
            .get(&plugin_id)
            .map(|plugin| plugin.manifest.capabilities.clone());
        let aliases = catalog
            .get(&plugin_id)
            .map(|plugin| plugin.manifest.aliases.clone())
            .unwrap_or_default();
        let supported_item_types = catalog
            .get(&plugin_id)
            .map(|plugin| plugin.manifest.supported_item_types.clone())
            .unwrap_or_default();
        Ok(
            crate::application::scraper::ScraperPluginClient::new_with_provider_key_and_capabilities(
                self.clone(),
                plugin_id,
                provider_key,
                aliases,
                capabilities,
                self.provider_cache(),
            )
            .with_supported_item_types(supported_item_types),
        )
    }

    pub(crate) async fn scraper_capabilities(&self, plugin_id: &str) -> Option<Vec<String>> {
        self.catalog_snapshot()
            .await
            .get(plugin_id)
            .map(|plugin| plugin.manifest.capabilities.clone())
    }

    /// The manifest display name for a scraper id (a plugin id or a known alias).
    ///
    /// Only the host-owned catalog name is returned; unknown ids and blank names yield `None` so a
    /// caller can fall back to a generic label instead of echoing arbitrary input.
    pub(crate) async fn scraper_display_name(&self, scraper_id: &str) -> Option<String> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(scraper_id, &catalog);
        let name = catalog.get(&plugin_id)?.manifest.name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }

    pub async fn restart(&self, plugin_id: &str) {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.supervisor.stop(&plugin_id).await;
        // A config save clears the cache before the process is replaced. The old process can still
        // answer during that window, so clear again after it has stopped; otherwise that response
        // stays cached under the new generation until the TTL expires.
        self.provider_cache.clear_provider(&plugin_id).await;
    }

    pub async fn stop_all(&self) {
        self.supervisor.stop_all().await;
    }

    pub async fn plugin_store_sources(&self) -> Vec<String> {
        if let Some(store) = self.store.as_ref() {
            store.sources().await
        } else {
            vec![crate::application::plugin_store::DEFAULT_PLUGIN_STORE_URL.to_owned()]
        }
    }

    pub async fn update_plugin_store_sources(
        &self,
        sources: &[String],
    ) -> Result<Vec<String>, PluginServiceError> {
        let Some(store) = self.store.as_ref() else {
            return Err(PluginServiceError::Store(PluginStoreError::InvalidSource));
        };
        store
            .save_sources(sources)
            .await
            .map_err(PluginServiceError::Store)
    }

    pub(super) async fn catalog_snapshot(&self) -> PluginCatalog {
        self.catalog.read().await.clone()
    }

    pub(super) async fn store_index(&self) -> PluginStoreIndex {
        let Some(store) = self.store.as_ref() else {
            return PluginStoreIndex {
                format_version: 1,
                plugins: Vec::new(),
            };
        };
        let results = store.fetch_catalogs().await;
        let total = results.len();
        let mut failed = 0;
        let mut catalogs = Vec::with_capacity(total);
        for (source, result) in results {
            match result {
                Ok(index) => catalogs.push(index),
                Err(_) if source == crate::application::plugin_store::DEFAULT_PLUGIN_STORE_URL => {
                    failed += 1;
                    if let Ok(index) = PluginStore::default_index() {
                        catalogs.push(index);
                    }
                }
                Err(_) => failed += 1,
            }
        }
        if failed > 0 {
            tracing::warn!(failed, total, "plugin store catalog fetch failed");
        }
        merge_catalogs(catalogs)
    }

    pub(super) async fn install_remote_package(
        &self,
        entry: &PluginStoreEntry,
        stop_running: bool,
    ) -> Result<(), PluginServiceError> {
        let Some(store) = self.store.as_ref() else {
            return Err(PluginServiceError::Store(PluginStoreError::InvalidPackage));
        };
        let archive = store
            .download_package(entry)
            .await
            .map_err(PluginServiceError::Store)?;
        let plugin_dir = self.config_dir.join("plugins");
        if let Err(error) = fs::create_dir_all(&plugin_dir).await {
            let _ = fs::remove_file(&archive).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        let validation_dir = self
            .config_dir
            .join(format!(".lux-plugin-validation-{}", Uuid::now_v7()));
        if let Err(error) = fs::create_dir_all(&validation_dir).await {
            let _ = fs::remove_file(&archive).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        let validation_archive = validation_dir.join("package.zip");
        if let Err(error) = fs::rename(&archive, &validation_archive).await {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        let validation_catalog = match discover_plugin_catalog(validation_dir.clone(), None).await {
            Ok(catalog) => catalog,
            Err(error) => {
                let _ = fs::remove_dir_all(&validation_dir).await;
                return Err(error);
            }
        };
        if validation_catalog.get(&entry.id).is_none() {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::Store(PluginStoreError::InvalidPackage));
        }
        let _catalog_refresh_guard = self.catalog_refresh_lock.lock().await;
        if stop_running {
            self.supervisor.stop(&entry.id).await;
        }
        let destination = plugin_dir.join(format!("{}-{}.zip", entry.id, entry.version));
        let staged_destination =
            plugin_dir.join(format!(".lux-plugin-install-{}.zip", Uuid::now_v7()));
        if let Err(error) = fs::rename(&validation_archive, &staged_destination).await {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        if let Err(error) = fs::rename(&staged_destination, &destination).await {
            let _ = fs::remove_file(&staged_destination).await;
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        // Keep the previous archives until the newly moved archive is visible in a
        // fresh catalog. This matters for updates: a discovery failure must leave
        // the old package available for the next attempt.
        let catalog = match discover_plugin_catalog(
            plugin_dir.clone(),
            Some((entry.id.clone(), entry.version.clone())),
        )
        .await
        {
            Ok(catalog) => catalog,
            Err(error) => {
                let _ = fs::remove_file(&destination).await;
                let _ = fs::remove_dir_all(&validation_dir).await;
                return Err(error);
            }
        };
        if !catalog
            .get(&entry.id)
            .is_some_and(|plugin| plugin.manifest.version == entry.version)
        {
            let _ = fs::remove_file(&destination).await;
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::Store(PluginStoreError::InvalidPackage));
        }
        let mut entries = fs::read_dir(&plugin_dir)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        while let Some(entry_result) = entries
            .next_entry()
            .await
            .map_err(PluginServiceError::ConfigIo)?
        {
            let path = entry_result.path();
            // `Path::is_file` resolves links and turns errors into `false`; mirror both instead of
            // using the dirent type, which would not resolve a linked archive.
            let is_file = fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_file());
            if is_file
                && path.extension().is_some_and(|extension| extension == "zip")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(&format!("{}-", entry.id)) && path != destination
                    })
            {
                let _ = fs::remove_file(path).await;
            }
        }
        let _ = fs::remove_dir_all(&validation_dir).await;
        *self.catalog.write().await = catalog;
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(&entry.id).await;
        Ok(())
    }

    pub(super) async fn view_for_id(
        &self,
        plugin_id: &str,
        installed: bool,
        enabled: bool,
    ) -> Result<PluginView, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let Some(plugin) = catalog.get(plugin_id) else {
            return Err(PluginServiceError::UnknownPlugin(plugin_id.to_owned()));
        };
        self.dynamic_view(plugin, installed, enabled).await
    }

    pub(super) async fn plugin_state(
        &self,
        plugin_id: &str,
    ) -> Result<(bool, bool), PluginServiceError> {
        let status = self.database.plugin_installation_status(plugin_id).await?;
        Ok((status.is_some(), status == Some(true)))
    }

    /// Whether a background task may call this plugin right now.
    ///
    /// A stopped or disabled plugin is not an error for a scheduler, so callers get `false`
    /// instead of a service error and can report a precondition failure.
    pub async fn plugin_installed_and_enabled(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let (installed, enabled) = self.plugin_state(plugin_id).await?;
        Ok(installed && enabled)
    }

    pub(super) async fn installed_other_ip_location_plugins(
        &self,
    ) -> Result<Vec<String>, PluginServiceError> {
        let mut plugin_ids = Vec::new();
        let catalog = self.catalog_snapshot().await;
        let mut candidate_ids = Vec::new();
        let mut seen_candidate_ids = HashSet::new();
        if let Some(plugin) = catalog.get(IP_HIOFD_PLUGIN_ID)
            && is_ip_location_plugin(plugin)
        {
            let plugin_id = IP_HIOFD_PLUGIN_ID.to_owned();
            if seen_candidate_ids.insert(plugin_id.clone()) {
                candidate_ids.push(plugin_id);
            }
        }
        for plugin in &catalog.plugins {
            if plugin.manifest.id == IP138_PLUGIN_ID
                || plugin.manifest.id == IP_HIOFD_PLUGIN_ID
                || !is_ip_location_plugin(plugin)
            {
                continue;
            }
            if seen_candidate_ids.insert(plugin.manifest.id.clone()) {
                candidate_ids.push(plugin.manifest.id.clone());
            }
        }
        let installation_statuses = self
            .database
            .list_plugin_installation_statuses_by_ids(&candidate_ids)
            .await?;
        for plugin_id in candidate_ids {
            if installation_statuses.get(&plugin_id) == Some(&true) {
                plugin_ids.push(plugin_id);
            }
        }
        Ok(plugin_ids)
    }

    pub(super) async fn dynamic_view(
        &self,
        plugin: &DiscoveredPlugin,
        installed: bool,
        enabled: bool,
    ) -> Result<PluginView, PluginServiceError> {
        self.dynamic_view_with_libraries(plugin, installed, enabled, None)
            .await
    }

    pub(super) async fn dynamic_view_with_library_options(
        &self,
        plugin: &DiscoveredPlugin,
        installed: bool,
        enabled: bool,
        library_options: &mut Option<Vec<StoredLibrary>>,
    ) -> Result<PluginView, PluginServiceError> {
        let libraries = if plugin_uses_library_options(plugin) {
            if library_options.is_none() {
                *library_options = Some(self.database.list_libraries().await?);
            }
            library_options.as_deref()
        } else {
            None
        };
        self.dynamic_view_with_libraries(plugin, installed, enabled, libraries)
            .await
    }

    pub(super) async fn dynamic_view_with_libraries(
        &self,
        plugin: &DiscoveredPlugin,
        installed: bool,
        enabled: bool,
        libraries: Option<&[StoredLibrary]>,
    ) -> Result<PluginView, PluginServiceError> {
        let runtime = self.supervisor.status(&plugin.manifest.id).await;
        let disabled_by_other_ip_provider = plugin.manifest.id == IP138_PLUGIN_ID
            && !self.installed_other_ip_location_plugins().await?.is_empty();
        let config_source = if plugin.manifest.config_fields.is_empty() {
            CONFIG_SOURCE_NONE.to_owned()
        } else {
            CONFIG_SOURCE_PLUGIN.to_owned()
        };
        let config_fields = self
            .config_fields_for_plugin_with_libraries(plugin, libraries)
            .await?;
        let mut stored_values = self.read_plugin_config(&plugin.manifest.id).await?;
        if is_chapter_detector_plugin(plugin) {
            stored_values.remove("libraryIds");
        }
        let config_values = normalize_plugin_config_for_fields(
            plugin,
            &config_fields,
            merge_default_config_values(&config_fields, stored_values),
        );
        let public_config_values = public_config_values(&config_fields, &config_values);
        // Notification fields describe one destination, not the installed provider, so their
        // requiredness is enforced when an administrator creates or updates a notification
        // destination. A provider without a destination yet is still selectable.
        let configured = is_notification_plugin(plugin)
            || config_fields.is_empty()
            || (validate_config_values(&config_fields, &config_values).is_ok()
                && validate_dynamic_plugin_config(plugin, &config_values).is_ok());
        let declared_host_api = plugin.manifest.permissions.host_api.clone();
        let granted_host_api = if installed && !declared_host_api.is_empty() {
            self.database
                .plugin_granted_host_api(&plugin.manifest.id)
                .await?
        } else {
            Vec::new()
        };
        let requires_permission_approval = !declared_host_api.is_empty()
            && declared_host_api
                .iter()
                .any(|permission| !granted_host_api.iter().any(|entry| entry == permission));
        let enabled = installed && enabled && !disabled_by_other_ip_provider;
        let available = enabled && configured && !requires_permission_approval;
        Ok(PluginView {
            id: plugin.manifest.id.clone(),
            name: plugin.manifest.name.clone(),
            description: plugin.manifest.description.clone().unwrap_or_default(),
            category: plugin.manifest.category.clone(),
            api_version: plugin.manifest.api_version,
            version: Some(plugin.manifest.version.clone()),
            runtime: Some(plugin.manifest.runtime.kind.clone()),
            provider_key: plugin.manifest.provider_key.clone(),
            capabilities: plugin.manifest.capabilities.clone(),
            subscribed_events: plugin.manifest.subscribed_events.clone(),
            declared_network_permissions: plugin.manifest.permissions.network.clone(),
            declared_host_api,
            granted_host_api,
            requires_permission_approval,
            status: if disabled_by_other_ip_provider {
                "DISABLED".to_owned()
            } else if runtime.running {
                "RUNNING".to_owned()
            } else if runtime.last_error.is_some() {
                "ERROR".to_owned()
            } else if enabled {
                "READY".to_owned()
            } else if installed {
                "DISABLED".to_owned()
            } else {
                "AVAILABLE".to_owned()
            },
            running: runtime.running,
            last_error: runtime.last_error,
            installed,
            enabled,
            configured,
            available,
            unavailable_reason: if disabled_by_other_ip_provider {
                Some("OTHER_IP_LOCATION_PLUGIN_INSTALLED".to_owned())
            } else if !installed {
                Some("NOT_INSTALLED".to_owned())
            } else if !enabled {
                Some("DISABLED".to_owned())
            } else if !configured {
                Some("NOT_CONFIGURED".to_owned())
            } else {
                None
            },
            configurable: !config_fields.is_empty(),
            config_fields,
            secret_field: plugin
                .manifest
                .secret_config_field()
                .filter(|_| is_notification_plugin(plugin))
                .cloned(),
            config_source,
            config_values: public_config_values,
            latest_version: None,
            update_available: false,
        })
    }

    pub(super) fn ensure_known_plugin(
        &self,
        plugin_id: &str,
        catalog: &PluginCatalog,
    ) -> Result<(), PluginServiceError> {
        if catalog.get(plugin_id).is_some() {
            Ok(())
        } else {
            Err(PluginServiceError::UnknownPlugin(plugin_id.to_owned()))
        }
    }

    pub(super) fn canonical_plugin_id(&self, plugin_id: &str, catalog: &PluginCatalog) -> String {
        let plugin_id = plugin_id.trim();
        if plugin_id == MEDIA_INFO_LEGACY_PLUGIN_ID {
            MEDIA_INFO_PLUGIN_ID.to_owned()
        } else if catalog.get(plugin_id).is_some() {
            plugin_id.to_owned()
        } else if let Some(plugin) = catalog.get_by_alias(plugin_id) {
            plugin.manifest.id.clone()
        } else if let Some(plugin) = catalog.get_by_provider_key(plugin_id) {
            plugin.manifest.id.clone()
        } else {
            plugin_id.to_owned()
        }
    }
}

pub(super) async fn discover_plugin_catalog(
    plugin_dir: PathBuf,
    preferred_plugin: Option<(String, String)>,
) -> Result<PluginCatalog, PluginServiceError> {
    tokio::task::spawn_blocking(move || match preferred_plugin {
        Some((plugin_id, plugin_version)) => {
            PluginCatalog::discover_prefer(&plugin_dir, &plugin_id, &plugin_version)
        }
        None => PluginCatalog::discover(&plugin_dir),
    })
    .await
    .map_err(|error| {
        PluginServiceError::ConfigIo(io::Error::other(format!(
            "plugin discovery task failed: {error}"
        )))
    })
}

pub(super) fn plugin_uses_library_options(plugin: &DiscoveredPlugin) -> bool {
    !is_chapter_detector_plugin(plugin)
        && plugin.manifest.config_fields.iter().any(|field| {
            field.options_source.as_deref() == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES)
        })
}

pub(super) fn normalize_plugin_config(
    plugin_id: &str,
    mut values: Map<String, Value>,
) -> Map<String, Value> {
    if plugin_id == THEINTRODB_CHAPTER_SOURCE_ID
        && values.get("schedule").and_then(Value::as_str) == Some("0 5 * * 0")
    {
        values.insert(
            "schedule".to_owned(),
            Value::String(DEFAULT_ONLINE_CHAPTER_DETECTION_SCHEDULE.to_owned()),
        );
    }
    if plugin_id != MEDIA_INFO_PLUGIN_ID {
        return values;
    }
    let legacy_include_ready = values.remove("includeReady");
    if !values.contains_key(MEDIA_INFO_EXISTING_INFO_POLICY_KEY) {
        if let Some(include_ready) = legacy_include_ready.and_then(|value| value.as_bool()) {
            let policy = if include_ready {
                MEDIA_INFO_EXISTING_INFO_POLICY_OVERWRITE
            } else {
                MEDIA_INFO_EXISTING_INFO_POLICY_SKIP
            };
            values.insert(
                MEDIA_INFO_EXISTING_INFO_POLICY_KEY.to_owned(),
                json!(policy),
            );
        }
    }
    values
}

pub(super) fn normalize_tmdb_language_values(
    values: &mut Map<String, Value>,
    fields: &[PluginConfigField],
) {
    let options = fields
        .iter()
        .find(|field| field.key == "preferredLanguage")
        .or_else(|| fields.iter().find(|field| field.key == "fallbackLanguages"))
        .map(|field| field.options.as_slice())
        .unwrap_or(&[]);
    if options.is_empty() {
        return;
    }
    if let Some(Value::String(value)) = values.get_mut("preferredLanguage") {
        let current = value.clone();
        if let Some(canonical) = canonical_tmdb_language_value(&current, options) {
            *value = canonical;
        }
    }
    let preferred_language = values
        .get("preferredLanguage")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(Value::Array(values_array)) = values.get_mut("fallbackLanguages") {
        let mut seen = HashSet::new();
        let normalized = values_array
            .drain(..)
            .map(|value| {
                if let Some(language) = value.as_str()
                    && let Some(canonical) = canonical_tmdb_language_value(language, options)
                {
                    return Value::String(canonical);
                }
                value
            })
            .filter(|value| {
                value.as_str().is_none_or(|language| {
                    preferred_language.as_deref() != Some(language)
                        && seen.insert(language.to_owned())
                })
            })
            .collect();
        *values_array = normalized;
    }
}

pub(super) fn canonical_tmdb_language_value(
    language: &str,
    options: &[PluginConfigOption],
) -> Option<String> {
    let language = language.trim();
    if let Some(option) = options.iter().find(|option| option.value == language) {
        return Some(option.value.clone());
    }
    let (language_code, region) = language.split_once('-')?;
    let canonical_code = if language_code.eq_ignore_ascii_case("zh") {
        match region {
            "CN" | "SG" => "zh-CN",
            "HK" | "TW" => "zh-TW",
            _ => return None,
        }
    } else {
        options
            .iter()
            .find(|option| {
                option
                    .value
                    .split_once('-')
                    .is_some_and(|(code, _)| code.eq_ignore_ascii_case(language_code))
            })?
            .value
            .as_str()
    };
    options
        .iter()
        .find(|option| option.value == canonical_code)
        .map(|option| option.value.clone())
}

pub(super) fn normalize_plugin_config_for_fields(
    plugin: &DiscoveredPlugin,
    fields: &[PluginConfigField],
    values: Map<String, Value>,
) -> Map<String, Value> {
    let mut values = normalize_plugin_config(&plugin.manifest.id, values);
    if plugin.manifest.id == TMDB_PLUGIN_ID {
        normalize_tmdb_language_values(&mut values, fields);
    }
    for field in fields {
        let is_library_selector = field.options_source.as_deref()
            == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES)
            || (is_danmaku_plugin(plugin) && field.key == "libraryIds");
        if !is_library_selector {
            continue;
        }
        let valid_ids = field
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<HashSet<_>>();
        if let Some(Value::Array(ids)) = values.get_mut(&field.key) {
            ids.retain(|value| value.as_str().is_some_and(|id| valid_ids.contains(id)));
        }
    }
    values
}

pub(super) fn validate_dynamic_plugin_config(
    plugin: &DiscoveredPlugin,
    values: &Map<String, Value>,
) -> Result<(), PluginServiceError> {
    if !is_danmaku_plugin(plugin) {
        return Ok(());
    }
    if !plugin
        .manifest
        .config_fields
        .iter()
        .any(|field| field.key == "providerBaseUrl")
    {
        return Ok(());
    }
    let provider_url = values
        .get("providerBaseUrl")
        .and_then(Value::as_str)
        .ok_or(PluginServiceError::InvalidConfig)?;
    crate::application::danmaku::validate_provider_base_url(provider_url)
        .map(|_| ())
        .map_err(|_| PluginServiceError::InvalidConfig)
}

pub(super) fn config_value_is_present(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(value)) => !value.trim().is_empty(),
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Bool(value)) => *value,
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

pub(super) fn media_info_schedule(
    values: &Map<String, Value>,
) -> Result<String, PluginServiceError> {
    let schedule = values
        .get("schedule")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_STRM_MEDIA_INFO_SCHEDULE)
        .trim();
    validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
    Ok(schedule.to_owned())
}

pub(super) fn danmaku_schedule(values: &Map<String, Value>) -> Result<String, PluginServiceError> {
    let schedule = values
        .get("schedule")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_DANMAKU_MATCH_SCHEDULE)
        .trim();
    validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
    Ok(schedule.to_owned())
}

pub(super) fn chapter_detector_settings_from_values(
    plugin: &DiscoveredPlugin,
    fields: &[PluginConfigField],
    values: &Map<String, Value>,
) -> Result<ChapterDetectorSettings, PluginServiceError> {
    let values = validate_config_values(fields, values)?;
    let default_schedule = if is_chapter_lookup_plugin(plugin) {
        DEFAULT_ONLINE_CHAPTER_DETECTION_SCHEDULE
    } else {
        DEFAULT_CHAPTER_DETECTION_SCHEDULE
    };
    let schedule = values
        .get("schedule")
        .and_then(Value::as_str)
        .unwrap_or(default_schedule)
        .trim();
    validate_cron(schedule).map_err(|_| PluginServiceError::InvalidConfig)?;
    let concurrency = values
        .get("concurrency")
        .and_then(Value::as_i64)
        .ok_or(PluginServiceError::InvalidConfig)?;
    let intro_window_seconds = values
        .get("introWindowSeconds")
        .and_then(Value::as_i64)
        .ok_or(PluginServiceError::InvalidConfig)?;
    let credits_window_seconds = values
        .get("creditsWindowSeconds")
        .and_then(Value::as_i64)
        .ok_or(PluginServiceError::InvalidConfig)?;
    let match_threshold = values
        .get("matchThreshold")
        .and_then(Value::as_i64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(PluginServiceError::InvalidConfig)?;
    Ok(ChapterDetectorSettings {
        concurrency,
        intro_window_seconds,
        credits_window_seconds,
        match_threshold,
        schedule: schedule.to_owned(),
    })
}

pub(super) fn optional_bool_config(
    values: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, PluginServiceError> {
    values
        .get(key)
        .map(Value::as_bool)
        .unwrap_or(Some(default))
        .ok_or(PluginServiceError::InvalidConfig)
}

pub(super) fn optional_i64_config(
    values: &Map<String, Value>,
    key: &str,
    default: i64,
    minimum: i64,
    maximum: i64,
) -> Result<i64, PluginServiceError> {
    let value = match values.get(key) {
        Some(value) => value.as_i64().ok_or(PluginServiceError::InvalidConfig)?,
        None => default,
    };
    (minimum..=maximum)
        .contains(&value)
        .then_some(value)
        .ok_or(PluginServiceError::InvalidConfig)
}

pub(super) fn remote_plugin_view(
    entry: &PluginStoreEntry,
    installed: bool,
    enabled: bool,
) -> PluginView {
    let enabled = installed && enabled;
    PluginView {
        id: entry.id.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        category: entry.category.clone(),
        api_version: PLUGIN_API_VERSION,
        version: Some(entry.version.clone()),
        runtime: (!entry.runtime.is_empty()).then(|| entry.runtime.clone()),
        provider_key: entry.provider_key.clone(),
        capabilities: entry.capabilities.clone(),
        subscribed_events: Vec::new(),
        declared_network_permissions: Vec::new(),
        declared_host_api: Vec::new(),
        granted_host_api: Vec::new(),
        requires_permission_approval: false,
        status: if enabled {
            "READY".to_owned()
        } else if installed {
            "DISABLED".to_owned()
        } else {
            "AVAILABLE".to_owned()
        },
        running: false,
        last_error: None,
        installed,
        enabled,
        configured: true,
        available: enabled,
        unavailable_reason: if !installed {
            Some("NOT_INSTALLED".to_owned())
        } else if !enabled {
            Some("DISABLED".to_owned())
        } else {
            None
        },
        configurable: false,
        config_fields: Vec::new(),
        secret_field: None,
        config_source: CONFIG_SOURCE_NONE.to_owned(),
        config_values: Map::new(),
        latest_version: Some(entry.version.clone()),
        update_available: false,
    }
}

pub(super) async fn remove_plugin_files(plugin: &DiscoveredPlugin) -> io::Result<()> {
    if plugin.is_archive {
        remove_directory_if_present(&plugin.root_path).await?;
        remove_file_if_present(&plugin.source_path).await?;
    } else {
        remove_directory_if_present(&plugin.source_path).await?;
    }
    Ok(())
}

pub(super) async fn remove_plugin_config(config_dir: &Path, plugin_id: &str) -> io::Result<()> {
    remove_file_if_present(&plugin_config_path(config_dir, plugin_id)).await?;
    if plugin_id == MEDIA_INFO_PLUGIN_ID {
        remove_file_if_present(&plugin_config_path(config_dir, MEDIA_INFO_LEGACY_PLUGIN_ID))
            .await?;
    }
    Ok(())
}

pub(super) async fn remove_directory_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) async fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn plugin_config_path(config_dir: &Path, plugin_id: &str) -> PathBuf {
    config_dir
        .join(PLUGIN_CONFIG_DIR)
        .join(format!("{plugin_id}.json"))
}

pub(super) fn merge_default_config_values(
    fields: &[PluginConfigField],
    stored: Map<String, Value>,
) -> Map<String, Value> {
    let mut values = Map::new();
    for field in fields {
        if let Some(default_value) = field.default_value.clone() {
            values.insert(field.key.clone(), default_value);
        }
    }
    values.extend(stored);
    values
}

pub(super) fn public_config_values(
    fields: &[PluginConfigField],
    values: &Map<String, Value>,
) -> Map<String, Value> {
    fields
        .iter()
        .filter(|field| !field.sensitive)
        .filter_map(|field| {
            values
                .get(&field.key)
                .cloned()
                .map(|value| (field.key.clone(), value))
        })
        .collect()
}

pub(super) fn validate_config_values(
    fields: &[PluginConfigField],
    values: &Map<String, Value>,
) -> Result<Map<String, Value>, PluginServiceError> {
    let allowed = fields
        .iter()
        .map(|field| field.key.as_str())
        .collect::<HashSet<_>>();
    if values.keys().any(|key| !allowed.contains(key.as_str())) {
        return Err(PluginServiceError::InvalidConfig);
    }
    let mut normalized = Map::new();
    for field in fields {
        let Some(value) = values.get(&field.key) else {
            if field.required {
                return Err(PluginServiceError::InvalidConfig);
            }
            continue;
        };
        match field.input_type.as_str() {
            "text" | "textarea" | "password" => {
                let Some(value) = value.as_str() else {
                    return Err(PluginServiceError::InvalidConfig);
                };
                if value.chars().count() > 4096 || (field.required && value.trim().is_empty()) {
                    return Err(PluginServiceError::InvalidConfig);
                }
            }
            "toggle" => {
                if !value.is_boolean() {
                    return Err(PluginServiceError::InvalidConfig);
                }
            }
            "number" => {
                let Some(value) = value.as_i64() else {
                    return Err(PluginServiceError::InvalidConfig);
                };
                if field.minimum.is_some_and(|minimum| value < minimum)
                    || field.maximum.is_some_and(|maximum| value > maximum)
                {
                    return Err(PluginServiceError::InvalidConfig);
                }
            }
            "select" => {
                if field.multiple {
                    let Some(values) = value.as_array() else {
                        return Err(PluginServiceError::InvalidConfig);
                    };
                    if field.required && values.is_empty() {
                        return Err(PluginServiceError::InvalidConfig);
                    }
                    if values
                        .iter()
                        .any(|value| !select_option_is_valid(field, value))
                    {
                        return Err(PluginServiceError::InvalidConfig);
                    }
                } else if !select_option_is_valid(field, value) {
                    return Err(PluginServiceError::InvalidConfig);
                }
            }
            "image" => {
                let Some(value) = value.as_str() else {
                    return Err(PluginServiceError::InvalidConfig);
                };
                if !is_valid_login_background_asset_id(value) {
                    return Err(PluginServiceError::InvalidConfig);
                }
            }
            _ => return Err(PluginServiceError::InvalidConfig),
        }
        normalized.insert(field.key.clone(), value.clone());
    }
    Ok(normalized)
}

pub(super) fn reject_direct_image_config_values(
    fields: &[PluginConfigField],
    values: &Map<String, Value>,
) -> Result<(), PluginServiceError> {
    if fields
        .iter()
        .any(|field| field.input_type == "image" && values.contains_key(&field.key))
    {
        return Err(PluginServiceError::InvalidConfig);
    }
    Ok(())
}

pub(super) fn login_background_asset_plugin_error(
    error: LoginBackgroundAssetError,
) -> PluginServiceError {
    PluginServiceError::ImageAsset(error)
}

pub(super) async fn remove_unreferenced_login_background_asset(
    assets: &LoginBackgroundAssetStore,
    uploaded: &StoredLoginBackgroundAsset,
) {
    if uploaded.created
        && let Err(error) = assets.remove(&uploaded.asset_id).await
    {
        tracing::warn!(%error, "failed to remove unreferenced login background asset");
    }
}

pub(super) fn select_option_is_valid(field: &PluginConfigField, value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|value| field.options.iter().any(|option| option.value == value))
}
