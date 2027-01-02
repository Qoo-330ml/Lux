use super::*;

impl PluginService {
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
        let mut notification_plugins = catalog
            .plugins
            .iter()
            .filter(|plugin| is_notification_plugin(plugin))
            .collect::<Vec<_>>();
        notification_plugins.sort_by(|left, right| left.manifest.id.cmp(&right.manifest.id));
        let total = i64::try_from(notification_plugins.len()).unwrap_or(i64::MAX);
        let start = offset.max(0).min(total) as usize;
        let end = offset.max(0).saturating_add(limit.max(0)).min(total) as usize;
        let page_plugins = &notification_plugins[start..end];
        let plugin_ids = page_plugins
            .iter()
            .map(|plugin| plugin.manifest.id.clone())
            .collect::<Vec<_>>();
        let installation_statuses = self.cached_installation_statuses(&plugin_ids).await?;
        let grant_plugin_ids: Vec<String> = page_plugins
            .iter()
            .filter(|plugin| {
                installation_statuses.contains_key(&plugin.manifest.id)
                    && !plugin.manifest.permissions.host_api.is_empty()
            })
            .map(|plugin| plugin.manifest.id.clone())
            .collect();
        if !grant_plugin_ids.is_empty() {
            let _ = self.cached_granted_host_apis(&grant_plugin_ids).await?;
        }
        let mut library_options = None;
        let mut views = Vec::with_capacity(page_plugins.len());
        for plugin in page_plugins {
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
        Ok(PluginPage {
            edition: self.current_edition().to_owned(),
            plugins: views,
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
        enum ListPluginDescriptor<'a> {
            Local {
                plugin: &'a DiscoveredPlugin,
                store_entry: Option<&'a PluginStoreEntry>,
                installed: bool,
                enabled: bool,
            },
            Remote {
                entry: &'a PluginStoreEntry,
                installed: bool,
                enabled: bool,
            },
        }

        let current_edition = self.current_edition();
        let catalog = self.catalog_snapshot().await;
        let store_index = if installed_only {
            self.cached_store_index_or_fallback().await
        } else {
            self.store_index().await
        };
        let mut status_ids = Vec::with_capacity(catalog.plugins.len() + store_index.plugins.len());
        let mut status_id_set = HashSet::new();
        if !installed_only {
            for entry in &store_index.plugins {
                if entry.is_hexgate_vfs() {
                    continue;
                }
                if status_id_set.insert(entry.id.clone()) {
                    status_ids.push(entry.id.clone());
                }
            }
        }
        for plugin in &catalog.plugins {
            if status_id_set.insert(plugin.manifest.id.clone()) {
                status_ids.push(plugin.manifest.id.clone());
            }
        }
        let installation_statuses = self.cached_installation_statuses(&status_ids).await?;
        let mut descriptors =
            Vec::with_capacity(catalog.plugins.len() + store_index.plugins.len() + 1);
        let mut listed_ids = HashSet::new();
        for entry in &store_index.plugins {
            if entry.is_hexgate_vfs() {
                continue;
            }
            let local_plugin = catalog.get(&entry.id);
            let status = installation_statuses.get(&entry.id).copied();
            let (installed, enabled) = match local_plugin {
                Some(plugin) => effective_plugin_installation_state(plugin.is_builtin(), status),
                None => (false, false),
            };
            if installed_only && !installed {
                continue;
            }
            if let Some(plugin) = local_plugin {
                descriptors.push(ListPluginDescriptor::Local {
                    plugin,
                    store_entry: Some(entry),
                    installed,
                    enabled,
                });
            } else {
                descriptors.push(ListPluginDescriptor::Remote {
                    entry,
                    installed,
                    enabled,
                });
            }
            listed_ids.insert(entry.id.clone());
        }
        for plugin in &catalog.plugins {
            if listed_ids.contains(&plugin.manifest.id) {
                continue;
            }
            let status = installation_statuses.get(&plugin.manifest.id).copied();
            let (installed, enabled) =
                effective_plugin_installation_state(plugin.is_builtin(), status);
            if !installed_only || installed {
                descriptors.push(ListPluginDescriptor::Local {
                    plugin,
                    store_entry: None,
                    installed,
                    enabled,
                });
            }
        }
        let total = i64::try_from(descriptors.len()).unwrap_or(i64::MAX);
        let start = offset.max(0).min(total) as usize;
        let end = (offset.max(0).saturating_add(limit.max(0))).min(total) as usize;
        let page_descriptors = &descriptors[start..end];
        let grant_plugin_ids: Vec<String> = page_descriptors
            .iter()
            .filter_map(|descriptor| match descriptor {
                ListPluginDescriptor::Local {
                    plugin,
                    installed: true,
                    ..
                } if !plugin.manifest.permissions.host_api.is_empty() => {
                    Some(plugin.manifest.id.clone())
                }
                _ => None,
            })
            .collect();
        if !grant_plugin_ids.is_empty() {
            let _ = self.cached_granted_host_apis(&grant_plugin_ids).await?;
        }
        let mut library_options = None;
        let mut views = Vec::with_capacity(page_descriptors.len());
        for descriptor in page_descriptors {
            match descriptor {
                ListPluginDescriptor::Local {
                    plugin,
                    store_entry,
                    installed,
                    enabled,
                } => {
                    let mut view = self
                        .dynamic_view_with_library_options(
                            plugin,
                            *installed,
                            *enabled,
                            &mut library_options,
                        )
                        .await?;
                    if let Some(entry) = store_entry {
                        if plugin.is_builtin() {
                            view.latest_version = None;
                            view.update_available = false;
                        } else {
                            view.latest_version = Some(entry.version.clone());
                            view.update_available = *installed
                                && entry.supports_edition(current_edition)
                                && is_newer_version(&entry.version, &plugin.manifest.version);
                            if view.compatible_editions.is_empty()
                                && !entry.compatible_editions.is_empty()
                            {
                                view.compatible_editions = entry.compatible_editions.clone();
                                view.compatible = entry.supports_edition(current_edition);
                            }
                            if view.icon_url.is_none() && entry.icon_url.is_some() {
                                view.icon_url = Some(plugin_icon_endpoint_url(
                                    &view.id,
                                    view.version.as_deref().or(Some(entry.version.as_str())),
                                ));
                            }
                        }
                    }
                    views.push(view);
                }
                ListPluginDescriptor::Remote {
                    entry,
                    installed,
                    enabled,
                } => {
                    views.push(remote_plugin_view(
                        entry,
                        current_edition,
                        *installed,
                        *enabled,
                    ));
                }
            }
        }
        Ok(PluginPage {
            edition: current_edition.to_owned(),
            plugins: views,
            total,
            offset,
            limit,
        })
    }

    pub async fn install(&self, plugin_id: &str) -> Result<PluginInstall, PluginServiceError> {
        let requested_id = plugin_id.trim().to_owned();
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(&requested_id, &catalog);
        let mut cached_store_index: Option<Arc<PluginStoreIndex>> = None;
        let plugin_id = if catalog.get(&plugin_id).is_none() {
            let store_index = self.store_index().await;
            let resolved = store_index
                .plugins
                .iter()
                .filter(|entry| !entry.is_hexgate_vfs())
                .find(|entry| {
                    entry.id == plugin_id
                        || entry
                            .aliases
                            .iter()
                            .any(|alias| alias.eq_ignore_ascii_case(&plugin_id))
                })
                .map(|entry| entry.id.clone())
                .unwrap_or(plugin_id);
            cached_store_index = Some(store_index);
            resolved
        } else {
            plugin_id
        };
        if catalog
            .get(&plugin_id)
            .is_some_and(DiscoveredPlugin::is_builtin)
        {
            self.database
                .install_plugin_with_enabled(&plugin_id, true)
                .await?;
            self.invalidate_installation_cache(Some(&plugin_id)).await;
            if catalog.get(&plugin_id).is_some_and(is_media_probe_plugin) {
                self.sync_media_info_scheduled_task().await?;
            }
            let plugin = self.view_for_id(&plugin_id, true, true).await?;
            return Ok(PluginInstall {
                plugin,
                was_installed: true,
            });
        }
        let was_installed = self.database.has_plugin_installation(&plugin_id).await?;
        let current_edition = self.current_edition();
        if let Some(local_plugin) = catalog.get(&plugin_id) {
            if !local_plugin.is_builtin()
                && !local_plugin.manifest.supports_edition(current_edition)
            {
                return Err(PluginServiceError::IncompatibleEdition {
                    plugin_id: plugin_id.clone(),
                    current_edition: current_edition.to_owned(),
                    required_editions: local_plugin.manifest.compatible_editions.clone(),
                });
            }
        } else {
            let store_index = match cached_store_index {
                Some(index) => index,
                None => self.store_index().await,
            };
            let entry = store_index
                .plugins
                .iter()
                .filter(|entry| !entry.is_hexgate_vfs())
                .find(|entry| entry.id == plugin_id)
                .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
            if !entry.supports_edition(current_edition) {
                return Err(PluginServiceError::IncompatibleEdition {
                    plugin_id: plugin_id.clone(),
                    current_edition: current_edition.to_owned(),
                    required_editions: entry.compatible_editions.clone(),
                });
            }
            self.install_remote_package(entry, false).await?;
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
        self.invalidate_installation_cache(Some(&plugin_id)).await;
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

    /// Installs and enables the bundled TMDb metadata scraper plugin if available.
    ///
    /// Intended to be called once when a fresh Lux instance completes initial setup so new
    /// installations get TMDb scraping out of the box without network access, while existing
    /// installations (or users who later uninstall TMDb) are never forced to reinstall it.
    pub async fn install_bundled_default_tmdb(&self) -> Result<bool, PluginServiceError> {
        self.install_bundled_plugin(TMDB_PLUGIN_ID).await
    }

    /// Installs a pre-packaged plugin archive from the configured bundled plugins directory into
    /// `{config_dir}/plugins` and marks it installed in the database.
    ///
    /// Returns `Ok(true)` when the plugin is installed and enabled after the call, or `Ok(false)`
    /// when no matching valid bundled archive is present (or the plugin remains disabled).
    pub async fn install_bundled_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<bool, PluginServiceError> {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return Ok(false);
        }
        if let Some(enabled) = self.database.plugin_installation_status(plugin_id).await? {
            return Ok(enabled);
        }
        let candidates = find_bundled_plugin_archives(&self.bundled_plugins_dir, plugin_id)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        if candidates.is_empty() {
            return Ok(false);
        }
        if self.catalog_snapshot().await.get(plugin_id).is_none() {
            let mut staged = false;
            for archive_path in candidates {
                match self.stage_bundled_archive(plugin_id, &archive_path).await {
                    Ok(true) => {
                        staged = true;
                        break;
                    }
                    Ok(false) => continue,
                    Err(error) => {
                        tracing::warn!(
                            plugin_id,
                            path = %archive_path.display(),
                            %error,
                            "skipping invalid bundled plugin archive"
                        );
                    }
                }
            }
            if !staged {
                return Ok(false);
            }
        }
        let current_catalog = self.catalog_snapshot().await;
        let Some(plugin) = current_catalog.get(plugin_id) else {
            return Ok(false);
        };
        let requires_host_api_approval = !plugin.manifest.permissions.host_api.is_empty();
        let initial_enabled = if requires_host_api_approval {
            self.database
                .install_plugin_with_enabled(plugin_id, false)
                .await?;
            false
        } else {
            self.database.install_plugin(plugin_id).await?;
            true
        };
        self.invalidate_installation_cache(Some(plugin_id)).await;
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(plugin_id).await;
        if initial_enabled && is_login_background_plugin(plugin) {
            self.request_login_background_refresh();
        }
        if is_media_probe_plugin(plugin) {
            self.sync_media_info_scheduled_task().await?;
        } else if is_chapter_detector_plugin(plugin) {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        Ok(initial_enabled)
    }

    async fn stage_bundled_archive(
        &self,
        plugin_id: &str,
        archive_path: &Path,
    ) -> Result<bool, PluginServiceError> {
        let plugin_dir = self.config_dir.join("plugins");
        fs::create_dir_all(&plugin_dir)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        let validation_dir = self
            .config_dir
            .join(format!(".lux-plugin-validation-{}", Uuid::now_v7()));
        fs::create_dir_all(&validation_dir)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        let validation_archive = validation_dir.join("package.zip");
        if let Err(error) = fs::copy(archive_path, &validation_archive).await {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::ConfigIo(error));
        }
        let validation_catalog =
            match discover_raw_plugin_catalog(validation_dir.clone(), None).await {
                Ok(catalog) => catalog,
                Err(error) => {
                    let _ = fs::remove_dir_all(&validation_dir).await;
                    return Err(error);
                }
            };
        let Some(validated_plugin) = validation_catalog.get(plugin_id) else {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Ok(false);
        };
        if !validated_plugin
            .manifest
            .supports_edition(self.current_edition())
        {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Ok(false);
        }
        let version = validated_plugin.manifest.version.clone();
        let validated_extracted_root = validated_plugin.root_path.clone();
        let validated_manifest = validated_plugin.manifest.clone();
        let _catalog_refresh_guard = self.catalog_refresh_lock.lock().await;
        if self.catalog.read().await.get(plugin_id).is_some() {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Ok(true);
        }
        let destination = plugin_dir.join(format!("{plugin_id}-{version}.zip"));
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
        let promoted_plugin = match promote_validated_archive_plugin(
            &plugin_dir,
            &destination,
            &validated_extracted_root,
            validated_manifest,
        )
        .await
        {
            Ok(plugin) => plugin,
            Err(error) => {
                let _ = fs::remove_file(&destination).await;
                let _ = fs::remove_dir_all(&validation_dir).await;
                return Err(error);
            }
        };
        let _ = fs::remove_dir_all(&validation_dir).await;
        let mut next_catalog = (**self.catalog.read().await).clone();
        next_catalog.upsert_plugin(promoted_plugin);
        next_catalog.merge_builtin_plugins(builtin::builtin_plugins());
        *self.catalog.write().await = Arc::new(next_catalog);
        self.invalidate_all_runtime_caches().await;
        self.invalidate_scraper_client_cache();
        self.provider_cache.clear_provider(plugin_id).await;
        Ok(true)
    }

    pub async fn uninstall(&self, plugin_id: &str) -> Result<(), PluginServiceError> {
        let catalog = self.catalog_snapshot().await;
        let plugin_id = self.canonical_plugin_id(plugin_id, &catalog);
        self.ensure_known_plugin(&plugin_id, &catalog)?;
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if plugin.is_builtin() {
            return Err(PluginServiceError::BuiltinPluginCannotBeUninstalled(
                plugin_id,
            ));
        }
        if !self.database.has_plugin_installation(&plugin_id).await? {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }

        remove_plugin_config(&self.config_dir, &plugin_id)
            .await
            .map_err(PluginServiceError::ConfigIo)?;
        self.invalidate_config_cache(Some(&plugin_id)).await;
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
        self.invalidate_installation_cache(Some(&plugin_id)).await;
        self.invalidate_scraper_client_cache();
        if is_media_probe_plugin(plugin) {
            self.sync_media_info_scheduled_task().await?;
        } else if is_chapter_detector_plugin(plugin) {
            self.sync_chapter_detection_scheduled_tasks().await?;
        }
        self.sync_manifest_scheduled_tasks().await?;
        let mut next_catalog = (**self.catalog.read().await).clone();
        next_catalog.remove_plugin(&plugin_id);
        next_catalog.merge_builtin_plugins(builtin::builtin_plugins());
        *self.catalog.write().await = Arc::new(next_catalog);
        self.invalidate_all_runtime_caches().await;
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
            self.invalidate_config_cache(Some(&plugin_id)).await;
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
            self.invalidate_config_cache(Some(&plugin_id)).await;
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
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        if plugin.is_builtin() {
            return Err(PluginServiceError::NoUpdate);
        }
        if !self.database.has_plugin_installation(&plugin_id).await? {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let store_index = self.store_index_with_refresh(true).await;
        let entry = store_index
            .plugins
            .iter()
            .find(|entry| entry.id == plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let current_edition = self.current_edition();
        if !entry.supports_edition(current_edition) {
            return Err(PluginServiceError::IncompatibleEdition {
                plugin_id: plugin_id.clone(),
                current_edition: current_edition.to_owned(),
                required_editions: entry.compatible_editions.clone(),
            });
        }
        if !is_newer_version(&entry.version, &plugin.manifest.version) {
            return Err(PluginServiceError::NoUpdate);
        }
        self.install_remote_package(entry, true).await?;
        let current_catalog = self.catalog_snapshot().await;
        if let Some(updated_plugin) = current_catalog.get(&plugin_id)
            && !updated_plugin.manifest.permissions.host_api.is_empty()
        {
            let granted = self.cached_granted_host_api(&plugin_id).await?;
            let missing = updated_plugin
                .manifest
                .permissions
                .host_api
                .iter()
                .any(|permission| !granted.iter().any(|entry| entry == permission));
            if missing {
                self.database.set_plugin_enabled(&plugin_id, false).await?;
                self.invalidate_installation_cache(Some(&plugin_id)).await;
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
        let (_, enabled) = self.plugin_state(&plugin_id).await?;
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
        let (installed, _) = self.plugin_state(&plugin_id).await?;
        if !installed {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let declared_host_api = catalog
            .get(&plugin_id)
            .map(|plugin| plugin.manifest.permissions.host_api.clone())
            .unwrap_or_default();
        let grants_to_persist = if enabled && !declared_host_api.is_empty() {
            let existing = self.cached_granted_host_api(&plugin_id).await?;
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
        let is_builtin = catalog
            .get(&plugin_id)
            .is_some_and(DiscoveredPlugin::is_builtin);
        if is_builtin && grants_to_persist.is_none() {
            self.database
                .install_plugin_with_enabled(&plugin_id, enabled)
                .await?;
        } else {
            self.database
                .set_plugin_enabled_with_grants(&plugin_id, enabled, grants_to_persist.as_deref())
                .await?;
        }
        self.invalidate_installation_cache(Some(&plugin_id)).await;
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
        let plugin = catalog
            .get(&scraper_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(scraper_id.clone()))?;
        if !self.database.is_plugin_installed(&scraper_id).await? {
            return Err(PluginServiceError::Unavailable(scraper_id));
        }
        let availability = self.plugin_availability(plugin, true, true).await?;
        if plugin.manifest.category != PLUGIN_CATEGORY_SCRAPER || !availability.available {
            return Err(PluginServiceError::Unavailable(scraper_id));
        }
        // A `type: metadata` plugin without `metadata.search` cannot answer a single scraper call.
        // The ratings plugin is exactly that: read-only, in the SCRAPER category, and never a
        // metadata source for a library.
        if !crate::application::scraper::declares_metadata_search(&plugin.manifest.capabilities) {
            return Err(PluginServiceError::Unsupported(METADATA_SEARCH_CAPABILITY));
        }
        Ok(())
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
            tracing::warn!("plugin store client is unavailable; cannot save store sources");
            return Err(PluginServiceError::Store(
                PluginStoreError::StoreUnavailable,
            ));
        };
        let saved = store
            .save_sources(sources)
            .await
            .map_err(PluginServiceError::Store)?;
        *self.store_index_cache.write().await = None;
        self.icon_cache.lock().await.clear();
        Ok(saved)
    }

    /// Returns merged Hexgate VFS plugin entries (`vfs_storage` / `vfs_source` / `vfs_downloader`)
    /// from all configured Lux plugin store sources, sharing the `store_index` cache.
    pub async fn hexgate_store_entries(&self) -> Vec<hexgate_core::HostHexgateStoreEntry> {
        let store_index = self.store_index().await;
        extract_hexgate_store_entries(&store_index)
    }

    pub(super) async fn store_index(&self) -> Arc<PluginStoreIndex> {
        self.store_index_with_refresh(false).await
    }

    pub(super) async fn store_index_with_refresh(
        &self,
        force_refresh: bool,
    ) -> Arc<PluginStoreIndex> {
        if !force_refresh {
            let guard = self.store_index_cache.read().await;
            if let Some((loaded_at, cached)) = guard.as_ref()
                && loaded_at.elapsed() < PLUGIN_STORE_INDEX_CACHE_TTL
            {
                return Arc::clone(cached);
            }
        }
        let _fetch_guard = self.store_index_fetch_lock.lock().await;
        if !force_refresh {
            let guard = self.store_index_cache.read().await;
            if let Some((loaded_at, cached)) = guard.as_ref()
                && loaded_at.elapsed() < PLUGIN_STORE_INDEX_CACHE_TTL
            {
                return Arc::clone(cached);
            }
        }
        let fetched = Arc::new(self.fetch_store_index_uncached().await);
        *self.store_index_cache.write().await = Some((Instant::now(), Arc::clone(&fetched)));
        fetched
    }

    /// Returns a cached store index immediately for `installed_only` listings so installed-plugin
    /// management never stalls waiting on outbound HTTPS store availability.
    async fn cached_store_index_or_fallback(&self) -> Arc<PluginStoreIndex> {
        let cached_entry = {
            let guard = self.store_index_cache.read().await;
            guard
                .as_ref()
                .map(|(loaded_at, index)| (*loaded_at, Arc::clone(index)))
        };
        if let Some((loaded_at, index)) = cached_entry {
            if loaded_at.elapsed() >= PLUGIN_STORE_INDEX_CACHE_TTL {
                self.spawn_store_index_background_refresh(true);
            }
            return index;
        }
        if self.store.is_none() {
            return Arc::new(empty_store_index());
        }
        self.spawn_store_index_background_refresh(false);
        Arc::new(PluginStore::default_index().unwrap_or_else(|_| empty_store_index()))
    }

    fn spawn_store_index_background_refresh(&self, force_refresh: bool) {
        if self.store.is_none() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            let _ = service.store_index_with_refresh(force_refresh).await;
        });
    }

    async fn fetch_store_index_uncached(&self) -> PluginStoreIndex {
        let Some(store) = self.store.as_ref() else {
            tracing::warn!(
                "plugin store client is unavailable; returning empty remote store index"
            );
            return empty_store_index();
        };
        let results = store.fetch_catalogs().await;
        let total = results.len();
        let mut failed = 0;
        let mut catalogs = Vec::with_capacity(total);
        for (source, result) in results {
            match result {
                Ok(index) => catalogs.push(index),
                Err(error)
                    if source == crate::application::plugin_store::DEFAULT_PLUGIN_STORE_URL =>
                {
                    failed += 1;
                    tracing::warn!(
                        %source,
                        %error,
                        "default plugin store catalog fetch failed; falling back to embedded catalog"
                    );
                    if let Ok(index) = PluginStore::default_index() {
                        catalogs.push(index);
                    }
                }
                Err(error) => {
                    failed += 1;
                    tracing::warn!(%source, %error, "plugin store catalog fetch failed");
                }
            }
        }
        if failed > 0 {
            tracing::warn!(
                failed,
                total,
                "one or more plugin store catalog fetches failed"
            );
        }
        merge_catalogs(catalogs)
    }

    pub(super) async fn install_remote_package(
        &self,
        entry: &PluginStoreEntry,
        stop_running: bool,
    ) -> Result<(), PluginServiceError> {
        let Some(store) = self.store.as_ref() else {
            tracing::warn!(
                plugin_id = %entry.id,
                version = %entry.version,
                "plugin store client is unavailable; cannot download remote package"
            );
            return Err(PluginServiceError::Store(
                PluginStoreError::StoreUnavailable,
            ));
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
        let validation_catalog =
            match discover_raw_plugin_catalog(validation_dir.clone(), None).await {
                Ok(catalog) => catalog,
                Err(error) => {
                    let _ = fs::remove_dir_all(&validation_dir).await;
                    return Err(error);
                }
            };
        let Some(validated_plugin) = validation_catalog.get(&entry.id) else {
            tracing::warn!(
                plugin_id = %entry.id,
                version = %entry.version,
                failures = ?validation_catalog.failures,
                discovered_ids = ?validation_catalog
                    .plugins
                    .iter()
                    .map(|plugin| plugin.manifest.id.as_str())
                    .collect::<Vec<_>>(),
                "downloaded plugin archive failed Lux manifest validation"
            );
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::Store(PluginStoreError::InvalidPackage));
        };
        if validated_plugin.manifest.version != entry.version {
            tracing::warn!(
                plugin_id = %entry.id,
                expected_version = %entry.version,
                discovered_version = %validated_plugin.manifest.version,
                "installed plugin archive did not match expected catalog version"
            );
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::Store(PluginStoreError::InvalidPackage));
        }
        let current_edition = self.current_edition();
        if !validated_plugin.manifest.supports_edition(current_edition) {
            let _ = fs::remove_dir_all(&validation_dir).await;
            return Err(PluginServiceError::IncompatibleEdition {
                plugin_id: entry.id.clone(),
                current_edition: current_edition.to_owned(),
                required_editions: validated_plugin.manifest.compatible_editions.clone(),
            });
        }
        let validated_extracted_root = validated_plugin.root_path.clone();
        let validated_manifest = validated_plugin.manifest.clone();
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
        // Promote the already-validated `.extracted/{id}-{version}` directory directly into
        // `plugins/.extracted/` and incrementally update the catalog without wiping or
        // re-extracting untouched plugins.
        let promoted_plugin = match promote_validated_archive_plugin(
            &plugin_dir,
            &destination,
            &validated_extracted_root,
            validated_manifest,
        )
        .await
        {
            Ok(plugin) => plugin,
            Err(error) => {
                let _ = fs::remove_file(&destination).await;
                let _ = fs::remove_dir_all(&validation_dir).await;
                return Err(error);
            }
        };
        let target_extracted_root = promoted_plugin.root_path.clone();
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
                && path != destination
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_plugin_archive_filename(name, &entry.id))
            {
                let _ = fs::remove_file(path).await;
            }
        }
        let extracted_base = plugin_dir.join(".extracted");
        if let Ok(mut extracted_entries) = fs::read_dir(&extracted_base).await {
            while let Ok(Some(entry_result)) = extracted_entries.next_entry().await {
                let path = entry_result.path();
                if path != target_extracted_root
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| is_plugin_extracted_dir_name(name, &entry.id))
                {
                    let _ = remove_directory_if_present(&path).await;
                }
            }
        }
        let _ = fs::remove_dir_all(&validation_dir).await;
        let mut next_catalog = (**self.catalog.read().await).clone();
        next_catalog.upsert_plugin(promoted_plugin);
        next_catalog.merge_builtin_plugins(builtin::builtin_plugins());
        *self.catalog.write().await = Arc::new(next_catalog);
        self.invalidate_all_runtime_caches().await;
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
        let installation_statuses = self.cached_installation_statuses(&candidate_ids).await?;
        for plugin_id in candidate_ids {
            if installation_statuses.get(&plugin_id) == Some(&true) {
                plugin_ids.push(plugin_id);
            }
        }
        Ok(plugin_ids)
    }

    /// Lightweight availability check for hot paths that only need `configured` / `available`.
    ///
    /// Avoids `supervisor.status()`, `PluginView` allocations, redundant `list_libraries()` DB
    /// queries (when library-selector fields are optional multi-selects), and disk re-parses, and
    /// caches the result in [`PluginRuntimeCache`] keyed by config stamp and generation counters.
    pub(super) async fn plugin_availability(
        &self,
        plugin: &DiscoveredPlugin,
        installed: bool,
        enabled: bool,
    ) -> Result<PluginAvailability, PluginServiceError> {
        if !installed || !enabled {
            return Ok(PluginAvailability {
                configured: false,
                available: false,
            });
        }
        let needs_config_stamp = !is_notification_plugin(plugin)
            && (!plugin.manifest.config_fields.is_empty() || is_media_probe_plugin(plugin));
        let fast_ttl = if needs_config_stamp {
            PLUGIN_CONFIG_STAT_TTL
        } else {
            PLUGIN_RUNTIME_CACHE_TTL
        };
        {
            let cache = self.runtime_cache.read().await;
            if let Some(availability) =
                cache.get_fresh_availability_without_stat(&plugin.manifest.id, fast_ttl)
            {
                return Ok(availability);
            }
        }
        let config_stamp = if needs_config_stamp {
            Some(config_file_stamp(&self.config_dir, &plugin.manifest.id).await?)
        } else {
            None
        };
        let observed_generations = {
            let cache = self.runtime_cache.read().await;
            match cache.get_availability(&plugin.manifest.id, config_stamp) {
                Ok(availability) => {
                    let generations = (
                        cache.config_generation,
                        cache.installation_generation,
                        cache.grants_generation,
                    );
                    drop(cache);
                    self.runtime_cache.write().await.touch_availability(
                        &plugin.manifest.id,
                        config_stamp,
                        generations,
                    );
                    return Ok(availability);
                }
                Err(generations) => generations,
            }
        };

        let disabled_by_other_ip_provider = plugin.manifest.id == IP138_PLUGIN_ID
            && !self.installed_other_ip_location_plugins().await?.is_empty();
        let availability = if disabled_by_other_ip_provider {
            PluginAvailability {
                configured: false,
                available: false,
            }
        } else {
            let configured = if is_notification_plugin(plugin) {
                true
            } else {
                let mut fields = base_config_fields_for_plugin(plugin);
                if fields.is_empty() {
                    true
                } else {
                    if config_fields_require_libraries_for_validation(plugin, &fields) {
                        let libraries = self.database.list_libraries().await?;
                        populate_library_options(plugin, &mut fields, &libraries);
                    }
                    let cached_values = self.read_plugin_config_cached(&plugin.manifest.id).await?;
                    let mut stored_values = (*cached_values).clone();
                    if is_chapter_detector_plugin(plugin) {
                        stored_values.remove("libraryIds");
                    }
                    let config_values = normalize_plugin_config_for_fields(
                        plugin,
                        &fields,
                        merge_default_config_values(&fields, stored_values),
                    );
                    validate_config_values(&fields, &config_values).is_ok()
                        && validate_dynamic_plugin_config(plugin, &config_values).is_ok()
                }
            };
            let declared_host_api = &plugin.manifest.permissions.host_api;
            let requires_permission_approval = if !declared_host_api.is_empty() {
                let granted_host_api = self.cached_granted_host_api(&plugin.manifest.id).await?;
                declared_host_api
                    .iter()
                    .any(|permission| !granted_host_api.iter().any(|entry| entry == permission))
            } else {
                false
            };
            PluginAvailability {
                configured,
                available: configured && !requires_permission_approval,
            }
        };
        self.runtime_cache.write().await.insert_availability(
            plugin.manifest.id.clone(),
            availability,
            config_stamp,
            observed_generations,
        );
        Ok(availability)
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
        let (public_config_values, configured) = if config_fields.is_empty() {
            (Map::new(), true)
        } else {
            let mut stored_values = self.read_plugin_config(&plugin.manifest.id).await?;
            if is_chapter_detector_plugin(plugin) {
                stored_values.remove("libraryIds");
            }
            let config_values = normalize_plugin_config_for_fields(
                plugin,
                &config_fields,
                merge_default_config_values(&config_fields, stored_values),
            );
            let public_values = public_config_values(&config_fields, &config_values);
            // Notification fields describe one destination, not the installed provider, so their
            // requiredness is enforced when an administrator creates or updates a notification
            // destination. A provider without a destination yet is still selectable.
            let configured = is_notification_plugin(plugin)
                || (validate_config_values(&config_fields, &config_values).is_ok()
                    && validate_dynamic_plugin_config(plugin, &config_values).is_ok());
            (public_values, configured)
        };
        let declared_host_api = plugin.manifest.permissions.host_api.clone();
        let granted_host_api = if installed && !declared_host_api.is_empty() {
            self.cached_granted_host_api(&plugin.manifest.id)
                .await?
                .to_vec()
        } else {
            Vec::new()
        };
        let requires_permission_approval = !declared_host_api.is_empty()
            && declared_host_api
                .iter()
                .any(|permission| !granted_host_api.iter().any(|entry| entry == permission));
        let enabled = installed && enabled && !disabled_by_other_ip_provider;
        let available = enabled && configured && !requires_permission_approval;
        let is_builtin = plugin.is_builtin();
        let current_edition = self.current_edition();
        let compatible = is_builtin || plugin.manifest.supports_edition(current_edition);
        let running = if is_builtin { enabled } else { runtime.running };
        let last_error = if is_builtin { None } else { runtime.last_error };
        Ok(PluginView {
            id: plugin.manifest.id.clone(),
            name: plugin.manifest.name.clone(),
            description: plugin.manifest.description.clone().unwrap_or_default(),
            icon_url: plugin.icon_path.as_ref().map(|_| {
                plugin_icon_endpoint_url(&plugin.manifest.id, Some(&plugin.manifest.version))
            }),
            category: plugin.manifest.category.clone(),
            api_version: plugin.manifest.api_version,
            version: Some(plugin.manifest.version.clone()),
            runtime: Some(plugin.manifest.runtime.kind.clone()),
            provider_key: plugin.manifest.provider_key.clone(),
            compatible_editions: plugin.manifest.compatible_editions.clone(),
            compatible,
            capabilities: plugin.manifest.capabilities.clone(),
            has_ui_panel: is_ui_panel_plugin(plugin),
            ui_panel: is_ui_panel_plugin(plugin)
                .then(|| plugin.manifest.ui_panel.clone())
                .flatten(),
            ui_mounts: if is_ui_panel_plugin(plugin) {
                plugin.manifest.ui_mounts.clone()
            } else {
                Vec::new()
            },
            public_webhooks: if is_public_webhook_plugin(plugin) {
                plugin.manifest.public_webhooks.clone()
            } else {
                Vec::new()
            },
            subscribed_events: plugin.manifest.subscribed_events.clone(),
            declared_network_permissions: plugin.manifest.permissions.network.clone(),
            declared_host_api,
            granted_host_api,
            requires_permission_approval,
            status: if disabled_by_other_ip_provider {
                "DISABLED".to_owned()
            } else if running {
                "RUNNING".to_owned()
            } else if last_error.is_some() {
                "ERROR".to_owned()
            } else if enabled {
                "READY".to_owned()
            } else if installed {
                "DISABLED".to_owned()
            } else {
                "AVAILABLE".to_owned()
            },
            running,
            last_error,
            installed,
            enabled,
            configured,
            available,
            unavailable_reason: if disabled_by_other_ip_provider {
                Some("OTHER_IP_LOCATION_PLUGIN_INSTALLED".to_owned())
            } else if !installed && !compatible {
                Some("INCOMPATIBLE_EDITION".to_owned())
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
            builtin: is_builtin,
            uninstallable: !is_builtin,
        })
    }
}

pub(super) fn remote_plugin_view(
    entry: &PluginStoreEntry,
    current_edition: &str,
    installed: bool,
    enabled: bool,
) -> PluginView {
    let enabled = installed && enabled;
    let compatible = entry.supports_edition(current_edition);
    PluginView {
        id: entry.id.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        icon_url: entry
            .icon_url
            .as_ref()
            .map(|_| plugin_icon_endpoint_url(&entry.id, Some(&entry.version))),
        category: entry.category.clone(),
        api_version: PLUGIN_API_VERSION,
        version: Some(entry.version.clone()),
        runtime: (!entry.runtime.is_empty()).then(|| entry.runtime.clone()),
        provider_key: entry.provider_key.clone(),
        compatible_editions: entry.compatible_editions.clone(),
        compatible,
        capabilities: entry.capabilities.clone(),
        has_ui_panel: entry
            .capabilities
            .iter()
            .any(|cap| cap == UI_PANEL_CAPABILITY),
        ui_panel: None,
        ui_mounts: Vec::new(),
        public_webhooks: Vec::new(),
        subscribed_events: Vec::new(),
        declared_network_permissions: Vec::new(),
        declared_host_api: Vec::new(),
        granted_host_api: Vec::new(),
        requires_permission_approval: false,
        status: if enabled {
            "READY".to_owned()
        } else if installed {
            "DISABLED".to_owned()
        } else if !compatible {
            "INCOMPATIBLE".to_owned()
        } else {
            "AVAILABLE".to_owned()
        },
        running: false,
        last_error: None,
        installed,
        enabled,
        configured: true,
        available: enabled,
        unavailable_reason: if !installed && !compatible {
            Some("INCOMPATIBLE_EDITION".to_owned())
        } else if !installed {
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
        builtin: false,
        uninstallable: true,
    }
}

pub(super) fn plugin_icon_endpoint_url(plugin_id: &str, version: Option<&str>) -> String {
    let mut url = format!("/api/v1/admin/plugins/{plugin_id}/icon");
    if let Some(version) = version.map(str::trim).filter(|value| !value.is_empty()) {
        let encoded_version = version.replace('+', "%2B");
        url.push_str("?v=");
        url.push_str(&encoded_version);
    }
    url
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

async fn find_bundled_plugin_archives(
    bundled_dir: &Path,
    plugin_id: &str,
) -> io::Result<Vec<PathBuf>> {
    let mut entries = match fs::read_dir(bundled_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let exact_name = format!("{plugin_id}.zip");
    let prefix = format!("{plugin_id}-");
    let mut candidates = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path).await else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let matches_plugin = file_name == exact_name
            || (file_name.starts_with(&prefix) && path.extension().is_some_and(|ext| ext == "zip"));
        if matches_plugin {
            candidates.push(path);
        }
    }
    candidates.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    Ok(candidates)
}

fn empty_store_index() -> PluginStoreIndex {
    PluginStoreIndex {
        format_version: 1,
        hexgate_registry: None,
        plugins: Vec::new(),
    }
}

fn is_valid_hexgate_short_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn resolve_hexgate_short_id(entry: &PluginStoreEntry) -> Option<String> {
    for alias in &entry.aliases {
        let normalized = hexgate_core::normalize_plugin_id(alias);
        if is_valid_hexgate_short_id(&normalized) {
            return Some(normalized);
        }
    }
    let normalized = hexgate_core::normalize_plugin_id(&entry.id);
    if is_valid_hexgate_short_id(&normalized) {
        return Some(normalized);
    }
    None
}

fn resolve_hexgate_category(entry: &PluginStoreEntry) -> &'static str {
    let plugin_type = entry.plugin_type.trim();
    let category = entry.category.trim();
    if plugin_type.eq_ignore_ascii_case(crate::application::plugin_protocol::PLUGIN_TYPE_VFS_SOURCE)
        || category
            .eq_ignore_ascii_case(crate::application::plugin_protocol::PLUGIN_CATEGORY_SOURCE)
    {
        "source"
    } else if plugin_type
        .eq_ignore_ascii_case(crate::application::plugin_protocol::PLUGIN_TYPE_VFS_DOWNLOADER)
        || category
            .eq_ignore_ascii_case(crate::application::plugin_protocol::PLUGIN_CATEGORY_DOWNLOADER)
    {
        "downloader"
    } else {
        "storage"
    }
}

pub(crate) fn extract_hexgate_store_entries(
    index: &PluginStoreIndex,
) -> Vec<hexgate_core::HostHexgateStoreEntry> {
    let mut entries: Vec<hexgate_core::HostHexgateStoreEntry> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();

    for entry in &index.plugins {
        if !entry.is_hexgate_vfs() {
            continue;
        }
        let manifest_url = entry
            .manifest_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if manifest_url.is_none() && entry.packages.is_empty() {
            continue;
        }
        let Some(short_id) = resolve_hexgate_short_id(entry) else {
            continue;
        };
        let display_name = if entry.name.trim().is_empty() {
            short_id.clone()
        } else {
            entry.name.trim().to_owned()
        };
        let icon_url = entry
            .icon_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|_| plugin_icon_endpoint_url(&entry.id, Some(&entry.version)));
        let packages = entry
            .packages
            .iter()
            .map(|pkg| hexgate_core::HostHexgateStorePackage {
                platform: pkg.platform.clone(),
                arch: pkg.arch.clone(),
                package_url: pkg.package_url.clone(),
                sha256: pkg.sha256.clone(),
            })
            .collect();
        let converted = hexgate_core::HostHexgateStoreEntry {
            id: short_id.clone(),
            unified_id: entry.id.clone(),
            category: resolve_hexgate_category(entry).to_owned(),
            display_name,
            description: entry.description.clone(),
            version: entry.version.clone(),
            manifest_url,
            icon_url,
            compatible_editions: entry.compatible_editions.clone(),
            packages,
        };

        if let Some(&pos) = positions.get(&short_id) {
            if is_newer_version(&converted.version, &entries[pos].version) {
                entries[pos] = converted;
            }
        } else {
            positions.insert(short_id, entries.len());
            entries.push(converted);
        }
    }

    entries
}

async fn promote_validated_archive_plugin(
    plugin_dir: &Path,
    destination: &Path,
    validated_extracted_root: &Path,
    manifest: crate::application::plugin_protocol::PluginManifest,
) -> Result<DiscoveredPlugin, PluginServiceError> {
    let extracted_base = plugin_dir.join(".extracted");
    fs::create_dir_all(&extracted_base)
        .await
        .map_err(PluginServiceError::ConfigIo)?;
    let target_extracted = extracted_base.join(format!("{}-{}", manifest.id, manifest.version));
    remove_directory_if_present(&target_extracted)
        .await
        .map_err(PluginServiceError::ConfigIo)?;
    let moved_extracted = fs::rename(validated_extracted_root, &target_extracted)
        .await
        .is_ok();
    let archive_path = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if moved_extracted {
            crate::application::plugin_runtime::finalize_promoted_archive_plugin(
                &archive_path,
                &target_extracted,
                manifest,
            )
        } else {
            crate::application::plugin_runtime::discover_single_archive(&archive_path)
        }
    })
    .await
    .map_err(|error| {
        PluginServiceError::ConfigIo(io::Error::other(format!(
            "plugin promotion task failed: {error}"
        )))
    })?
    .map_err(|error| {
        tracing::warn!(%error, "failed to finalize promoted plugin archive");
        PluginServiceError::Store(PluginStoreError::InvalidPackage)
    })
}

fn is_plugin_extracted_dir_name(dir_name: &str, plugin_id: &str) -> bool {
    let Some(version) = dir_name
        .strip_prefix(plugin_id)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    is_valid_archive_semver(version)
}

fn is_plugin_archive_filename(file_name: &str, plugin_id: &str) -> bool {
    let Some(version) = file_name
        .strip_prefix(plugin_id)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".zip"))
    else {
        return false;
    };
    is_valid_archive_semver(version)
}

fn is_valid_archive_semver(value: &str) -> bool {
    let (core_and_pre, build) = match value.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (value, None),
    };
    if let Some(build) = build
        && (build.is_empty()
            || !build.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
    {
        return false;
    }
    let (core, prerelease) = match core_and_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (core_and_pre, None),
    };
    let mut parts = core.split('.');
    let core_valid = (0..3).all(|_| {
        parts.next().is_some_and(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        })
    }) && parts.next().is_none();
    if !core_valid {
        return false;
    }
    if let Some(pre) = prerelease
        && (pre.is_empty()
            || !pre.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{extract_hexgate_store_entries, is_plugin_archive_filename};
    use crate::application::plugin_store::{
        PluginStoreEntry, PluginStoreIndex, PluginStorePackage,
    };

    #[test]
    fn extract_hexgate_store_entries_normalizes_and_deduplicates_multi_source_vfs_plugins() {
        let index = PluginStoreIndex {
            format_version: 1,
            hexgate_registry: None,
            plugins: vec![
                PluginStoreEntry {
                    id: "org.lux.tmdb".to_owned(),
                    name: "TMDb".to_owned(),
                    description: String::new(),
                    icon_url: None,
                    category: "SCRAPER".to_owned(),
                    plugin_type: "metadata".to_owned(),
                    version: "0.1.14".to_owned(),
                    runtime: "process".to_owned(),
                    transport: String::new(),
                    manifest_url: None,
                    provider_key: Some("tmdb".to_owned()),
                    aliases: vec!["tmdb".to_owned()],
                    compatible_editions: vec!["lux".to_owned(), "lux-hexgate".to_owned()],
                    capabilities: Vec::new(),
                    packages: vec![PluginStorePackage {
                        platform: "linux".to_owned(),
                        arch: "x86_64".to_owned(),
                        package_url: "https://example.com/tmdb.zip".to_owned(),
                        sha256: "a".repeat(64),
                    }],
                    package_url: String::new(),
                    sha256: String::new(),
                },
                PluginStoreEntry {
                    id: "hdhaven".to_owned(),
                    name: "HDHaven Old".to_owned(),
                    description: "older".to_owned(),
                    icon_url: None,
                    category: "SOURCE".to_owned(),
                    plugin_type: "vfs_source".to_owned(),
                    version: "0.3.0".to_owned(),
                    runtime: "process".to_owned(),
                    transport: "uds-http".to_owned(),
                    manifest_url: Some("https://example.com/old/manifest.json".to_owned()),
                    provider_key: None,
                    aliases: Vec::new(),
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    capabilities: Vec::new(),
                    packages: Vec::new(),
                    package_url: String::new(),
                    sha256: String::new(),
                },
                PluginStoreEntry {
                    id: "org.hexgate.hdhaven".to_owned(),
                    name: "栖影 HDHaven".to_owned(),
                    description: "HDHaven 资源源".to_owned(),
                    icon_url: Some("https://example.com/icons/hdhaven.png".to_owned()),
                    category: "SOURCE".to_owned(),
                    plugin_type: "vfs_source".to_owned(),
                    version: "0.3.4".to_owned(),
                    runtime: "process".to_owned(),
                    transport: "uds-http".to_owned(),
                    manifest_url: Some("https://example.com/hdhaven/manifest.json".to_owned()),
                    provider_key: None,
                    aliases: vec!["hdhaven".to_owned()],
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    capabilities: Vec::new(),
                    packages: vec![PluginStorePackage {
                        platform: "linux".to_owned(),
                        arch: "x86_64".to_owned(),
                        package_url: "https://example.com/hdhaven.zip".to_owned(),
                        sha256: "b".repeat(64),
                    }],
                    package_url: String::new(),
                    sha256: String::new(),
                },
                PluginStoreEntry {
                    id: "org.hexgate.hdhive".to_owned(),
                    name: "影巢 HDHive".to_owned(),
                    description: "HDHive 资源源".to_owned(),
                    icon_url: None,
                    category: "SOURCE".to_owned(),
                    plugin_type: "vfs_source".to_owned(),
                    version: "0.4.3".to_owned(),
                    runtime: "process".to_owned(),
                    transport: "uds-http".to_owned(),
                    manifest_url: Some("https://example.com/hdhive/manifest.json".to_owned()),
                    provider_key: None,
                    aliases: vec!["hdhive".to_owned()],
                    compatible_editions: vec!["lux-hexgate".to_owned()],
                    capabilities: Vec::new(),
                    packages: Vec::new(),
                    package_url: String::new(),
                    sha256: String::new(),
                },
            ],
        };

        let entries = extract_hexgate_store_entries(&index);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "hdhaven");
        assert_eq!(entries[0].unified_id, "org.hexgate.hdhaven");
        assert_eq!(entries[0].category, "source");
        assert_eq!(entries[0].version, "0.3.4");
        assert_eq!(entries[0].display_name, "栖影 HDHaven");
        assert_eq!(
            entries[0].manifest_url.as_deref(),
            Some("https://example.com/hdhaven/manifest.json")
        );
        assert_eq!(
            entries[0].icon_url.as_deref(),
            Some("/api/v1/admin/plugins/org.hexgate.hdhaven/icon?v=0.3.4")
        );
        assert_eq!(entries[0].packages.len(), 1);

        assert_eq!(entries[1].id, "hdhive");
        assert_eq!(entries[1].unified_id, "org.hexgate.hdhive");
        assert_eq!(entries[1].category, "source");
        assert_eq!(entries[1].version, "0.4.3");
        assert_eq!(entries[1].icon_url, None);
    }

    #[test]
    fn plugin_archive_filename_matches_only_exact_plugin_id_and_valid_semver() {
        assert!(is_plugin_archive_filename(
            "org.lux.foo-1.0.0.zip",
            "org.lux.foo"
        ));
        assert!(is_plugin_archive_filename(
            "org.lux.foo-0.12.3-beta.1.zip",
            "org.lux.foo"
        ));
        assert!(is_plugin_archive_filename(
            "org.lux.foo-2.3.4+build.5.zip",
            "org.lux.foo"
        ));
        assert!(is_plugin_archive_filename(
            "org.lux.foo-bar-1.0.0.zip",
            "org.lux.foo-bar"
        ));

        // Must never match another plugin whose ID shares a prefix.
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-bar-1.0.0.zip",
            "org.lux.foo"
        ));
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-2-1.0.0.zip",
            "org.lux.foo"
        ));
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-extra.zip",
            "org.lux.foo"
        ));
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-1.0.0.tar.gz",
            "org.lux.foo"
        ));
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-01.0.0.zip",
            "org.lux.foo"
        ));
        assert!(!is_plugin_archive_filename(
            "org.lux.foo-.zip",
            "org.lux.foo"
        ));
    }
}
