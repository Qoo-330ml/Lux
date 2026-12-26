use super::super::*;

pub(super) type PreloadedCachedNfoEntry = (
    crate::application::nfo::LocalNfoDetails,
    Vec<u8>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
);
pub(super) type PreloadedPersonIndexState = (Option<String>, i64, Option<String>);

#[derive(Default)]
pub(super) struct PreloadedNfoItemCheck {
    pub(super) cached_nfo: Option<Option<PreloadedCachedNfoEntry>>,
    pub(super) person_index_state: Option<Option<PreloadedPersonIndexState>>,
    pub(super) complementary_nfo_path: Option<Option<PathBuf>>,
}

#[derive(Default)]
pub(super) struct PreloadedNfoBatchChecks {
    pub(super) cached_nfo_by_item: Option<HashMap<String, PreloadedCachedNfoEntry>>,
    pub(super) person_index_states_by_item: Option<HashMap<String, PreloadedPersonIndexState>>,
    pub(super) complementary_nfo_by_item: HashMap<String, Option<PathBuf>>,
}

impl PreloadedNfoBatchChecks {
    pub(super) fn take_for_item(&mut self, item_id: &str) -> PreloadedNfoItemCheck {
        PreloadedNfoItemCheck {
            cached_nfo: self
                .cached_nfo_by_item
                .as_mut()
                .map(|map| map.remove(item_id)),
            person_index_state: self
                .person_index_states_by_item
                .as_mut()
                .map(|map| map.remove(item_id)),
            complementary_nfo_path: self.complementary_nfo_by_item.remove(item_id),
        }
    }
}

impl MetadataEnricher {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_nfo_item_best_effort_with_metadata(
        &self,
        report: &mut MetadataReport,
        item_id: &str,
        nfo_path: &Path,
        metadata: NfoMetadataLookup<'_>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        background_cpu_budgeted: bool,
        preloaded: Option<PreloadedNfoItemCheck>,
    ) {
        self.enrich_nfo_item_best_effort_with_metadata_media_path_and_prefetch(
            report,
            item_id,
            nfo_path,
            None,
            metadata,
            deferred_actor_credits,
            background_cpu_budgeted,
            preloaded,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_nfo_item_best_effort_with_metadata_media_path_and_prefetch(
        &self,
        report: &mut MetadataReport,
        item_id: &str,
        nfo_path: &Path,
        media_path: Option<&Path>,
        metadata: NfoMetadataLookup<'_>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        background_cpu_budgeted: bool,
        preloaded: Option<PreloadedNfoItemCheck>,
    ) {
        let enriched = match metadata {
            NfoMetadataLookup::Snapshot {
                metadata_by_item,
                deferred_metadata_updates,
            } => {
                self.enrich_nfo_item_with_metadata_media_path_and_prefetch(
                    item_id,
                    nfo_path,
                    media_path,
                    metadata_by_item.remove(item_id),
                    deferred_actor_credits,
                    deferred_metadata_updates,
                    background_cpu_budgeted,
                    preloaded,
                )
                .await
            }
            NfoMetadataLookup::OwnedSnapshot {
                metadata,
                deferred_metadata_updates,
            } => {
                self.enrich_nfo_item_with_metadata_media_path_and_prefetch(
                    item_id,
                    nfo_path,
                    media_path,
                    metadata.map(|metadata| *metadata),
                    deferred_actor_credits,
                    Some(deferred_metadata_updates),
                    background_cpu_budgeted,
                    preloaded,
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
    pub(in crate::application::metadata) async fn enrich_nfo_item(
        &self,
        item_id: &str,
        nfo_path: &Path,
    ) -> Result<MetadataReport, MetadataError> {
        self.enrich_nfo_item_with_actor_credit_batch(item_id, nfo_path, None, false)
            .await
    }

    #[cfg(test)]
    pub(in crate::application::metadata) async fn enrich_nfo_item_with_actor_credit_batch(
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

    pub(in crate::application::metadata) async fn refresh_cached_movie_collection_reference(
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
    pub(in crate::application::metadata) async fn store_local_nfo_snapshot(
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
        if let Some(local_nfo) = &self.local_nfo {
            local_nfo.forget_item(item_id);
        }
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

    #[cfg(test)]
    pub(in crate::application::metadata) async fn enrich_nfo_item_with_metadata(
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

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::application::metadata) async fn enrich_nfo_item_with_metadata_and_media_path(
        &self,
        item_id: &str,
        nfo_path: &Path,
        media_path: Option<&Path>,
        metadata: Option<StoredMediaMetadata>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
        background_cpu_budgeted: bool,
    ) -> Result<MetadataReport, MetadataError> {
        self.enrich_nfo_item_with_metadata_media_path_and_prefetch(
            item_id,
            nfo_path,
            media_path,
            metadata,
            deferred_actor_credits,
            deferred_metadata_updates,
            background_cpu_budgeted,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn enrich_nfo_item_with_metadata_media_path_and_prefetch(
        &self,
        item_id: &str,
        nfo_path: &Path,
        media_path: Option<&Path>,
        metadata: Option<StoredMediaMetadata>,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
        deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
        background_cpu_budgeted: bool,
        preloaded: Option<PreloadedNfoItemCheck>,
    ) -> Result<MetadataReport, MetadataError> {
        let mut report = MetadataReport::default();
        let (preloaded_cached_nfo, preloaded_person_state, preloaded_complementary_nfo) =
            match preloaded {
                Some(preloaded) => (
                    preloaded.cached_nfo,
                    preloaded.person_index_state,
                    preloaded.complementary_nfo_path,
                ),
                None => (None, None, None),
            };
        let complementary_nfo_path = if metadata
            .as_ref()
            .is_some_and(|item| item.item_type == "MOVIE")
        {
            match preloaded_complementary_nfo {
                Some(preloaded) => preloaded,
                None => movie_complementary_nfo_path(nfo_path, metadata.as_ref()).await,
            }
        } else {
            None
        };
        let fingerprint =
            combined_nfo_fingerprint(nfo_path, complementary_nfo_path.as_deref()).await;
        let already_checked = fingerprint.as_deref().is_some_and(|fingerprint| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.metadata_fingerprint.as_deref())
                == Some(fingerprint)
        });
        let cached_nfo = if let Some(cached) = preloaded_cached_nfo {
            cached
        } else if let Some(local_nfo) = &self.local_nfo {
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
            let check = match preloaded_person_state.as_ref() {
                Some(state) => {
                    people
                        .nfo_relation_snapshot_is_current_with_state(item_id, Some(state.as_ref()))
                        .await
                }
                None => people.nfo_relation_snapshot_is_current(item_id).await,
            };
            match check {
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
                if metadata.item_type == "MOVIE" {
                    let expected_reference =
                        nfo_movie_collection_reference(metadata, details, None);
                    let expected_key = expected_reference
                        .as_ref()
                        .map(GlobalMovieCollectionReference::identity_key);
                    if metadata.collection_reference_identity_key.as_deref()
                        != expected_key.as_deref()
                    {
                        self.database
                            .update_movie_collection_reference(
                                item_id,
                                expected_reference.as_ref(),
                                unqualified_nfo_set_id_from_details(details).as_deref(),
                            )
                            .await?;
                    }
                }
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
        let bytes: Arc<[u8]> = match read_local_nfo_bytes_bounded(nfo_path).await {
            Ok(bytes) => bytes,
            Err(NfoError::TooLarge) => {
                tracing::warn!(
                    item_id,
                    nfo_path = %nfo_path.display(),
                    max_bytes = MAX_LOCAL_NFO_BYTES,
                    "local NFO exceeds size limit; skipping item"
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
                report.mark_item_non_retryable_failed(item_id);
                return Ok(report);
            }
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
                    None,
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
            let mut state = MetadataState::from_stored(current);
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
            let mut state = MetadataState::from_stored(current);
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{libraries::LibraryService, scanner::LibraryScanner},
        config::Config,
        library::LibraryKind,
    };

    #[tokio::test]
    async fn unchanged_nfo_skips_redundant_collection_ref_query_and_batches_page_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config_dir = directory.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let media_root = directory.path().join("Movies");
        for (folder, file, title, tmdb_id, set_xml) in [
            (
                "Movie One (2024)",
                "Movie.One.2024.mkv",
                "Movie One",
                "1001",
                "<set>Saga</set><setid>tmdb:9001</setid>",
            ),
            (
                "Movie Two (2024)",
                "Movie.Two.2024.mkv",
                "Movie Two",
                "1002",
                "",
            ),
            (
                "Movie Three (2024)",
                "Movie.Three.2024.mkv",
                "Movie Three",
                "1003",
                "<set>Saga</set><setid>tmdb:9001</setid>",
            ),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(file), b"video").await?;
            tokio::fs::write(
                movie_dir.join("movie.nfo"),
                format!(
                    "<movie><title>{title}</title><year>2024</year><tmdbid>{tmdb_id}</tmdbid>{set_xml}<actor><name>Actor {tmdb_id}</name><tmdbid>{tmdb_id}</tmdbid></actor></movie>"
                ),
            )
            .await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let entry_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM filesystem_entries WHERE relative_path LIKE 'Movie %' ORDER BY relative_path",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), 3);

        let local_nfo = LocalNfoMetadataStore::new(database.clone());
        let people = PeopleService::new(config_dir).with_database(database.clone());
        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(local_nfo)
            .with_people(people);

        let image_batch = enricher
            .index_scan_local_metadata_batch_images(&entry_ids)
            .await?;
        let first_nfo = enricher
            .enrich_scan_local_metadata_batch_nfo(image_batch.sources, &[])
            .await?;
        assert_eq!(first_nfo.report.nfo_loaded, 3);
        assert_eq!(first_nfo.report.nfo_skipped, 0);

        // Second pass on all 3 unchanged movies (cold decode cache after flush):
        // 1 (current source ids) + 1 (metadata batch) + 1 (NFO snapshots batch)
        // + 1 (person index states batch) = 4 queries total (zero per-item collection ref queries).
        let second_sources = database
            .list_scan_local_metadata_sources(&entry_ids)
            .await?;
        database.reset_query_count();
        let second_nfo = enricher
            .enrich_scan_local_metadata_batch_nfo(second_sources, &[])
            .await?;
        assert_eq!(second_nfo.report.nfo_loaded, 0);
        assert_eq!(second_nfo.report.nfo_skipped, 3);
        assert_eq!(
            database.query_count(),
            4,
            "unchanged NFO page must batch metadata, NFO cache, and person index state checks without per-item collection reference queries"
        );

        // Third pass with warm decode cache: still 4 queries, validating via column-only validity batch.
        let third_sources = database
            .list_scan_local_metadata_sources(&entry_ids)
            .await?;
        database.reset_query_count();
        let third_nfo = enricher
            .enrich_scan_local_metadata_batch_nfo(third_sources, &[])
            .await?;
        assert_eq!(third_nfo.report.nfo_loaded, 0);
        assert_eq!(third_nfo.report.nfo_skipped, 3);
        assert_eq!(database.query_count(), 4);

        let collection_ref_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_item_references")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(collection_ref_count, 2);
        Ok(())
    }

    #[tokio::test]
    async fn oversized_local_nfo_is_rejected_without_unbounded_read_and_marked_non_retryable()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config_dir = directory.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir,
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let item_id = "oversized-nfo-movie";
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Original Title', 'original title', 'PENDING')",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        let nfo_path = directory.path().join("oversized.nfo");
        let mut oversized = Vec::with_capacity(MAX_LOCAL_NFO_BYTES + 64);
        oversized.extend_from_slice(b"<movie><title>Huge</title><plot>");
        oversized.resize(MAX_LOCAL_NFO_BYTES + 32, b'a');
        oversized.extend_from_slice(b"</plot></movie>");
        tokio::fs::write(&nfo_path, &oversized).await?;

        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
        let report = enricher.enrich_nfo_item(item_id, &nfo_path).await?;

        assert_eq!(report.nfo_loaded, 0);
        assert_eq!(report.nfo_failed, 1);
        assert_eq!(report.non_retryable_failed_item_ids, vec![item_id]);
        assert_eq!(report.retryable_failed_item_count(), 0);
        let title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
            .bind(item_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(title, "Original Title");
        Ok(())
    }
}
