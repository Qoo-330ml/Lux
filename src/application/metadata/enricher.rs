use super::*;

impl MetadataEnricher {
    pub fn new(database: Database) -> Self {
        Self {
            database,
            people: None,
            local_nfo: None,
            resources: ResourceMetrics::new(),
            #[cfg(test)]
            scan_local_movie_nfo_concurrency_probe: None,
        }
    }

    pub fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.resources = resources;
        self
    }

    pub fn with_people(mut self, people: PeopleService) -> Self {
        self.people = Some(people);
        self
    }

    pub fn with_nfo_store(mut self, local_nfo: LocalNfoMetadataStore) -> Self {
        self.local_nfo = Some(local_nfo);
        self
    }

    pub fn with_movie_nfo_store(self, local_nfo: LocalNfoMetadataStore) -> Self {
        self.with_nfo_store(local_nfo)
    }

    pub async fn enrich_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        let movie_sources = self
            .database
            .list_movie_metadata_sources_for_incremental_scan(scan_job_id)
            .await?;
        self.enrich_movie_sources(movie_sources, &mut report, true)
            .await;

        let home_video_sources = self
            .database
            .list_home_video_metadata_sources_for_incremental_scan(scan_job_id)
            .await?;
        self.enrich_home_video_sources(home_video_sources, &mut report, true)
            .await;

        let series_sources = self
            .database
            .list_series_metadata_sources_for_incremental_scan(scan_job_id)
            .await?;
        let mut series_context = SeriesEnrichmentContext::tracking_hierarchy();
        self.enrich_series_sources(
            series_sources,
            &mut report,
            &mut series_context,
            SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesAndNfo, true),
        )
        .await?;
        Ok(report)
    }

    pub async fn enrich_scan_job(
        &self,
        scan_job_id: &str,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        loop {
            let sources = self
                .database
                .list_scan_job_target_movie_items_page(
                    scan_job_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    0,
                )
                .await?;
            if sources.is_empty() {
                break;
            }
            let item_ids = sources
                .iter()
                .map(|source| source.item_id.clone())
                .collect::<Vec<_>>();
            let mut batch_report = MetadataReport::default();
            self.enrich_movie_sources(sources, &mut batch_report, true)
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
        }

        loop {
            let sources = self
                .database
                .list_scan_job_target_home_video_items_page(
                    scan_job_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    0,
                )
                .await?;
            if sources.is_empty() {
                break;
            }
            let item_ids = sources
                .iter()
                .map(|source| source.item_id.clone())
                .collect::<Vec<_>>();
            let mut batch_report = MetadataReport::default();
            self.enrich_home_video_sources(sources, &mut batch_report, true)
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
        }

        let mut series_context = SeriesEnrichmentContext::default();
        loop {
            let sources = self
                .database
                .list_scan_job_target_series_items_page(
                    scan_job_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    0,
                )
                .await?;
            if sources.is_empty() {
                break;
            }
            let item_ids = sources
                .iter()
                .map(|source| source.episode_id.clone())
                .collect::<Vec<_>>();
            let mut batch_report = MetadataReport::default();
            self.enrich_series_scan_job_sources(
                sources,
                &mut batch_report,
                &mut series_context,
                SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesAndNfo, true),
            )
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
        }
        Ok(report)
    }

    pub async fn enrich_one_scan_job_target(
        &self,
        scan_job_id: &str,
    ) -> Result<Option<MetadataReport>, MetadataError> {
        let report = self.enrich_scan_job_batch(scan_job_id, 1).await?;
        Ok((report.items_processed > 0).then_some(report))
    }

    pub async fn enrich_scan_job_targets(
        &self,
        scan_job_id: &str,
        batch_size: usize,
    ) -> Result<MetadataReport, MetadataError> {
        // The target queries use offset 0 because successful targets move out of
        // the PENDING set when they are marked DONE or FAILED below.
        self.enrich_scan_job_batch(
            scan_job_id,
            batch_size.clamp(
                MIN_SCAN_JOB_METADATA_BATCH_SIZE,
                MAX_SCAN_JOB_METADATA_BATCH_SIZE,
            ),
        )
        .await
    }

    pub(crate) async fn index_scan_local_metadata_batch_images(
        &self,
        filesystem_entry_ids: &[String],
    ) -> Result<ScanLocalMetadataImageBatch, MetadataError> {
        let sources = self
            .database
            .list_scan_local_metadata_sources(filesystem_entry_ids)
            .await?;
        let (movies, _, episodes) = split_scan_local_metadata_sources(&sources);
        let mut report = MetadataReport::default();
        let mut directory_cache = DirectoryPathCache::default();
        if let Some((first_movie, remaining_movies)) = movies.split_first() {
            // Publish the first poster as soon as it is ready. Later pages use the
            // bounded multi-item transaction to reduce SQLite/PostgreSQL write churn.
            self.index_scan_local_movie_image_page(
                std::slice::from_ref(first_movie),
                &mut directory_cache,
                &mut report,
            )
            .await?;
            for page in remaining_movies.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
                self.index_scan_local_movie_image_page(page, &mut directory_cache, &mut report)
                    .await?;
            }
        }
        let mut series_context = SeriesEnrichmentContext::tracking_hierarchy();
        self.enrich_series_scan_job_sources(
            episodes,
            &mut report,
            &mut series_context,
            SeriesEnrichmentOptions::new(SeriesEnrichmentMode::ImagesOnly, true),
        )
        .await;
        Ok(ScanLocalMetadataImageBatch { report, sources })
    }

    pub(crate) async fn index_scan_local_metadata_file_change_image(
        &self,
        source_snapshot: &[StoredScanLocalMetadataSource],
        image_path: &Path,
        remove: bool,
    ) -> Result<usize, MetadataError> {
        if !remove
            && is_extrafanart_image_path(image_path)
            && !is_regular_extrafanart_image_path(image_path).await?
        {
            return Ok(0);
        }
        let mut candidates = Vec::<(String, LocalImage)>::new();
        for source in source_snapshot {
            let root = Path::new(&source.root_path);
            let media_path = root.join(&source.relative_path);
            match source.item_type.as_str() {
                "MOVIE" | "VIDEO" => {
                    if let Some(media_stem) =
                        media_path.file_stem().and_then(|value| value.to_str())
                        && let Some(image_type) = if is_resource_extrafanart_image(
                            image_path,
                            media_path.parent().unwrap_or(Path::new(".")),
                        ) {
                            Some(ImageType::Fanart)
                        } else {
                            image_type_for_media(image_path, media_stem)
                                .or_else(|| image_type_for(image_path))
                        }
                    {
                        push_changed_local_image_candidate(
                            &mut candidates,
                            &source.item_id,
                            image_type,
                            image_path,
                        );
                    }
                }
                "EPISODE" => {
                    let Some(series_dir) = series_directory(root, &source.relative_path) else {
                        continue;
                    };
                    let season_number = source.season_number.unwrap_or_default();
                    let season_dir = media_path.parent().unwrap_or(&series_dir);
                    let image_parent = image_path.parent();
                    let one_path = [image_path.to_owned()];
                    if is_resource_extrafanart_image(image_path, &series_dir)
                        && let Some(series_id) = source.series_id.as_deref()
                    {
                        push_changed_local_image_candidate(
                            &mut candidates,
                            series_id,
                            ImageType::Fanart,
                            image_path,
                        );
                    }
                    if image_parent == Some(series_dir.as_path())
                        && let Some(series_id) = source.series_id.as_deref()
                    {
                        for image in find_series_images(&one_path, None) {
                            push_changed_local_image_candidate(
                                &mut candidates,
                                series_id,
                                image.image_type,
                                &image.path,
                            );
                        }
                        if is_prefixed_season_image(image_path, season_number) {
                            for image in find_series_images(&one_path, Some(season_number)) {
                                if let Some(season_id) = source.season_id.as_deref() {
                                    push_changed_local_image_candidate(
                                        &mut candidates,
                                        season_id,
                                        image.image_type,
                                        &image.path,
                                    );
                                }
                            }
                        }
                    }
                    if image_parent == Some(season_dir)
                        && let Some(season_id) = source.season_id.as_deref()
                    {
                        for image in find_series_images(&one_path, Some(season_number)) {
                            push_changed_local_image_candidate(
                                &mut candidates,
                                season_id,
                                image.image_type,
                                &image.path,
                            );
                        }
                    }
                    if image_parent == media_path.parent() {
                        for image in find_episode_images(&one_path, &media_path) {
                            push_changed_local_image_candidate(
                                &mut candidates,
                                &source.item_id,
                                image.image_type,
                                &image.path,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        if candidates.is_empty() {
            return Ok(0);
        }

        let mut item_ids = candidates
            .iter()
            .map(|(item_id, _)| item_id.clone())
            .collect::<Vec<_>>();
        item_ids.sort_unstable();
        item_ids.dedup();
        let indexed_images = self.database.list_item_images_by_ids(&item_ids).await?;
        if remove {
            let mut removed_count = 0_usize;
            let changed_path = image_path.to_string_lossy();
            for (item_id, image) in candidates {
                let existing = indexed_images
                    .get(&item_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                for indexed in existing.iter().filter(|indexed| {
                    indexed.source == "LOCAL"
                        && indexed.image_type == image.image_type.as_str()
                        && indexed.local_path == changed_path
                }) {
                    if self
                        .database
                        .delete_item_image(&item_id, &indexed.id)
                        .await?
                    {
                        removed_count = removed_count.saturating_add(1);
                    }
                }
            }
            return Ok(removed_count);
        }

        let mut inserts_by_item = BTreeMap::<String, ItemImageBatchInsert>::new();
        let mut assigned_indexes = BTreeMap::<String, BTreeMap<&'static str, BTreeSet<i64>>>::new();
        for (item_id, image) in candidates {
            let indexed = indexed_images
                .get(&item_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if image.image_type == ImageType::Thumb
                && indexed.iter().any(|existing| {
                    existing.image_type.eq_ignore_ascii_case("FANART")
                        && Path::new(&existing.local_path) == image.path
                })
            {
                continue;
            }
            let prepared = prepare_local_image(image.clone(), true)
                .await
                .map_err(|error| MetadataError::Io {
                    path: error.path,
                    source: error.error,
                })?;
            let local_path = prepared.image.path.to_string_lossy().into_owned();
            let item_assigned = assigned_indexes.entry(item_id.clone()).or_default();
            let image_index = next_local_image_index(
                image.image_type,
                &prepared.image.path,
                indexed,
                item_assigned,
            );
            let insert =
                inserts_by_item
                    .entry(item_id.clone())
                    .or_insert_with(|| ItemImageBatchInsert {
                        item_id: item_id.clone(),
                        images: Vec::new(),
                        clear_poster_fallback: false,
                    });
            insert.clear_poster_fallback |=
                matches!(image.image_type, ImageType::Poster | ImageType::Thumb);
            insert.images.push(ItemImageInsert {
                image_type: image.image_type.as_str().to_owned(),
                image_index,
                local_path,
                file_size: prepared.file_size,
                width: prepared.dimensions.map(|(width, _)| width),
                height: prepared.dimensions.map(|(_, height)| height),
                content_tag: prepared.content_tag,
                source: "LOCAL".to_owned(),
                source_url: None,
            });
        }
        self.database
            .insert_item_images_batch_at_indices(&inserts_by_item.into_values().collect::<Vec<_>>())
            .await
            .map_err(MetadataError::Storage)
    }

    pub(super) async fn index_scan_local_movie_image_page(
        &self,
        sources: &[StoredMediaSourcePath],
        directory_cache: &mut DirectoryPathCache,
        report: &mut MetadataReport,
    ) -> Result<(), MetadataError> {
        let item_ids = sources
            .iter()
            .map(|source| source.item_id.clone())
            .collect::<Vec<_>>();
        let indexed_images = self.database.list_item_images_by_ids(&item_ids).await?;
        let mut items = Vec::with_capacity(sources.len());
        for source in sources {
            report.items_processed += 1;
            let indexed = indexed_images
                .get(&source.item_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if let Some((item, skipped_image_count)) = prepare_scan_local_movie_image_batch_item(
                source,
                indexed,
                directory_cache,
                report,
                true,
            )
            .await
            {
                if skipped_image_count > 0 {
                    report.mark_item_image_skipped(&source.item_id);
                }
                items.push(item);
            }
        }
        if !items.is_empty() {
            report.images_found += self
                .database
                .insert_item_images_batch_at_indices(&items)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn enrich_scan_local_metadata_batch_nfo(
        &self,
        source_snapshot: Vec<StoredScanLocalMetadataSource>,
        excluded_item_ids: &[String],
    ) -> Result<ScanLocalMetadataNfoBatch, MetadataError> {
        let item_count = source_snapshot.len();
        let started = Instant::now();
        let result = self
            .enrich_scan_local_metadata_batch_nfo_inner(source_snapshot, excluded_item_ids, None)
            .await;
        let complete = result
            .as_ref()
            .is_ok_and(|batch| batch.report.failed_item_ids.is_empty());
        self.resources.record_metadata_batch(
            "local_nfo_page",
            item_count,
            started.elapsed(),
            complete,
        );
        result
    }

    pub(crate) async fn enrich_scan_local_metadata_file_change_nfo(
        &self,
        source_snapshot: Vec<StoredScanLocalMetadataSource>,
        changed_nfo_path: &Path,
    ) -> Result<ScanLocalMetadataNfoBatch, MetadataError> {
        let item_count = source_snapshot.len();
        let started = Instant::now();
        let result = self
            .enrich_scan_local_metadata_batch_nfo_inner(
                source_snapshot,
                &[],
                Some(changed_nfo_path),
            )
            .await;
        let complete = result
            .as_ref()
            .is_ok_and(|batch| batch.report.failed_item_ids.is_empty());
        self.resources.record_metadata_batch(
            "local_nfo_file_change",
            item_count,
            started.elapsed(),
            complete,
        );
        result
    }

    pub(super) async fn enrich_scan_local_metadata_batch_nfo_inner(
        &self,
        source_snapshot: Vec<StoredScanLocalMetadataSource>,
        excluded_item_ids: &[String],
        changed_nfo_path: Option<&Path>,
    ) -> Result<ScanLocalMetadataNfoBatch, MetadataError> {
        let excluded_item_ids = excluded_item_ids
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let mut sources = source_snapshot
            .into_iter()
            .filter(|source| !excluded_item_ids.contains(source.item_id.as_str()))
            .collect::<Vec<_>>();
        let requested_source_identities = sources
            .iter()
            .map(|source| (source.item_id.clone(), source.source_id.clone()))
            .collect::<Vec<_>>();
        let current_item_ids = self
            .database
            .list_current_scan_local_metadata_item_ids(&requested_source_identities)
            .await?
            .into_iter()
            .collect::<HashSet<_>>();
        sources.retain(|source| current_item_ids.contains(&source.item_id));
        let mut nfo_snapshot = scan_local_metadata_nfo_paths(&sources).await;
        #[cfg(test)]
        if let Some(gate) = self
            .scan_local_movie_nfo_concurrency_probe
            .as_ref()
            .and_then(|probe| probe.identity_conflict_gate.as_ref())
        {
            nfo_snapshot
                .deferred_metadata_updates
                .identity_conflict_gate = Some(Arc::clone(gate));
        }
        if let Some(changed_nfo_path) = changed_nfo_path {
            let movie_item_ids = sources
                .iter()
                .filter(|source| source.item_type == "MOVIE")
                .map(|source| source.item_id.as_str())
                .collect::<HashSet<_>>();
            let changed_is_movie_nfo =
                changed_nfo_path.file_name() == Some(std::ffi::OsStr::new("movie.nfo"));
            let affected_item_ids = nfo_snapshot
                .nfo_paths_by_item
                .iter()
                .filter(|(item_id, nfo_path)| {
                    nfo_path.as_path() == changed_nfo_path
                        || (changed_is_movie_nfo
                            && movie_item_ids.contains(item_id.as_str())
                            && nfo_path.parent() == changed_nfo_path.parent())
                })
                .map(|(item_id, _)| item_id.clone())
                .collect::<HashSet<_>>();
            nfo_snapshot
                .nfo_paths_by_item
                .retain(|item_id, _| affected_item_ids.contains(item_id));
            sources.retain(|source| {
                affected_item_ids.contains(&source.item_id)
                    || source
                        .series_id
                        .as_ref()
                        .is_some_and(|series_id| affected_item_ids.contains(series_id))
                    || source
                        .season_id
                        .as_ref()
                        .is_some_and(|season_id| affected_item_ids.contains(season_id))
            });
        }
        let mut metadata_item_ids = nfo_snapshot
            .nfo_paths_by_item
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        metadata_item_ids.sort_unstable();
        nfo_snapshot.metadata_by_item = self
            .database
            .list_media_item_metadata_by_ids(&metadata_item_ids)
            .await?;
        let source_identities = sources
            .iter()
            .map(|source| (source.item_id.clone(), source.source_id.clone()))
            .collect();
        let (movies, home_videos, episodes) = split_scan_local_metadata_sources(&sources);
        let mut report = MetadataReport::default();
        let deferred_actor_credits = self
            .people
            .as_ref()
            .map(|_| DeferredNfoActorCredits::default());
        let mut movie_nfo_requests = Vec::with_capacity(movies.len());
        for source in movies {
            report.items_processed += 1;
            if let Some(nfo_path) = nfo_snapshot.nfo_paths_by_item.remove(&source.item_id) {
                movie_nfo_requests.push(ScanLocalMovieNfoRequest {
                    item_id: source.item_id.clone(),
                    nfo_path,
                    media_path: PathBuf::from(&source.root_path).join(&source.relative_path),
                    metadata: nfo_snapshot.metadata_by_item.remove(&source.item_id),
                    deferred_metadata_updates: nfo_snapshot.deferred_metadata_updates.clone(),
                });
            }
        }
        let movie_nfo_item_ids = movie_nfo_requests
            .iter()
            .map(|request| request.item_id.clone())
            .collect::<Vec<_>>();
        let movie_nfo_results =
            run_bounded_tasks_in_order(movie_nfo_requests, LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY, {
                let enricher = self.clone();
                let deferred_actor_credits = deferred_actor_credits.clone();
                move |request| {
                    let enricher = enricher.clone();
                    let deferred_actor_credits = deferred_actor_credits.clone();
                    async move {
                        #[cfg(test)]
                        let _concurrency_guard =
                            match &enricher.scan_local_movie_nfo_concurrency_probe {
                                Some(probe) => Some(probe.enter().await),
                                None => None,
                            };
                        let mut item_report = MetadataReport::default();
                        enricher
                            .enrich_nfo_item_best_effort_with_metadata_and_media_path(
                                &mut item_report,
                                &request.item_id,
                                &request.nfo_path,
                                Some(&request.media_path),
                                NfoMetadataLookup::OwnedSnapshot {
                                    metadata: request.metadata.map(Box::new),
                                    deferred_metadata_updates: request.deferred_metadata_updates,
                                },
                                deferred_actor_credits,
                                true,
                            )
                            .await;
                        item_report
                    }
                }
            })
            .await;
        for (result, item_id) in movie_nfo_results.into_iter().zip(movie_nfo_item_ids) {
            match result {
                Ok(item_report) => report.merge(item_report),
                Err(error) => {
                    tracing::error!(
                        item_id = %item_id,
                        %error,
                        "local movie NFO task failed unexpectedly; continuing with remaining items"
                    );
                    report.nfo_failed += 1;
                    report.mark_item_failed(&item_id);
                }
            }
        }
        self.enrich_home_video_sources_with_snapshot(
            home_videos,
            &mut report,
            &mut nfo_snapshot,
            deferred_actor_credits.clone(),
        )
        .await;
        let mut series_context = SeriesEnrichmentContext::tracking_hierarchy();
        self.enrich_series_scan_job_sources(
            episodes,
            &mut report,
            &mut series_context,
            SeriesEnrichmentOptions::new(SeriesEnrichmentMode::NfoOnly, true)
                .with_nfo_snapshot(&mut nfo_snapshot)
                .with_deferred_actor_credits(deferred_actor_credits.clone()),
        )
        .await;
        let deferred_metadata_updates = &nfo_snapshot.deferred_metadata_updates;
        self.flush_deferred_local_nfo_metadata_updates(deferred_metadata_updates)
            .await;
        for failure in deferred_metadata_updates.take_failures().await {
            tracing::warn!(
                item_id = %failure.item_id,
                error = %failure.error,
                "local NFO metadata update failed"
            );
            match failure.stage {
                DeferredLocalNfoFailureStage::Loaded => {
                    report.nfo_loaded = report.nfo_loaded.saturating_sub(1);
                }
                DeferredLocalNfoFailureStage::Skipped => {
                    report.nfo_skipped = report.nfo_skipped.saturating_sub(1);
                }
            }
            report.nfo_failed += 1;
            report.mark_item_failed(&failure.item_id);
        }
        if let (Some(people), Some(deferred_actor_credits)) =
            (&self.people, deferred_actor_credits.as_ref())
        {
            for failure in people
                .flush_deferred_nfo_actor_credits_with_metrics(
                    deferred_actor_credits,
                    &self.resources,
                )
                .await
            {
                tracing::warn!(
                    item_ids = ?failure.item_ids,
                    error = %failure.error,
                    "local NFO actor credits batch could not be committed"
                );
                for item_id in failure.item_ids {
                    report.mark_item_failed(&item_id);
                }
            }
        }
        Ok(ScanLocalMetadataNfoBatch {
            report,
            source_identities,
        })
    }

    pub(super) async fn flush_deferred_local_nfo_metadata_updates(
        &self,
        deferred_updates: &DeferredLocalNfoMetadataUpdates,
    ) {
        let updates = deferred_updates.take_pending().await;
        let repairs = deferred_updates.take_default_repairs().await;
        let mut update_offset = 0;
        let mut repair_offset = 0;
        while update_offset < updates.len() || repair_offset < repairs.len() {
            let update_end =
                (update_offset + LOCAL_NFO_METADATA_UPDATE_BATCH_SIZE).min(updates.len());
            let update_count = update_end - update_offset;
            let repair_end = (repair_offset + LOCAL_NFO_METADATA_UPDATE_BATCH_SIZE - update_count)
                .min(repairs.len());
            let update_chunk = &updates[update_offset..update_end];
            let repair_chunk = &repairs[repair_offset..repair_end];
            let batch_updates = update_chunk
                .iter()
                .map(DeferredLocalNfoMetadataUpdate::as_update)
                .collect::<Vec<_>>();
            let batch_repairs = repair_chunk
                .iter()
                .map(DeferredLocalNfoDefaultsRepair::as_repair)
                .collect::<Vec<_>>();
            let batch_collection_references = update_chunk
                .iter()
                .filter_map(|update| {
                    update.collection_reference.as_ref().map(|reference| {
                        GlobalMovieCollectionReferenceUpdate {
                            item_id: &update.item_id,
                            reference: reference.as_ref(),
                            unqualified_nfo_set_id: update.unqualified_nfo_set_id.as_deref(),
                            nfo_collection_reference_key: update
                                .nfo_collection_reference_key
                                .as_deref()
                                .unwrap_or_default(),
                        }
                    })
                })
                .collect::<Vec<_>>();
            let transaction_started = std::time::Instant::now();
            let result = self
                .database
                .commit_local_nfo_state_batch_with_collection_references(
                    &batch_updates,
                    &batch_repairs,
                    &batch_collection_references,
                )
                .await;
            self.resources.record_local_nfo_state_transaction(
                update_chunk.len(),
                repair_chunk.len(),
                transaction_started.elapsed(),
                result.is_ok(),
            );
            drop(batch_updates);
            drop(batch_repairs);
            drop(batch_collection_references);
            if let Err(batch_error) = result {
                tracing::warn!(
                    item_count = update_chunk.len() + repair_chunk.len(),
                    %batch_error,
                    "local NFO metadata page transaction failed; retrying items individually"
                );
                for update in update_chunk {
                    let transaction_started = std::time::Instant::now();
                    let result = if let Some(reference) = update.collection_reference.as_ref() {
                        self.database
                            .update_media_item_metadata_with_collection_reference(
                                update.as_update(),
                                reference.as_ref(),
                                update.unqualified_nfo_set_id.as_deref(),
                                update
                                    .nfo_collection_reference_key
                                    .as_deref()
                                    .unwrap_or_default(),
                            )
                            .await
                    } else {
                        self.database
                            .update_media_item_metadata(update.as_update())
                            .await
                    };
                    self.resources.record_local_nfo_state_transaction(
                        1,
                        0,
                        transaction_started.elapsed(),
                        result.is_ok(),
                    );
                    if let Err(error) = result {
                        tracing::warn!(
                            item_id = %update.item_id,
                            %error,
                            "local NFO metadata update failed"
                        );
                        deferred_updates
                            .record_failure(
                                update.item_id.clone(),
                                error.to_string(),
                                DeferredLocalNfoFailureStage::Loaded,
                            )
                            .await;
                    }
                }
                for repair in repair_chunk {
                    let repair_update = repair.as_repair();
                    let transaction_started = std::time::Instant::now();
                    let result = self
                        .database
                        .repair_local_nfo_defaults(
                            repair_update.item_id,
                            repair_update.provider_ids,
                            repair_update.premiere_date,
                        )
                        .await;
                    self.resources.record_local_nfo_state_transaction(
                        0,
                        1,
                        transaction_started.elapsed(),
                        result.is_ok(),
                    );
                    if let Err(error) = result {
                        tracing::warn!(
                            item_id = %repair.item_id,
                            %error,
                            "local NFO default repair failed"
                        );
                        deferred_updates
                            .record_failure(
                                repair.item_id.clone(),
                                error.to_string(),
                                DeferredLocalNfoFailureStage::Skipped,
                            )
                            .await;
                    }
                }
            }
            update_offset = update_end;
            repair_offset = repair_end;
        }

        // Parsed NFO snapshots deferred by the page are written in one transaction per chunk,
        // instead of one commit per item.
        let nfo_writes = deferred_updates.take_nfo_writes().await;
        for chunk in nfo_writes.chunks(LOCAL_NFO_METADATA_UPDATE_BATCH_SIZE) {
            let updates = chunk
                .iter()
                .map(|write| crate::storage::MediaItemNfoMetadataUpdate {
                    item_id: &write.item_id,
                    json: Some(&write.json),
                    source_fingerprint: Some(&write.source_fingerprint),
                })
                .collect::<Vec<_>>();
            if let Err(error) = self
                .database
                .update_media_item_nfo_metadata_batch(&updates)
                .await
            {
                tracing::warn!(
                    %error,
                    "local NFO cache page transaction failed; retrying items individually"
                );
                for write in chunk {
                    if let Err(error) = self
                        .database
                        .update_media_item_nfo_metadata(
                            &write.item_id,
                            Some(&write.json),
                            Some(&write.source_fingerprint),
                        )
                        .await
                    {
                        tracing::warn!(
                            item_id = %write.item_id,
                            %error,
                            "local NFO cache write failed"
                        );
                    }
                }
            }
        }
    }

    pub(super) async fn enrich_scan_job_batch(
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

    pub(super) async fn enrich_series_scan_job_sources(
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

    pub(super) async fn enrich_movie_sources(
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

    pub(super) async fn enrich_home_video_sources(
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

    pub(super) async fn enrich_home_video_sources_with_snapshot(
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

    pub(super) async fn enrich_movie_nfo(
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

    pub(super) async fn enrich_series_sources(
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

    pub(super) async fn enrich_nfo_item_best_effort_with_metadata(
        &self,
        report: &mut MetadataReport,
        item_id: &str,
        nfo_path: &Path,
        metadata: NfoMetadataLookup<'_>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        background_cpu_budgeted: bool,
    ) {
        self.enrich_nfo_item_best_effort_with_metadata_and_media_path(
            report,
            item_id,
            nfo_path,
            None,
            metadata,
            deferred_actor_credits,
            background_cpu_budgeted,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_nfo_item_best_effort_with_metadata_and_media_path(
        &self,
        report: &mut MetadataReport,
        item_id: &str,
        nfo_path: &Path,
        media_path: Option<&Path>,
        metadata: NfoMetadataLookup<'_>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        background_cpu_budgeted: bool,
    ) {
        let enriched = match metadata {
            NfoMetadataLookup::OnDemand => {
                let metadata = match self.database.find_media_item_metadata(item_id).await {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        let error = MetadataError::Storage(error);
                        tracing::warn!(
                            item_id,
                            %error,
                            "local NFO metadata lookup failed; continuing with remaining metadata"
                        );
                        report.nfo_failed += 1;
                        report.mark_item_error(item_id, &error);
                        return;
                    }
                };
                self.enrich_nfo_item_with_metadata_and_media_path(
                    item_id,
                    nfo_path,
                    media_path,
                    metadata,
                    deferred_actor_credits,
                    None,
                    background_cpu_budgeted,
                )
                .await
            }
            NfoMetadataLookup::Snapshot {
                metadata_by_item,
                deferred_metadata_updates,
            } => {
                self.enrich_nfo_item_with_metadata_and_media_path(
                    item_id,
                    nfo_path,
                    media_path,
                    metadata_by_item.remove(item_id),
                    deferred_actor_credits,
                    deferred_metadata_updates,
                    background_cpu_budgeted,
                )
                .await
            }
            NfoMetadataLookup::OwnedSnapshot {
                metadata,
                deferred_metadata_updates,
            } => {
                self.enrich_nfo_item_with_metadata_and_media_path(
                    item_id,
                    nfo_path,
                    media_path,
                    metadata.map(|metadata| *metadata),
                    deferred_actor_credits,
                    Some(deferred_metadata_updates),
                    background_cpu_budgeted,
                )
                .await
            }
        };
        match enriched {
            Ok(nfo_report) => {
                let failed = nfo_report.nfo_failed > 0;
                report.merge(nfo_report);
                if failed {
                    report.mark_item_failed(item_id);
                }
            }
            Err(error) => {
                if let MetadataError::ConflictingMovieIdentity {
                    conflicting_item_id,
                    ..
                } = &error
                {
                    tracing::warn!(
                        item_id,
                        conflicting_item_id,
                        %error,
                        "local NFO enrichment failed; continuing with remaining metadata"
                    );
                } else {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local NFO enrichment failed; continuing with remaining metadata"
                    );
                }
                report.nfo_failed += 1;
                report.mark_item_error(item_id, &error);
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn enrich_nfo_item(
        &self,
        item_id: &str,
        nfo_path: &Path,
    ) -> Result<MetadataReport, MetadataError> {
        self.enrich_nfo_item_with_actor_credit_batch(item_id, nfo_path, None, false)
            .await
    }

    pub(super) async fn enrich_nfo_item_with_actor_credit_batch(
        &self,
        item_id: &str,
        nfo_path: &Path,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        background_cpu_budgeted: bool,
    ) -> Result<MetadataReport, MetadataError> {
        let metadata = self.database.find_media_item_metadata(item_id).await?;
        self.enrich_nfo_item_with_metadata(
            item_id,
            nfo_path,
            metadata,
            deferred_actor_credits,
            None,
            background_cpu_budgeted,
        )
        .await
    }

    pub(super) async fn refresh_cached_movie_collection_reference(
        &self,
        item_id: &str,
        metadata: &StoredMediaMetadata,
        details: &crate::application::nfo::LocalNfoDetails,
    ) -> Result<(), MetadataError> {
        if metadata.item_type != "MOVIE" {
            return Ok(());
        }
        let reference = nfo_movie_collection_reference(metadata, details, None);
        self.database
            .update_movie_collection_reference(
                item_id,
                reference.as_ref(),
                unqualified_nfo_set_id_from_details(details).as_deref(),
            )
            .await?;
        Ok(())
    }

    /// Stores the parsed NFO snapshot immediately, or defers it to the page-level batch flush.
    pub(super) async fn store_local_nfo_snapshot(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
        semantic_fingerprint: Option<&[u8]>,
        relation_fingerprint: Option<&[u8]>,
        details: &crate::application::nfo::LocalNfoDetails,
        deferred: Option<&DeferredLocalNfoMetadataUpdates>,
    ) -> Result<(), MetadataError> {
        let json = crate::application::nfo::encode_local_nfo_cache(
            details,
            semantic_fingerprint,
            relation_fingerprint,
        )
        .map_err(MetadataError::NfoCache)?;
        if json.len() > crate::application::nfo::MAX_LOCAL_NFO_BYTES {
            return Err(MetadataError::NfoCache(
                crate::application::nfo::LocalNfoMetadataStoreError::TooLarge,
            ));
        }
        if let Some(deferred) = deferred {
            deferred
                .defer_nfo_write(item_id, json, source_fingerprint)
                .await;
            return Ok(());
        }
        self.database
            .update_media_item_nfo_metadata_batch(&[crate::storage::MediaItemNfoMetadataUpdate {
                item_id,
                json: Some(&json),
                source_fingerprint: Some(source_fingerprint),
            }])
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn skip_conflicting_local_nfo_if_needed(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        nfo_path: &Path,
        media_path: Option<&Path>,
        local_nfo_provider_ids: &BTreeMap<String, String>,
        fingerprint: Option<&[u8]>,
    ) -> Result<bool, MetadataError> {
        let Some(authoritative_ids) =
            authoritative_provider_ids_for_nfo(current, nfo_path, media_path)
        else {
            return Ok(false);
        };
        if !provider_ids_conflict(&authoritative_ids, local_nfo_provider_ids) {
            return Ok(false);
        }
        tracing::warn!(
            item_id,
            nfo_path = %nfo_path.display(),
            expected_provider_ids = ?authoritative_ids,
            local_nfo_provider_ids = ?local_nfo_provider_ids,
            "skipping local NFO whose provider IDs conflict with authoritative item identity"
        );
        if let Some(fingerprint) = fingerprint {
            let indexed_reference_key = (current.item_type == "MOVIE").then_some("");
            self.database
                .mark_media_item_metadata_checked(item_id, fingerprint, indexed_reference_key)
                .await?;
        }
        Ok(true)
    }

    pub(super) async fn enrich_nfo_item_with_metadata(
        &self,
        item_id: &str,
        nfo_path: &Path,
        metadata: Option<StoredMediaMetadata>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
        background_cpu_budgeted: bool,
    ) -> Result<MetadataReport, MetadataError> {
        self.enrich_nfo_item_with_metadata_and_media_path(
            item_id,
            nfo_path,
            None,
            metadata,
            deferred_actor_credits,
            deferred_metadata_updates,
            background_cpu_budgeted,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_nfo_item_with_metadata_and_media_path(
        &self,
        item_id: &str,
        nfo_path: &Path,
        media_path: Option<&Path>,
        metadata: Option<StoredMediaMetadata>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
        background_cpu_budgeted: bool,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        let complementary_nfo_path =
            movie_complementary_nfo_path(nfo_path, metadata.as_ref()).await;
        let fingerprint =
            combined_nfo_fingerprint(nfo_path, complementary_nfo_path.as_deref()).await;
        let already_checked = fingerprint.as_deref().is_some_and(|fingerprint| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.metadata_fingerprint.as_deref())
                == Some(fingerprint)
        });
        let cached_nfo = if let Some(local_nfo) = &self.local_nfo {
            local_nfo
                .read_item_if_usable_with_fingerprint(item_id)
                .await
                .map_err(MetadataError::NfoCache)?
        } else {
            None
        };
        let rich_cache_missing = self.local_nfo.is_some() && cached_nfo.is_none();
        let semantic_cache_missing = self.local_nfo.is_some()
            && cached_nfo
                .as_ref()
                .is_some_and(|(_, _, semantic_fingerprint, _)| semantic_fingerprint.is_none());
        let movie_collection_reference_needs_nfo_reindex = if let Some(metadata) = metadata
            .as_ref()
            .filter(|metadata| metadata.item_type == "MOVIE")
        {
            match metadata.nfo_collection_reference_key.as_deref() {
                None => true,
                Some("") => false,
                Some(expected_key) => {
                    metadata.collection_reference_identity_key.as_deref() != Some(expected_key)
                }
            }
        } else {
            false
        };
        let actor_relation_missing = if let Some(people) = &self.people {
            match people.nfo_relation_snapshot_is_current(item_id).await {
                Ok(exists) => !exists,
                Err(error) => {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local actor relation could not be checked; retrying NFO actor sync"
                    );
                    true
                }
            }
        } else {
            false
        };
        if already_checked
            && !rich_cache_missing
            && !semantic_cache_missing
            && !movie_collection_reference_needs_nfo_reindex
            && !actor_relation_missing
        {
            if let (Some(metadata), Some((details, _, _, _))) =
                (metadata.as_ref(), cached_nfo.as_ref())
            {
                if self
                    .skip_conflicting_local_nfo_if_needed(
                        item_id,
                        metadata,
                        nfo_path,
                        media_path,
                        &details.provider_ids,
                        None,
                    )
                    .await?
                {
                    report.nfo_skipped = 1;
                    return Ok(report);
                }
                self.refresh_cached_movie_collection_reference(item_id, metadata, details)
                    .await?;
                if local_nfo_defaults_missing(metadata, details) {
                    if let Some(deferred_updates) = deferred_metadata_updates.as_ref() {
                        deferred_updates
                            .push_default_repair(
                                item_id,
                                &details.provider_ids,
                                local_nfo_premiere_date(details),
                            )
                            .await;
                    } else {
                        self.database
                            .repair_local_nfo_defaults(
                                item_id,
                                &details.provider_ids,
                                local_nfo_premiere_date(details),
                            )
                            .await?;
                    }
                }
            }
            report.nfo_skipped = 1;
            return Ok(report);
        }
        let bytes: Arc<[u8]> = match fs::read(nfo_path).await {
            Ok(bytes) => Arc::from(bytes),
            Err(error) => {
                tracing::warn!(
                    item_id,
                    nfo_path = %nfo_path.display(),
                    %error,
                    "local NFO file could not be read; will retry"
                );
                report.nfo_failed = 1;
                report.mark_item_failed(item_id);
                return Ok(report);
            }
        };
        let complementary_bytes: Option<Arc<[u8]>> = match complementary_nfo_path.as_deref() {
            Some(path) => read_complementary_movie_nfo_bytes(path).await,
            None => None,
        };
        let source_fingerprint = if background_cpu_budgeted {
            let fingerprint_bytes = Arc::clone(&bytes);
            let complementary_fingerprint_bytes = complementary_bytes.clone();
            run_process_background_blocking(BackgroundWorkStage::LocalNfo, move || {
                combined_content_fingerprint(
                    &fingerprint_bytes,
                    complementary_fingerprint_bytes.as_deref(),
                )
            })
            .await
            .map_err(|error| MetadataError::Io {
                path: nfo_path.to_owned(),
                source: std::io::Error::other(error.to_string()),
            })?
        } else {
            combined_content_fingerprint(&bytes, complementary_bytes.as_deref())
        };
        if !actor_relation_missing
            && let (Some(metadata), Some((details, cached_fingerprint, _, _))) =
                (metadata.as_ref(), cached_nfo.as_ref())
            && cached_fingerprint == &source_fingerprint
            && cached_nfo
                .as_ref()
                .is_some_and(|(_, _, semantic_fingerprint, _)| semantic_fingerprint.is_some())
            && !local_nfo_defaults_missing(metadata, details)
        {
            if self
                .skip_conflicting_local_nfo_if_needed(
                    item_id,
                    metadata,
                    nfo_path,
                    media_path,
                    &details.provider_ids,
                    fingerprint.as_deref(),
                )
                .await?
            {
                report.nfo_skipped = 1;
                return Ok(report);
            }
            let collection_reference_key = (metadata.item_type == "MOVIE").then(|| {
                let reference = cached_nfo.as_ref().and_then(|(details, _, _, _)| {
                    nfo_movie_collection_reference(metadata, details, None)
                });
                nfo_collection_reference_key(reference.as_ref())
            });
            if let Some((details, _, _, _)) = cached_nfo.as_ref() {
                self.refresh_cached_movie_collection_reference(item_id, metadata, details)
                    .await?;
            }
            if let Some(fingerprint) = fingerprint.as_deref() {
                self.database
                    .mark_media_item_metadata_checked(
                        item_id,
                        fingerprint,
                        collection_reference_key.as_deref(),
                    )
                    .await?;
            }
            report.nfo_skipped = 1;
            return Ok(report);
        }
        let needs_semantic_fingerprint = self.local_nfo.is_some();
        let parsed_projection = if background_cpu_budgeted {
            let parse_bytes = Arc::clone(&bytes);
            let parse_complementary_bytes = complementary_bytes.clone();
            run_process_background_blocking(BackgroundWorkStage::LocalNfo, move || {
                parse_movie_nfo_with_complementary(
                    &parse_bytes,
                    parse_complementary_bytes.as_deref(),
                    needs_semantic_fingerprint,
                )
            })
            .await
            .map_err(|error| MetadataError::Io {
                path: nfo_path.to_owned(),
                source: std::io::Error::other(error.to_string()),
            })?
        } else {
            parse_movie_nfo_with_complementary(
                &bytes,
                complementary_bytes.as_deref(),
                needs_semantic_fingerprint,
            )
        };
        let (projection, semantic_fingerprint) = match parsed_projection {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::warn!(
                    item_id,
                    nfo_path = %nfo_path.display(),
                    %error,
                    "local NFO could not be parsed; skipping item"
                );
                if let Some(local_nfo) = &self.local_nfo {
                    local_nfo
                        .clear_item(item_id)
                        .await
                        .map_err(MetadataError::NfoCache)?;
                }
                if let Some(fingerprint) = fingerprint.as_deref() {
                    let indexed_reference_key = metadata
                        .as_ref()
                        .is_some_and(|metadata| metadata.item_type == "MOVIE")
                        .then_some("");
                    self.database
                        .mark_media_item_metadata_checked(
                            item_id,
                            fingerprint,
                            indexed_reference_key,
                        )
                        .await?;
                }
                report.nfo_failed = 1;
                if matches!(error, NfoError::Io(_)) {
                    report.mark_item_failed(item_id);
                } else {
                    report.mark_item_non_retryable_failed(item_id);
                }
                return Ok(report);
            }
        };
        if let Some(current) = metadata.as_ref()
            && self
                .skip_conflicting_local_nfo_if_needed(
                    item_id,
                    current,
                    nfo_path,
                    media_path,
                    &projection.details.provider_ids,
                    fingerprint.as_deref(),
                )
                .await?
        {
            report.nfo_skipped = 1;
            return Ok(report);
        }
        let semantically_unchanged = cached_nfo.as_ref().is_some_and(
            |(_, cached_fingerprint, cached_semantic_fingerprint, _)| {
                cached_semantic_fingerprint.as_deref() == Some(semantic_fingerprint.as_slice())
                    && cached_fingerprint.len() == 32
            },
        );
        let relation_current_for_cached_revision = if semantically_unchanged {
            if let (Some(people), Some((_, cached_fingerprint, _, cached_relation_fingerprint))) =
                (self.people.as_ref(), cached_nfo.as_ref())
            {
                let relation_fingerprint = cached_relation_fingerprint
                    .as_deref()
                    .unwrap_or(cached_fingerprint);
                match people
                    .item_actor_relation_is_current(item_id, relation_fingerprint)
                    .await
                {
                    Ok(current) => current,
                    Err(error) => {
                        tracing::warn!(
                            item_id,
                            %error,
                            "local actor relation could not be checked against cached NFO revision"
                        );
                        false
                    }
                }
            } else {
                true
            }
        } else {
            false
        };
        if semantically_unchanged
            && relation_current_for_cached_revision
            && !actor_relation_missing
            && let Some(metadata) = metadata.as_ref()
            && !local_nfo_defaults_missing(metadata, &projection.details)
        {
            let collection_reference = nfo_movie_collection_reference(
                metadata,
                &projection.details,
                projection.metadata.production_year.map(i64::from),
            );
            let reference_key = nfo_collection_reference_key(collection_reference.as_ref());
            self.database
                .update_movie_collection_reference(
                    item_id,
                    collection_reference.as_ref(),
                    unqualified_nfo_set_id_from_details(&projection.details).as_deref(),
                )
                .await?;
            if let (Some(_), Some((details, _, Some(_), relation_fingerprint))) =
                (self.local_nfo.as_ref(), cached_nfo.as_ref())
            {
                let relation_fingerprint = relation_fingerprint
                    .as_deref()
                    .or_else(|| cached_nfo.as_ref().map(|(_, raw, _, _)| raw.as_slice()));
                self.store_local_nfo_snapshot(
                    item_id,
                    &source_fingerprint,
                    Some(&semantic_fingerprint),
                    relation_fingerprint,
                    details,
                    deferred_metadata_updates.as_ref(),
                )
                .await?;
            }
            if let Some(fingerprint) = fingerprint.as_deref() {
                self.database
                    .mark_media_item_metadata_checked(
                        item_id,
                        fingerprint,
                        (metadata.item_type == "MOVIE").then_some(reference_key.as_str()),
                    )
                    .await?;
            }
            report.nfo_skipped = 1;
            return Ok(report);
        }
        let current = metadata;
        let mut identity_update_guard = None;
        #[cfg(test)]
        let mut identity_conflict_gate = None;
        if let Some(current) = current.as_ref() {
            let mut state = MetadataState::from_persisted(
                NfoMetadata {
                    title: Some(current.title.clone()),
                    original_title: current.original_title.clone(),
                    overview: current.overview.clone(),
                    production_year: current
                        .production_year
                        .and_then(|year| i32::try_from(year).ok()),
                },
                current.provenance_json.as_deref(),
                current.locked_fields_json.as_deref(),
            );
            state.apply_automatic(&MetadataCandidate {
                source: MetadataSource::LocalNfo,
                metadata: projection.metadata.clone(),
            });
            let title_changed = state.metadata.title.as_deref() != Some(current.title.as_str());
            let year_changed =
                state.metadata.production_year.map(i64::from) != current.production_year;
            if title_changed || year_changed {
                #[cfg(test)]
                if let Some(gate) = self
                    .scan_local_movie_nfo_concurrency_probe
                    .as_ref()
                    .and_then(|probe| probe.identity_conflict_gate.as_ref())
                {
                    gate.meet_contenders_before_guard().await;
                    identity_conflict_gate = Some(Arc::clone(gate));
                }
                if let Some(deferred_updates) = deferred_metadata_updates.as_ref() {
                    identity_update_guard = Some(
                        Arc::clone(&deferred_updates.identity_update_guard)
                            .lock_owned()
                            .await,
                    );
                }
            }
            if (title_changed || year_changed)
                && let Some(production_year) = state.metadata.production_year
            {
                let title = state
                    .metadata
                    .title
                    .as_deref()
                    .unwrap_or(&current.title)
                    .to_lowercase();
                if let Some(conflicting_item_id) = self
                    .database
                    .movie_metadata_identity_conflict(item_id, &title, i64::from(production_year))
                    .await?
                {
                    return Err(MetadataError::ConflictingMovieIdentity {
                        item_id: item_id.to_owned(),
                        conflicting_item_id,
                    });
                }
                if let Some(deferred_updates) = deferred_metadata_updates.as_ref() {
                    let pending_identity_item_ids = deferred_updates
                        .pending_identity_item_ids(item_id, &title, i64::from(production_year))
                        .await;
                    if !pending_identity_item_ids.is_empty()
                        && let Some(conflicting_item_id) = self
                            .database
                            .movie_metadata_pending_identity_conflict(
                                item_id,
                                &pending_identity_item_ids,
                            )
                            .await?
                    {
                        return Err(MetadataError::ConflictingMovieIdentity {
                            item_id: item_id.to_owned(),
                            conflicting_item_id,
                        });
                    }
                }
            }
        }
        #[cfg(test)]
        if let Some(gate) = identity_conflict_gate {
            gate.hold_first_successful_conflict_check(
                deferred_metadata_updates
                    .as_ref()
                    .map(|deferred_updates| &deferred_updates.identity_update_guard),
            )
            .await;
        }
        let local_rating = projection.details.rating;
        if let Some(local_nfo) = &self.local_nfo {
            let current = local_nfo
                .is_current(item_id, &source_fingerprint)
                .await
                .map_err(MetadataError::NfoCache)?;
            let cache_has_semantic_fingerprint = cached_nfo
                .as_ref()
                .is_some_and(|(_, _, semantic_fingerprint, _)| semantic_fingerprint.is_some());
            if !current || !cache_has_semantic_fingerprint {
                self.store_local_nfo_snapshot(
                    item_id,
                    &source_fingerprint,
                    Some(&semantic_fingerprint),
                    Some(&source_fingerprint),
                    &projection.details,
                    deferred_metadata_updates.as_ref(),
                )
                .await?;
            }
        }
        let provider_ids_json = merged_provider_ids_json(
            current
                .as_ref()
                .and_then(|metadata| metadata.provider_ids_json.as_deref()),
            &projection.details.provider_ids,
        );
        let collection_reference = current.as_ref().and_then(|metadata| {
            nfo_movie_collection_reference(
                metadata,
                &projection.details,
                projection.metadata.production_year.map(i64::from),
            )
        });
        let unqualified_nfo_set_id = unqualified_nfo_set_id_from_details(&projection.details);
        if let Some(people) = &self.people {
            let relation_current = match people
                .item_actor_relation_is_current(item_id, &source_fingerprint)
                .await
            {
                Ok(current) => current,
                Err(error) => {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local actor relation could not be checked; retrying NFO actor sync"
                    );
                    false
                }
            };
            if !relation_current {
                let persist_result =
                    if let Some(deferred_actor_credits) = deferred_actor_credits.as_ref() {
                        people
                            .persist_nfo_item_actors_deferred(
                                item_id,
                                "tmdb",
                                &projection.actors,
                                &source_fingerprint,
                                deferred_actor_credits,
                            )
                            .await
                    } else {
                        people
                            .persist_nfo_item_actors(
                                item_id,
                                "tmdb",
                                &projection.actors,
                                &source_fingerprint,
                            )
                            .await
                    };
                match persist_result {
                    Ok(actor_report) => {
                        if !actor_report.pending_assets.is_empty() {
                            tracing::warn!(
                                item_id,
                                pending_actors = actor_report.pending_assets.len(),
                                "local actor relation saved with pending person assets"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::warn!(item_id, %error, "local NFO actors could not be persisted; relation remains retryable");
                    }
                }
            }
        }
        // Provider IDs, the local NFO cache, and actor relations are stored separately from
        // the metadata columns above, so this enrichment pass can reuse its initial snapshot
        // instead of issuing the same full metadata read a second time.
        if let Some(fingerprint) = fingerprint.as_deref()
            && let Some(current) = current.as_ref()
        {
            let mut state = MetadataState::from_persisted(
                NfoMetadata {
                    title: Some(current.title.clone()),
                    original_title: current.original_title.clone(),
                    overview: current.overview.clone(),
                    production_year: current
                        .production_year
                        .and_then(|year| i32::try_from(year).ok()),
                },
                current.provenance_json.as_deref(),
                current.locked_fields_json.as_deref(),
            );
            state.apply_automatic(&MetadataCandidate {
                source: MetadataSource::LocalNfo,
                metadata: projection.metadata,
            });
            let provenance_json = state.provenance_json();
            let locked_fields_json = state.locked_fields_json();
            let update = MediaMetadataUpdate {
                item_id,
                title: state.metadata.title.as_deref().unwrap_or(&current.title),
                original_title: state.metadata.original_title.as_deref(),
                overview: state.metadata.overview.as_deref(),
                production_year: state.metadata.production_year.map(i64::from),
                premiere_date: local_nfo_premiere_date(&projection.details),
                rating: local_rating,
                rating_source: local_rating.map(|_| "NFO"),
                provider_ids_json: provider_ids_json.as_deref(),
                metadata_fingerprint: fingerprint,
                provenance_json: &provenance_json,
                locked_fields_json: &locked_fields_json,
            };
            if let Some(deferred_metadata_updates) = deferred_metadata_updates {
                let collection_reference_update =
                    (current.item_type == "MOVIE").then_some(collection_reference.clone());
                let unqualified_nfo_set_id = (current.item_type == "MOVIE")
                    .then(|| unqualified_nfo_set_id.clone())
                    .flatten();
                let collection_reference_key = (current.item_type == "MOVIE")
                    .then(|| nfo_collection_reference_key(collection_reference.as_ref()));
                deferred_metadata_updates
                    .push(
                        update,
                        collection_reference_update,
                        unqualified_nfo_set_id,
                        collection_reference_key,
                    )
                    .await;
                drop(identity_update_guard.take());
            } else if current.item_type == "MOVIE" {
                self.database
                    .update_media_item_metadata_with_collection_reference(
                        update,
                        collection_reference.as_ref(),
                        unqualified_nfo_set_id.as_deref(),
                        &nfo_collection_reference_key(collection_reference.as_ref()),
                    )
                    .await?;
                drop(identity_update_guard.take());
            } else {
                self.database.update_media_item_metadata(update).await?;
                drop(identity_update_guard.take());
            }
        }
        report.nfo_loaded = 1;
        Ok(report)
    }

    pub(super) async fn index_images_batch(
        &self,
        candidates: Vec<(String, Vec<LocalImage>)>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for page in candidates.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
            let item_ids = page
                .iter()
                .map(|(item_id, _)| item_id.clone())
                .collect::<Vec<_>>();
            let indexed_images = match self.database.list_item_images_by_ids(&item_ids).await {
                Ok(images) => images,
                Err(error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %error,
                        "local series image page could not read existing images; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                    continue;
                }
            };

            let mut inserts = Vec::with_capacity(page.len());
            for (item_id, images) in page {
                let indexed = indexed_images
                    .get(item_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let prepared = prepare_local_image_batch_item(
                    item_id,
                    images.clone(),
                    indexed,
                    background_cpu_budgeted,
                )
                .await;
                if prepared.skipped_image_count > 0 {
                    report.mark_item_image_skipped(item_id);
                }
                inserts.push(prepared.insert);
            }

            if inserts.is_empty() {
                continue;
            }
            match self
                .database
                .insert_item_images_batch_at_indices(&inserts)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(batch_error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %batch_error,
                        "local series image page failed; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                }
            }
        }
    }

    pub(super) async fn index_images_individually(
        &self,
        candidates: &[(String, Vec<LocalImage>)],
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for (item_id, images) in candidates {
            match self
                .index_images(item_id, images.clone(), report, background_cpu_budgeted)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(error) => {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local series images could not be indexed"
                    );
                    report.mark_item_error(item_id, &error);
                }
            }
        }
    }

    pub(super) async fn index_images(
        &self,
        item_id: &str,
        images: Vec<LocalImage>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) -> Result<usize, MetadataError> {
        let indexed_images = self.database.list_item_images(item_id).await?;
        let prepared = prepare_local_image_batch_item(
            item_id,
            images,
            &indexed_images,
            background_cpu_budgeted,
        )
        .await;
        if prepared.skipped_image_count > 0 {
            report.mark_item_image_skipped(item_id);
        }
        self.database
            .insert_item_images_batch_at_indices(&[prepared.insert])
            .await
            .map_err(MetadataError::Storage)
    }
}

pub(super) struct PreparedItemImageBatch {
    pub(super) insert: ItemImageBatchInsert,
    pub(super) skipped_image_count: usize,
}

pub(super) async fn prepare_local_image_batch_item(
    item_id: &str,
    images: Vec<LocalImage>,
    indexed_images: &[StoredItemImage],
    background_cpu_budgeted: bool,
) -> PreparedItemImageBatch {
    let images = images
        .into_iter()
        .filter(|image| {
            !(image.image_type == ImageType::Thumb
                && indexed_images.iter().any(|indexed| {
                    indexed.image_type.eq_ignore_ascii_case("FANART")
                        && Path::new(&indexed.local_path) == image.path
                }))
        })
        .collect::<Vec<_>>();
    let prepared = prepare_local_images(images, background_cpu_budgeted).await;
    let mut assigned_indexes = BTreeMap::<&'static str, BTreeSet<i64>>::new();
    let mut records = Vec::new();
    let mut skipped_image_count = 0;
    for result in prepared {
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(
                    item_id,
                    path = %error.path.display(),
                    error = %error.error,
                    "local series image could not be read; skipping image"
                );
                skipped_image_count += 1;
                continue;
            }
        };
        let image_index = next_local_image_index(
            prepared.image.image_type,
            &prepared.image.path,
            indexed_images,
            &mut assigned_indexes,
        );
        records.push(ItemImageInsert {
            image_type: prepared.image.image_type.as_str().to_owned(),
            image_index,
            local_path: prepared.image.path.to_string_lossy().into_owned(),
            file_size: prepared.file_size,
            width: prepared.dimensions.map(|(width, _)| width),
            height: prepared.dimensions.map(|(_, height)| height),
            content_tag: prepared.content_tag,
            source: "LOCAL".to_owned(),
            source_url: None,
        });
    }
    let clear_poster_fallback = records
        .iter()
        .any(|image| image.image_type == "POSTER" || image.image_type == "THUMB");
    PreparedItemImageBatch {
        insert: ItemImageBatchInsert {
            item_id: item_id.to_owned(),
            images: records,
            clear_poster_fallback,
        },
        skipped_image_count,
    }
}

pub(super) async fn prepare_scan_local_movie_image_batch_item(
    source: &StoredMediaSourcePath,
    indexed_images: &[StoredItemImage],
    directory_cache: &mut DirectoryPathCache,
    report: &mut MetadataReport,
    background_cpu_budgeted: bool,
) -> Option<(ItemImageBatchInsert, usize)> {
    let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
    let mut image_paths = match directory_cache
        .get(media_path.parent().unwrap_or(Path::new(".")))
        .await
    {
        Ok(paths) => paths.as_ref().clone(),
        Err(error) => {
            tracing::warn!(item_id = %source.item_id, %error, "local movie image directory failed");
            report.mark_item_failed(&source.item_id);
            return None;
        }
    };
    let resource_directory = media_path.parent().unwrap_or(Path::new("."));
    if let Err(error) =
        append_extrafanart_image_paths(&mut image_paths, resource_directory, directory_cache).await
    {
        tracing::warn!(
            item_id = %source.item_id,
            %error,
            "local movie extrafanart directory could not be read"
        );
        report.mark_item_failed(&source.item_id);
        return None;
    }
    let local_image_paths = image_paths
        .iter()
        .filter(|path| !is_resource_extrafanart_image(path, resource_directory))
        .cloned()
        .collect::<Vec<_>>();
    let mut images =
        if let Some(media_stem) = media_path.file_stem().and_then(|value| value.to_str()) {
            find_local_images_for_media(local_image_paths.iter(), media_stem)
        } else {
            find_local_images(local_image_paths.iter())
        };
    images.extend(extrafanart_local_images(&image_paths, resource_directory));
    images.sort_by(|left, right| left.path.cmp(&right.path));
    let prepared = prepare_local_images(images, background_cpu_budgeted).await;
    let mut assigned_indexes = BTreeMap::<&'static str, BTreeSet<i64>>::new();
    let mut records = Vec::new();
    let mut skipped_image_count = 0;
    for result in prepared {
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(
                    item_id = %source.item_id,
                    path = %error.path.display(),
                    error = %error.error,
                    "local movie image could not be read; skipping image"
                );
                skipped_image_count += 1;
                continue;
            }
        };
        let image_index = next_local_image_index(
            prepared.image.image_type,
            &prepared.image.path,
            indexed_images,
            &mut assigned_indexes,
        );
        records.push(ItemImageInsert {
            image_type: prepared.image.image_type.as_str().to_owned(),
            image_index,
            local_path: prepared.image.path.to_string_lossy().into_owned(),
            file_size: prepared.file_size,
            width: prepared.dimensions.map(|(width, _)| width),
            height: prepared.dimensions.map(|(_, height)| height),
            content_tag: prepared.content_tag,
            source: "LOCAL".to_owned(),
            source_url: None,
        });
    }
    let clear_poster_fallback = records
        .iter()
        .any(|image| image.image_type == "POSTER" || image.image_type == "THUMB");
    Some((
        ItemImageBatchInsert {
            item_id: source.item_id.clone(),
            images: records,
            clear_poster_fallback,
        },
        skipped_image_count,
    ))
}

/// Picks the image index one local image registers under.
///
/// Fanart is the only type with several indexes. An index the item already registers for this
/// exact path is kept, so a rescan never renumbers a file that is already indexed. Any other
/// registered index of the same type, and every index an earlier image of this pass took, is
/// avoided: `next_local_image_index` must not hand a new file an index that points at a different
/// file. Other types keep the single canonical index the scanner assigns.
pub(super) fn next_local_image_index(
    image_type: ImageType,
    path: &Path,
    indexed_images: &[StoredItemImage],
    assigned: &mut BTreeMap<&'static str, BTreeSet<i64>>,
) -> i64 {
    let key = image_type.as_str();
    if image_type != ImageType::Fanart {
        return 0;
    }
    let assigned = assigned.entry(key).or_default();
    let registered_index = indexed_images
        .iter()
        .find(|image| {
            image.image_type.eq_ignore_ascii_case(key) && Path::new(&image.local_path) == path
        })
        .map(|image| image.image_index)
        .filter(|index| *index >= 0 && !assigned.contains(index));
    if let Some(index) = registered_index {
        assigned.insert(index);
        return index;
    }
    let mut index = 0_i64;
    loop {
        let taken = assigned.contains(&index)
            || indexed_images.iter().any(|image| {
                image.image_type.eq_ignore_ascii_case(key)
                    && image.image_index == index
                    && Path::new(&image.local_path) != path
            });
        if !taken {
            assigned.insert(index);
            return index;
        }
        match index.checked_add(1) {
            Some(next) => index = next,
            None => return 0,
        }
    }
}

#[derive(Debug)]
pub(super) struct PreparedLocalImage {
    pub(super) image: LocalImage,
    pub(super) file_size: i64,
    pub(super) content_tag: String,
    pub(super) dimensions: Option<(i32, i32)>,
}

#[derive(Debug)]
pub(super) struct LocalImageReadError {
    pub(super) path: PathBuf,
    pub(super) error: std::io::Error,
}

pub(super) async fn prepare_local_images(
    images: Vec<LocalImage>,
    background_cpu_budgeted: bool,
) -> Vec<Result<PreparedLocalImage, LocalImageReadError>> {
    let permits = local_image_read_permits();
    let mut pending = JoinSet::new();
    let mut results = (0..images.len())
        .map(|_| None)
        .collect::<Vec<Option<Result<PreparedLocalImage, LocalImageReadError>>>>();
    for (index, image) in images.into_iter().enumerate() {
        while pending.len() >= LOCAL_IMAGE_READ_CONCURRENCY {
            collect_local_image_task(&mut pending, &mut results).await;
        }
        let path = image.path.clone();
        let permit = match permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(error) => {
                results[index] = Some(Err(LocalImageReadError {
                    path,
                    error: std::io::Error::other(format!("image read semaphore closed: {error}")),
                }));
                continue;
            }
        };
        pending.spawn(async move {
            let _permit = permit;
            (
                index,
                prepare_local_image(image, background_cpu_budgeted).await,
            )
        });
    }
    while !pending.is_empty() {
        collect_local_image_task(&mut pending, &mut results).await;
    }
    results.into_iter().flatten().collect()
}

pub(super) async fn collect_local_image_task(
    pending: &mut JoinSet<(usize, Result<PreparedLocalImage, LocalImageReadError>)>,
    results: &mut [Option<Result<PreparedLocalImage, LocalImageReadError>>],
) {
    if let Some(result) = pending.join_next().await {
        match result {
            Ok((index, result)) => results[index] = Some(result),
            Err(error) => {
                tracing::error!(%error, "local image metadata worker panicked");
            }
        }
    }
}

pub(super) async fn prepare_local_image(
    image: LocalImage,
    background_cpu_budgeted: bool,
) -> Result<PreparedLocalImage, LocalImageReadError> {
    let bytes = fs::read(&image.path)
        .await
        .map_err(|error| LocalImageReadError {
            path: image.path.clone(),
            error,
        })?;
    let file_size = i64::try_from(bytes.len()).map_err(|_| LocalImageReadError {
        path: image.path.clone(),
        error: std::io::Error::other(format!(
            "image is too large for storage: {} bytes",
            bytes.len()
        )),
    })?;
    let dimensions_and_tag = if background_cpu_budgeted {
        background_image_content_tag_and_dimensions_from_bytes(bytes).await
    } else {
        image_content_tag_and_dimensions_from_bytes(bytes).await
    };
    let (content_tag, dimensions) = dimensions_and_tag.map_err(|error| LocalImageReadError {
        path: image.path.clone(),
        error,
    })?;
    Ok(PreparedLocalImage {
        image,
        file_size,
        content_tag,
        dimensions,
    })
}

pub(super) fn local_nfo_premiere_date(
    details: &crate::application::nfo::LocalNfoDetails,
) -> Option<&str> {
    details
        .premiered
        .as_deref()
        .or(details.release_date.as_deref())
        .or(details.aired.as_deref())
}

pub(super) fn local_nfo_defaults_missing(
    metadata: &StoredMediaMetadata,
    details: &crate::application::nfo::LocalNfoDetails,
) -> bool {
    let provider_id_missing =
        merged_provider_ids_json(metadata.provider_ids_json.as_deref(), &details.provider_ids)
            .is_some();
    let premiere_date_missing = local_nfo_premiere_date(details)
        .filter(|value| !value.trim().is_empty())
        .is_some_and(|_| {
            metadata
                .premiere_date
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
        });

    provider_id_missing || premiere_date_missing
}
