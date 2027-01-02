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

    /// Async initializer that discovers the plugin catalog and proxy bypass list on Tokio's
    /// blocking pool instead of running synchronous filesystem IO on core worker threads.
    pub async fn init(database: Database, config_dir: PathBuf) -> Result<Self, PluginServiceError> {
        Self::init_with_proxy(database, config_dir, None).await
    }

    /// Async initializer with an optional outbound network proxy URL.
    pub async fn init_with_proxy(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
    ) -> Result<Self, PluginServiceError> {
        let initial_catalog = discover_plugin_catalog(config_dir.join("plugins"), None).await?;
        let bypass_dir = config_dir.clone();
        let proxy_bypass = tokio::task::spawn_blocking(move || {
            crate::application::settings::read_plugin_proxy_bypass(&bypass_dir)
        })
        .await
        .map_err(|error| PluginServiceError::ConfigIo(io::Error::other(error.to_string())))?;
        let service = Self::build_with_catalog(
            database,
            config_dir,
            proxy_url,
            initial_catalog,
            proxy_bypass,
        );
        service.start_login_background_refresh_worker();
        Ok(service)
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

    /// Overrides the read-only directory scanned for bundled default plugins during initial setup.
    pub fn with_bundled_plugins_dir(mut self, bundled_plugins_dir: PathBuf) -> Self {
        self.bundled_plugins_dir = bundled_plugins_dir;
        self
    }

    /// Overrides the resolved metadata root directory used for `METADATA_ONLY` / mirrored sidecars.
    pub fn with_metadata_dir(mut self, metadata_dir: PathBuf) -> Self {
        self.host_api_handler.set_metadata_dir(metadata_dir.clone());
        self.metadata_dir = metadata_dir;
        self
    }

    pub(super) fn build_with_proxy(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
    ) -> Self {
        let mut initial_catalog = PluginCatalog::discover(&config_dir.join("plugins"));
        initial_catalog.merge_builtin_plugins(builtin::builtin_plugins());
        let proxy_bypass = crate::application::settings::read_plugin_proxy_bypass(&config_dir);
        Self::build_with_catalog(
            database,
            config_dir,
            proxy_url,
            initial_catalog,
            proxy_bypass,
        )
    }

    fn build_with_catalog(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
        initial_catalog: PluginCatalog,
        proxy_bypass: Vec<String>,
    ) -> Self {
        let metadata_dir = crate::application::metadata_paths::metadata_root(&config_dir);
        let bundled_plugins_dir = default_bundled_plugins_dir();
        let catalog = Arc::new(RwLock::new(Arc::new(initial_catalog)));
        let runtime_cache = Arc::new(RwLock::new(PluginRuntimeCache::default()));
        let task_tracker = Arc::new(host_api::PluginTaskTracker::default());
        let host_api_handler = Arc::new(host_api::PluginHostApiHandler::new(
            database.clone(),
            catalog.clone(),
            task_tracker.clone(),
            runtime_cache.clone(),
        ));
        host_api_handler.set_metadata_dir(metadata_dir.clone());
        let supervisor = PluginSupervisor::new_with_shared_catalog(catalog.clone())
            .with_config_dir(config_dir.clone())
            .with_network_proxy_url(proxy_url.clone())
            .with_proxy_bypass(proxy_bypass)
            .with_host_rpc_handler(host_api_handler.clone());
        let danmaku_call_timeout = Duration::from_secs(60).max(supervisor.call_timeout());
        let store = match PluginStore::new(config_dir.clone(), proxy_url.clone()) {
            Ok(store) => Some(store),
            Err(error) => {
                tracing::warn!(
                    %error,
                    proxy_configured = proxy_url.is_some(),
                    "failed to initialize plugin store client; remote plugin store will be unavailable"
                );
                None
            }
        };
        Self {
            database,
            config_dir: config_dir.clone(),
            metadata_dir,
            bundled_plugins_dir,
            proxy_url,
            catalog,
            runtime_cache,
            catalog_refresh_lock: Arc::new(Mutex::new(())),
            scraper_client_revision: Arc::new(AtomicU64::new(0)),
            dynamic_plugin_config_update_lock: Arc::new(Mutex::new(())),
            supervisor,
            builtin_logs: Arc::new(builtin::BuiltinPluginLogBuffer::default()),
            store,
            store_index_cache: Arc::new(RwLock::new(None)),
            store_index_fetch_lock: Arc::new(Mutex::new(())),
            icon_cache: Arc::new(Mutex::new(HashMap::new())),
            provider_cache: ProviderResponseCache::new(Some(
                config_dir.join("metadata/provider-responses.json"),
            )),
            login_background_refresh_notify: Arc::new(Notify::new()),
            login_background_refresh_worker:
                crate::application::background_loop::BackgroundLoopHandle::empty(),
            login_background_refresh_failures: Arc::new(Mutex::new(HashMap::new())),
            login_background_asset_upload_lock: Arc::new(Mutex::new(())),
            danmaku_call_timeout,
            task_tracker,
            host_api_handler,
            event_dispatch_semaphore: Arc::new(Semaphore::new(8)),
            probe_report_semaphore: Arc::new(Semaphore::new(16)),
            hexgate: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Loads the verified icon bytes for a plugin from its installed package (`manifest.icon`)
    /// or, if absent locally, from the configured plugin store index (`entry.icon_url`).
    pub async fn load_plugin_icon(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginIconAsset>, PluginServiceError> {
        let requested_id = plugin_id.trim();
        if requested_id.is_empty() {
            return Ok(None);
        }
        let catalog = self.catalog_snapshot().await;
        let canonical_id = self.canonical_plugin_id(requested_id, &catalog);
        if let Some(plugin) = catalog.get(&canonical_id)
            && !plugin.is_builtin()
            && let Some(icon_path) = plugin.icon_path.clone()
        {
            let root_path = plugin.root_path.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                let canonical_root = std::fs::canonicalize(&root_path).ok()?;
                let canonical_icon = std::fs::canonicalize(&icon_path).ok()?;
                if !canonical_icon.starts_with(&canonical_root) {
                    return None;
                }
                let metadata = std::fs::metadata(&canonical_icon).ok()?;
                if !metadata.is_file()
                    || metadata.len() == 0
                    || metadata.len()
                        > crate::application::plugin_protocol::MAX_PLUGIN_ICON_BYTES as u64
                {
                    return None;
                }
                let bytes = std::fs::read(&canonical_icon).ok()?;
                let content_type =
                    crate::application::plugin_protocol::detect_plugin_icon_content_type(&bytes)?;
                Some(PluginIconAsset {
                    bytes,
                    content_type,
                })
            })
            .await
            .map_err(|error| PluginServiceError::ConfigIo(io::Error::other(error.to_string())))?;
            if let Some(asset) = loaded {
                return Ok(Some(asset));
            }
        }

        // Check the TTL-bounded remote icon cache before fetching/inspecting the store index.
        let cache_key = canonical_id.clone();
        {
            let guard = self.icon_cache.lock().await;
            let cached = guard.get(&cache_key).or_else(|| {
                (requested_id != cache_key)
                    .then(|| guard.get(requested_id))
                    .flatten()
            });
            if let Some(cached) = cached
                && cached.loaded_at.elapsed() < PLUGIN_ICON_CACHE_TTL
            {
                return Ok(Some(cached.asset.clone()));
            }
        }

        let store_index = self.store_index().await;
        let store_entry = store_index
            .plugins
            .iter()
            .filter(|entry| !entry.is_hexgate_vfs())
            .find(|entry| {
                entry.id == canonical_id
                    || entry.id == requested_id
                    || entry
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(requested_id))
            });
        let Some(remote_url) = store_entry.and_then(|entry| entry.icon_url.clone()) else {
            return Ok(None);
        };
        {
            let guard = self.icon_cache.lock().await;
            if let Some(cached) = guard.get(&cache_key)
                && cached.source_url == remote_url
                && cached.loaded_at.elapsed() < PLUGIN_ICON_CACHE_TTL
            {
                return Ok(Some(cached.asset.clone()));
            }
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(None);
        };
        let (bytes, content_type) = match store.fetch_icon(&remote_url).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    plugin_id = %canonical_id,
                    %error,
                    "failed to fetch remote plugin store icon"
                );
                return Ok(None);
            }
        };
        let asset = PluginIconAsset {
            bytes,
            content_type,
        };
        {
            let mut guard = self.icon_cache.lock().await;
            if guard.len() >= MAX_CACHED_PLUGIN_ICONS && !guard.contains_key(&cache_key) {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.loaded_at)
                    .map(|(key, _)| key.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
            guard.insert(
                cache_key,
                CachedPluginIcon {
                    source_url: remote_url,
                    loaded_at: Instant::now(),
                    asset: asset.clone(),
                },
            );
        }
        Ok(Some(asset))
    }

    pub(crate) fn set_host_scan_trigger(
        &self,
        trigger: Option<Arc<dyn host_api::HostStrmScanTrigger>>,
    ) {
        self.host_api_handler.set_strm_scan_trigger(trigger);
    }

    pub(crate) fn set_host_metadata_searcher(
        &self,
        searcher: Option<Arc<dyn host_api::HostMetadataSearcher>>,
    ) {
        self.host_api_handler.set_metadata_searcher(searcher);
    }

    pub(crate) fn set_host_user_lifecycle(
        &self,
        bridge: Option<Arc<dyn host_api::HostUserLifecycleBridge>>,
    ) {
        self.host_api_handler.set_user_lifecycle(bridge);
    }

    pub(crate) fn set_host_notification_dispatcher(
        &self,
        dispatcher: Option<Arc<dyn host_api::HostNotificationDispatcher>>,
    ) {
        self.host_api_handler
            .set_notification_dispatcher(dispatcher);
    }

    pub(crate) fn set_host_runtime_config_reader(
        &self,
        reader: Option<Arc<dyn host_api::HostRuntimeConfigReader>>,
    ) {
        self.host_api_handler.set_runtime_config_reader(reader);
    }

    /// Lists dynamic UI mounts declared by all installed and enabled `ui.panel` plugins for `scope`.
    pub async fn list_active_ui_mounts(
        &self,
        scope: PluginUiMountScope,
    ) -> Result<Vec<ActivePluginUiMount>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut mounts = Vec::new();
        for plugin in &catalog.plugins {
            if !is_ui_panel_plugin(plugin) || plugin.manifest.ui_mounts.is_empty() {
                continue;
            }
            let matching_mounts: Vec<&PluginUiMount> = plugin
                .manifest
                .ui_mounts
                .iter()
                .filter(|mount| scope.matches_placement(&mount.placement))
                .collect();
            if matching_mounts.is_empty() {
                continue;
            }
            if self.cached_installation_status(&plugin.manifest.id).await? != Some(true) {
                continue;
            }
            let ui_base_url = scope.ui_base_url(&plugin.manifest.id);
            for mount in matching_mounts {
                mounts.push(ActivePluginUiMount {
                    plugin_id: plugin.manifest.id.clone(),
                    plugin_name: plugin.manifest.name.clone(),
                    mount: mount.clone(),
                    ui_base_url: ui_base_url.clone(),
                });
            }
        }
        mounts.sort_by(|a, b| {
            a.mount
                .order
                .unwrap_or(100)
                .cmp(&b.mount.order.unwrap_or(100))
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
                .then_with(|| a.mount.id.cmp(&b.mount.id))
        });
        Ok(mounts)
    }

    /// Proxies an admin UI HTTP request to an installed, enabled `ui.panel` plugin over its UDS.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_ui_http(
        &self,
        plugin_id: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<lux_plugin_supervisor::UdsHttpResponse, PluginServiceError> {
        self.proxy_ui_http_for_scope(
            PluginUiMountScope::Admin,
            plugin_id,
            method,
            sub_path,
            query,
            headers,
            body,
            max_response_bytes,
            timeout,
        )
        .await
    }

    /// Proxies an admin, user, or public UI HTTP request to an installed, enabled `ui.panel`
    /// plugin over its UDS, enforcing declared mount path isolation for non-admin scopes.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_ui_http_for_scope(
        &self,
        scope: PluginUiMountScope,
        plugin_id: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<lux_plugin_supervisor::UdsHttpResponse, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_ui_panel_plugin(plugin) {
            return Err(PluginServiceError::Unsupported(UI_PANEL_CAPABILITY));
        }
        if scope != PluginUiMountScope::Admin {
            let scoped_mounts: Vec<&PluginUiMount> = plugin
                .manifest
                .ui_mounts
                .iter()
                .filter(|mount| scope.matches_placement(&mount.placement))
                .collect();
            if scoped_mounts.is_empty() {
                return Err(PluginServiceError::Unsupported(UI_PANEL_CAPABILITY));
            }
            if !scoped_mounts
                .iter()
                .any(|mount| mount.matches_sub_path(sub_path))
            {
                return Err(PluginServiceError::InvalidRequest(
                    "path is outside the plugin's declared UI mount scope",
                ));
            }
        }
        let installed_enabled = self.cached_installation_status(&plugin_id).await?;
        if installed_enabled != Some(true) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        self.supervisor
            .proxy_ui_http(
                &plugin_id,
                method,
                sub_path,
                query,
                headers,
                body,
                max_response_bytes,
                timeout,
            )
            .await
            .map_err(PluginServiceError::Runtime)
    }

    /// Proxies a public webhook HTTP request to an installed, enabled `http.public_webhook`
    /// plugin over its UDS after verifying declared route prefix and HTTP method allowlist.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_webhook_http(
        &self,
        plugin_id: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<lux_plugin_supervisor::UdsHttpResponse, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if !is_public_webhook_plugin(plugin) {
            return Err(PluginServiceError::Unsupported(
                HTTP_PUBLIC_WEBHOOK_CAPABILITY,
            ));
        }
        if !plugin
            .manifest
            .public_webhooks
            .iter()
            .any(|webhook| webhook.matches_request(method.as_str(), sub_path))
        {
            return Err(PluginServiceError::InvalidRequest(
                "webhook path or method is not declared by this plugin",
            ));
        }
        let installed_enabled = self.cached_installation_status(&plugin_id).await?;
        if installed_enabled != Some(true) {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        self.supervisor
            .proxy_webhook_http(
                &plugin_id,
                method,
                sub_path,
                query,
                headers,
                body,
                max_response_bytes,
                timeout,
            )
            .await
            .map_err(PluginServiceError::Runtime)
    }

    async fn active_quota_charge_plugin_id(&self) -> Result<Option<String>, PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let mut candidates: Vec<&str> = catalog
            .plugins
            .iter()
            .filter(|plugin| is_quota_charge_hook_plugin(plugin))
            .map(|plugin| plugin.manifest.id.as_str())
            .collect();
        candidates.sort_unstable();
        for plugin_id in candidates {
            if self.cached_installation_status(plugin_id).await? == Some(true) {
                return Ok(Some(plugin_id.to_owned()));
            }
        }
        Ok(None)
    }

    /// Returns true when at least one `quota.charge_hook` plugin is currently installed & enabled.
    pub async fn has_active_quota_charge_plugin(&self) -> bool {
        matches!(self.active_quota_charge_plugin_id().await, Ok(Some(_)))
    }

    /// Invokes `quota.reserve` on the active `quota.charge_hook` plugin, returning `Ok(None)` when
    /// no quota charge plugin is installed and enabled.
    pub async fn quota_reserve(
        &self,
        request: QuotaReserveRpcRequest,
    ) -> Result<Option<QuotaReserveRpcResult>, PluginServiceError> {
        let Some(plugin_id) = self.active_quota_charge_plugin_id().await? else {
            return Ok(None);
        };
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .supervisor
            .call(&plugin_id, QUOTA_RESERVE_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let parsed: QuotaReserveRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        Ok(Some(parsed))
    }

    /// Invokes `quota.commit` on the active `quota.charge_hook` plugin, returning `Ok(None)` when
    /// no quota charge plugin is installed and enabled.
    pub async fn quota_commit(
        &self,
        request: QuotaCommitRpcRequest,
    ) -> Result<Option<QuotaCommitRpcResult>, PluginServiceError> {
        let Some(plugin_id) = self.active_quota_charge_plugin_id().await? else {
            return Ok(None);
        };
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .supervisor
            .call(&plugin_id, QUOTA_COMMIT_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let parsed: QuotaCommitRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        Ok(Some(parsed))
    }

    /// Invokes `quota.refund` on the active `quota.charge_hook` plugin, returning `Ok(None)` when
    /// no quota charge plugin is installed and enabled.
    pub async fn quota_refund(
        &self,
        request: QuotaRefundRpcRequest,
    ) -> Result<Option<QuotaRefundRpcResult>, PluginServiceError> {
        let Some(plugin_id) = self.active_quota_charge_plugin_id().await? else {
            return Ok(None);
        };
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .supervisor
            .call(&plugin_id, QUOTA_REFUND_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let parsed: QuotaRefundRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        Ok(Some(parsed))
    }

    /// Invokes `quota.balance` on the active `quota.charge_hook` plugin, returning `Ok(None)` when
    /// no quota charge plugin is installed and enabled.
    pub async fn quota_balance(
        &self,
        request: QuotaBalanceRpcRequest,
    ) -> Result<Option<QuotaBalanceRpcResult>, PluginServiceError> {
        let Some(plugin_id) = self.active_quota_charge_plugin_id().await? else {
            return Ok(None);
        };
        let params =
            serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
        let value = self
            .supervisor
            .call(&plugin_id, QUOTA_BALANCE_METHOD, params)
            .await
            .map_err(PluginServiceError::Runtime)?;
        let parsed: QuotaBalanceRpcResult =
            serde_json::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)?;
        Ok(Some(parsed))
    }

    pub(crate) fn set_hexgate(
        &self,
        hexgate: Option<crate::application::hexgate::EmbeddedHexgateHandle>,
    ) {
        if let Ok(mut guard) = self.hexgate.write() {
            *guard = hexgate.clone();
        }
        self.host_api_handler.set_hexgate(hexgate);
    }

    pub(crate) fn hexgate(&self) -> Option<crate::application::hexgate::EmbeddedHexgateHandle> {
        self.hexgate.read().ok().and_then(|guard| guard.clone())
    }

    pub fn current_edition(&self) -> &'static str {
        if self.hexgate().is_some() {
            LUX_EDITION_HEXGATE
        } else {
            LUX_EDITION_STANDARD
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

    /// Stops the login-background refresh loop and gracefully shuts down all running plugin
    /// processes so shutdown / online restart never leaves orphan child processes mid-request.
    pub(crate) async fn shutdown(&self) {
        self.login_background_refresh_worker.shutdown().await;
        self.supervisor.stop_all().await;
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

    pub(super) async fn catalog_snapshot(&self) -> Arc<PluginCatalog> {
        Arc::clone(&*self.catalog.read().await)
    }

    pub(super) async fn invalidate_installation_cache(&self, plugin_id: Option<&str>) {
        self.runtime_cache
            .write()
            .await
            .invalidate_installation_and_grants(plugin_id);
    }

    pub(super) async fn invalidate_config_cache(&self, plugin_id: Option<&str>) {
        self.runtime_cache
            .write()
            .await
            .invalidate_config(plugin_id);
    }

    pub(super) async fn invalidate_login_background_cache(&self, plugin_id: Option<&str>) {
        self.runtime_cache
            .write()
            .await
            .invalidate_login_background(plugin_id);
    }

    pub(crate) async fn invalidate_all_runtime_caches(&self) {
        self.runtime_cache.write().await.invalidate_all();
    }

    pub(super) async fn cached_installation_status(
        &self,
        plugin_id: &str,
    ) -> Result<Option<bool>, PluginServiceError> {
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            if let Some(status) = cache.get_installation_status(plugin_id) {
                return Ok(status);
            }
            cache.installation_generation
        };
        let status = self.database.plugin_installation_status(plugin_id).await?;
        let mut cache = self.runtime_cache.write().await;
        cache.insert_installation_status(plugin_id.to_owned(), status, observed_generation);
        Ok(status)
    }

    pub(super) async fn cached_installation_statuses(
        &self,
        plugin_ids: &[String],
    ) -> Result<HashMap<String, bool>, PluginServiceError> {
        if plugin_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut result = HashMap::with_capacity(plugin_ids.len());
        let mut missing = Vec::new();
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            for plugin_id in plugin_ids {
                match cache.get_installation_status(plugin_id) {
                    Some(Some(enabled)) => {
                        result.insert(plugin_id.clone(), enabled);
                    }
                    Some(None) => {}
                    None => {
                        if !missing.contains(plugin_id) {
                            missing.push(plugin_id.clone());
                        }
                    }
                }
            }
            cache.installation_generation
        };
        if missing.is_empty() {
            return Ok(result);
        }
        let fetched = self
            .database
            .list_plugin_installation_statuses_by_ids(&missing)
            .await?;
        for (plugin_id, enabled) in &fetched {
            result.insert(plugin_id.clone(), *enabled);
        }
        let mut cache = self.runtime_cache.write().await;
        if cache.installation_generation == observed_generation {
            for plugin_id in missing {
                let status = fetched.get(&plugin_id).copied();
                cache.insert_installation_status(plugin_id, status, observed_generation);
            }
        }
        Ok(result)
    }

    pub(super) async fn cached_granted_host_api(
        &self,
        plugin_id: &str,
    ) -> Result<Arc<[String]>, PluginServiceError> {
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            match cache.get_granted_host_api(plugin_id) {
                Ok(grants) => return Ok(grants),
                Err(generation) => generation,
            }
        };
        let grants = self.database.plugin_granted_host_api(plugin_id).await?;
        let shared: Arc<[String]> = Arc::from(grants);
        let mut cache = self.runtime_cache.write().await;
        cache.insert_granted_host_api(
            plugin_id.to_owned(),
            Arc::clone(&shared),
            observed_generation,
        );
        Ok(shared)
    }

    pub(super) async fn cached_granted_host_apis(
        &self,
        plugin_ids: &[String],
    ) -> Result<HashMap<String, Arc<[String]>>, PluginServiceError> {
        if plugin_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut result = HashMap::with_capacity(plugin_ids.len());
        let mut missing = Vec::new();
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            for plugin_id in plugin_ids {
                match cache.get_granted_host_api(plugin_id) {
                    Ok(grants) => {
                        result.insert(plugin_id.clone(), grants);
                    }
                    Err(_) => {
                        if !missing.contains(plugin_id) {
                            missing.push(plugin_id.clone());
                        }
                    }
                }
            }
            cache.grants_generation
        };
        if missing.is_empty() {
            return Ok(result);
        }
        let mut fetched = self
            .database
            .list_plugin_granted_host_api_by_ids(&missing)
            .await?;
        let mut shared_fetched: Vec<(String, Arc<[String]>)> = Vec::with_capacity(missing.len());
        for plugin_id in missing {
            let grants = fetched.remove(&plugin_id).unwrap_or_default();
            let shared: Arc<[String]> = Arc::from(grants);
            result.insert(plugin_id.clone(), Arc::clone(&shared));
            shared_fetched.push((plugin_id, shared));
        }
        let mut cache = self.runtime_cache.write().await;
        if cache.grants_generation == observed_generation {
            for (plugin_id, shared) in shared_fetched {
                cache.insert_granted_host_api(plugin_id, shared, observed_generation);
            }
        }
        Ok(result)
    }

    /// Returns `true` if at least one installed and enabled v2 plugin subscribes to `event_type`.
    ///
    /// Short-circuits in O(1) without touching the database whenever no discovered v2 plugin
    /// declares `events.subscribe` for `event_type`.
    pub(crate) async fn has_event_subscribers(&self, event_type: &str) -> bool {
        let catalog = self.catalog_snapshot().await;
        if !catalog.has_any_event_subscriber(event_type) {
            return false;
        }
        let subscriber_ids = catalog.event_subscriber_ids(event_type);
        match self.cached_installation_statuses(subscriber_ids).await {
            Ok(statuses) => subscriber_ids
                .iter()
                .any(|plugin_id| statuses.get(plugin_id).copied() == Some(true)),
            Err(_) => true,
        }
    }

    pub(super) async fn plugin_state(
        &self,
        plugin_id: &str,
    ) -> Result<(bool, bool), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let is_builtin = catalog
            .get(plugin_id)
            .is_some_and(DiscoveredPlugin::is_builtin);
        let status = self.cached_installation_status(plugin_id).await?;
        Ok(effective_plugin_installation_state(is_builtin, status))
    }

    pub async fn is_builtin_plugin(&self, plugin_id: &str) -> bool {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        catalog
            .get(&plugin_id)
            .is_some_and(DiscoveredPlugin::is_builtin)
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

pub(super) fn default_bundled_plugins_dir() -> PathBuf {
    if let Some(directory) =
        std::env::var_os(BUNDLED_PLUGINS_DIR_ENV).filter(|value| !value.is_empty())
    {
        return PathBuf::from(directory);
    }
    PathBuf::from(DEFAULT_BUNDLED_PLUGINS_DIR)
}

pub(super) fn effective_plugin_installation_state(
    is_builtin: bool,
    db_status: Option<bool>,
) -> (bool, bool) {
    if is_builtin {
        (true, db_status.unwrap_or(true))
    } else {
        (db_status.is_some(), db_status == Some(true))
    }
}

pub(super) async fn discover_raw_plugin_catalog(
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

pub(super) async fn discover_plugin_catalog(
    plugin_dir: PathBuf,
    preferred_plugin: Option<(String, String)>,
) -> Result<PluginCatalog, PluginServiceError> {
    let mut catalog = discover_raw_plugin_catalog(plugin_dir, preferred_plugin).await?;
    catalog.merge_builtin_plugins(builtin::builtin_plugins());
    Ok(catalog)
}
