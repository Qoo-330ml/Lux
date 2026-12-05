use super::*;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataSelectionMode {
    FillMissing,
    RefreshUnlocked,
}

impl MetadataSelectionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FillMissing => "fillMissing",
            Self::RefreshUnlocked => "refreshUnlocked",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataSelectionReport {
    pub item_id: String,
    pub candidate_id: String,
    pub mode: MetadataSelectionMode,
    pub status: &'static str,
    pub image_types: Vec<&'static str>,
    pub actor_count: usize,
}

/// Optional selection inputs a caller may already hold.
///
/// Bundles the two optional arguments of the `select_*` entry points so they stay within the
/// argument-count budget.
#[derive(Clone, Copy, Default)]
pub(crate) struct SelectionInputs<'a> {
    pub(crate) image_policy: Option<ImageSelectionPolicy>,
    /// The caller's item snapshot, when nothing has rewritten the row since it was read
    /// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M8).
    pub(crate) current: Option<&'a StoredMediaMetadata>,
}

pub(super) struct MetadataSelectionOptions<'a> {
    pub(super) keep_pending: bool,
    pub(super) scraper_id: Option<&'a str>,
    pub(super) supplemental: bool,
    pub(super) preserve_identity: bool,
    pub(super) image_policy: Option<ImageSelectionPolicy>,
    /// The caller's snapshot of the item, when it can prove nothing rewrote the row since.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M8: selection re-read the same
    /// `media_items` row (wide projection, NFO cache columns) the caller already held.
    pub(super) current: Option<&'a StoredMediaMetadata>,
}

#[derive(Clone)]
pub struct MetadataSelectionService {
    pub(super) database: Database,
    pub(super) nfo: NfoWriteService,
    pub(super) images: ImageWriteService,
    pub(super) people: crate::application::people::PeopleService,
    pub(super) resources: ResourceMetrics,
    pub(super) home: Option<HomeService>,
}

impl MetadataSelectionService {
    pub fn new(database: Database, images: ImageWriteService) -> Self {
        Self::with_config_dir(database, images, std::path::PathBuf::from("./config"))
    }

    pub fn with_config_dir(
        database: Database,
        images: ImageWriteService,
        config_dir: std::path::PathBuf,
    ) -> Self {
        Self {
            nfo: NfoWriteService::new_with_config_dir(database.clone(), config_dir.clone()),
            database: database.clone(),
            images,
            people: crate::application::people::PeopleService::new(config_dir)
                .with_database(database.clone()),
            resources: ResourceMetrics::new(),
            home: None,
        }
    }

    pub fn with_people(mut self, people: crate::application::people::PeopleService) -> Self {
        self.people = people;
        self
    }

    pub(crate) fn with_home(mut self, home: HomeService) -> Self {
        self.home = Some(home);
        self
    }

    pub(crate) fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.images = self.images.clone().with_resource_metrics(resources.clone());
        self.resources = resources;
        self
    }

    pub(crate) async fn fill_missing_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        prefetched_attempts: Option<&MetadataAttemptHistory>,
    ) -> Result<FillMissingRequestPlan, MetadataSelectionError> {
        let (_, requestable, actual_missing_image_mask) = self
            .fill_missing_request_plans_for_current(
                item_id,
                current,
                MetadataAttemptMode::RespectRetryState,
                prefetched_attempts,
            )
            .await?;
        Ok(FillMissingRequestPlan {
            requestable,
            actual_missing_image_mask,
        })
    }

    pub(crate) async fn fallback_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataRequestPlan, MetadataSelectionError> {
        let (actual_plan, _, _) = self
            .fill_missing_request_plans_for_current(
                item_id,
                current,
                MetadataAttemptMode::IgnoreRetryState,
                None,
            )
            .await?;
        Ok(actual_plan)
    }

    pub(crate) async fn local_metadata_completeness_plans(
        &self,
        items: &[(&str, &StoredMediaMetadata)],
    ) -> Result<HashMap<String, Option<LocalMetadataCompletenessPlan>>, MetadataSelectionError>
    {
        let supported_items = items
            .iter()
            .filter(|(_, current)| fill_missing_fields(&current.item_type).is_some())
            .collect::<Vec<_>>();
        if supported_items.is_empty() {
            return Ok(items
                .iter()
                .map(|(item_id, _)| ((*item_id).to_owned(), None))
                .collect());
        }
        let item_ids = supported_items
            .iter()
            .map(|(item_id, _)| (*item_id).to_owned())
            .collect::<Vec<_>>();
        let strategies = self
            .database
            .list_item_media_strategy_settings_by_ids(&item_ids)
            .await?;
        let indexed_images = self.database.list_item_images_by_ids(&item_ids).await?;
        let writeback_contexts = self
            .database
            .list_media_item_writeback_contexts_by_ids(&item_ids)
            .await?;

        let mut actual_plans = Vec::with_capacity(supported_items.len());
        let mut attempt_item_ids = Vec::new();
        let page_caches = LocalCompletenessPlanningCaches::new(
            supported_items
                .iter()
                .map(|(item_id, _)| (*item_id).to_owned()),
        );
        for (chunk_index, supported_chunk) in supported_items
            .chunks(COMPLETENESS_PLAN_ITEM_CONCURRENCY)
            .enumerate()
        {
            let chunk_start = chunk_index * COMPLETENESS_PLAN_ITEM_CONCURRENCY;
            let mut planning_tasks = Vec::with_capacity(supported_chunk.len());
            for (chunk_offset, supported_item) in supported_chunk.iter().enumerate() {
                let index = chunk_start + chunk_offset;
                let (item_id, current) = **supported_item;
                let Some((library_strategy, global_strategy)) = strategies.get(item_id) else {
                    return Err(MetadataSelectionError::ItemNotFound);
                };
                let image_policy = ImageSelectionPolicy::from_json(
                    library_strategy.as_deref(),
                    global_strategy.as_deref(),
                );
                let image_types = image_policy.enabled_types_for_item_type(&current.item_type);
                let indexed_item_images = indexed_images.get(item_id).cloned().unwrap_or_default();
                let writeback_context = writeback_contexts
                    .get(item_id)
                    .cloned()
                    .ok_or(MetadataSelectionError::ItemNotFound)?;
                let item_id = item_id.to_owned();
                let current = (*current).clone();
                let page_caches = page_caches.clone();
                let service = self.clone();
                let task: CompletenessPlanTask<Result<_, MetadataSelectionError>> =
                    Box::pin(async move {
                        let local_image_types = service
                            .images
                            .local_image_types_with_indexed_images_and_context(
                                &item_id,
                                &image_types,
                                image_policy
                                    .thumbnail_scraping_mode_for_item_type(&current.item_type)
                                    .prefers_screenshots(),
                                &indexed_item_images,
                                &writeback_context,
                            )
                            .await?;
                        let actual_missing_image_mask =
                            missing_image_mask(&image_types, &local_image_types);
                        let (actual_plan, capability_identity, actor_profile_retry_after) = service
                            .actual_request_plan_for_current(
                                &item_id,
                                &current,
                                image_policy,
                                actual_missing_image_mask,
                                Some(&writeback_context),
                                Some(page_caches),
                            )
                            .await?;
                        let should_read_attempt_state = capability_identity.is_some()
                            && automatic_fill_missing_plan_has_work(actual_plan);
                        Ok((
                            item_id,
                            image_types,
                            actual_plan,
                            capability_identity,
                            actor_profile_retry_after,
                            should_read_attempt_state,
                        ))
                    });
                planning_tasks.push((index, task));
            }
            let chunk_plans = run_bounded_completeness_plan_tasks(planning_tasks)
                .await
                .map_err(|_| {
                    MetadataSelectionError::InvalidCandidate(
                        "local completeness planning task failed".to_owned(),
                    )
                })?
                .into_iter()
                .map(|(index, result)| result.map(|plan| (index, plan)))
                .collect::<Result<Vec<_>, _>>()?;
            actual_plans.extend(chunk_plans);
        }
        attempt_item_ids.extend(
            actual_plans
                .iter()
                .filter(|(_, (_, _, _, _, _, should_read_attempt_state))| {
                    *should_read_attempt_state
                })
                .map(|(_, (item_id, _, _, _, _, _))| item_id.clone()),
        );

        let attempts = self
            .database
            .list_metadata_attempts_by_item_ids(&attempt_item_ids)
            .await?;
        let mut plans = HashMap::with_capacity(items.len());
        for (
            index,
            (
                item_id,
                image_types,
                actual_plan,
                capability_identity,
                actor_profile_retry_after,
                should_read_attempt_state,
            ),
        ) in actual_plans
        {
            let (_, current) = **supported_items
                .get(index)
                .ok_or(MetadataSelectionError::ItemNotFound)?;
            let attempt_state = should_read_attempt_state
                .then(|| attempts.get(&item_id))
                .flatten();
            let requestable_plan = requestable_metadata_plan(
                actual_plan,
                &image_types,
                capability_identity.as_ref(),
                attempt_state,
                actor_profile_retry_after,
            );
            plans.insert(
                item_id.clone(),
                local_metadata_completeness_plan(&item_id, current, actual_plan, requestable_plan),
            );
        }
        for (item_id, _current) in items {
            plans.entry((*item_id).to_owned()).or_insert_with(|| None);
        }
        Ok(plans)
    }

    pub(super) async fn actual_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        image_policy: ImageSelectionPolicy,
        actual_missing_image_mask: u16,
        writeback_context: Option<&crate::storage::StoredMediaWritebackContext>,
        page_caches: Option<LocalCompletenessPlanningCaches>,
    ) -> Result<(MetadataRequestPlan, Option<(String, String)>, Option<i64>), MetadataSelectionError>
    {
        let details = current
            .nfo_metadata_json
            .as_deref()
            .and_then(local_nfo_details_from_cache_json);
        let details = if details.is_some() {
            details
        } else {
            let disk_details = if let (Some(page_caches), Some(context)) =
                (page_caches.as_ref(), writeback_context)
            {
                self.nfo
                    .read_item_projection_with_writeback_context_cached(
                        current.season_number,
                        context,
                        &page_caches.nfo_projection,
                    )
                    .await?
                    .0
                    .map(|projection| projection.details)
            } else if let Some(context) = writeback_context {
                self.nfo
                    .read_item_projection_with_writeback_context(current.season_number, context)
                    .await?
                    .map(|projection| projection.details)
            } else {
                self.nfo
                    .read_item_projection(item_id)
                    .await?
                    .map(|projection| projection.details)
            };
            let current_ids = current_provider_ids(current);
            disk_details.filter(|details| {
                !crate::application::metadata::provider_ids_conflict(
                    &current_ids,
                    &details.provider_ids,
                )
            })
        };
        let (credits_missing, actor_profiles_missing, actor_profile_retry_after) =
            match current.item_type.as_str() {
                "MOVIE" | "SERIES" => {
                    let relation_state = if let Some(page_caches) = page_caches.as_ref() {
                        self.people
                            .item_actor_relation_state_with_page_cache(
                                item_id,
                                &page_caches.actor_relation,
                            )
                            .await?
                            .0
                    } else {
                        self.people.item_actor_relation_state(item_id).await?
                    };
                    let credits_missing = !credits_need_actor_relation_check(details.as_ref())
                        || !relation_state.exists;
                    (
                        credits_missing,
                        relation_state.missing_profile_images,
                        relation_state.profile_sync_retry_after,
                    )
                }
                _ => (false, false, None),
            };
        let mut actual_plan = metadata_request_plan(
            current,
            actual_missing_image_mask != 0,
            credits_missing,
            details.as_ref(),
        );
        actual_plan.needs_actor_profiles = actor_profiles_missing;
        actual_plan.image_policy = Some(image_policy);
        actual_plan.missing_image_mask = actual_missing_image_mask;
        if !has_selected_provider_id(current) {
            actual_plan.needs_metadata = true;
        }
        Ok((
            actual_plan,
            selected_capability_identity(current),
            actor_profile_retry_after,
        ))
    }

    pub(crate) async fn supplemental_request_plan(
        &self,
        item_id: &str,
    ) -> Result<MetadataRequestPlan, MetadataSelectionError> {
        let image_policy = self.image_selection_policy(item_id).await?;
        Ok(MetadataRequestPlan {
            image_policy: Some(image_policy),
            ..MetadataRequestPlan::full()
        })
    }

    pub(crate) fn should_schedule_thumbnail_scraper_retry(
        request_plan: FillMissingRequestPlan,
    ) -> bool {
        let Some(image_policy) = request_plan.requestable.image_policy else {
            return false;
        };
        if image_policy.thumbnail_scraping_mode != ThumbnailScrapingMode::ScraperFirst {
            return false;
        }
        let mut thumbnail_mask = 0_u16;
        for image_type in image_policy
            .enabled_types()
            .filter(|image_type| matches!(*image_type, "POSTER" | "THUMB"))
        {
            if let Some(index) = SCRAPER_IMAGE_TYPES
                .iter()
                .position(|candidate| *candidate == image_type)
            {
                thumbnail_mask |= 1_u16 << index;
            }
        }
        request_plan.actual_missing_image_mask & thumbnail_mask != 0
    }

    pub(super) async fn fill_missing_request_plans_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        attempt_mode: MetadataAttemptMode,
        prefetched_attempts: Option<&MetadataAttemptHistory>,
    ) -> Result<(MetadataRequestPlan, MetadataRequestPlan, u16), MetadataSelectionError> {
        if fill_missing_fields(&current.item_type).is_none() {
            return Ok((MetadataRequestPlan::full(), MetadataRequestPlan::full(), 0));
        }
        let image_policy = self.image_selection_policy(item_id).await?;
        let image_types = image_policy.enabled_types_for_item_type(&current.item_type);
        let local_image_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(&current.item_type)
            .prefers_screenshots()
        {
            self.images
                .local_image_types_including_fallback(item_id, &image_types)
                .await?
        } else {
            self.images.local_image_types(item_id, &image_types).await?
        };
        let actual_missing_image_mask = missing_image_mask(&image_types, &local_image_types);
        let (actual_plan, selected_identity, actor_profile_retry_after) = self
            .actual_request_plan_for_current(
                item_id,
                current,
                image_policy,
                actual_missing_image_mask,
                None,
                None,
            )
            .await?;
        let capability_identity = matches!(attempt_mode, MetadataAttemptMode::RespectRetryState)
            .then_some(selected_identity)
            .flatten();
        let actor_profile_retry_after =
            matches!(attempt_mode, MetadataAttemptMode::RespectRetryState)
                .then_some(actor_profile_retry_after)
                .flatten();
        // Retry history only affects work that is actually missing and has a
        // confirmed provider identity. Backups use actual missing data only.
        let should_read_attempt_state =
            capability_identity.is_some() && metadata_request_plan_has_work(actual_plan);
        // A claim batch already read this item's history (audit S4); that snapshot is taken before
        // the item's first search, so it is the state the single-item read would have returned here.
        // Later reads must not reuse it -- the item's own attempts changed by then.
        let read_attempts;
        let attempts: Option<&MetadataAttemptHistory> = if !should_read_attempt_state {
            None
        } else if let Some(prefetched_attempts) = prefetched_attempts {
            Some(prefetched_attempts)
        } else {
            read_attempts = self.database.list_metadata_attempts(item_id).await?;
            Some(&read_attempts)
        };
        let requestable_plan = requestable_metadata_plan(
            actual_plan,
            &image_types,
            capability_identity.as_ref(),
            attempts,
            actor_profile_retry_after,
        );
        Ok((actual_plan, requestable_plan, actual_missing_image_mask))
    }

    pub async fn select(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id: None,
                supplemental: false,
                preserve_identity: false,
                image_policy: None,
                current: None,
            },
        )
        .await
    }

    pub async fn select_with_scraper(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_with_scraper_and_policy(
            item_id,
            candidate_id,
            mode,
            scraper_id,
            supplemental,
            SelectionInputs::default(),
        )
        .await
    }

    pub(crate) async fn select_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id,
                supplemental,
                preserve_identity: false,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    pub(crate) async fn select_for_review_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: true,
                scraper_id,
                supplemental,
                preserve_identity: false,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    pub async fn select_for_review(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: true,
                scraper_id: None,
                supplemental: false,
                preserve_identity: false,
                image_policy: None,
                current: None,
            },
        )
        .await
    }

    pub(crate) async fn enrich_selected_actors(
        &self,
        item_id: &str,
        candidate_id: &str,
        scraper: &ScraperProvider,
    ) -> Result<usize, MetadataSelectionError> {
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        let mut actors = candidate_actor_credits(&candidate.candidate_json)?;
        if actors.is_empty() {
            return Ok(0);
        }
        enrich_actor_metadata(scraper, &mut actors).await;
        for actor in &mut actors {
            if actor.provider.is_none() && !actor.id.trim().is_empty() {
                actor.provider = Some(candidate.provider.to_ascii_lowercase());
            }
        }
        self.people
            .update_item_actor_metadata(item_id, &candidate.provider, &actors)
            .await
            .map_err(MetadataSelectionError::People)
    }

    pub async fn confirm_best_pending(
        &self,
        item_id: &str,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        let candidate = self
            .database
            .find_best_pending_metadata_candidate(item_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        self.select(item_id, &candidate.id, MetadataSelectionMode::FillMissing)
            .await
    }

    pub(crate) async fn select_fallback_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        scraper_id: &str,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            MetadataSelectionMode::FillMissing,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id: Some(scraper_id),
                supplemental: false,
                preserve_identity: true,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    pub(super) async fn select_internal(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        options: MetadataSelectionOptions<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        let _selection_guard = acquire_metadata_selection_lock(item_id).await;
        let fetched_current;
        let current = match options.current {
            Some(current) => current,
            None => {
                fetched_current = self
                    .database
                    .find_media_item_metadata(item_id)
                    .await?
                    .ok_or(MetadataSelectionError::ItemNotFound)?;
                &fetched_current
            }
        };
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        if candidate.status != "PENDING" {
            return Err(MetadataSelectionError::CandidateNotPending(
                candidate.status,
            ));
        }
        let mut payload = candidate_payload(&candidate)?;
        let collection_reference = (current.item_type == "MOVIE")
            .then(|| {
                let current_provider_ids = current_provider_ids(current);
                let (movie_provider, movie_provider_id) = if options.preserve_identity {
                    Some((
                        candidate.provider.as_str(),
                        provider_id_for_key(&current_provider_ids, &candidate.provider)?,
                    ))
                } else if options.supplemental {
                    Some((
                        candidate.provider.as_str(),
                        provider_id_for_key(&current_provider_ids, &candidate.provider)
                            .unwrap_or(candidate.provider.as_str()),
                    ))
                } else {
                    Some((candidate.provider.as_str(), candidate.provider_id.as_str()))
                }?;
                crate::storage::GlobalMovieCollectionReference::from_scraper(
                    movie_provider,
                    movie_provider_id,
                    payload
                        .movie_nfo
                        .set_id
                        .as_deref()
                        .or(payload.collection_provider_id.as_deref()),
                    payload
                        .movie_nfo
                        .set_name
                        .as_deref()
                        .or(payload.collection_name.as_deref()),
                    payload
                        .metadata
                        .production_year
                        .map(i64::from)
                        .or(current.production_year),
                )
            })
            .flatten();
        let candidate_provider = candidate.provider.trim().to_ascii_lowercase();
        for actor in &mut payload.actors {
            if actor.provider.is_none() && !actor.id.trim().is_empty() {
                actor.provider = Some(candidate_provider.clone());
            }
        }
        let candidate_supplied_actors = !payload.actors.is_empty();
        payload.movie_nfo.actors = payload.actors.clone();
        payload.movie_nfo.provider_ids =
            crate::application::metadata::normalize_provider_ids(&payload.movie_nfo.provider_ids);
        let mut candidate_identity = payload.movie_nfo.provider_ids.clone();
        insert_provider_id_if_missing(
            &mut candidate_identity,
            &candidate_provider,
            &candidate.provider_id,
        );
        let mut conflicted_nfo_provider_ids = None;
        if matches!(mode, MetadataSelectionMode::FillMissing) || options.supplemental {
            let projection = self.nfo.read_item_projection(item_id).await?;
            let nfo_conflicted = merge_supplemental_movie_nfo(
                &mut payload.movie_nfo,
                &candidate_provider,
                &candidate.provider_id,
                projection.as_ref(),
                options.supplemental,
            );
            if nfo_conflicted && let Some(projection) = projection.as_ref() {
                conflicted_nfo_provider_ids =
                    Some(crate::application::metadata::normalize_provider_ids(
                        &projection.details.provider_ids,
                    ));
            }
            payload.actors = payload.movie_nfo.actors.clone();
            payload.end_date = payload.movie_nfo.last_air_date.clone();
            if options.supplemental {
                preserve_supplemental_scalar_values(&mut payload, current);
            }
        }
        let current_ids = current_provider_ids(current);
        let item_conflicts_with_candidate =
            crate::application::metadata::provider_ids_conflict(&candidate_identity, &current_ids);
        let current_conflicts =
            !options.supplemental && !options.preserve_identity && item_conflicts_with_candidate;
        let conflicting_local_nfo = !options.supplemental
            && !options.preserve_identity
            && conflicted_nfo_provider_ids.is_some();
        let replace_conflicting_identity = conflicting_local_nfo || current_conflicts;
        let image_source = options.scraper_id.unwrap_or(candidate.provider.as_str());
        let image_policy = match options.image_policy {
            Some(image_policy) => image_policy,
            None => self.image_selection_policy(item_id).await?,
        };
        let mut state = metadata_state(current);
        if replace_conflicting_identity {
            clear_unlocked_local_nfo_fields(&mut state);
        }
        let metadata_candidate = MetadataCandidate {
            source: MetadataSource::ScraperLocalized,
            metadata: payload.metadata.clone(),
        };
        let application_mode = if options.supplemental || options.preserve_identity {
            MetadataSelectionMode::FillMissing
        } else {
            mode
        };
        match application_mode {
            MetadataSelectionMode::FillMissing => state.apply_fill_missing(&metadata_candidate),
            MetadataSelectionMode::RefreshUnlocked => {
                state.apply_refresh_unlocked(&metadata_candidate)
            }
        }
        let mut movie_nfo = payload.movie_nfo.clone();
        movie_nfo.base = state.metadata.clone();
        movie_nfo.provider_ids =
            crate::application::metadata::normalize_provider_ids(&movie_nfo.provider_ids);
        let image_types = self
            .write_selected_images(
                item_id,
                &payload,
                image_policy,
                SelectedImageWrite {
                    item_type: &current.item_type,
                    source: image_source,
                    mode: application_mode,
                    supplemental: options.supplemental,
                },
            )
            .await?;
        let screenshot_fallback_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(&current.item_type)
            .prefers_screenshots()
        {
            self.images
                .fallback_image_types(item_id, &["POSTER", "THUMB"])
                .await?
        } else {
            BTreeSet::new()
        };
        let has_primary_artwork = image_types
            .iter()
            .any(|image_type| matches!(*image_type, "POSTER" | "THUMB"))
            || !screenshot_fallback_types.is_empty()
            || self.images.has_local_image(item_id, "POSTER").await?
            || self.images.has_local_image(item_id, "THUMB").await?;
        // An empty credits response means the provider did not supply cast data;
        // avoid rewriting the persisted relation (and its database index) on
        // every fill-missing refresh. Existing local/NFO credits remain intact.
        // Full refresh keeps its replacement semantics for an explicit empty
        // credits result.
        let actor_count = if payload.actors.is_empty()
            && matches!(application_mode, MetadataSelectionMode::FillMissing)
            && !replace_conflicting_identity
        {
            0
        } else {
            self.people
                .persist_item_actors_with_profile_sync(
                    item_id,
                    &candidate.provider,
                    &payload.actors,
                    candidate_supplied_actors,
                )
                .await?
        };
        let nfo_started = std::time::Instant::now();
        let replace_conflicting_disk_nfo =
            (!options.supplemental && !options.preserve_identity) || !item_conflicts_with_candidate;
        let nfo_report = match match current.item_type.as_str() {
            "MOVIE" if replace_conflicting_disk_nfo => {
                self.nfo
                    .write_item_movie_nfo_for_identity(item_id, &movie_nfo, &candidate_identity)
                    .await
            }
            "MOVIE" => self.nfo.write_item_movie_nfo(item_id, &movie_nfo).await,
            "SERIES" if replace_conflicting_disk_nfo => {
                self.nfo
                    .write_item_series_nfo_for_identity(item_id, &movie_nfo, &candidate_identity)
                    .await
            }
            "SERIES" => self.nfo.write_item_series_nfo(item_id, &movie_nfo).await,
            _ => self.nfo.write_item_nfo(item_id, &state.metadata).await,
        } {
            Ok(report) => Some(report),
            // Items without a sidecar NFO directory (such as a root-level series or an item with
            // no active local source) still persist their database metadata without failing.
            Err(NfoWriteError::ItemNotFound) => None,
            Err(error) => return Err(MetadataSelectionError::Nfo(error)),
        };
        self.resources
            .record_metadata_stage("nfo_write", nfo_started.elapsed());
        let mut provider_ids = if current_conflicts {
            BTreeMap::new()
        } else {
            current_ids
        };
        if let Some(conflicted_ids) = conflicted_nfo_provider_ids.as_ref()
            && !options.supplemental
            && !options.preserve_identity
        {
            provider_ids.retain(|provider, value| {
                let is_candidate_id =
                    candidate_identity
                        .iter()
                        .any(|(expected_provider, expected_value)| {
                            expected_provider.eq_ignore_ascii_case(provider)
                                && expected_value.trim() == value.trim()
                        });
                let came_from_conflicting_nfo =
                    conflicted_ids.iter().any(|(nfo_provider, nfo_value)| {
                        nfo_provider.eq_ignore_ascii_case(provider)
                            && nfo_value.trim().eq_ignore_ascii_case(value.trim())
                    });
                is_candidate_id || !came_from_conflicting_nfo
            });
        }
        if options.supplemental || options.preserve_identity {
            for (provider, provider_id) in &movie_nfo.provider_ids {
                insert_provider_id_if_missing(&mut provider_ids, provider, provider_id);
            }
            insert_provider_id_if_missing(
                &mut provider_ids,
                &candidate.provider,
                &candidate.provider_id,
            );
        } else {
            // The candidate payload carries the identity Lux resolved itself. Replace stale
            // provider ids that came from a sidecar NFO with the same provider namespace instead
            // of keeping both: a leftover IMDb/TVDB id from another film would otherwise feed the
            // automatic merge with a false identity key.
            for (provider, provider_id) in &movie_nfo.provider_ids {
                replace_provider_id_with_candidate(&mut provider_ids, provider, provider_id);
            }
            replace_provider_id_with_candidate(
                &mut provider_ids,
                &candidate.provider,
                &candidate.provider_id,
            );
        }
        let provider_ids_json = serde_json::to_string(&provider_ids)
            .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
        let metadata_fingerprint = nfo_report
            .as_ref()
            .map(|report| report.fingerprint.as_slice())
            .unwrap_or_else(|| current.metadata_fingerprint.as_deref().unwrap_or(&[]));
        let update = SelectedMetadataUpdate {
            item_id,
            candidate_id,
            title: state.metadata.title.as_deref().unwrap_or(&current.title),
            original_title: state.metadata.original_title.as_deref(),
            overview: state.metadata.overview.as_deref(),
            production_year: state.metadata.production_year.map(i64::from),
            premiere_date: payload.premiere_date.as_deref(),
            last_air_date: payload.end_date.as_deref(),
            status: payload.status.as_deref(),
            original_language: payload.original_language.as_deref(),
            rating: payload.rating,
            rating_source: payload.rating.as_ref().map(|_| candidate.provider.as_str()),
            provider_ids_json: &provider_ids_json,
            metadata_scraper_id: (!options.supplemental
                && !options.preserve_identity
                && !options.keep_pending)
                .then_some(options.scraper_id)
                .flatten(),
            metadata_fingerprint,
            provenance_json: &state.provenance_json(),
            locked_fields_json: &state.locked_fields_json(),
            poster_fallback_required: !has_primary_artwork,
            keep_pending: options.keep_pending,
        };
        let nfo_details_json = matches!(current.item_type.as_str(), "MOVIE" | "SERIES")
            .then(|| selected_nfo_details(current, &movie_nfo, replace_conflicting_identity))
            .map(|details| {
                serde_json::to_string(&details)
                    .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))
            })
            .transpose()?;
        let content_fingerprint = nfo_report
            .as_ref()
            .map(|report| report.content_fingerprint.as_slice());
        let selected = if let Some(nfo_details_json) = nfo_details_json.as_deref() {
            self.database
                .select_metadata_candidate_with_nfo_cache_and_collection_reference(
                    update,
                    collection_reference.as_ref(),
                    nfo_details_json,
                    content_fingerprint,
                )
                .await?
        } else {
            self.database
                .select_metadata_candidate_with_collection_reference(
                    update,
                    collection_reference.as_ref(),
                )
                .await?
        };
        if !selected {
            return Err(MetadataSelectionError::CandidateNotPending(
                "CONCURRENTLY_SELECTED".to_owned(),
            ));
        }
        if let Some(home) = &self.home {
            home.invalidate_directory();
        }
        Ok(MetadataSelectionReport {
            item_id: item_id.to_owned(),
            candidate_id: candidate_id.to_owned(),
            mode,
            status: if options.keep_pending {
                "PENDING"
            } else {
                "ONLINE_CONFIRMED"
            },
            image_types,
            actor_count,
        })
    }

    pub(super) async fn write_selected_images(
        &self,
        item_id: &str,
        payload: &CandidatePayload,
        image_policy: ImageSelectionPolicy,
        context: SelectedImageWrite<'_>,
    ) -> Result<Vec<&'static str>, MetadataSelectionError> {
        let SelectedImageWrite {
            item_type,
            source,
            mode,
            supplemental,
        } = context;
        let mut specs = Vec::new();
        let screenshot_fallback_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(item_type)
            .prefers_screenshots()
        {
            self.images
                .fallback_image_types(item_id, &["POSTER", "THUMB"])
                .await?
        } else {
            BTreeSet::new()
        };
        // A level/type cell may forbid online images; local-only cells keep
        // whatever the media directory already has.
        let source_role = if image_policy.has_scraper_role_restrictions(item_type) {
            self.database
                .find_item_scraper_role(item_id, source)
                .await
                .map_err(MetadataSelectionError::Storage)?
        } else {
            None
        };
        let scraper_allowed = |image_type: &str| {
            let cell = image_policy.type_policy_for_item_type(item_type, image_type);
            cell.sources.scraper
                && source_role
                    .as_deref()
                    .is_none_or(|role| cell.scraper_roles.allows(role))
        };
        macro_rules! add_spec {
            ($image_type:expr, $urls:expr) => {
                let urls = $urls;
                if !urls.is_empty()
                    && !screenshot_fallback_types.contains($image_type)
                    && scraper_allowed($image_type)
                    && image_policy
                        .type_policy_for_item_type(item_type, $image_type)
                        .enabled
                {
                    specs.push(($image_type, urls, 0_i64));
                }
            };
        }
        let max_count_for = |image_type: &str| {
            image_policy
                .type_policy_for_item_type(item_type, image_type)
                .max_count
                .min(MAX_IMAGE_VARIANTS)
        };
        // Episode stills only belong to FANART, and only when the episode image
        // policy wants an online still instead of a local screenshot.
        let episode_still_allowed = item_type != "EPISODE"
            || matches!(
                image_policy.episode_image_policy(),
                EpisodeImagePolicy::ScraperStill
            );
        // A `Primary`/`Poster` typed image also fills `DISC`, but only as a fallback: it may fill
        // an item that has no disc artwork and must never replace one that exists. Explicit
        // `Disc` candidates keep the normal overwrite rules.
        let disc_urls = candidate_disc_urls(&payload.images);
        if payload.typed_images_present {
            for image_type in image_policy.enabled_types_for_item_type(item_type) {
                if screenshot_fallback_types.contains(image_type) || !scraper_allowed(image_type) {
                    continue;
                }
                if image_type == "FANART" && !episode_still_allowed {
                    continue;
                }
                let max_count = max_count_for(image_type);
                if max_count == 0 {
                    continue;
                }
                let candidate_urls = if image_type == "DISC" {
                    (!disc_urls.explicit.is_empty()).then(|| disc_urls.explicit.clone())
                } else {
                    payload.images.get(image_type).cloned()
                };
                if let Some(urls) = candidate_urls {
                    if image_type == "FANART" && supplemental {
                        let urls = self
                            .filter_new_supplemental_image_urls(item_id, image_type, urls)
                            .await?;
                        let start = self.images.next_image_index(item_id, image_type).await?;
                        let remaining =
                            max_count.saturating_sub(usize::try_from(start).unwrap_or(usize::MAX));
                        for (offset, url) in urls.into_iter().take(remaining).enumerate() {
                            specs.push((
                                image_type,
                                vec![url],
                                start.saturating_add(i64::try_from(offset).unwrap_or(0)),
                            ));
                        }
                    } else if image_type == "FANART" {
                        for (offset, url) in urls.into_iter().take(max_count).enumerate() {
                            specs.push((image_type, vec![url], i64::try_from(offset).unwrap_or(0)));
                        }
                    } else {
                        add_spec!(image_type, urls);
                    }
                }
            }
        }
        // Typed images are authoritative only for the types they actually carry. A provider can
        // return an empty or partial image map (no image in the requested language, a failed
        // images call, or a scraper that only fills the legacy poster/backdrop fields) while the
        // metadata payload still carries a poster or backdrop URL, so fall back per missing type
        // instead of dropping artwork the provider already supplied.
        let poster_is_typed = specs.iter().any(|(kind, _, _)| *kind == "POSTER");
        if !poster_is_typed
            && max_count_for("POSTER") > 0
            && let Some(url) = payload.poster_url.clone()
        {
            add_spec!("POSTER", vec![url]);
        }
        let fanart_is_typed = specs.iter().any(|(kind, _, _)| *kind == "FANART");
        if !fanart_is_typed
            && let Some(url) = payload.fanart_url.clone()
            && scraper_allowed("FANART")
            && episode_still_allowed
            && !screenshot_fallback_types.contains("FANART")
        {
            let max_count = max_count_for("FANART");
            if supplemental {
                let mut urls = self
                    .filter_new_supplemental_image_urls(item_id, "FANART", vec![url])
                    .await?;
                if let Some(url) = urls.pop() {
                    let start = self.images.next_image_index(item_id, "FANART").await?;
                    if usize::try_from(start).unwrap_or(usize::MAX) < max_count {
                        specs.push(("FANART", vec![url], start));
                    }
                }
            } else if max_count > 0 {
                specs.push(("FANART", vec![url], 0));
            }
        }
        // A poster stands in for disc artwork only as the last attempt: the explicit `Disc`
        // candidates are written first, and the poster URLs are used only when none of them
        // produced an image and the item still has no disc artwork. Whether the item already has
        // disc artwork is checked right before that attempt, where a failed probe can be handled
        // without failing the selection.
        let disc_policy = image_policy.type_policy_for_item_type(item_type, "DISC");
        let poster_disc_fallback = (!disc_urls.poster_fallback.is_empty()
            && disc_policy.enabled
            && max_count_for("DISC") > 0
            && scraper_allowed("DISC")
            && !screenshot_fallback_types.contains("DISC"))
        .then(|| disc_urls.poster_fallback.clone());
        if specs.is_empty() && poster_disc_fallback.is_none() {
            return Ok(Vec::new());
        }
        if !self.images.has_local_writeback_directory(item_id).await? {
            return Ok(Vec::new());
        }
        let item_permits = Arc::new(Semaphore::new(IMAGE_ITEM_CONCURRENCY));
        let mut tasks = JoinSet::new();
        for (index, (image_type, urls, image_index)) in specs.into_iter().enumerate() {
            let permit = item_permits.clone().acquire_owned().await.map_err(|_| {
                MetadataSelectionError::InvalidCandidate("image semaphore closed".to_owned())
            })?;
            let images = self.images.clone();
            let item_id = item_id.to_owned();
            let source = source.to_owned();
            let overwrite = image_policy
                .type_policy_for_item_type(item_type, image_type)
                .overwrite;
            tasks.spawn(async move {
                let _permit = permit;
                if matches!(overwrite, ArtworkOverwrite::Keep) {
                    match images.has_local_image(&item_id, image_type).await {
                        Ok(true) => return Ok(None),
                        Ok(false) => {}
                        Err(error) => return Err(error),
                    }
                }
                // The job mode is a ceiling: fill-missing never replaces, even
                // when a cell asks for OVERWRITE.
                let replace = matches!(mode, MetadataSelectionMode::RefreshUnlocked)
                    && matches!(
                        overwrite,
                        ArtworkOverwrite::Inherit | ArtworkOverwrite::Overwrite
                    );
                let mut last_error = None;
                for url in urls.into_iter().take(4) {
                    let result = if replace {
                        if image_index == 0 {
                            images
                                .download_item_image_from_scraper(
                                    &item_id, image_type, &url, &source,
                                )
                                .await
                        } else {
                            images
                                .download_item_image_from_scraper_at_index(
                                    &item_id,
                                    image_type,
                                    &url,
                                    &source,
                                    image_index,
                                )
                                .await
                        }
                    } else {
                        images
                            .try_download_item_image_if_missing_from_scraper_at_index(
                                &item_id,
                                image_type,
                                &url,
                                &source,
                                image_index,
                            )
                            .await
                    };
                    match result {
                        Ok(Some(report)) => {
                            let _ = report;
                            return Ok(Some((index, image_type)));
                        }
                        Ok(None) => continue,
                        Err(error) => {
                            last_error = Some(error);
                        }
                    }
                }
                if last_error.is_some() {
                    tracing::warn!(
                        item_id,
                        image_type,
                        "metadata image candidates were unavailable"
                    );
                }
                Ok(None)
            });
        }
        let mut image_types = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result.map_err(|_| {
                MetadataSelectionError::InvalidCandidate("image task failed".to_owned())
            })? {
                Ok(Some(image_type)) => image_types.push(image_type),
                Ok(None) => {}
                Err(error) => return Err(MetadataSelectionError::Image(error)),
            }
        }
        image_types.sort_unstable_by_key(|(index, _)| *index);
        let mut result = Vec::new();
        for (_, image_type) in image_types {
            if !result.contains(&image_type) {
                result.push(image_type);
            }
        }
        // Last attempt for disc artwork: every explicit `Disc` candidate failed (or the candidate
        // only had poster-derived URLs), so use the poster when the item still has no disc. A
        // failed probe must not fail the whole selection, so `disc_artwork_present` reports
        // "present" on errors and only logs a desensitized warning.
        if let Some(poster_urls) = poster_disc_fallback
            && !result.contains(&"DISC")
            && !self.disc_artwork_present(item_id).await
        {
            let mut written = false;
            let mut failed = false;
            for url in poster_urls.into_iter().take(4) {
                match self
                    .images
                    .try_download_item_image_if_missing_from_scraper_at_index(
                        item_id, "DISC", &url, source, 0,
                    )
                    .await
                {
                    Ok(Some(_)) => {
                        written = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => failed = true,
                }
            }
            if written {
                result.push("DISC");
            } else if failed {
                tracing::warn!(
                    item_id,
                    image_type = "DISC",
                    "metadata image candidates were unavailable"
                );
            }
        }
        Ok(result)
    }

    /// Whether the item already has disc artwork.
    ///
    /// The probe is optional groundwork for the poster fallback, and it can fail on paths the
    /// writer deliberately refuses to follow (for example a symlinked `disc.jpg`). Such a failure
    /// counts as "present" so the fallback is skipped and the selection keeps going; the warning
    /// carries no path or URL.
    pub(super) async fn disc_artwork_present(&self, item_id: &str) -> bool {
        match self.images.has_local_image(item_id, "DISC").await {
            Ok(present) => present,
            Err(_) => {
                tracing::warn!(
                    item_id,
                    image_type = "DISC",
                    "could not check existing disc artwork; skipping the poster fallback"
                );
                true
            }
        }
    }

    pub(super) async fn filter_new_supplemental_image_urls(
        &self,
        item_id: &str,
        image_type: &str,
        urls: Vec<String>,
    ) -> Result<Vec<String>, MetadataSelectionError> {
        const IMAGE_SOURCE_URL_LOOKUP_BATCH_SIZE: usize = 100;

        let mut seen = HashSet::new();
        let mut filtered = Vec::with_capacity(MAX_IMAGE_VARIANTS);
        for chunk in urls.chunks(IMAGE_SOURCE_URL_LOOKUP_BATCH_SIZE) {
            let candidates = chunk
                .iter()
                .map(|url| url.trim())
                .filter(|url| !url.is_empty())
                .filter(|url| seen.insert((*url).to_owned()))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                continue;
            }
            let existing = self
                .images
                .existing_image_source_urls(item_id, image_type, &candidates)
                .await?;
            for url in candidates {
                if !existing.contains(&url) {
                    filtered.push(url);
                    if filtered.len() == MAX_IMAGE_VARIANTS {
                        return Ok(filtered);
                    }
                }
            }
        }
        Ok(filtered)
    }

    pub(super) async fn image_selection_policy(
        &self,
        item_id: &str,
    ) -> Result<ImageSelectionPolicy, MetadataSelectionError> {
        let Some((library_strategy, global_strategy)) = self
            .database
            .find_item_media_strategy_settings(item_id)
            .await?
        else {
            return Err(MetadataSelectionError::ItemNotFound);
        };
        Ok(ImageSelectionPolicy::from_json(
            library_strategy.as_deref(),
            global_strategy.as_deref(),
        ))
    }
}

pub(super) fn clear_unlocked_local_nfo_fields(state: &mut MetadataState) {
    for field in [
        MetadataField::Title,
        MetadataField::OriginalTitle,
        MetadataField::Overview,
        MetadataField::ProductionYear,
    ] {
        if state.locked_fields.contains(&field)
            || state.provenance.get(&field) != Some(&MetadataSource::LocalNfo)
        {
            continue;
        }
        state.provenance.remove(&field);
        match field {
            MetadataField::Title => state.metadata.title = None,
            MetadataField::OriginalTitle => state.metadata.original_title = None,
            MetadataField::Overview => state.metadata.overview = None,
            MetadataField::ProductionYear => state.metadata.production_year = None,
        }
    }
}

/// Merges non-conflicting local NFO metadata into the selected candidate payload.
///
/// Returns `true` when the local NFO was skipped because its provider IDs conflict with the
/// selected candidate's effective identity.
pub(super) fn merge_supplemental_movie_nfo(
    candidate: &mut MovieNfoMetadata,
    candidate_provider: &str,
    candidate_provider_id: &str,
    existing: Option<&crate::application::nfo::LocalNfoProjection>,
    append_lists: bool,
) -> bool {
    candidate.provider_ids =
        crate::application::metadata::normalize_provider_ids(&candidate.provider_ids);
    let mut candidate_identity = candidate.provider_ids.clone();
    insert_provider_id_if_missing(
        &mut candidate_identity,
        candidate_provider,
        candidate_provider_id,
    );
    let Some(existing) = existing else {
        return false;
    };
    let details = &existing.details;
    if crate::application::metadata::provider_ids_conflict(
        &candidate_identity,
        &details.provider_ids,
    ) {
        return true;
    }
    macro_rules! preserve {
        ($field:ident) => {
            if candidate.$field.is_none() {
                candidate.$field = details.$field.clone();
            }
        };
    }
    if append_lists {
        replace_if_present(&mut candidate.rating, details.rating);
        replace_if_present(&mut candidate.votes, details.votes);
        replace_if_present(&mut candidate.tagline, details.tagline.clone());
        replace_if_present(&mut candidate.premiered, details.premiered.clone());
        replace_if_present(&mut candidate.last_air_date, details.last_air_date.clone());
    } else {
        preserve!(rating);
        preserve!(votes);
        preserve!(tagline);
        preserve!(premiered);
        preserve!(last_air_date);
    }
    if candidate.releasedate.is_none() {
        candidate.releasedate = details.release_date.clone();
    }
    if append_lists {
        replace_if_present(&mut candidate.releasedate, details.release_date.clone());
        replace_if_present(&mut candidate.runtime, details.runtime);
        replace_if_present(&mut candidate.status, details.status.clone());
        replace_if_present(
            &mut candidate.original_language,
            details.original_language.clone(),
        );
        replace_if_present(&mut candidate.website, details.website.clone());
        replace_if_present(&mut candidate.set_name, details.set_name.clone());
        replace_if_present(&mut candidate.set_id, details.set_id.clone());
        replace_if_present(&mut candidate.certification, details.certification.clone());
        candidate.countries = merge_string_values(&details.countries, &candidate.countries);
        candidate.genres = merge_string_values(&details.genres, &candidate.genres);
        candidate.studios = merge_string_values(&details.studios, &candidate.studios);
        candidate.directors = merge_credit_values(&details.directors, &candidate.directors);
        candidate.writers = merge_credit_values(&details.writers, &candidate.writers);
        candidate.trailers = merge_string_values(&details.trailers, &candidate.trailers);
        candidate.actors = merge_actor_values(&existing.actors, &candidate.actors);
    } else {
        preserve!(runtime);
        preserve!(status);
        preserve!(original_language);
        preserve!(website);
        preserve!(set_name);
        preserve!(set_id);
        preserve!(certification);
        if !details.countries.is_empty() {
            candidate.countries = details.countries.clone();
        }
        if !details.genres.is_empty() {
            candidate.genres = details.genres.clone();
        }
        if !details.studios.is_empty() {
            candidate.studios = details.studios.clone();
        }
        if !details.directors.is_empty() {
            candidate.directors = details
                .directors
                .iter()
                .map(|credit| MovieNfoCredit {
                    provider_id: credit.provider_id.clone(),
                    name: credit.name.clone(),
                })
                .collect();
        }
        if !details.writers.is_empty() {
            candidate.writers = details
                .writers
                .iter()
                .map(|credit| MovieNfoCredit {
                    provider_id: credit.provider_id.clone(),
                    name: credit.name.clone(),
                })
                .collect();
        }
        if !details.trailers.is_empty() {
            candidate.trailers = details.trailers.clone();
        }
        if !existing.actors.is_empty() {
            candidate.actors = fill_missing_actor_values(&existing.actors, &candidate.actors);
        }
    }
    for (provider, id) in &details.provider_ids {
        insert_provider_id_if_missing(&mut candidate.provider_ids, provider, id);
    }
    false
}

pub(super) fn selected_nfo_details(
    current: &StoredMediaMetadata,
    selected: &MovieNfoMetadata,
    discard_existing_cache: bool,
) -> LocalNfoDetails {
    let mut details = if discard_existing_cache {
        LocalNfoDetails::default()
    } else {
        current
            .nfo_metadata_json
            .as_deref()
            .and_then(local_nfo_details_from_cache_json)
            .unwrap_or_default()
    };
    merge_nfo_detail_text(&mut details.tagline, selected.tagline.as_deref());
    merge_nfo_detail_text(&mut details.premiered, selected.premiered.as_deref());
    merge_nfo_detail_text(&mut details.release_date, selected.releasedate.as_deref());
    merge_nfo_detail_text(
        &mut details.last_air_date,
        selected.last_air_date.as_deref(),
    );
    merge_nfo_detail_text(&mut details.status, selected.status.as_deref());
    merge_nfo_detail_text(
        &mut details.original_language,
        selected.original_language.as_deref(),
    );
    merge_nfo_detail_text(&mut details.website, selected.website.as_deref());
    merge_nfo_detail_text(&mut details.set_name, selected.set_name.as_deref());
    merge_nfo_detail_text(&mut details.set_id, selected.set_id.as_deref());
    merge_nfo_detail_text(
        &mut details.certification,
        selected.certification.as_deref(),
    );
    if let Some(rating) = selected.rating {
        details.rating = Some(rating);
    }
    if let Some(votes) = selected.votes {
        details.votes = Some(votes);
    }
    if let Some(runtime) = selected.runtime {
        details.runtime = Some(runtime);
    }
    if !selected.countries.is_empty() {
        details.countries.clone_from(&selected.countries);
    }
    if !selected.genres.is_empty() {
        details.genres.clone_from(&selected.genres);
    }
    if !selected.studios.is_empty() {
        details.studios.clone_from(&selected.studios);
    }
    if !selected.directors.is_empty() {
        details.directors = selected
            .directors
            .iter()
            .map(|credit| LocalNfoCredit {
                provider_id: credit.provider_id.clone(),
                name: credit.name.clone(),
            })
            .collect();
    }
    if !selected.writers.is_empty() {
        details.writers = selected
            .writers
            .iter()
            .map(|credit| LocalNfoCredit {
                provider_id: credit.provider_id.clone(),
                name: credit.name.clone(),
            })
            .collect();
    }
    if !selected.trailers.is_empty() {
        details.trailers.clone_from(&selected.trailers);
    }
    for (provider, id) in &selected.provider_ids {
        let provider = provider.trim().to_ascii_lowercase();
        let id = id.trim();
        if id.is_empty() || !matches!(provider.as_str(), "tmdb" | "imdb" | "tvdb" | "wikidata") {
            continue;
        }
        details.provider_ids.insert(provider, id.to_owned());
    }
    details
}

pub(super) fn merge_nfo_detail_text(target: &mut Option<String>, incoming: Option<&str>) {
    if let Some(value) = incoming.map(str::trim).filter(|value| !value.is_empty()) {
        *target = Some(value.to_owned());
    }
}

pub(super) fn replace_if_present<T>(target: &mut Option<T>, value: Option<T>) {
    if value.is_some() {
        *target = value;
    }
}

pub(super) fn merge_string_values(existing: &[String], incoming: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for value in existing.iter().chain(incoming) {
        let trimmed = value.trim();
        if trimmed.is_empty()
            || merged
                .iter()
                .any(|stored: &String| stored.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        merged.push(trimmed.to_owned());
    }
    merged
}

pub(super) fn merge_credit_values(
    existing: &[MovieNfoCredit],
    incoming: &[MovieNfoCredit],
) -> Vec<MovieNfoCredit> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for credit in existing.iter().chain(incoming) {
        if credit.name.trim().is_empty() {
            continue;
        }
        let duplicate = merged.iter().any(|stored: &MovieNfoCredit| {
            if !credit.provider_id.trim().is_empty() && !stored.provider_id.trim().is_empty() {
                credit.provider_id.eq_ignore_ascii_case(&stored.provider_id)
            } else {
                credit.name.trim().eq_ignore_ascii_case(stored.name.trim())
            }
        });
        if !duplicate {
            merged.push(credit.clone());
        }
    }
    merged
}

pub(super) fn fill_missing_actor_values(
    existing: &[ActorCredit],
    incoming: &[ActorCredit],
) -> Vec<ActorCredit> {
    let mut merged = Vec::with_capacity(existing.len());
    for actor in existing {
        if actor.name.trim().is_empty() {
            continue;
        }
        let mut stored = actor.clone();
        if let Some(index) = find_matching_actor_index(incoming, &stored) {
            merge_missing_actor_fields(&mut stored, &incoming[index]);
        }
        merged.push(stored);
    }
    merged
}

pub(super) fn merge_actor_values(
    existing: &[ActorCredit],
    incoming: &[ActorCredit],
) -> Vec<ActorCredit> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for actor in existing {
        if actor.name.trim().is_empty() {
            continue;
        }
        merged.push(actor.clone());
    }
    for actor in incoming {
        if actor.name.trim().is_empty() {
            continue;
        }
        if let Some(index) = find_matching_actor_index(&merged, actor) {
            merge_missing_actor_fields(&mut merged[index], actor);
        } else {
            merged.push(actor.clone());
        }
    }
    merged
}

pub(super) fn actor_identity_pairs(actor: &ActorCredit) -> Vec<(&str, &str)> {
    let mut pairs = Vec::with_capacity(actor.identities.len() + 1);
    for identity in &actor.identities {
        let provider = identity.provider.trim();
        let id = identity.id.trim();
        if !provider.is_empty() && !id.is_empty() {
            pairs.push((provider, id));
        }
    }
    if let Some(provider) = actor
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let id = actor.id.trim();
        if !id.is_empty()
            && !pairs
                .iter()
                .any(|(p, i)| p.eq_ignore_ascii_case(provider) && i.eq_ignore_ascii_case(id))
        {
            pairs.push((provider, id));
        }
    }
    pairs
}

pub(super) fn actors_share_identity(left: &ActorCredit, right: &ActorCredit) -> bool {
    let left_pairs = actor_identity_pairs(left);
    if left_pairs.is_empty() {
        return false;
    }
    let right_pairs = actor_identity_pairs(right);
    left_pairs.iter().any(|(lp, li)| {
        right_pairs
            .iter()
            .any(|(rp, ri)| lp.eq_ignore_ascii_case(rp) && li.eq_ignore_ascii_case(ri))
    })
}

pub(super) fn actors_have_conflicting_provider_identity(
    left: &ActorCredit,
    right: &ActorCredit,
) -> bool {
    let left_pairs = actor_identity_pairs(left);
    if left_pairs.is_empty() {
        return false;
    }
    let right_pairs = actor_identity_pairs(right);
    left_pairs.iter().any(|(lp, li)| {
        right_pairs
            .iter()
            .any(|(rp, ri)| lp.eq_ignore_ascii_case(rp) && !li.eq_ignore_ascii_case(ri))
    })
}

pub(super) fn find_matching_actor_index(
    candidates: &[ActorCredit],
    needle: &ActorCredit,
) -> Option<usize> {
    if let Some(index) = candidates
        .iter()
        .position(|candidate| actors_share_identity(candidate, needle))
    {
        return Some(index);
    }

    let needle_name = needle.name.trim();
    if needle_name.is_empty() {
        return None;
    }
    let needle_character = needle
        .character
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(needle_character) = needle_character
        && let Some(index) = candidates.iter().position(|candidate| {
            !actors_have_conflicting_provider_identity(candidate, needle)
                && candidate.name.trim().eq_ignore_ascii_case(needle_name)
                && candidate
                    .character
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|character| character.eq_ignore_ascii_case(needle_character))
        })
    {
        return Some(index);
    }

    let mut name_matches = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            !actors_have_conflicting_provider_identity(candidate, needle)
                && candidate.name.trim().eq_ignore_ascii_case(needle_name)
        })
        .map(|(index, _)| index);
    let first = name_matches.next()?;
    name_matches.next().is_none().then_some(first)
}

pub(super) fn merge_missing_actor_fields(target: &mut ActorCredit, incoming: &ActorCredit) {
    if target.id.trim().is_empty() && !incoming.id.trim().is_empty() {
        target.id = incoming.id.clone();
        if target.provider.is_none() {
            target.provider = incoming.provider.clone();
        }
    } else if target.provider.is_none() {
        target.provider = incoming.provider.clone();
    }
    fill_missing_string(&mut target.character, &incoming.character);
    if target.order.is_none() {
        target.order = incoming.order;
    }
    fill_missing_string(&mut target.profile_url, &incoming.profile_url);
    for (provider, id) in actor_identity_pairs(incoming) {
        let matches_primary = target
            .provider
            .as_deref()
            .is_some_and(|target_provider| target_provider.eq_ignore_ascii_case(provider))
            && target.id.trim().eq_ignore_ascii_case(id);
        let already_in_identities = target.identities.iter().any(|stored| {
            stored.provider.eq_ignore_ascii_case(provider) && stored.id.eq_ignore_ascii_case(id)
        });
        if !already_in_identities && (!matches_primary || !target.identities.is_empty()) {
            target
                .identities
                .push(crate::application::people::PersonIdentity {
                    provider: provider.to_ascii_lowercase(),
                    id: id.to_owned(),
                });
        }
    }
    match (&mut target.person, &incoming.person) {
        (Some(target), Some(incoming)) => merge_missing_person_fields(target, incoming),
        (None, Some(incoming)) => target.person = Some(incoming.clone()),
        _ => {}
    }
}

pub(super) fn fill_missing_string(target: &mut Option<String>, incoming: &Option<String>) {
    if target
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && incoming
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        *target = incoming.clone();
    }
}

pub(super) fn merge_missing_person_fields(
    target: &mut crate::application::people::PersonMetadata,
    incoming: &crate::application::people::PersonMetadata,
) {
    fill_missing_string(&mut target.biography, &incoming.biography);
    fill_missing_string(&mut target.birthday, &incoming.birthday);
    fill_missing_string(&mut target.deathday, &incoming.deathday);
    fill_missing_string(
        &mut target.known_for_department,
        &incoming.known_for_department,
    );
    fill_missing_string(&mut target.place_of_birth, &incoming.place_of_birth);
    if target.production_year.is_none() {
        target.production_year = incoming.production_year;
    }
    fill_missing_string(&mut target.premiere_date, &incoming.premiere_date);
    for (provider, id) in &incoming.provider_ids {
        target
            .provider_ids
            .entry(provider.clone())
            .or_insert_with(|| id.clone());
    }
    target.genres = merge_string_values(&target.genres, &incoming.genres);
    target.tags = merge_string_values(&target.tags, &incoming.tags);
    target.production_locations =
        merge_string_values(&target.production_locations, &incoming.production_locations);
    target.taglines = merge_string_values(&target.taglines, &incoming.taglines);
}

pub(super) fn preserve_supplemental_scalar_values(
    candidate: &mut CandidatePayload,
    current: &StoredMediaMetadata,
) {
    if current.premiere_date.is_some() {
        candidate.premiere_date = None;
    }
    if current.last_air_date.is_some() {
        candidate.end_date = None;
    }
    if current.status.is_some() {
        candidate.status = None;
    }
    if current.original_language.is_some() {
        candidate.original_language = None;
    }
    if current.rating.is_some() {
        candidate.rating = None;
    }
}

pub(super) const MOVIE_FILL_MISSING_FIELDS: &[MetadataField] = &[
    MetadataField::Title,
    MetadataField::OriginalTitle,
    MetadataField::Overview,
    MetadataField::ProductionYear,
];
pub(super) const SERIES_FILL_MISSING_FIELDS: &[MetadataField] = MOVIE_FILL_MISSING_FIELDS;
pub(super) const CHILD_FILL_MISSING_FIELDS: &[MetadataField] =
    &[MetadataField::Title, MetadataField::Overview];

pub(super) fn fill_missing_fields(item_type: &str) -> Option<&'static [MetadataField]> {
    match item_type {
        "MOVIE" => Some(MOVIE_FILL_MISSING_FIELDS),
        "SERIES" => Some(SERIES_FILL_MISSING_FIELDS),
        "SEASON" | "EPISODE" => Some(CHILD_FILL_MISSING_FIELDS),
        _ => None,
    }
}

pub(super) fn metadata_state(current: &StoredMediaMetadata) -> MetadataState {
    MetadataState::from_persisted(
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
    )
}

pub(super) fn fill_missing_scalar_values_complete(current: &StoredMediaMetadata) -> bool {
    let has_text = |value: Option<&String>| value.is_some_and(|value| !value.trim().is_empty());
    match current.item_type.as_str() {
        "MOVIE" => {
            has_text(current.premiere_date.as_ref())
                && has_text(current.original_language.as_ref())
                && current.rating.is_some()
        }
        "SERIES" => {
            has_text(current.premiere_date.as_ref())
                && has_text(current.last_air_date.as_ref())
                && has_text(current.status.as_ref())
                && has_text(current.original_language.as_ref())
                && current.rating.is_some()
        }
        "SEASON" | "EPISODE" => has_text(current.premiere_date.as_ref()),
        _ => false,
    }
}

pub(crate) fn has_selected_provider_id(current: &StoredMediaMetadata) -> bool {
    let Some(scraper) = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())
    else {
        return true;
    };
    let Some(raw) = current.provider_ids_json.as_deref() else {
        return false;
    };
    let Ok(Value::Object(provider_ids)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let short_scraper = scraper.rsplit(['.', ':', '/']).next().unwrap_or(scraper);
    provider_ids.iter().any(|(provider, id)| {
        id.as_str().is_some_and(|value| !value.trim().is_empty())
            && (provider.eq_ignore_ascii_case(scraper)
                || provider.eq_ignore_ascii_case(short_scraper))
    })
}

#[derive(Debug)]
pub enum MetadataSelectionError {
    ItemNotFound,
    CandidateNotFound,
    CandidateNotPending(String),
    InvalidCandidate(String),
    Nfo(NfoWriteError),
    Image(ImageWriteError),
    People(PeopleError),
    Storage(StorageError),
}

impl fmt::Display for MetadataSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemNotFound => formatter.write_str("media item not found"),
            Self::CandidateNotFound => formatter.write_str("metadata candidate not found"),
            Self::CandidateNotPending(status) => {
                write!(formatter, "metadata candidate is not pending: {status}")
            }
            Self::InvalidCandidate(message) => {
                write!(formatter, "invalid metadata candidate: {message}")
            }
            Self::Nfo(error) => error.fmt(formatter),
            Self::Image(error) => error.fmt(formatter),
            Self::People(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MetadataSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Nfo(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::People(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::ItemNotFound
            | Self::CandidateNotFound
            | Self::CandidateNotPending(_)
            | Self::InvalidCandidate(_) => None,
        }
    }
}

impl From<StorageError> for MetadataSelectionError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<NfoWriteError> for MetadataSelectionError {
    fn from(error: NfoWriteError) -> Self {
        Self::Nfo(error)
    }
}

impl From<ImageWriteError> for MetadataSelectionError {
    fn from(error: ImageWriteError) -> Self {
        Self::Image(error)
    }
}

impl From<PeopleError> for MetadataSelectionError {
    fn from(error: PeopleError) -> Self {
        Self::People(error)
    }
}

pub(super) struct CandidatePayload {
    pub(super) metadata: NfoMetadata,
    pub(super) movie_nfo: MovieNfoMetadata,
    pub(super) collection_name: Option<String>,
    pub(super) collection_provider_id: Option<String>,
    pub(super) premiere_date: Option<String>,
    pub(super) end_date: Option<String>,
    pub(super) status: Option<String>,
    pub(super) original_language: Option<String>,
    pub(super) rating: Option<f64>,
    pub(super) images: BTreeMap<String, Vec<String>>,
    pub(super) typed_images_present: bool,
    pub(super) poster_url: Option<String>,
    pub(super) fanart_url: Option<String>,
    pub(super) actors: Vec<ActorCredit>,
}

pub(crate) const IMAGE_TYPE_KEYS: [&str; 8] = [
    "POSTER",
    "FANART",
    "LOGO",
    "THUMB",
    "BANNER",
    "DISC",
    "ART",
    "WALLPAPER",
];

/// Maps the persisted settings key (camelCase artwork name) to the internal
/// image type stored in `item_images`.
pub(super) fn image_type_index_from_settings_key(key: &str) -> Option<usize> {
    let image_type = match key {
        "poster" => "POSTER",
        "backdrop" => "FANART",
        "artwork" => "ART",
        "logo" => "LOGO",
        "thumbnail" => "THUMB",
        "banner" => "BANNER",
        "disc" => "DISC",
        "wallpaper" => "WALLPAPER",
        _ => return None,
    };
    image_type_index(image_type)
}

pub(super) const fn image_type_index(image_type: &str) -> Option<usize> {
    let mut index = 0;
    while index < IMAGE_TYPE_KEYS.len() {
        if const_str_eq(IMAGE_TYPE_KEYS[index], image_type) {
            return Some(index);
        }
        index += 1;
    }
    None
}

pub(super) const fn const_str_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}
