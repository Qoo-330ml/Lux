use super::*;

impl PluginService {
    pub(super) fn start_login_background_refresh_worker(&self) {
        let service = self.clone();
        self.login_background_refresh_worker.spawn_if_idle(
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
        self.cached_login_background_result_for_selected_plugin(plugin_id)
            .await
    }

    async fn cached_login_background_result_for_selected_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<Option<LoginBackgroundRpcResult>, PluginServiceError> {
        let observed_generations = {
            let cache = self.runtime_cache.read().await;
            match cache.get_login_background_result(plugin_id) {
                Ok(result) => return Ok(Some(result)),
                Err(generations) => generations,
            }
        };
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
        self.runtime_cache
            .write()
            .await
            .insert_login_background_result(
                plugin_id.to_owned(),
                result.clone(),
                observed_generations,
            );
        Ok(Some(result))
    }

    pub(super) async fn clear_login_background_cache(&self, plugin_id: &str) {
        let _ = self
            .database
            .delete_login_background_plugin_cache(plugin_id)
            .await;
        self.login_background_refresh_failures
            .lock()
            .await
            .remove(plugin_id);
        self.invalidate_login_background_cache(Some(plugin_id))
            .await;
    }

    pub async fn selected_custom_login_background_asset_id(
        &self,
    ) -> Result<Option<String>, PluginServiceError> {
        let plugin_id = crate::application::plugin_protocol::UNIFIED_LOGIN_BACKGROUND_PLUGIN_ID;
        let source = format!("PLUGIN:{plugin_id}");
        if self.database.login_background_source().await?.as_deref() != Some(source.as_str()) {
            return Ok(None);
        }
        let observed_generations = {
            let cache = self.runtime_cache.read().await;
            match cache.get_selected_custom_login_background_asset_id() {
                Ok(asset_id) => return Ok(asset_id),
                Err(generations) => generations,
            }
        };
        let Some(result) = self
            .cached_login_background_result_for_selected_plugin(plugin_id)
            .await?
        else {
            return Ok(None);
        };
        let asset_id = if result.content_kind
            != crate::application::plugin_protocol::LoginBackgroundContentKind::HeroImage
            || result.items.len() != 1
            || result.items[0].image_url
                != crate::application::plugin_protocol::LOGIN_BACKGROUND_CUSTOM_IMAGE_PATH
        {
            None
        } else {
            let values = self.plugin_config_values(plugin_id).await?;
            if values.get("source").and_then(Value::as_str) != Some("CUSTOM_IMAGE")
                || values
                    .get("customImageRightsConfirmed")
                    .and_then(Value::as_bool)
                    != Some(true)
            {
                None
            } else {
                values
                    .get("customImage")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }
        };
        self.runtime_cache
            .write()
            .await
            .insert_selected_custom_login_background_asset_id(
                asset_id.clone(),
                observed_generations,
            );
        Ok(asset_id)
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
        let status = self
            .cached_installation_status(plugin_id)
            .await
            .map_err(|_| "PLUGIN_UNAVAILABLE")?;
        let installed = status.is_some();
        let enabled = status == Some(true);
        if !installed {
            return Err("PLUGIN_NOT_INSTALLED");
        }
        if !enabled {
            return Err("PLUGIN_DISABLED");
        }
        let availability = self
            .plugin_availability(plugin, installed, enabled)
            .await
            .map_err(|_| "PLUGIN_UNAVAILABLE")?;
        if !availability.available {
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
            .map_err(|_| "CACHE_WRITE_FAILED")?;
        {
            let mut cache = self.runtime_cache.write().await;
            cache.invalidate_login_background(Some(plugin_id));
            let generations = (
                cache.login_background_generation,
                cache.installation_generation,
                cache.config_generation,
            );
            cache.insert_login_background_result(plugin_id.to_owned(), result, generations);
        }
        Ok(())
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
