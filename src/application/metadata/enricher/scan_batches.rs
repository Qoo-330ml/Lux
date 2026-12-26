use super::super::*;
use super::nfo_item::{PreloadedNfoBatchChecks, PreloadedNfoItemCheck};

impl MetadataEnricher {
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

    pub(in crate::application::metadata) async fn index_scan_local_movie_image_page(
        &self,
        sources: &[StoredMediaSourcePath],
        directory_cache: &mut DirectoryPathCache,
        report: &mut MetadataReport,
    ) -> Result<(), MetadataError> {
        report.items_processed += sources.len();
        let item_ids = sources
            .iter()
            .map(|source| source.item_id.clone())
            .collect::<Vec<_>>();
        let indexed_images = self
            .database
            .list_item_images_with_metadata_by_ids(&item_ids)
            .await?;
        let items = super::local_images::prepare_scan_local_movie_image_page(
            sources,
            &indexed_images,
            directory_cache,
            report,
            true,
        )
        .await;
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

    pub(in crate::application::metadata) async fn enrich_scan_local_metadata_batch_nfo_inner(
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
        let mut preloaded_batch = PreloadedNfoBatchChecks::default();
        if let Some(local_nfo) = &self.local_nfo
            && !metadata_item_ids.is_empty()
        {
            match local_nfo
                .read_items_if_usable_with_fingerprint(&metadata_item_ids)
                .await
            {
                Ok(cached) => preloaded_batch.cached_nfo_by_item = Some(cached),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "batch local NFO cache lookup failed; falling back to per-item reads"
                    );
                }
            }
        }
        if let Some(people) = &self.people
            && !metadata_item_ids.is_empty()
        {
            match people
                .load_person_index_item_states_by_ids(&metadata_item_ids)
                .await
            {
                Ok(states) => preloaded_batch.person_index_states_by_item = states,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "batch person index state lookup failed; falling back to per-item checks"
                    );
                }
            }
        }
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
        let mut movie_nfo_requests: Vec<(ScanLocalMovieNfoRequest, PreloadedNfoItemCheck)> =
            Vec::with_capacity(movies.len());
        for source in movies {
            report.items_processed += 1;
            if let Some(nfo_path) = nfo_snapshot.nfo_paths_by_item.remove(&source.item_id) {
                let preloaded = preloaded_batch.take_for_item(&source.item_id);
                movie_nfo_requests.push((
                    ScanLocalMovieNfoRequest {
                        item_id: source.item_id.clone(),
                        nfo_path,
                        media_path: PathBuf::from(&source.root_path).join(&source.relative_path),
                        metadata: nfo_snapshot.metadata_by_item.remove(&source.item_id),
                        deferred_metadata_updates: nfo_snapshot.deferred_metadata_updates.clone(),
                    },
                    preloaded,
                ));
            }
        }
        let movie_nfo_item_ids = movie_nfo_requests
            .iter()
            .map(|(request, _)| request.item_id.clone())
            .collect::<Vec<_>>();
        let movie_nfo_results =
            run_bounded_tasks_in_order(movie_nfo_requests, LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY, {
                let enricher = self.clone();
                let deferred_actor_credits = deferred_actor_credits.clone();
                move |(request, preloaded)| {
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
                            .enrich_nfo_item_best_effort_with_metadata_media_path_and_prefetch(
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
                                Some(preloaded),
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
            Some(&mut preloaded_batch),
        )
        .await;
        let mut series_context = SeriesEnrichmentContext::tracking_hierarchy();
        self.enrich_series_scan_job_sources_with_prefetch(
            episodes,
            &mut report,
            &mut series_context,
            SeriesEnrichmentOptions::new(SeriesEnrichmentMode::NfoOnly, true)
                .with_nfo_snapshot(&mut nfo_snapshot)
                .with_deferred_actor_credits(deferred_actor_credits.clone()),
            Some(&mut preloaded_batch),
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

    pub(in crate::application::metadata) async fn flush_deferred_local_nfo_metadata_updates(
        &self,
        deferred_updates: &DeferredLocalNfoMetadataUpdates,
    ) {
        // Flush parsed NFO snapshots BEFORE metadata + collection-reference updates:
        // `update_media_item_nfo_metadata_in_transaction` clears `nfo_collection_reference_key`
        // whenever a new NFO cache JSON is stored, so the metadata batch below must run after
        // it to stamp the freshly derived `nfo_collection_reference_key`.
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
            if let Some(local_nfo) = &self.local_nfo {
                for write in chunk {
                    local_nfo.forget_item(&write.item_id);
                }
            }
        }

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
    }
}
