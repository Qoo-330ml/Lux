use super::*;

impl PluginService {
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
            && self.cached_installation_status(IP138_PLUGIN_ID).await? != Some(false)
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
            if !json_encoded_size_within(&value, 64 * 1024) {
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
        if !self
            .plugin_availability(&plugin, installed, enabled)
            .await?
            .available
        {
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
            .plugin_availability(&plugin, installed, enabled)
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
            self.plugin_availability(&plugin, installed, enabled).await,
            Ok(availability) if availability.available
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
    /// written here: the plugin payload is decoded and validated with `validate_danmaku_xml` on a
    /// blocking worker before it is returned, and callers still own persistence.
    pub async fn fetch_danmaku(
        &self,
        provider: Option<&str>,
        episode_id: &str,
    ) -> Result<DanmakuFetchResult, PluginServiceError> {
        let result = self.fetch_danmaku_raw(provider, episode_id).await?;
        tokio::task::spawn_blocking(move || {
            result
                .decode_xml()
                .map_err(|_| PluginServiceError::InvalidResponse)?;
            Ok::<_, PluginServiceError>(result)
        })
        .await
        .map_err(|_| PluginServiceError::InvalidResponse)?
    }

    /// Fetches, base64-decodes, validates, and SHA-256 fingerprints one episode's danmaku XML in a
    /// single `spawn_blocking` pass so manual-match workers never decode or parse the XML twice.
    pub(crate) async fn fetch_danmaku_xml_and_fingerprint(
        &self,
        provider: Option<&str>,
        episode_id: &str,
    ) -> Result<(Vec<u8>, Vec<u8>), PluginServiceError> {
        let result = self.fetch_danmaku_raw(provider, episode_id).await?;
        tokio::task::spawn_blocking(move || {
            let xml = result
                .decode_xml()
                .map_err(|_| PluginServiceError::InvalidResponse)?;
            let digest = crate::application::danmaku::fingerprint(&xml);
            Ok((xml, digest))
        })
        .await
        .map_err(|_| PluginServiceError::InvalidResponse)?
    }

    async fn fetch_danmaku_raw(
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
        DanmakuFetchResult::from_value(value).map_err(|_| PluginServiceError::InvalidResponse)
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
        let availability = self
            .plugin_availability(&plugin, installed, enabled)
            .await?;
        if !availability.configured {
            return Err(PluginServiceError::InvalidConfig);
        }
        if !availability.available {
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
        let states = self.cached_installation_statuses(&plugin_ids).await?;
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

    pub(crate) async fn get_plugin_host_item(
        &self,
        item_id: &str,
    ) -> Result<Option<crate::storage::StoredPluginHostItem>, StorageError> {
        self.database.plugin_host_get_item(item_id).await
    }

    pub(crate) async fn write_item_subtitle_sidecar(
        &self,
        input: host_api::SubtitleSidecarWriteInput<'_>,
    ) -> Result<
        crate::application::plugin_protocol::HostSidecarWriteSubtitleResult,
        host_api::SubtitleSidecarWriteError,
    > {
        host_api::write_item_subtitle_sidecar(&self.database, Some(&self.metadata_dir), input).await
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
            .plugin_availability(plugin, installed, enabled)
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
            .cached_installation_statuses(&detector_plugin_ids)
            .await?;
        let mut sources = Vec::new();
        for plugin in detector_plugins {
            if installation_statuses.get(&plugin.manifest.id) != Some(&true) {
                continue;
            }
            if self
                .plugin_availability(plugin, true, true)
                .await?
                .available
            {
                sources.push(ChapterSourceView {
                    id: plugin.manifest.id.clone(),
                    name: plugin.manifest.name.clone(),
                    description: plugin.manifest.description.clone().unwrap_or_default(),
                    version: Some(plugin.manifest.version.clone()),
                    capabilities: plugin.manifest.capabilities.clone(),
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
        user_agent: Option<&str>,
    ) -> Result<Option<String>, PluginServiceError> {
        let kind = classify_strm_target(target).kind;
        let plugin_ids = match kind {
            StrmTargetKind::Smb | StrmTargetKind::Ftp => self.available_strm_resolver_ids().await?,
            StrmTargetKind::Plugin => {
                let Some((owner_plugin_id, _)) =
                    crate::application::plugin_protocol::parse_plugin_strm_target(target)
                else {
                    return Ok(None);
                };
                let available = self.available_strm_resolver_ids().await?;
                if available.iter().any(|id| id == owner_plugin_id) {
                    vec![owner_plugin_id.to_owned()]
                } else {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        };
        let sanitized_user_agent = sanitize_strm_user_agent(user_agent);
        let mut first_error = None;
        for plugin_id in plugin_ids {
            let request = StrmResolveRpcRequest {
                target: target.to_owned(),
                user_agent: sanitized_user_agent.clone(),
            };
            let params =
                serde_json::to_value(request).map_err(|_| PluginServiceError::InvalidResponse)?;
            let value = match self
                .supervisor
                .call_with_timeout(
                    &plugin_id,
                    STRM_RESOLVE_METHOD,
                    params.clone(),
                    STRM_RESOLVE_CALL_TIMEOUT,
                )
                .await
            {
                Ok(value) => value,
                Err(error) if is_exited_reused_process_error(&error) => match self
                    .supervisor
                    .call_with_timeout(
                        &plugin_id,
                        STRM_RESOLVE_METHOD,
                        params,
                        STRM_RESOLVE_CALL_TIMEOUT,
                    )
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(PluginServiceError::Runtime(error));
                        }
                        continue;
                    }
                },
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
        let installation_statuses = self.cached_installation_statuses(&resolver_ids).await?;
        for plugin in resolver_plugins {
            if installation_statuses.get(&plugin.manifest.id) != Some(&true) {
                continue;
            }
            if self
                .plugin_availability(plugin, true, true)
                .await?
                .available
            {
                plugin_ids.push(plugin.manifest.id.clone());
            }
        }
        Ok(plugin_ids)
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
        self.probe_media_with_hints(
            url,
            include_media_info,
            include_thumbnail,
            thumbnail_position_percent,
            user_agent,
            None,
            None,
        )
        .await
    }

    /// Probes one media target through the active media-probe plugin, optionally supplying
    /// pre-indexed content identity hints (`content_sha1` and `source_size`) for cache-backed
    /// external plugins.
    ///
    /// When an external `media_probe` plugin returns [`MEDIA_PROBE_CACHE_MISS_ERROR_CODE`], Lux
    /// falls back to the built-in container range probe so cache misses remain transparent.
    #[allow(clippy::too_many_arguments)]
    pub async fn probe_media_with_hints(
        &self,
        url: &str,
        include_media_info: bool,
        include_thumbnail: bool,
        thumbnail_position_percent: i64,
        user_agent: Option<&str>,
        content_sha1: Option<&str>,
        source_size: Option<i64>,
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
        if plugin.is_builtin() {
            return self.probe_media_builtin(plugin_id, url, user_agent).await;
        }
        let call_result = self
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
                    content_sha1,
                    source_size,
                ),
                MEDIA_PROBE_CALL_TIMEOUT,
            )
            .await;
        match call_result {
            Ok(value) => {
                let response: MediaProbeRpcResult = serde_json::from_value(value)
                    .map_err(|_| PluginServiceError::InvalidResponse)?;
                media_probe_output(response).ok_or(PluginServiceError::InvalidResponse)
            }
            Err(PluginRuntimeError::Plugin { code, .. })
                if code == MEDIA_PROBE_CACHE_MISS_ERROR_CODE =>
            {
                tracing::debug!(
                    plugin_id = %plugin_id,
                    "external media_probe plugin reported cache miss; falling back to built-in range probe"
                );
                let output = self
                    .probe_media_builtin(MEDIA_INFO_PLUGIN_ID, url, user_agent)
                    .await?;
                self.maybe_report_builtin_probe_result(
                    &plugin,
                    content_sha1,
                    source_size,
                    &output.media,
                );
                Ok(output)
            }
            Err(error) => Err(PluginServiceError::Runtime(error)),
        }
    }

    /// Queries the active external `media_probe` plugin strictly in cache-only mode (`cacheOnly: true`)
    /// without ever falling back to Lux's built-in network range probe (ADR-062).
    ///
    /// Returns `Ok(None)` when only the built-in probe is active, when `content_sha1` is not a valid
    /// 40-character hexadecimal SHA-1, or when the plugin returns `MEDIA_PROBE_CACHE_MISS`.
    pub async fn probe_media_cache_only(
        &self,
        content_sha1: &str,
        source_size: Option<i64>,
    ) -> Result<Option<MediaProbeOutput>, PluginServiceError> {
        let Some(sha1) = valid_media_probe_sha1_40(content_sha1) else {
            return Ok(None);
        };
        let catalog = self.catalog_snapshot().await;
        let Some((plugin, installed, enabled)) = self
            .resolve_capability_candidate(&catalog, MEDIA_INFO_PLUGIN_ID, is_media_probe_plugin)
            .await?
        else {
            return Ok(None);
        };
        if !installed || !enabled || plugin.is_builtin() {
            return Ok(None);
        }
        let plugin_id = &plugin.manifest.id;
        let call_result = self
            .supervisor
            .call_with_timeout(
                plugin_id,
                "media.probe",
                media_probe_params_with_mode(
                    "",
                    true,
                    false,
                    10,
                    None,
                    Some(&sha1),
                    source_size,
                    true,
                ),
                Duration::from_secs(5),
            )
            .await;
        match call_result {
            Ok(value) => {
                let response: MediaProbeRpcResult = serde_json::from_value(value)
                    .map_err(|_| PluginServiceError::InvalidResponse)?;
                media_probe_output(response)
                    .map(Some)
                    .ok_or(PluginServiceError::InvalidResponse)
            }
            Err(PluginRuntimeError::Plugin { code, .. })
                if code == MEDIA_PROBE_CACHE_MISS_ERROR_CODE =>
            {
                Ok(None)
            }
            Err(error) => Err(PluginServiceError::Runtime(error)),
        }
    }

    fn maybe_report_builtin_probe_result(
        &self,
        plugin: &DiscoveredPlugin,
        content_sha1: Option<&str>,
        source_size: Option<i64>,
        media: &MediaProbeResult,
    ) {
        if !plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability == MEDIA_PROBE_REPORT_CAPABILITY)
        {
            return;
        }
        let Some(sha1) = content_sha1.and_then(valid_media_probe_sha1_40) else {
            return;
        };
        let Some(file_size) = source_size
            .filter(|&size| size > 0)
            .or_else(|| media.source_size.filter(|&size| size > 0))
        else {
            return;
        };
        if media.duration_ticks.is_none_or(|ticks| ticks <= 0) || media.streams.is_empty() {
            return;
        }
        let Ok(permit) = self.probe_report_semaphore.clone().try_acquire_owned() else {
            tracing::debug!(
                plugin_id = %plugin.manifest.id,
                "dropping media.probe.report write-back because report concurrency limit is saturated"
            );
            return;
        };
        let request = MediaProbeReportRpcRequest {
            sha1,
            file_size,
            media: media_probe_result_to_rpc(media),
            probed_by: Some("lux-container-probe/1".to_owned()),
        };
        let Ok(params) = serde_json::to_value(request) else {
            return;
        };
        let supervisor = self.supervisor.clone();
        let plugin_id = plugin.manifest.id.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = supervisor
                .call_with_timeout(
                    &plugin_id,
                    MEDIA_PROBE_REPORT_METHOD,
                    params,
                    Duration::from_secs(3),
                )
                .await
            {
                tracing::debug!(
                    plugin_id = %plugin_id,
                    %error,
                    "asynchronous media.probe.report callback failed"
                );
            }
        });
    }

    async fn probe_media_builtin(
        &self,
        plugin_id: &str,
        url: &str,
        user_agent: Option<&str>,
    ) -> Result<MediaProbeOutput, PluginServiceError> {
        let started = Instant::now();
        let forwarded_ua = user_agent.filter(|value| valid_media_probe_user_agent(value));
        let mut effective_url = url.to_owned();
        let mut effective_ua = forwarded_ua.map(str::to_owned);
        let mut extra_headers: Vec<(String, String)> = Vec::new();

        if let Some(hexgate) = self.hexgate()
            && let Some(resolved) = hexgate_server::redirect302::resolve_direct_url_for_probe(
                hexgate.state(),
                url,
                forwarded_ua.unwrap_or(""),
            )
            .await
        {
            match resolved {
                Ok(target) => {
                    effective_url = target.url;
                    for (k, v) in target.headers {
                        if k.eq_ignore_ascii_case("user-agent") && !v.trim().is_empty() {
                            effective_ua = Some(v);
                        } else {
                            extra_headers.push((k, v));
                        }
                    }
                }
                Err(detail) => {
                    let elapsed_ms = started.elapsed().as_millis();
                    self.builtin_logs
                        .record(
                            plugin_id,
                            "stderr",
                            format!(
                                "hexgate in-process probe resolution failed: detail={detail} elapsed_ms={elapsed_ms}"
                            ),
                        )
                        .await;
                    return Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                        code: "MEDIA_PROBE_NETWORK_ERROR".to_owned(),
                        message: detail,
                    }));
                }
            }
        }

        let probe_result = tokio::time::timeout(
            MEDIA_PROBE_CALL_TIMEOUT,
            crate::application::media_container_probe::probe_media_target_with_headers(
                &effective_url,
                effective_ua.as_deref(),
                &extra_headers,
                self.proxy_url.as_deref(),
            ),
        )
        .await;
        let elapsed_ms = started.elapsed().as_millis();
        match probe_result {
            Ok(Ok(media)) => {
                self.builtin_logs
                    .record(
                        plugin_id,
                        "info",
                        format!(
                            "range probe ok: container={} streams={} duration_ms={} elapsed_ms={elapsed_ms}",
                            media.container.as_deref().unwrap_or("unknown"),
                            media.streams.len(),
                            media.duration_ticks.unwrap_or(0) / 10_000,
                        ),
                    )
                    .await;
                Ok(MediaProbeOutput {
                    media,
                    thumbnail_jpeg: None,
                })
            }
            Ok(Err(error)) => {
                let code = error.error_code();
                let detail = error.to_string();
                self.builtin_logs
                    .record(
                        plugin_id,
                        "stderr",
                        format!(
                            "range probe failed: code={code} detail={detail} elapsed_ms={elapsed_ms}"
                        ),
                    )
                    .await;
                Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                    code: code.to_owned(),
                    message: detail,
                }))
            }
            Err(_) => {
                self.builtin_logs
                    .record(
                        plugin_id,
                        "stderr",
                        format!(
                            "range probe timed out after {elapsed_ms}ms (limit={}s)",
                            MEDIA_PROBE_CALL_TIMEOUT.as_secs()
                        ),
                    )
                    .await;
                Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                    code: "MEDIA_PROBE_TIMEOUT".to_owned(),
                    message: "built-in media container probe timed out".to_owned(),
                }))
            }
        }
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
            .plugin_availability(plugin, installed, enabled)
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
            .plugin_availability(plugin, installed, enabled)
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
        let plugin = catalog
            .get(&plugin_id)
            .ok_or_else(|| PluginServiceError::UnknownPlugin(plugin_id.clone()))?;
        let (installed, enabled) = self.plugin_state(&plugin_id).await?;
        let availability = self.plugin_availability(plugin, installed, enabled).await?;
        if plugin.manifest.category != PLUGIN_CATEGORY_SCRAPER || !availability.available {
            return Err(PluginServiceError::Unavailable(plugin_id));
        }
        let provider_key = plugin.manifest.provider_key.clone().unwrap_or_else(|| {
            crate::application::scraper::provider_key_from_plugin_id(&plugin_id)
        });
        let capabilities = Some(plugin.manifest.capabilities.clone());
        let aliases = plugin.manifest.aliases.clone();
        let supported_item_types = plugin.manifest.supported_item_types.clone();
        let scraper_backoff = Arc::clone(&self.runtime_cache.read().await.scraper_backoff);
        Ok(
            crate::application::scraper::ScraperPluginClient::new_with_provider_key_and_capabilities(
                self.clone(),
                plugin_id,
                provider_key,
                aliases,
                capabilities,
                self.provider_cache(),
            )
            .with_backoff_registry(scraper_backoff)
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
}

fn is_exited_reused_process_error(error: &PluginRuntimeError) -> bool {
    match error {
        PluginRuntimeError::Exited => true,
        PluginRuntimeError::Io(io_error) => io_error.kind() == io::ErrorKind::BrokenPipe,
        PluginRuntimeError::Protocol(message) => message == "plugin process exited",
        _ => false,
    }
}

fn sanitize_strm_user_agent(user_agent: Option<&str>) -> Option<String> {
    let trimmed = user_agent?.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > crate::application::plugin_protocol::MAX_PLUGIN_STRM_USER_AGENT_BYTES {
            break;
        }
        end = next;
    }
    (end > 0).then(|| trimmed[..end].to_owned())
}
