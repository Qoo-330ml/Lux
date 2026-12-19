use super::super::*;

impl MetadataEnricher {
    pub(in crate::application::metadata) async fn enrich_scan_job_batch(
        &self,
        scan_job_id: &str,
        limit: usize,
    ) -> Result<MetadataReport, MetadataError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let page = self
            .database
            .load_scan_job_metadata_page(scan_job_id, limit)
            .await?;
        self.enrich_scan_job_metadata_page(scan_job_id, page).await
    }

    pub(crate) async fn enrich_scan_job_metadata_page(
        &self,
        scan_job_id: &str,
        page: StoredScanJobMetadataPage,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        match page.sources {
            StoredScanJobMetadataSources::None => Ok(report),
            StoredScanJobMetadataSources::Movies(movie_sources) => {
                let item_ids = movie_sources
                    .iter()
                    .map(|source| source.item_id.clone())
                    .collect::<Vec<_>>();
                let mut batch_report = MetadataReport::default();
                self.enrich_movie_sources(movie_sources, &mut batch_report, true)
                    .await;
                let failed_item_ids = batch_report.failed_item_ids.clone();
                report.merge(batch_report);
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &failed_item_ids,
                        "METADATA",
                        "FAILED",
                    )
                    .await?;
                let completed_item_ids = item_ids
                    .into_iter()
                    .filter(|item_id| !failed_item_ids.iter().any(|failed| failed == item_id))
                    .collect::<Vec<_>>();
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &completed_item_ids,
                        "METADATA",
                        "DONE",
                    )
                    .await?;
                report
                    .locally_enriched_item_ids
                    .extend(completed_item_ids.iter().cloned());
                Ok(report)
            }
            StoredScanJobMetadataSources::HomeVideos(home_video_sources) => {
                let item_ids = home_video_sources
                    .iter()
                    .map(|source| source.item_id.clone())
                    .collect::<Vec<_>>();
                let mut batch_report = MetadataReport::default();
                self.enrich_home_video_sources(home_video_sources, &mut batch_report, true)
                    .await;
                let failed_item_ids = batch_report.failed_item_ids.clone();
                report.merge(batch_report);
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &failed_item_ids,
                        "METADATA",
                        "FAILED",
                    )
                    .await?;
                let completed_item_ids = item_ids
                    .into_iter()
                    .filter(|item_id| !failed_item_ids.iter().any(|failed| failed == item_id))
                    .collect::<Vec<_>>();
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &completed_item_ids,
                        "METADATA",
                        "DONE",
                    )
                    .await?;
                report
                    .locally_enriched_item_ids
                    .extend(completed_item_ids.iter().cloned());
                Ok(report)
            }
            StoredScanJobMetadataSources::Episodes(series_sources) => {
                let item_ids = series_sources
                    .iter()
                    .map(|source| source.episode_id.clone())
                    .collect::<Vec<_>>();
                let hierarchy_item_ids = series_sources
                    .iter()
                    .map(|source| {
                        (
                            source.episode_id.clone(),
                            source.series_id.clone(),
                            source.season_id.clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                let mut batch_report = MetadataReport::default();
                let mut series_context = SeriesEnrichmentContext::default();
                self.enrich_series_scan_job_sources(
                    series_sources,
                    &mut batch_report,
                    &mut series_context,
                    SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesAndNfo, true),
                )
                .await;
                let failed_item_ids = batch_report.failed_item_ids.clone();
                let failed_item_id_set = failed_item_ids.iter().cloned().collect::<HashSet<_>>();
                report.merge(batch_report);
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &failed_item_ids,
                        "METADATA",
                        "FAILED",
                    )
                    .await?;
                let completed_item_ids = item_ids
                    .into_iter()
                    .filter(|item_id| !failed_item_ids.iter().any(|failed| failed == item_id))
                    .collect::<Vec<_>>();
                self.database
                    .mark_scan_job_target_stage(
                        scan_job_id,
                        "ITEM",
                        &completed_item_ids,
                        "METADATA",
                        "DONE",
                    )
                    .await?;
                report
                    .locally_enriched_item_ids
                    .extend(completed_item_ids.iter().cloned());
                let completed_item_id_set =
                    completed_item_ids.iter().cloned().collect::<HashSet<_>>();
                for (episode_id, series_id, season_id) in hierarchy_item_ids {
                    if !completed_item_id_set.contains(&episode_id) {
                        continue;
                    }
                    if !failed_item_id_set.contains(&series_id) {
                        report.locally_enriched_item_ids.push(series_id);
                    }
                    if !failed_item_id_set.contains(&season_id) {
                        report.locally_enriched_item_ids.push(season_id);
                    }
                }
                report.locally_enriched_item_ids.sort_unstable();
                report.locally_enriched_item_ids.dedup();
                Ok(report)
            }
        }
    }

    pub(in crate::application::metadata) async fn enrich_series_scan_job_sources(
        &self,
        sources: Vec<StoredSeriesMetadataSource>,
        report: &mut MetadataReport,
        context: &mut SeriesEnrichmentContext,
        options: SeriesEnrichmentOptions<'_>,
    ) {
        if let Err(error) = self
            .enrich_series_sources(sources, report, context, options)
            .await
        {
            tracing::warn!(%error, "local series metadata batch failed");
        }
    }

    pub async fn enrich_movie_library(
        &self,
        library_id: LibraryId,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        let library_id = library_id.to_string();
        let mut offset = 0_i64;
        loop {
            let sources = self
                .database
                .list_movie_metadata_sources_page(
                    &library_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    offset,
                )
                .await?;
            let last_page = sources.len() < LIBRARY_SOURCE_PAGE_SIZE;
            self.enrich_movie_sources(sources, &mut report, false).await;
            if last_page {
                break;
            }
            offset = offset.saturating_add(LIBRARY_SOURCE_PAGE_SIZE as i64);
        }
        Ok(report)
    }

    pub(in crate::application::metadata) async fn enrich_movie_sources(
        &self,
        sources: Vec<StoredMediaSourcePath>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        let mut directory_cache = DirectoryPathCache::default();
        for source_page in sources.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
            report.items_processed += source_page.len();
            let nfo_requests = source_page
                .iter()
                .map(|source| {
                    (
                        source.item_id.clone(),
                        PathBuf::from(&source.root_path).join(&source.relative_path),
                    )
                })
                .collect();
            let nfo_results =
                run_bounded_tasks_in_order(nfo_requests, LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY, {
                    let enricher = self.clone();
                    move |(item_id, media_path)| {
                        let enricher = enricher.clone();
                        async move {
                            enricher
                                .enrich_movie_nfo(&item_id, &media_path, background_cpu_budgeted)
                                .await
                        }
                    }
                })
                .await;
            for (source, result) in source_page.iter().zip(nfo_results) {
                match result {
                    Ok(Ok(nfo_report)) => {
                        let failed = nfo_report.nfo_failed > 0;
                        report.merge(nfo_report);
                        if failed {
                            report.mark_item_failed(&source.item_id);
                        }
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(
                            item_id = %source.item_id,
                            %error,
                            "local movie NFO failed; continuing with images and remaining items"
                        );
                        report.nfo_failed += 1;
                        report.mark_item_error(&source.item_id, &error);
                    }
                    Err(error) => {
                        tracing::error!(
                            item_id = %source.item_id,
                            %error,
                            "local movie NFO task failed unexpectedly"
                        );
                        report.nfo_failed += 1;
                        report.mark_item_failed(&source.item_id);
                    }
                }
            }

            let page_item_ids = source_page
                .iter()
                .map(|source| source.item_id.clone())
                .collect::<Vec<_>>();
            let page_indexed_images =
                match self.database.list_item_images_by_ids(&page_item_ids).await {
                    Ok(images) => images,
                    Err(error) => {
                        // Registration still avoids duplicate paths in storage; the allocator just
                        // cannot keep an already registered index for a recognisable file.
                        tracing::warn!(
                            item_count = source_page.len(),
                            %error,
                            "local movie image page could not read existing images"
                        );
                        HashMap::new()
                    }
                };
            let mut image_items = Vec::with_capacity(source_page.len());
            for source in source_page {
                let indexed = page_indexed_images
                    .get(&source.item_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if let Some((item, skipped_image_count)) =
                    prepare_scan_local_movie_image_batch_item(
                        source,
                        indexed,
                        &mut directory_cache,
                        report,
                        background_cpu_budgeted,
                    )
                    .await
                {
                    if skipped_image_count > 0 {
                        report.mark_item_image_skipped(&source.item_id);
                    }
                    image_items.push(item);
                }
            }

            if image_items.is_empty() {
                continue;
            }
            match self
                .database
                .insert_item_images_batch_at_indices(&image_items)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(batch_error) => {
                    tracing::warn!(
                        item_count = image_items.len(),
                        %batch_error,
                        "local movie image page failed; retrying items individually"
                    );
                    for item in &image_items {
                        match self
                            .database
                            .insert_item_images_batch_at_indices(std::slice::from_ref(item))
                            .await
                        {
                            Ok(images_found) => report.images_found += images_found,
                            Err(error) => {
                                tracing::warn!(
                                    item_id = %item.item_id,
                                    %error,
                                    "local movie image registration failed"
                                );
                                report.mark_item_failed(&item.item_id);
                            }
                        }
                    }
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn enrich_home_video_sources(
        &self,
        sources: Vec<StoredMediaSourcePath>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for source in sources {
            report.items_processed += 1;
            let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
            let nfo_path = media_path.with_extension("nfo");
            match fs::try_exists(&nfo_path).await {
                Ok(true) => {
                    self.enrich_nfo_item_best_effort_with_metadata_and_media_path(
                        report,
                        &source.item_id,
                        &nfo_path,
                        Some(&media_path),
                        NfoMetadataLookup::OnDemand,
                        None,
                        background_cpu_budgeted,
                    )
                    .await;
                }
                Ok(false) => {}
                Err(io_error) => {
                    let error = MetadataError::Io {
                        path: nfo_path,
                        source: io_error,
                    };
                    tracing::warn!(
                        item_id = %source.item_id,
                        %error,
                        "local home video NFO failed; continuing with remaining items"
                    );
                    report.nfo_failed += 1;
                    report.mark_item_error(&source.item_id, &error);
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn enrich_home_video_sources_with_snapshot(
        &self,
        sources: Vec<StoredMediaSourcePath>,
        report: &mut MetadataReport,
        snapshot: &mut ScanLocalMetadataNfoSnapshot,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
    ) {
        for source in sources {
            report.items_processed += 1;
            if let Some(error) = snapshot.nfo_errors_by_item.remove(&source.item_id) {
                tracing::warn!(
                    item_id = %source.item_id,
                    %error,
                    "local home video NFO could not be checked"
                );
                report.nfo_failed += 1;
                report.mark_item_error(&source.item_id, &error);
                continue;
            }
            if let Some(nfo_path) = snapshot.nfo_paths_by_item.remove(&source.item_id) {
                let deferred_metadata_updates = Some(snapshot.deferred_metadata_updates.clone());
                self.enrich_nfo_item_best_effort_with_metadata(
                    report,
                    &source.item_id,
                    &nfo_path,
                    NfoMetadataLookup::Snapshot {
                        metadata_by_item: &mut snapshot.metadata_by_item,
                        deferred_metadata_updates,
                    },
                    deferred_actor_credits.clone(),
                    true,
                )
                .await;
            }
        }
    }

    pub async fn enrich_mixed_library(
        &self,
        library_id: LibraryId,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = self.enrich_movie_library(library_id).await?;
        report.merge(self.enrich_series_library(library_id).await?);
        Ok(report)
    }

    pub(in crate::application::metadata) async fn enrich_movie_nfo(
        &self,
        item_id: &str,
        media_path: &Path,
        background_cpu_budgeted: bool,
    ) -> Result<MetadataReport, MetadataError> {
        let Some(nfo_path) = find_nfo_path(media_path).await else {
            return Ok(MetadataReport::default());
        };
        let metadata = self.database.find_media_item_metadata(item_id).await?;
        self.enrich_nfo_item_with_metadata_and_media_path(
            item_id,
            &nfo_path,
            Some(media_path),
            metadata,
            None,
            None,
            background_cpu_budgeted,
        )
        .await
    }

    pub async fn enrich_series_library(
        &self,
        library_id: LibraryId,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        let library_id = library_id.to_string();
        let mut offset = 0_i64;
        let mut series_context = SeriesEnrichmentContext::default();
        loop {
            let sources = self
                .database
                .list_series_metadata_sources_page(
                    &library_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    offset,
                )
                .await?;
            let last_page = sources.len() < LIBRARY_SOURCE_PAGE_SIZE;
            self.enrich_series_sources(
                sources,
                &mut report,
                &mut series_context,
                SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesAndNfo, false),
            )
            .await?;
            if last_page {
                break;
            }
            offset = offset.saturating_add(LIBRARY_SOURCE_PAGE_SIZE as i64);
        }
        Ok(report)
    }

    pub(in crate::application::metadata) async fn enrich_series_sources(
        &self,
        sources: Vec<StoredSeriesMetadataSource>,
        report: &mut MetadataReport,
        context: &mut SeriesEnrichmentContext,
        options: SeriesEnrichmentOptions<'_>,
    ) -> Result<(), MetadataError> {
        let SeriesEnrichmentOptions {
            mode,
            mut nfo_snapshot,
            deferred_actor_credits,
            background_cpu_budgeted,
        } = options;
        let process_images = mode.process_images();
        let process_nfo = mode.process_nfo();
        let mut image_candidates = Vec::new();
        let mut queued_image_items = HashSet::new();
        let mut nfo_requests = Vec::new();
        for source in sources {
            report.items_processed += 1;
            let root = PathBuf::from(&source.root_path);
            let media_path = root.join(&source.relative_path);
            let Some(series_dir) = series_directory(&root, &source.relative_path) else {
                continue;
            };
            let series_paths = if process_images {
                let mut paths = match context.directory_cache.get(&series_dir).await {
                    Ok(paths) => paths.as_ref().clone(),
                    Err(error) => {
                        tracing::warn!(
                            item_id = %source.episode_id,
                            %error,
                            "local series directory could not be read"
                        );
                        report.mark_item_error(&source.episode_id, &error);
                        Vec::new()
                    }
                };
                if let Err(error) = append_extrafanart_image_paths(
                    &mut paths,
                    &series_dir,
                    &mut context.directory_cache,
                )
                .await
                {
                    tracing::warn!(
                        item_id = %source.episode_id,
                        %error,
                        "local series extrafanart directory could not be read"
                    );
                    report.mark_item_error(&source.episode_id, &error);
                }
                Some(Arc::new(paths))
            } else {
                None
            };
            let new_series = context
                .last_series_id
                .as_deref()
                .is_none_or(|id| id != source.series_id.as_str());
            if new_series {
                let nfo_path = if process_nfo {
                    match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.series_id),
                        None => find_tvshow_nfo(&series_dir).await,
                    }
                } else {
                    None
                };
                if let Some(nfo_path) = nfo_path {
                    let metadata = nfo_snapshot
                        .as_deref_mut()
                        .and_then(|snapshot| snapshot.metadata_by_item.remove(&source.series_id));
                    let deferred_metadata_updates = nfo_snapshot
                        .as_deref()
                        .map(|snapshot| snapshot.deferred_metadata_updates.clone());
                    nfo_requests.push(SeriesNfoRequest {
                        item_id: source.series_id.clone(),
                        nfo_path,
                        metadata,
                        on_demand: nfo_snapshot.is_none(),
                        background_cpu_budgeted,
                        deferred_metadata_updates,
                    });
                }
                if process_images && let Some(series_paths) = series_paths.as_ref() {
                    let mut images = find_series_images(series_paths, None);
                    images.retain(|image| !is_resource_extrafanart_image(&image.path, &series_dir));
                    images.extend(extrafanart_local_images(series_paths, &series_dir));
                    images.sort_by(|left, right| left.path.cmp(&right.path));
                    if !images.is_empty() && queued_image_items.insert(source.series_id.clone()) {
                        image_candidates.push((source.series_id.clone(), images));
                    }
                }
                if let Some(last_series_id) = context.last_series_id.as_mut() {
                    *last_series_id = source.series_id.clone();
                }
                if let Some(last_season_id) = context.last_season_id.as_mut() {
                    last_season_id.clear();
                }
                if let Some(last_episode_id) = context.last_episode_id.as_mut() {
                    last_episode_id.clear();
                }
            }

            let season_number = source.season_number.unwrap_or_default();
            let season_dir = media_path.parent().unwrap_or(&series_dir);
            let new_season = context
                .last_season_id
                .as_deref()
                .is_none_or(|id| id != source.season_id.as_str());
            let mut season_paths = series_paths
                .as_ref()
                .map(|paths| paths.as_ref().clone())
                .unwrap_or_default();
            if process_images && season_dir != series_dir {
                season_paths = season_paths
                    .iter()
                    .filter(|path| is_prefixed_season_image(path, season_number))
                    .cloned()
                    .collect();
                let directory_paths = match context.directory_cache.get(season_dir).await {
                    Ok(paths) => Some(paths),
                    Err(error) => {
                        tracing::warn!(
                            item_id = %source.episode_id,
                            %error,
                            "local season directory could not be read"
                        );
                        report.mark_item_error(&source.episode_id, &error);
                        None
                    }
                };
                if let Some(directory_paths) = directory_paths {
                    season_paths.extend(directory_paths.iter().cloned());
                }
            }
            if new_season {
                let nfo_path = if process_nfo {
                    match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.season_id),
                        None => find_season_nfo(&series_dir, season_dir, season_number).await,
                    }
                } else {
                    None
                };
                if let Some(nfo_path) = nfo_path {
                    let metadata = nfo_snapshot
                        .as_deref_mut()
                        .and_then(|snapshot| snapshot.metadata_by_item.remove(&source.season_id));
                    let deferred_metadata_updates = nfo_snapshot
                        .as_deref()
                        .map(|snapshot| snapshot.deferred_metadata_updates.clone());
                    nfo_requests.push(SeriesNfoRequest {
                        item_id: source.season_id.clone(),
                        nfo_path,
                        metadata,
                        on_demand: nfo_snapshot.is_none(),
                        background_cpu_budgeted,
                        deferred_metadata_updates,
                    });
                }
                if process_images {
                    let images = find_series_images(&season_paths, Some(season_number));
                    if !images.is_empty() && queued_image_items.insert(source.season_id.clone()) {
                        image_candidates.push((source.season_id.clone(), images));
                    }
                }
                if let Some(last_season_id) = context.last_season_id.as_mut() {
                    *last_season_id = source.season_id.clone();
                }
                if let Some(last_episode_id) = context.last_episode_id.as_mut() {
                    last_episode_id.clear();
                }
            }

            let new_episode = context
                .last_episode_id
                .as_deref()
                .is_none_or(|id| id != source.episode_id.as_str());
            if new_episode {
                let nfo_path = if process_nfo {
                    match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.episode_id),
                        None => find_episode_nfo(&media_path).await,
                    }
                } else {
                    None
                };
                if let Some(nfo_path) = nfo_path {
                    let metadata = nfo_snapshot
                        .as_deref_mut()
                        .and_then(|snapshot| snapshot.metadata_by_item.remove(&source.episode_id));
                    let deferred_metadata_updates = nfo_snapshot
                        .as_deref()
                        .map(|snapshot| snapshot.deferred_metadata_updates.clone());
                    nfo_requests.push(SeriesNfoRequest {
                        item_id: source.episode_id.clone(),
                        nfo_path,
                        metadata,
                        on_demand: nfo_snapshot.is_none(),
                        background_cpu_budgeted,
                        deferred_metadata_updates,
                    });
                }
                if process_images {
                    let images = find_episode_images(&season_paths, &media_path);
                    if !images.is_empty() && queued_image_items.insert(source.episode_id.clone()) {
                        image_candidates.push((source.episode_id.clone(), images));
                    }
                }
                if let Some(last_episode_id) = context.last_episode_id.as_mut() {
                    *last_episode_id = source.episode_id.clone();
                }
            }
        }
        let nfo_item_ids = nfo_requests
            .iter()
            .map(|request| request.item_id.clone())
            .collect::<Vec<_>>();
        let nfo_results =
            run_bounded_tasks_in_order(nfo_requests, LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY, {
                let enricher = self.clone();
                let deferred_actor_credits = deferred_actor_credits.clone();
                move |request| {
                    let enricher = enricher.clone();
                    let deferred_actor_credits = deferred_actor_credits.clone();
                    async move {
                        let item_id = request.item_id.clone();
                        let result = if request.on_demand {
                            enricher
                                .enrich_nfo_item_with_actor_credit_batch(
                                    &request.item_id,
                                    &request.nfo_path,
                                    deferred_actor_credits,
                                    request.background_cpu_budgeted,
                                )
                                .await
                        } else {
                            enricher
                                .enrich_nfo_item_with_metadata(
                                    &request.item_id,
                                    &request.nfo_path,
                                    request.metadata,
                                    deferred_actor_credits,
                                    request.deferred_metadata_updates,
                                    request.background_cpu_budgeted,
                                )
                                .await
                        };
                        (item_id, result)
                    }
                }
            })
            .await;
        for (result, item_id) in nfo_results.into_iter().zip(nfo_item_ids) {
            match result {
                Ok((_, Ok(nfo_report))) => {
                    let failed = nfo_report.nfo_failed > 0;
                    report.merge(nfo_report);
                    if failed {
                        report.mark_item_failed(&item_id);
                    }
                }
                Ok((_, Err(error))) => {
                    tracing::warn!(item_id = %item_id, %error, "local series NFO failed");
                    report.nfo_failed += 1;
                    report.mark_item_error(&item_id, &error);
                }
                Err(error) => {
                    tracing::error!(item_id = %item_id, %error, "local series NFO task failed unexpectedly");
                    report.nfo_failed += 1;
                    report.mark_item_failed(&item_id);
                }
            }
        }
        self.index_images_batch(image_candidates, report, background_cpu_budgeted)
            .await;
        Ok(())
    }
}
