use super::*;

impl PluginService {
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
        let values = normalize_plugin_config_for_fields(
            plugin,
            &fields,
            merge_default_config_values(
                &fields,
                self.read_plugin_config(&plugin.manifest.id).await?,
            ),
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
            .cached_installation_statuses(&detector_plugin_ids)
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
            .cached_installation_statuses(&scheduled_plugin_ids)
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
            let (installed, enabled) =
                effective_plugin_installation_state(plugin.is_builtin(), status);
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
        let mut fields = base_config_fields_for_plugin(plugin);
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
            populate_library_options(plugin, &mut fields, libraries);
        }
        Ok(fields)
    }

    pub(super) async fn read_plugin_config_cached(
        &self,
        plugin_id: &str,
    ) -> Result<Arc<Map<String, Value>>, PluginServiceError> {
        let (stale_entry, observed_generation) = {
            let cache = self.runtime_cache.read().await;
            if let Some(cached) = cache.config_values.get(plugin_id)
                && cached.config_generation == cache.config_generation
            {
                if cached.stamp.primary.is_some()
                    && cached.loaded_at.elapsed() < PLUGIN_CONFIG_STAT_TTL
                {
                    return Ok(Arc::clone(&cached.values));
                }
                (
                    Some((cached.stamp, Arc::clone(&cached.values))),
                    cache.config_generation,
                )
            } else {
                (None, cache.config_generation)
            }
        };
        let stamp = config_file_stamp(&self.config_dir, plugin_id).await?;
        if let Some((cached_stamp, cached_values)) = stale_entry
            && cached_stamp == stamp
        {
            let mut cache = self.runtime_cache.write().await;
            if cache.config_generation == observed_generation
                && let Some(entry) = cache.config_values.get_mut(plugin_id)
                && entry.stamp == stamp
            {
                entry.loaded_at = Instant::now();
            }
            return Ok(cached_values);
        }
        if stamp.primary.is_none() && stamp.legacy.is_none() {
            let empty = Arc::new(Map::new());
            let mut cache = self.runtime_cache.write().await;
            if cache.config_generation == observed_generation {
                cache.config_values.insert(
                    plugin_id.to_owned(),
                    CachedPluginConfig {
                        loaded_at: Instant::now(),
                        config_generation: observed_generation,
                        stamp,
                        values: Arc::clone(&empty),
                    },
                );
            }
            return Ok(empty);
        }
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
            return Ok(Arc::new(Map::new()));
        };
        let values =
            serde_json::from_str(&contents).map_err(|_| PluginServiceError::InvalidConfig)?;
        let values = normalize_plugin_config(plugin_id, values);
        if should_migrate {
            self.write_plugin_config(plugin_id, &values).await?;
            return Ok(Arc::new(values));
        }
        let shared = Arc::new(values);
        if stamp.primary.is_some() {
            let mut cache = self.runtime_cache.write().await;
            if cache.config_generation == observed_generation {
                cache.config_values.insert(
                    plugin_id.to_owned(),
                    CachedPluginConfig {
                        loaded_at: Instant::now(),
                        config_generation: observed_generation,
                        stamp,
                        values: Arc::clone(&shared),
                    },
                );
            }
        }
        Ok(shared)
    }

    pub(super) async fn read_plugin_config(
        &self,
        plugin_id: &str,
    ) -> Result<Map<String, Value>, PluginServiceError> {
        Ok((*self.read_plugin_config_cached(plugin_id).await?).clone())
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
        self.invalidate_config_cache(Some(plugin_id)).await;
        self.invalidate_scraper_client_cache();
        // The response cache key carries the plugin id but not its configuration, so a saved
        // config would otherwise keep serving the previous plugin output until the TTL expires.
        self.provider_cache.clear_provider(plugin_id).await;
        Ok(())
    }
}

pub(super) fn base_config_fields_for_plugin(plugin: &DiscoveredPlugin) -> Vec<PluginConfigField> {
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
    fields
}

pub(super) fn populate_library_options(
    plugin: &DiscoveredPlugin,
    fields: &mut [PluginConfigField],
    libraries: &[StoredLibrary],
) {
    let options = libraries
        .iter()
        .filter(|library| {
            library.is_enabled && (!is_chapter_detector_plugin(plugin) || library.kind != "MOVIE")
        })
        .map(|library| PluginConfigOption {
            value: library.id.clone(),
            label: library.name.clone(),
        })
        .collect::<Vec<_>>();
    for field in fields {
        if field.options_source.as_deref() == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES) {
            field.options = options.clone();
        }
    }
}

pub(super) fn config_fields_require_libraries_for_validation(
    plugin: &DiscoveredPlugin,
    fields: &[PluginConfigField],
) -> bool {
    fields.iter().any(|field| {
        let is_library_selector = field.options_source.as_deref()
            == Some(CONFIG_OPTIONS_SOURCE_MEDIA_LIBRARIES)
            || (is_danmaku_plugin(plugin) && field.key == "libraryIds");
        if !is_library_selector {
            return false;
        }
        // Optional multi-select library fields strip unknown library IDs during normalization and
        // accept an empty list, so validity depends only on the stored value being absent or a
        // JSON array, never on the current library table.
        !(field.input_type == "select" && field.multiple && !field.required)
    })
}

async fn stat_optional_file(path: &Path) -> Result<Option<FileMetaStamp>, PluginServiceError> {
    match fs::metadata(path).await {
        Ok(metadata) => Ok(Some(FileMetaStamp::from_metadata(&metadata))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PluginServiceError::ConfigIo(error)),
    }
}

pub(super) async fn config_file_stamp(
    config_dir: &Path,
    plugin_id: &str,
) -> Result<ConfigFileStamp, PluginServiceError> {
    let primary = stat_optional_file(&plugin_config_path(config_dir, plugin_id)).await?;
    let legacy = if primary.is_none() && plugin_id == MEDIA_INFO_PLUGIN_ID {
        stat_optional_file(&plugin_config_path(config_dir, MEDIA_INFO_LEGACY_PLUGIN_ID)).await?
    } else {
        None
    };
    Ok(ConfigFileStamp { primary, legacy })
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
    if plugin.is_builtin() && plugin.manifest.id == MEDIA_INFO_PLUGIN_ID {
        let allowed_keys = fields
            .iter()
            .map(|field| field.key.as_str())
            .collect::<HashSet<_>>();
        for legacy_key in ["thumbnailEnabled", "thumbnailPositionPercent"] {
            if !allowed_keys.contains(legacy_key) {
                values.remove(legacy_key);
            }
        }
    }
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

pub(super) fn select_option_is_valid(field: &PluginConfigField, value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|value| field.options.iter().any(|option| option.value == value))
}
