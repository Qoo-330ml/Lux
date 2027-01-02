use super::super::*;
use super::nfo_item::{PreloadedNfoBatchChecks, PreloadedNfoItemCheck};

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
                let (completed_item_ids, _) = self
                    .record_scan_job_metadata_stage(
                        scan_job_id,
                        item_ids,
                        batch_report,
                        &mut report,
                    )
                    .await?;
                report.locally_enriched_item_ids.extend(completed_item_ids);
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
                let (completed_item_ids, _) = self
                    .record_scan_job_metadata_stage(
                        scan_job_id,
                        item_ids,
                        batch_report,
                        &mut report,
                    )
                    .await?;
                report.locally_enriched_item_ids.extend(completed_item_ids);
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
                let (completed_item_ids, failed_item_ids) = self
                    .record_scan_job_metadata_stage(
                        scan_job_id,
                        item_ids,
                        batch_report,
                        &mut report,
                    )
                    .await?;
                let failed_item_id_set = failed_item_ids.into_iter().collect::<HashSet<_>>();
                report
                    .locally_enriched_item_ids
                    .extend(completed_item_ids.iter().cloned());
                let completed_item_id_set = completed_item_ids.into_iter().collect::<HashSet<_>>();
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
        self.enrich_series_scan_job_sources_with_prefetch(sources, report, context, options, None)
            .await;
    }

    pub(super) async fn enrich_series_scan_job_sources_with_prefetch(
        &self,
        sources: Vec<StoredSeriesMetadataSource>,
        report: &mut MetadataReport,
        context: &mut SeriesEnrichmentContext,
        options: SeriesEnrichmentOptions<'_>,
        preloaded_batch: Option<&mut PreloadedNfoBatchChecks>,
    ) {
        if let Err(error) = self
            .enrich_series_sources_with_prefetch(sources, report, context, options, preloaded_batch)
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
            let missing_dirs = source_page
                .iter()
                .filter_map(|source| {
                    let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
                    let dir = media_path.parent().unwrap_or(Path::new(".")).to_owned();
                    (!directory_cache.contains(&dir)).then_some(dir)
                })
                .collect::<Vec<_>>();
            if !missing_dirs.is_empty() {
                let _ = directory_cache
                    .prewarm(missing_dirs, LOCAL_NFO_PATH_DISCOVERY_CONCURRENCY)
                    .await;
            }

            let movie_override_keys = source_page
                .iter()
                .map(|source| (source.item_id.as_str(), "MOVIE"))
                .collect::<Vec<_>>();
            let metadata_only_nfos = self
                .resolve_metadata_only_nfo_overrides(&movie_override_keys)
                .await;
            let mut discovered_nfos = Vec::new();
            for source in source_page {
                let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
                if let Some(nfo_path) = metadata_only_nfos.get(&source.item_id) {
                    discovered_nfos.push((
                        source.item_id.clone(),
                        nfo_path.clone(),
                        media_path,
                        Some(None),
                    ));
                    continue;
                }
                let nfo_path = match directory_cache.find_nfo_path_cached(&media_path) {
                    Some(found) => found,
                    None => find_nfo_path(&media_path).await,
                };
                if let Some(nfo_path) = nfo_path {
                    let complementary =
                        directory_cache.find_movie_complementary_nfo_cached(&nfo_path);
                    discovered_nfos.push((
                        source.item_id.clone(),
                        nfo_path,
                        media_path,
                        complementary,
                    ));
                }
            }

            if !discovered_nfos.is_empty() {
                let mut nfo_item_ids = discovered_nfos
                    .iter()
                    .map(|(item_id, ..)| item_id.clone())
                    .collect::<Vec<_>>();
                nfo_item_ids.sort_unstable();
                nfo_item_ids.dedup();
                match self
                    .database
                    .list_media_item_metadata_by_ids(&nfo_item_ids)
                    .await
                {
                    Ok(mut metadata_by_item) => {
                        let mut preloaded_batch =
                            self.preload_nfo_batch_checks(&nfo_item_ids).await;
                        for (item_id, _, _, complementary) in &discovered_nfos {
                            if let Some(complementary) = complementary {
                                preloaded_batch
                                    .complementary_nfo_by_item
                                    .insert(item_id.clone(), complementary.clone());
                            }
                        }
                        self.prefetch_people_source_locators_for_nfo_page(
                            &nfo_item_ids,
                            &metadata_by_item,
                            &preloaded_batch,
                        )
                        .await;
                        let deferred_metadata_updates = DeferredLocalNfoMetadataUpdates::default();
                        let deferred_actor_credits = self
                            .people
                            .as_ref()
                            .map(|_| DeferredNfoActorCredits::default());
                        let mut nfo_requests = Vec::with_capacity(discovered_nfos.len());
                        let mut request_item_ids = Vec::with_capacity(discovered_nfos.len());
                        for (item_id, nfo_path, media_path, _) in discovered_nfos {
                            let preloaded = preloaded_batch.take_for_item(&item_id);
                            let metadata = metadata_by_item.remove(&item_id);
                            request_item_ids.push(item_id.clone());
                            nfo_requests.push((
                                ScanLocalMovieNfoRequest {
                                    item_id,
                                    nfo_path,
                                    media_path,
                                    metadata,
                                    deferred_metadata_updates: deferred_metadata_updates.clone(),
                                },
                                preloaded,
                            ));
                        }
                        let nfo_results = run_bounded_tasks_in_order(
                            nfo_requests,
                            LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY,
                            {
                                let enricher = self.clone();
                                let deferred_actor_credits = deferred_actor_credits.clone();
                                move |(request, preloaded)| {
                                    let enricher = enricher.clone();
                                    let deferred_actor_credits = deferred_actor_credits.clone();
                                    async move {
                                        let mut item_report = MetadataReport::default();
                                        enricher
                                            .enrich_nfo_item_best_effort_with_metadata_media_path_and_prefetch(
                                                &mut item_report,
                                                &request.item_id,
                                                &request.nfo_path,
                                                Some(&request.media_path),
                                                NfoMetadataLookup::OwnedSnapshot {
                                                    metadata: request.metadata.map(Box::new),
                                                    deferred_metadata_updates: request
                                                        .deferred_metadata_updates,
                                                },
                                                deferred_actor_credits,
                                                background_cpu_budgeted,
                                                Some(preloaded),
                                            )
                                            .await;
                                        item_report
                                    }
                                }
                            },
                        )
                        .await;
                        for (item_id, result) in request_item_ids.into_iter().zip(nfo_results) {
                            match result {
                                Ok(item_report) => report.merge(item_report),
                                Err(error) => {
                                    tracing::error!(
                                        item_id = %item_id,
                                        %error,
                                        "local movie NFO task failed unexpectedly"
                                    );
                                    report.nfo_failed += 1;
                                    report.mark_item_failed(&item_id);
                                }
                            }
                        }
                        self.flush_deferred_nfo_page(
                            report,
                            &deferred_metadata_updates,
                            deferred_actor_credits.as_ref(),
                        )
                        .await;
                    }
                    Err(error) => {
                        let error = MetadataError::Storage(error);
                        tracing::warn!(
                            item_count = nfo_item_ids.len(),
                            %error,
                            "local movie NFO metadata batch lookup failed; continuing with images"
                        );
                        for (item_id, ..) in discovered_nfos {
                            report.nfo_failed += 1;
                            report.mark_item_error(&item_id, &error);
                        }
                    }
                }
            }

            let page_item_ids = source_page
                .iter()
                .map(|source| source.item_id.clone())
                .collect::<Vec<_>>();
            let image_items = match self
                .database
                .list_item_images_with_metadata_by_ids(&page_item_ids)
                .await
            {
                Ok(page_indexed_images) => {
                    super::local_images::prepare_scan_local_movie_image_page(
                        source_page,
                        &page_indexed_images,
                        &mut directory_cache,
                        report,
                        background_cpu_budgeted,
                    )
                    .await
                }
                Err(error) => {
                    // Registration still avoids duplicate paths in storage; the allocator just
                    // cannot keep an already registered index for a recognisable file.
                    tracing::warn!(
                        item_count = source_page.len(),
                        %error,
                        "local movie image page could not read existing images"
                    );
                    let mut image_items = Vec::with_capacity(source_page.len());
                    for source in source_page {
                        if let Some((item, skipped_image_count)) =
                            prepare_scan_local_movie_image_batch_item(
                                source,
                                &[],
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
                    image_items
                }
            };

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
        for source_page in sources.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
            let video_override_keys = source_page
                .iter()
                .map(|source| (source.item_id.as_str(), "VIDEO"))
                .collect::<Vec<_>>();
            let metadata_only_nfos = self
                .resolve_metadata_only_nfo_overrides(&video_override_keys)
                .await;
            let mut discovered_nfos = Vec::new();
            for source in source_page {
                report.items_processed += 1;
                let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
                if let Some(nfo_path) = metadata_only_nfos.get(&source.item_id) {
                    discovered_nfos.push((source.item_id.clone(), nfo_path.clone(), media_path));
                    continue;
                }
                let nfo_path = media_path.with_extension("nfo");
                match fs::try_exists(&nfo_path).await {
                    Ok(true) => {
                        discovered_nfos.push((source.item_id.clone(), nfo_path, media_path));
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
            if discovered_nfos.is_empty() {
                continue;
            }
            let mut nfo_item_ids = discovered_nfos
                .iter()
                .map(|(item_id, ..)| item_id.clone())
                .collect::<Vec<_>>();
            nfo_item_ids.sort_unstable();
            nfo_item_ids.dedup();
            match self
                .database
                .list_media_item_metadata_by_ids(&nfo_item_ids)
                .await
            {
                Ok(mut metadata_by_item) => {
                    let mut preloaded_batch = self.preload_nfo_batch_checks(&nfo_item_ids).await;
                    self.prefetch_people_source_locators_for_nfo_page(
                        &nfo_item_ids,
                        &metadata_by_item,
                        &preloaded_batch,
                    )
                    .await;
                    let deferred_metadata_updates = DeferredLocalNfoMetadataUpdates::default();
                    let deferred_actor_credits = self
                        .people
                        .as_ref()
                        .map(|_| DeferredNfoActorCredits::default());
                    for (item_id, nfo_path, media_path) in discovered_nfos {
                        let preloaded = preloaded_batch.take_for_item(&item_id);
                        self.enrich_nfo_item_best_effort_with_metadata_media_path_and_prefetch(
                            report,
                            &item_id,
                            &nfo_path,
                            Some(&media_path),
                            NfoMetadataLookup::Snapshot {
                                metadata_by_item: &mut metadata_by_item,
                                deferred_metadata_updates: Some(deferred_metadata_updates.clone()),
                            },
                            deferred_actor_credits.clone(),
                            background_cpu_budgeted,
                            Some(preloaded),
                        )
                        .await;
                    }
                    self.flush_deferred_nfo_page(
                        report,
                        &deferred_metadata_updates,
                        deferred_actor_credits.as_ref(),
                    )
                    .await;
                }
                Err(error) => {
                    let error = MetadataError::Storage(error);
                    tracing::warn!(
                        item_count = nfo_item_ids.len(),
                        %error,
                        "local home video NFO metadata batch lookup failed; continuing with remaining items"
                    );
                    for (item_id, ..) in discovered_nfos {
                        report.nfo_failed += 1;
                        report.mark_item_error(&item_id, &error);
                    }
                }
            }
        }
    }

    pub(super) async fn enrich_home_video_sources_with_snapshot(
        &self,
        sources: Vec<StoredMediaSourcePath>,
        report: &mut MetadataReport,
        snapshot: &mut ScanLocalMetadataNfoSnapshot,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        mut preloaded_batch: Option<&mut PreloadedNfoBatchChecks>,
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
                let preloaded = preloaded_batch
                    .as_deref_mut()
                    .map(|batch| batch.take_for_item(&source.item_id));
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
                    preloaded,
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
        self.enrich_series_sources_with_prefetch(sources, report, context, options, None)
            .await
    }

    async fn enrich_series_sources_with_prefetch(
        &self,
        sources: Vec<StoredSeriesMetadataSource>,
        report: &mut MetadataReport,
        context: &mut SeriesEnrichmentContext,
        options: SeriesEnrichmentOptions<'_>,
        mut preloaded_batch: Option<&mut PreloadedNfoBatchChecks>,
    ) -> Result<(), MetadataError> {
        let SeriesEnrichmentOptions {
            mode,
            mut nfo_snapshot,
            deferred_actor_credits,
            background_cpu_budgeted,
        } = options;
        let process_images = mode.process_images();
        let process_nfo = mode.process_nfo();
        let uses_external_nfo_snapshot = nfo_snapshot.is_some();
        let metadata_only_nfos = if process_nfo && !uses_external_nfo_snapshot {
            let mut override_keys = Vec::with_capacity(sources.len() * 3);
            for source in &sources {
                override_keys.push((source.series_id.as_str(), "SERIES"));
                override_keys.push((source.season_id.as_str(), "SEASON"));
                override_keys.push((source.episode_id.as_str(), "EPISODE"));
            }
            self.resolve_metadata_only_nfo_overrides(&override_keys)
                .await
        } else {
            HashMap::new()
        };
        let mut image_candidates = Vec::new();
        let mut queued_image_items = HashSet::new();
        let mut checked_series_images = HashSet::new();
        let mut checked_season_images = HashSet::new();
        let mut queued_nfo_items = HashSet::new();
        let mut nfo_requests: Vec<(SeriesNfoRequest, Option<PreloadedNfoItemCheck>)> = Vec::new();
        for source in sources {
            report.items_processed += 1;
            let root = PathBuf::from(&source.root_path);
            let media_path = root.join(&source.relative_path);
            let Some(series_dir) = series_directory(&root, &source.relative_path) else {
                continue;
            };
            let new_series = context
                .last_series_id
                .as_deref()
                .is_none_or(|id| id != source.series_id.as_str());
            let season_number = source.season_number.unwrap_or_default();
            let season_dir = media_path.parent().unwrap_or(&series_dir);
            let new_season = new_series
                || context
                    .last_season_id
                    .as_deref()
                    .is_none_or(|id| id != source.season_id.as_str());
            let new_episode = new_season
                || context
                    .last_episode_id
                    .as_deref()
                    .is_none_or(|id| id != source.episode_id.as_str());

            let needs_series_images =
                process_images && new_series && !checked_series_images.contains(&source.series_id);
            let needs_season_images =
                process_images && new_season && !checked_season_images.contains(&source.season_id);
            let series_paths = if needs_series_images
                || needs_season_images
                || (process_images && new_episode && season_dir == series_dir)
            {
                resolve_series_paths_cached(context, &series_dir, &source.episode_id, report).await
            } else {
                None
            };

            if new_series {
                if process_nfo && queued_nfo_items.insert(source.series_id.clone()) {
                    let nfo_path = match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.series_id),
                        None => match metadata_only_nfos.get(&source.series_id) {
                            Some(path) => Some(path.clone()),
                            None => {
                                match context.directory_cache.find_tvshow_nfo_cached(&series_dir) {
                                    Some(found) => found,
                                    None => find_tvshow_nfo(&series_dir).await,
                                }
                            }
                        },
                    };
                    if let Some(nfo_path) = nfo_path {
                        push_series_nfo_request(
                            &mut nfo_requests,
                            &source.series_id,
                            nfo_path,
                            false,
                            nfo_snapshot.as_deref_mut(),
                            preloaded_batch.as_deref_mut(),
                            background_cpu_budgeted,
                        );
                    }
                }
                if needs_series_images
                    && checked_series_images.insert(source.series_id.clone())
                    && let Some(series_paths) = series_paths.as_ref()
                {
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

            let season_dir_paths = if process_images
                && season_dir != series_dir
                && (needs_season_images || new_episode)
            {
                match context.directory_cache.get(season_dir).await {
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
                }
            } else {
                None
            };

            if new_season {
                if process_nfo && queued_nfo_items.insert(source.season_id.clone()) {
                    let nfo_path = match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.season_id),
                        None => match metadata_only_nfos.get(&source.season_id) {
                            Some(path) => Some(path.clone()),
                            None => match context.directory_cache.find_season_nfo_cached(
                                &series_dir,
                                season_dir,
                                season_number,
                            ) {
                                Some(found) => found,
                                None => {
                                    find_season_nfo(&series_dir, season_dir, season_number).await
                                }
                            },
                        },
                    };
                    if let Some(nfo_path) = nfo_path {
                        push_series_nfo_request(
                            &mut nfo_requests,
                            &source.season_id,
                            nfo_path,
                            false,
                            nfo_snapshot.as_deref_mut(),
                            preloaded_batch.as_deref_mut(),
                            background_cpu_budgeted,
                        );
                    }
                }
                if needs_season_images && checked_season_images.insert(source.season_id.clone()) {
                    let images = if season_dir == series_dir {
                        series_paths
                            .as_deref()
                            .map(|paths| find_series_images(paths, Some(season_number)))
                            .unwrap_or_default()
                    } else {
                        let mut season_paths = series_paths
                            .as_deref()
                            .map(|paths| {
                                paths
                                    .iter()
                                    .filter(|path| is_prefixed_season_image(path, season_number))
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if let Some(directory_paths) = season_dir_paths.as_ref() {
                            season_paths.extend(directory_paths.iter().cloned());
                        }
                        find_series_images(&season_paths, Some(season_number))
                    };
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

            if new_episode {
                if process_nfo && queued_nfo_items.insert(source.episode_id.clone()) {
                    let nfo_path = match nfo_snapshot.as_deref_mut() {
                        Some(snapshot) => snapshot.nfo_paths_by_item.remove(&source.episode_id),
                        None => match metadata_only_nfos.get(&source.episode_id) {
                            Some(path) => Some(path.clone()),
                            None => {
                                match context.directory_cache.find_episode_nfo_cached(&media_path) {
                                    Some(found) => found,
                                    None => find_episode_nfo(&media_path).await,
                                }
                            }
                        },
                    };
                    if let Some(nfo_path) = nfo_path {
                        push_series_nfo_request(
                            &mut nfo_requests,
                            &source.episode_id,
                            nfo_path,
                            true,
                            nfo_snapshot.as_deref_mut(),
                            preloaded_batch.as_deref_mut(),
                            background_cpu_budgeted,
                        );
                    }
                }
                if process_images {
                    let episode_paths = if season_dir == series_dir {
                        series_paths.as_deref().map(Vec::as_slice)
                    } else {
                        season_dir_paths.as_deref().map(Vec::as_slice)
                    }
                    .unwrap_or_default();
                    let images = find_episode_images(episode_paths, &media_path);
                    if !images.is_empty() && queued_image_items.insert(source.episode_id.clone()) {
                        image_candidates.push((source.episode_id.clone(), images));
                    }
                }
                if let Some(last_episode_id) = context.last_episode_id.as_mut() {
                    *last_episode_id = source.episode_id.clone();
                }
            }
        }
        if uses_external_nfo_snapshot {
            self.run_series_nfo_request_batch(nfo_requests, deferred_actor_credits, report)
                .await;
        } else if !nfo_requests.is_empty() {
            let mut request_iter = nfo_requests.into_iter().peekable();
            while request_iter.peek().is_some() {
                let mut page = Vec::with_capacity(LOCAL_IMAGE_ITEM_BATCH_SIZE);
                for _ in 0..LOCAL_IMAGE_ITEM_BATCH_SIZE {
                    let Some(item) = request_iter.next() else {
                        break;
                    };
                    page.push(item);
                }
                let mut page_item_ids = page
                    .iter()
                    .map(|(request, _)| request.item_id.clone())
                    .collect::<Vec<_>>();
                page_item_ids.sort_unstable();
                page_item_ids.dedup();
                let mut metadata_by_item = self
                    .database
                    .list_media_item_metadata_by_ids(&page_item_ids)
                    .await?;
                let mut local_preloaded = self.preload_nfo_batch_checks(&page_item_ids).await;
                if let (Some(people), Some(person_states)) = (
                    &self.people,
                    local_preloaded.person_index_states_by_item.as_ref(),
                ) {
                    let episode_locator_ids = page
                        .iter()
                        .filter(|(request, _)| {
                            request.is_episode && !person_states.contains_key(&request.item_id)
                        })
                        .map(|(request, _)| request.item_id.clone())
                        .collect::<Vec<_>>();
                    if !episode_locator_ids.is_empty() {
                        people
                            .prefetch_item_source_locators(&episode_locator_ids)
                            .await;
                    }
                }
                let deferred_metadata_updates = DeferredLocalNfoMetadataUpdates::default();
                let owns_actor_credits = deferred_actor_credits.is_none();
                let page_actor_credits = deferred_actor_credits.clone().or_else(|| {
                    self.people
                        .as_ref()
                        .map(|_| DeferredNfoActorCredits::default())
                });
                let prepared_page = page
                    .into_iter()
                    .map(|(mut request, _)| {
                        let preloaded = local_preloaded.take_for_item(&request.item_id);
                        request.metadata = metadata_by_item.remove(&request.item_id);
                        request.deferred_metadata_updates = Some(deferred_metadata_updates.clone());
                        (request, Some(preloaded))
                    })
                    .collect::<Vec<_>>();
                self.run_series_nfo_request_batch(
                    prepared_page,
                    page_actor_credits.clone(),
                    report,
                )
                .await;
                self.flush_deferred_nfo_page(
                    report,
                    &deferred_metadata_updates,
                    owns_actor_credits
                        .then_some(page_actor_credits.as_ref())
                        .flatten(),
                )
                .await;
            }
        }
        self.index_images_batch(image_candidates, report, background_cpu_budgeted)
            .await;
        Ok(())
    }

    async fn run_series_nfo_request_batch(
        &self,
        nfo_requests: Vec<(SeriesNfoRequest, Option<PreloadedNfoItemCheck>)>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        report: &mut MetadataReport,
    ) {
        if nfo_requests.is_empty() {
            return;
        }
        let nfo_item_ids = nfo_requests
            .iter()
            .map(|(request, _)| request.item_id.clone())
            .collect::<Vec<_>>();
        let nfo_results =
            run_bounded_tasks_in_order(nfo_requests, LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY, {
                let enricher = self.clone();
                let deferred_actor_credits = deferred_actor_credits.clone();
                move |(request, preloaded)| {
                    let enricher = enricher.clone();
                    let deferred_actor_credits = deferred_actor_credits.clone();
                    async move {
                        let item_id = request.item_id.clone();
                        let result = enricher
                            .enrich_nfo_item_with_metadata_media_path_and_prefetch(
                                &request.item_id,
                                &request.nfo_path,
                                None,
                                request.metadata,
                                deferred_actor_credits,
                                request.deferred_metadata_updates,
                                request.background_cpu_budgeted,
                                preloaded,
                            )
                            .await;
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
    }
}

async fn resolve_series_paths_cached(
    context: &mut SeriesEnrichmentContext,
    series_dir: &Path,
    episode_id: &str,
    report: &mut MetadataReport,
) -> Option<Arc<Vec<PathBuf>>> {
    if let Some(cached) = context.series_paths_cache.get(series_dir) {
        return Some(Arc::clone(cached));
    }
    let mut paths = match context.directory_cache.get(series_dir).await {
        Ok(paths) => paths.as_ref().clone(),
        Err(error) => {
            tracing::warn!(
                item_id = %episode_id,
                %error,
                "local series directory could not be read"
            );
            report.mark_item_error(episode_id, &error);
            return None;
        }
    };
    let extrafanart_ok =
        match append_extrafanart_image_paths(&mut paths, series_dir, &mut context.directory_cache)
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    item_id = %episode_id,
                    %error,
                    "local series extrafanart directory could not be read"
                );
                report.mark_item_error(episode_id, &error);
                false
            }
        };
    let paths = Arc::new(paths);
    if extrafanart_ok {
        context
            .series_paths_cache
            .insert(series_dir.to_owned(), Arc::clone(&paths));
    }
    Some(paths)
}

fn push_series_nfo_request(
    requests: &mut Vec<(SeriesNfoRequest, Option<PreloadedNfoItemCheck>)>,
    item_id: &str,
    nfo_path: PathBuf,
    is_episode: bool,
    nfo_snapshot: Option<&mut ScanLocalMetadataNfoSnapshot>,
    preloaded_batch: Option<&mut PreloadedNfoBatchChecks>,
    background_cpu_budgeted: bool,
) {
    let (metadata, deferred_metadata_updates) = match nfo_snapshot {
        Some(snapshot) => (
            snapshot.metadata_by_item.remove(item_id),
            Some(snapshot.deferred_metadata_updates.clone()),
        ),
        None => (None, None),
    };
    let preloaded = preloaded_batch.map(|batch| batch.take_for_item(item_id));
    requests.push((
        SeriesNfoRequest {
            item_id: item_id.to_owned(),
            nfo_path,
            metadata,
            is_episode,
            background_cpu_budgeted,
            deferred_metadata_updates,
        },
        preloaded,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{libraries::LibraryService, scanner::LibraryScanner},
        config::Config,
        library::LibraryKind,
    };

    fn encode_png(rgba: [u8; 4]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(1, 1, image::Rgba(rgba)))
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode png");
        cursor.into_inner()
    }

    #[tokio::test]
    async fn series_enrichment_context_caches_series_paths_and_extrafanart_across_episodes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Series");
        let series_dir = media_root.join("Show (2024)");
        let extrafanart_dir = series_dir.join("extrafanart");
        let season1_dir = series_dir.join("Season 01");
        let season2_dir = series_dir.join("Season 02");
        tokio::fs::create_dir_all(&extrafanart_dir).await?;
        tokio::fs::create_dir_all(&season1_dir).await?;
        tokio::fs::create_dir_all(&season2_dir).await?;
        tokio::fs::write(series_dir.join("poster.png"), encode_png([10, 20, 30, 255])).await?;
        tokio::fs::write(
            series_dir.join("season01-poster.png"),
            encode_png([40, 50, 60, 255]),
        )
        .await?;
        tokio::fs::write(
            series_dir.join("season02-poster.png"),
            encode_png([70, 80, 90, 255]),
        )
        .await?;
        tokio::fs::write(
            extrafanart_dir.join("extra1.png"),
            encode_png([100, 110, 120, 255]),
        )
        .await?;
        for ep in 1..=3 {
            tokio::fs::write(
                season1_dir.join(format!("Show.S01E{ep:02}.mkv")),
                b"episode",
            )
            .await?;
            tokio::fs::write(
                season1_dir.join(format!("Show.S01E{ep:02}-thumb.png")),
                encode_png([ep as u8, 200, 50, 255]),
            )
            .await?;
        }
        tokio::fs::write(season2_dir.join("Show.S02E01.mkv"), b"episode").await?;

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Series", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;

        let sources = database
            .list_series_metadata_sources_page(&library.id.to_string(), 100, 0)
            .await?;
        assert_eq!(sources.len(), 4);

        let enricher = MetadataEnricher::new(database.clone());
        let mut context = SeriesEnrichmentContext::tracking_hierarchy();
        let mut report = MetadataReport::default();
        enricher
            .enrich_series_sources(
                sources,
                &mut report,
                &mut context,
                SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesOnly, false),
            )
            .await?;

        assert_eq!(context.series_paths_cache.len(), 1);
        let cached_series_paths = context
            .series_paths_cache
            .get(&series_dir)
            .ok_or("series_dir must be cached in SeriesEnrichmentContext")?;
        assert!(
            cached_series_paths
                .iter()
                .any(|path| path.ends_with("extrafanart/extra1.png")),
            "cached series_paths must include validated extrafanart entries"
        );
        // 1 series poster + 1 series extrafanart + 2 season posters + 3 episode thumbs = 7 images.
        assert_eq!(report.images_found, 7);
        Ok(())
    }

    #[tokio::test]
    async fn library_movie_and_series_enrichment_batches_nfo_and_actor_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config_dir = directory.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let movie_root = directory.path().join("Movies");
        for idx in 1..=4 {
            let folder = format!("Movie {idx:02} (2024)");
            let movie_dir = movie_root.join(&folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("Movie.{idx:02}.2024.mkv")), b"video").await?;
            tokio::fs::write(
                movie_dir.join("movie.nfo"),
                format!(
                    "<movie><title>Batch Movie {idx}</title><year>2024</year><tmdbid>{}</tmdbid><actor><name>Shared Actor</name><tmdbid>5001</tmdbid></actor></movie>",
                    2000 + idx
                ),
            )
            .await?;
        }
        let series_root = directory.path().join("Series");
        let series_dir = series_root.join("Batch Show (2024)");
        let season_dir = series_dir.join("Season 01");
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(
            series_dir.join("tvshow.nfo"),
            "<tvshow><title>Batch Show NFO</title><year>2024</year></tvshow>",
        )
        .await?;
        for ep in 1..=3 {
            tokio::fs::write(
                season_dir.join(format!("Batch.Show.S01E{ep:02}.mkv")),
                b"video",
            )
            .await?;
            tokio::fs::write(
                season_dir.join(format!("Batch.Show.S01E{ep:02}.nfo")),
                format!("<episodedetails><title>Ep {ep}</title></episodedetails>"),
            )
            .await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let movie_lib = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                movie_lib.id,
                movie_root.to_str().ok_or("non-UTF8 movie root")?,
            )
            .await?;
        let series_lib = libraries
            .create_library("Series", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(
                series_lib.id,
                series_root.to_str().ok_or("non-UTF8 series root")?,
            )
            .await?;
        let scanner = LibraryScanner::new(database.clone());
        scanner.scan_movie_library(movie_lib.id).await?;
        scanner.scan_series_library(series_lib.id).await?;

        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
            .with_people(PeopleService::new(config_dir).with_database(database.clone()));

        let first_movie_report = enricher.enrich_movie_library(movie_lib.id).await?;
        assert_eq!(first_movie_report.nfo_loaded, 4);
        assert_eq!(first_movie_report.nfo_failed, 0);

        // Second pass on all 4 unchanged movies:
        // 1 (source page) + 1 (metadata batch) + 1 (NFO snapshots batch)
        // + 1 (person index states batch) + 1 (existing images batch) = 5 queries total.
        database.reset_query_count();
        let second_movie_report = enricher.enrich_movie_library(movie_lib.id).await?;
        assert_eq!(second_movie_report.nfo_loaded, 0);
        assert_eq!(second_movie_report.nfo_skipped, 4);
        assert_eq!(
            database.query_count(),
            5,
            "unchanged movie library enrichment must batch metadata, NFO cache, person state, and image lookups"
        );

        let first_series_report = enricher.enrich_series_library(series_lib.id).await?;
        assert_eq!(first_series_report.nfo_loaded, 4);
        assert_eq!(first_series_report.nfo_failed, 0);

        // Second pass on unchanged series (1 tvshow.nfo + 3 episode NFOs):
        // 1 (source page) + 1 (metadata batch) + 1 (NFO snapshots batch)
        // + 1 (person index states batch) = 4 queries total.
        database.reset_query_count();
        let second_series_report = enricher.enrich_series_library(series_lib.id).await?;
        assert_eq!(second_series_report.nfo_loaded, 0);
        assert_eq!(second_series_report.nfo_skipped, 4);
        assert_eq!(
            database.query_count(),
            4,
            "unchanged series library enrichment must batch metadata, NFO cache, and person state lookups"
        );
        Ok(())
    }
}
