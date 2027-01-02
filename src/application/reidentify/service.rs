use super::*;
use crate::{
    application::candidates::{FillMissingPlanPrefetch, SelectionPrefetch},
    storage::{StoredItemImage, StoredMediaMetadata, StoredMediaWritebackContext},
};

#[derive(Default)]
struct ExpandedClaimBatchPrefetch {
    base: ClaimBatchPrefetch,
    active_metadata: Option<HashMap<String, StoredMediaMetadata>>,
    image_policies: Option<HashMap<String, ImageSelectionPolicy>>,
    indexed_images: Option<HashMap<String, Vec<StoredItemImage>>>,
    writeback_contexts: Option<HashMap<String, StoredMediaWritebackContext>>,
}

#[derive(Default)]
struct ExpandedItemPrefetch {
    base: ItemPrefetch,
    active_metadata: Option<StoredMediaMetadata>,
    image_policy: Option<ImageSelectionPolicy>,
    indexed_images: Option<Vec<StoredItemImage>>,
    writeback_context: Option<StoredMediaWritebackContext>,
}

impl ExpandedClaimBatchPrefetch {
    fn for_item(&self, item_id: &str) -> ExpandedItemPrefetch {
        ExpandedItemPrefetch {
            base: self.base.for_item(item_id),
            active_metadata: self
                .active_metadata
                .as_ref()
                .and_then(|rows| rows.get(item_id).cloned()),
            image_policy: self
                .image_policies
                .as_ref()
                .and_then(|policies| policies.get(item_id).copied()),
            indexed_images: self
                .indexed_images
                .as_ref()
                .map(|images| images.get(item_id).cloned().unwrap_or_default()),
            writeback_context: self
                .writeback_contexts
                .as_ref()
                .and_then(|contexts| contexts.get(item_id).cloned()),
        }
    }
}

struct RoleRefreshPrefetch<'a> {
    image_policy: Option<ImageSelectionPolicy>,
    writeback_context: Option<&'a StoredMediaWritebackContext>,
    local_image_types: Option<std::collections::BTreeSet<String>>,
    checked_primary_images: bool,
    nfo_projection: Option<crate::application::nfo::LocalNfoProjection>,
}

struct RefreshItemCall<'a> {
    options: RefreshItemOptions<'a>,
    selection_prefetch: SelectionPrefetch<'a>,
}

fn should_enqueue_actor_enrichment(item_type: &str, actor_count: usize) -> bool {
    actor_count > 0 && matches!(item_type, "MOVIE" | "SERIES")
}

fn candidate_json_has_actors(candidate_json: &str) -> bool {
    serde_json::from_str::<Value>(candidate_json)
        .ok()
        .and_then(|value| {
            value
                .get("actors")
                .and_then(Value::as_array)
                .map(|actors| !actors.is_empty())
        })
        .unwrap_or(false)
}

impl MetadataReidentifyService {
    pub(crate) async fn list_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
        include_pending: bool,
    ) -> Result<Vec<crate::storage::StoredMetadataReidentifyJob>, StorageError> {
        self.database
            .list_metadata_reidentify_jobs(status, offset, limit, include_pending)
            .await
    }

    pub async fn shutdown(&self) {
        if let Some(dispatchers) = self.fill_missing_dispatchers.as_ref() {
            if let Some(workers) = dispatchers.shutdown().await {
                let actor_enrichment = self.actor_enrichment.clone();
                let scraper = self.scraper.clone();
                let resolver = self.resolver.clone();
                tokio::spawn(async move {
                    for worker in workers {
                        if let Err(error) = worker.await {
                            tracing::error!(
                                worker_panicked = error.is_panic(),
                                worker_cancelled = error.is_cancelled(),
                                "FILL_MISSING dispatcher stopped during shutdown"
                            );
                        }
                    }
                    actor_enrichment.shutdown().await;
                    scraper.flush_response_cache().await;
                    if let Some(resolver) = resolver {
                        resolver.flush_response_cache().await;
                    }
                });
            }
        } else {
            self.actor_enrichment.shutdown().await;
        }
        self.scraper.flush_response_cache().await;
        if let Some(resolver) = &self.resolver {
            resolver.flush_response_cache().await;
        }
    }

    pub(super) async fn fail_panicked_dispatch_job(&self, job_id: &str) {
        if let Err(error) = self
            .database
            .fail_running_metadata_reidentify_items(job_id, "WORKER_PANICKED")
            .await
        {
            tracing::error!(job_id, %error, "panicked metadata job items could not be reconciled");
        }
        let cancel_requested = self
            .database
            .metadata_reidentify_job_cancel_requested(job_id)
            .await
            .unwrap_or(false);
        let (status, error_code) = dispatch_panic_outcome(cancel_requested);
        match self
            .database
            .finish_metadata_reidentify_job(job_id, status, error_code)
            .await
        {
            Ok(()) => self.publish_job_finished(job_id),
            Err(error) => {
                tracing::error!(job_id, %error, "panicked metadata job could not be marked failed")
            }
        }
    }

    pub(super) fn without_fill_missing_dispatchers(&self) -> Self {
        let mut service = self.clone();
        service.fill_missing_dispatchers = None;
        service
    }

    fn build(
        database: Database,
        scraper: ScraperProvider,
        resolver: Option<ScraperResolver>,
        selection: Option<MetadataSelectionService>,
    ) -> Self {
        if let Some(selection) = selection.as_ref() {
            selection.attach_lazy_hydration(scraper.clone(), resolver.clone());
        }
        Self {
            candidates: MetadataCandidateService::new(database.clone()),
            selection,
            database,
            scraper,
            resolver,
            admin_events: AdminEventHub::new(),
            resources: ResourceMetrics::new(),
            webhooks: None,
            progress_events: MetadataProgressEventGate::default(),
            worker_permits: metadata_global_permits(),
            fill_missing_worker_permits: metadata_fill_missing_global_permits(),
            fill_missing_worker_limit: metadata_fill_missing_configured_worker_limit(),
            #[cfg(feature = "performance-benchmarks")]
            benchmark_item_timings: None,
            fill_missing_dispatchers: Some(MetadataFillMissingDispatchers::default()),
            running_jobs: MetadataJobOwners::default(),
            library_job_creation: Arc::new(AsyncMutex::new(())),
            actor_enrichment: ActorEnrichmentQueue::new(),
        }
    }

    pub fn new<T>(database: Database, scraper: T) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self::build(database, scraper.into(), None, None)
    }

    pub fn with_resolver<T>(database: Database, scraper: T, resolver: ScraperResolver) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self::build(database, scraper.into(), Some(resolver), None)
    }

    pub fn with_selection<T>(
        database: Database,
        scraper: T,
        selection: Option<MetadataSelectionService>,
    ) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self::build(database, scraper.into(), None, selection)
    }

    pub fn with_resolver_and_selection<T>(
        database: Database,
        scraper: T,
        resolver: ScraperResolver,
        selection: Option<MetadataSelectionService>,
    ) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self::build(database, scraper.into(), Some(resolver), selection)
    }

    pub fn with_admin_events(mut self, admin_events: AdminEventHub) -> Self {
        self.admin_events = admin_events;
        self
    }

    pub fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.selection = self
            .selection
            .clone()
            .map(|selection| selection.with_resource_metrics(resources.clone()));
        self.scraper = self
            .scraper
            .clone()
            .with_resource_metrics(resources.clone());
        self.resolver = self
            .resolver
            .clone()
            .map(|resolver| resolver.with_resource_metrics(resources.clone()));
        self.resources = resources;
        self
    }

    #[cfg(feature = "performance-benchmarks")]
    #[doc(hidden)]
    pub fn with_fill_missing_concurrency_for_benchmark(
        mut self,
        concurrency: usize,
    ) -> Result<Self, &'static str> {
        if !matches!(concurrency, 4 | 8 | 12) {
            return Err("benchmark concurrency must be one of 4, 8, or 12");
        }
        self.fill_missing_worker_limit = concurrency;
        self.fill_missing_worker_permits = Arc::new(Semaphore::new(concurrency));
        Ok(self)
    }

    #[cfg(feature = "performance-benchmarks")]
    #[doc(hidden)]
    pub fn with_item_timing_samples_for_benchmark(
        mut self,
        samples: MetadataBenchmarkItemTimings,
    ) -> Self {
        self.benchmark_item_timings = Some(samples);
        self
    }

    pub(super) fn worker_concurrency_limit(
        &self,
        supports_concurrent_writers: bool,
        mode: MetadataRefreshMode,
    ) -> usize {
        metadata_worker_configured_concurrency(
            supports_concurrent_writers,
            mode,
            self.fill_missing_worker_limit,
        )
    }

    pub fn with_webhooks(mut self, webhooks: WebhookService) -> Self {
        self.webhooks = Some(webhooks);
        self
    }

    pub async fn create_job(
        &self,
        item_ids: Vec<String>,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        self.create_job_with_mode(item_ids, MetadataRefreshMode::Reidentify)
            .await
    }

    pub async fn create_item_refresh_job(
        &self,
        item_id: &str,
        mode: MetadataRefreshMode,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        if matches!(mode, MetadataRefreshMode::Reidentify) {
            return Err(MetadataReidentifyError::InvalidRefreshMode);
        }
        let item_ids = self
            .database
            .list_metadata_refresh_item_ids(item_id)
            .await?;
        if item_ids.is_empty() {
            return Err(MetadataReidentifyError::ItemNotFound(item_id.to_owned()));
        }
        self.create_job_with_mode(item_ids, mode).await
    }

    pub async fn create_fill_missing_job(
        &self,
        item_ids: Vec<String>,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        self.create_job_with_mode(item_ids, MetadataRefreshMode::FillMissing)
            .await
    }

    pub async fn enqueue_fill_missing_job(
        &self,
        job: &MetadataReidentifyJob,
    ) -> Result<Option<oneshot::Receiver<()>>, MetadataDispatchError> {
        if job.mode != MetadataRefreshMode::FillMissing.as_str() {
            return Err(MetadataDispatchError::InvalidJob);
        }
        let Some(library_id) = job.library_id.as_deref() else {
            return Err(MetadataDispatchError::InvalidJob);
        };
        self.enqueue_fill_missing_job_verified(&job.id, Some(library_id))
            .await
    }

    pub async fn dispatch_job(
        &self,
        job: &MetadataReidentifyJob,
    ) -> Result<(), MetadataDispatchError> {
        if job.mode == MetadataRefreshMode::FillMissing.as_str() {
            self.enqueue_fill_missing_job(job).await?;
        } else {
            let worker = self.clone();
            let job_id = job.id.clone();
            tokio::spawn(async move {
                worker.run(&job_id).await;
            });
        }
        Ok(())
    }

    pub(crate) async fn enqueue_fill_missing_job_id(
        &self,
        job_id: &str,
    ) -> Result<Option<oneshot::Receiver<()>>, MetadataDispatchError> {
        self.enqueue_fill_missing_job_verified(job_id, None).await
    }

    pub(super) async fn enqueue_fill_missing_job_verified(
        &self,
        job_id: &str,
        expected_library_id: Option<&str>,
    ) -> Result<Option<oneshot::Receiver<()>>, MetadataDispatchError> {
        let result = self
            .enqueue_fill_missing_job_inner(job_id, expected_library_id)
            .await;
        if let Err(error) = &result
            && dispatch_error_strands_queued_job(error)
        {
            self.fail_undispatched_job(job_id).await;
        }
        result
    }

    /// A persisted QUEUED job that never reached a dispatcher would otherwise
    /// stay QUEUED forever; fail it so the admin task page can retry it.
    pub(super) async fn fail_undispatched_job(&self, job_id: &str) {
        match self.database.find_metadata_reidentify_job(job_id).await {
            Ok(Some(job)) if job.status == "QUEUED" => {}
            _ => return,
        }
        match self
            .database
            .finish_metadata_reidentify_job(job_id, "FAILED", Some("DISPATCH_FAILED"))
            .await
        {
            Ok(()) => {
                tracing::warn!(
                    job_id,
                    "metadata job could not be dispatched and was failed"
                );
                self.publish_job_finished(job_id);
            }
            Err(error) => {
                tracing::error!(job_id, %error, "undispatched metadata job could not be failed");
            }
        }
    }

    pub(super) async fn enqueue_fill_missing_job_inner(
        &self,
        job_id: &str,
        expected_library_id: Option<&str>,
    ) -> Result<Option<oneshot::Receiver<()>>, MetadataDispatchError> {
        let Some(dispatchers) = self.fill_missing_dispatchers.as_ref() else {
            return Err(MetadataDispatchError::ShuttingDown);
        };
        if dispatchers.is_shutting_down().await? {
            return Err(MetadataDispatchError::ShuttingDown);
        }
        let job = self
            .database
            .find_metadata_reidentify_job(job_id)
            .await
            .map_err(|error| MetadataDispatchError::Storage(error.to_string()))?
            .ok_or(MetadataDispatchError::InvalidJob)?;
        let Some(library_id) = job.library_id.as_deref() else {
            return Err(MetadataDispatchError::InvalidJob);
        };
        if job.mode != MetadataRefreshMode::FillMissing.as_str()
            || expected_library_id.is_some_and(|expected| expected != library_id)
        {
            return Err(MetadataDispatchError::InvalidJob);
        }
        let dispatch_source = self
            .database
            .metadata_reidentify_job_dispatch_source(job_id)
            .await
            .map_err(|error| MetadataDispatchError::Storage(error.to_string()))?;
        match dispatch_source.as_deref() {
            Some("AUTOMATIC") => {
                dispatchers
                    .enqueue(self.clone(), library_id, job_id, true)
                    .await
            }
            Some("EXPLICIT") => {
                dispatchers
                    .enqueue(self.clone(), library_id, job_id, false)
                    .await
            }
            _ => Err(MetadataDispatchError::InvalidJob),
        }
    }

    pub(crate) async fn search_item_candidates(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_item_candidates_with_provider_ids(item_id, Some(query), year, None)
            .await
    }

    pub(crate) async fn search_item_candidates_with_provider_ids(
        &self,
        item_id: &str,
        query: Option<&str>,
        year: Option<i32>,
        provider_ids: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        // The search needs the item's type and metadata; read the wide row once and hand it to
        // the candidate search instead of reading kind and metadata separately
        // (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S3).
        let current = self
            .database
            .find_media_item_metadata(item_id)
            .await
            .map_err(MetadataCandidateError::Storage)?
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        if current.item_type == "VIDEO" {
            return Err(MetadataCandidateError::VideoItemUnsupported);
        }
        let scrapers = match self.providers_for_item(item_id, false, None).await {
            Ok(scrapers) => scrapers.unwrap_or_default(),
            // The configured scrapers exist but none of them can be used. Report which plugin and
            // why instead of a generic "scraper unavailable".
            Err(error) => return Err(self.scraper_resolution_failure(&error).await),
        };
        self.search_item_candidates_with_scrapers_and_provider_ids(
            item_id,
            query,
            year,
            provider_ids,
            &scrapers,
            &current,
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn search_item_candidates_with_scrapers(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scrapers: &[ResolvedScraper],
        current: &crate::storage::StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_item_candidates_with_scrapers_and_provider_ids(
            item_id,
            Some(query),
            year,
            None,
            scrapers,
            current,
        )
        .await
    }

    pub(super) async fn search_item_candidates_with_scrapers_and_provider_ids(
        &self,
        item_id: &str,
        query: Option<&str>,
        year: Option<i32>,
        provider_ids: Option<&std::collections::BTreeMap<String, String>>,
        scrapers: &[ResolvedScraper],
        current: &crate::storage::StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let candidates = scrapers
            .iter()
            .filter(|scraper| {
                matches!(
                    scraper.role,
                    crate::library::LibraryScraperRole::Primary
                        | crate::library::LibraryScraperRole::Backup
                        | crate::library::LibraryScraperRole::Both
                )
            })
            .collect::<Vec<_>>();
        // An empty role set and the host's unconfigured placeholder (no plugin id, no provider
        // key) both mean the library has no online scraper at all.
        if candidates.is_empty()
            || candidates.iter().all(|scraper| {
                scraper.provider.plugin_id().is_none()
                    && scraper.provider.provider_key().trim().is_empty()
            })
        {
            return Err(MetadataCandidateError::ScraperNotConfigured);
        }

        let mut last_page = None;
        let mut failures = Vec::new();
        let mut last_attempt_failed = false;

        for scraper in candidates {
            match self
                .candidates
                .search_and_store_for_current_with_provider_ids(
                    item_id,
                    query,
                    year,
                    provider_ids,
                    &scraper.provider,
                    current,
                )
                .await
            {
                Ok(page) if !page.items.is_empty() => {
                    last_page = Some(page);
                    last_attempt_failed = false;
                }
                Ok(page) => {
                    if last_page.is_none() {
                        last_page = Some(page);
                    }
                    last_attempt_failed = false;
                }
                Err(MetadataCandidateError::Scraper(error)) => {
                    let cause = ScraperFailureCause::from_error(&error);
                    tracing::warn!(
                        item_id,
                        scraper_id = %scraper.scraper_id,
                        failure_reason = cause.as_str(),
                        "metadata candidate scraper failed; trying the next configured scraper"
                    );
                    let label = self.scraper_label(scraper).await;
                    failures.push(ScraperAttemptFailure {
                        scraper_id: scraper.scraper_id.clone(),
                        label,
                        cause,
                    });
                    last_attempt_failed = true;
                }
                Err(error) => return Err(error),
            }
        }

        if last_attempt_failed {
            if let Some(page) = last_page.filter(|page| !page.items.is_empty()) {
                return Ok(page);
            }
            if failures.is_empty() {
                return Err(MetadataCandidateError::ScraperNotConfigured);
            }
            return Err(MetadataCandidateError::ScraperFailed(failures));
        }
        last_page.ok_or(MetadataCandidateError::ScraperNotConfigured)
    }

    /// The configured scraper id the host could not resolve, when the error names one.
    pub(super) async fn scraper_resolution_failure(
        &self,
        error: &ScraperError,
    ) -> MetadataCandidateError {
        let cause = ScraperFailureCause::from_error(error);
        let scraper_id = match error {
            ScraperError::Plugin(
                crate::application::plugins::PluginServiceError::UnknownPlugin(scraper_id)
                | crate::application::plugins::PluginServiceError::Unavailable(scraper_id),
            ) => scraper_id.trim().to_owned(),
            ScraperError::Plugin(crate::application::plugins::PluginServiceError::Runtime(
                crate::application::plugin_runtime::PluginRuntimeError::UnknownPlugin(scraper_id),
            )) => scraper_id.trim().to_owned(),
            _ => String::new(),
        };
        let label = self.scraper_label_for_id(&scraper_id).await;
        MetadataCandidateError::ScraperFailed(vec![ScraperAttemptFailure {
            scraper_id,
            label,
            cause,
        }])
    }

    /// The display name for a resolved scraper: the plugin manifest name when the resolver knows
    /// the plugin, otherwise the provider key (for example `tmdb`).
    pub(super) async fn scraper_label(&self, scraper: &ResolvedScraper) -> Option<String> {
        if let Some(label) = self.scraper_label_for_id(&scraper.scraper_id).await {
            return Some(label);
        }
        let provider_key = scraper.provider.provider_key().trim();
        (!provider_key.is_empty()).then(|| provider_key.to_owned())
    }

    pub(super) async fn scraper_label_for_id(&self, scraper_id: &str) -> Option<String> {
        let scraper_id = scraper_id.trim();
        if scraper_id.is_empty() {
            return None;
        }
        let resolver = self.resolver.as_ref()?;
        resolver.scraper_display_name(scraper_id).await
    }

    pub async fn enqueue_selected_actor_enrichment(
        &self,
        item_id: &str,
        candidate_id: &str,
    ) -> Result<(), MetadataReidentifyError> {
        let Some(selection) = self.selection.as_ref() else {
            return Ok(());
        };
        if let Some(kind) = self.database.find_media_item_kind(item_id).await?
            && !matches!(kind.item_type.as_str(), "MOVIE" | "SERIES")
        {
            return Ok(());
        }
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataReidentifyError::Selection(
                MetadataSelectionError::CandidateNotFound,
            ))?;
        if !candidate_json_has_actors(&candidate.candidate_json) {
            return Ok(());
        }
        let scrapers = self
            .providers_for_item(item_id, false, None)
            .await
            .map_err(MetadataReidentifyError::Scraper)?
            .unwrap_or_default();
        let scraper = scrapers
            .into_iter()
            .find(|scraper| {
                scraper
                    .provider
                    .provider_key()
                    .eq_ignore_ascii_case(&candidate.provider)
            })
            .map(|scraper| scraper.provider)
            .unwrap_or_else(|| self.scraper.clone());
        if !self
            .actor_enrichment
            .enqueue(item_id, candidate_id, selection.clone(), scraper)
            .await
        {
            return Err(MetadataReidentifyError::SelectionUnavailable);
        }
        Ok(())
    }

    pub(super) async fn create_job_with_mode(
        &self,
        item_ids: Vec<String>,
        mode: MetadataRefreshMode,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        let unique_ids = deduplicate_item_ids_preserving_first_occurrence(item_ids);
        if unique_ids.is_empty() || unique_ids.len() > 100 {
            return Err(MetadataReidentifyError::InvalidItemCount);
        }
        let metadata_by_item = self
            .database
            .list_active_media_item_metadata_by_ids(&unique_ids)
            .await?;
        for item_id in &unique_ids {
            let Some(item) = metadata_by_item.get(item_id) else {
                return Err(MetadataReidentifyError::ItemNotFound(item_id.clone()));
            };
            if item.item_type == "VIDEO" {
                return Err(MetadataReidentifyError::InvalidItemCount);
            }
        }
        if matches!(mode, MetadataRefreshMode::FillMissing) {
            let mut library_ids = metadata_by_item
                .values()
                .map(|item| item.library_id.as_str())
                .collect::<Vec<_>>();
            library_ids.sort_unstable();
            library_ids.dedup();
            if let [library_id] = library_ids.as_slice() {
                let job_id = self
                    .database
                    .create_or_merge_fill_missing_job(library_id, &unique_ids)
                    .await?;
                self.admin_events.publish(AdminEventScope::Jobs);
                return self.get_job(&job_id).await;
            }
        }
        let job_id = Uuid::now_v7().to_string();
        self.database
            .create_metadata_reidentify_job(&job_id, &unique_ids, mode.as_str())
            .await?;
        self.admin_events.publish(AdminEventScope::Jobs);
        self.get_job(&job_id).await
    }

    pub async fn create_library_job(
        &self,
        library_id: &str,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        self.create_library_job_with_mode(library_id, MetadataRefreshMode::Reidentify)
            .await
    }

    pub async fn create_library_refresh_job(
        &self,
        library_id: &str,
        mode: MetadataRefreshMode,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        if matches!(mode, MetadataRefreshMode::Reidentify) {
            return Err(MetadataReidentifyError::InvalidRefreshMode);
        }
        self.create_library_job_with_mode(library_id, mode).await
    }

    pub(super) async fn create_library_job_with_mode(
        &self,
        library_id: &str,
        mode: MetadataRefreshMode,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        let Some(library) = self.database.find_library(library_id).await? else {
            return Err(MetadataReidentifyError::ItemNotFound(library_id.to_owned()));
        };
        if !library.is_enabled {
            return Err(MetadataReidentifyError::ItemNotFound(library_id.to_owned()));
        }
        let _creation_guard = self.library_job_creation.lock().await;
        if let Some(job_id) = self
            .database
            .active_library_metadata_reidentify_job_id()
            .await?
        {
            return Err(MetadataReidentifyError::LibraryJobAlreadyActive(job_id));
        }
        let job_id = Uuid::now_v7().to_string();
        let total_count = self
            .database
            .create_metadata_reidentify_library_job(&job_id, library_id, mode.as_str())
            .await?;
        if total_count == 0 {
            return Err(MetadataReidentifyError::InvalidItemCount);
        }
        self.admin_events.publish(AdminEventScope::Jobs);
        self.get_job(&job_id).await
    }

    pub async fn run(&self, job_id: &str) {
        let Some(owner) = self.running_jobs.claim(job_id) else {
            return;
        };
        let Ok(Some(job)) = self.database.find_metadata_reidentify_job(job_id).await else {
            return;
        };
        if matches!(
            job.status.as_str(),
            "COMPLETED" | "COMPLETED_WITH_ISSUES" | "DEFERRED" | "FAILED" | "CANCELLED"
        ) {
            return;
        }
        if job.cancel_requested {
            let _ = self
                .database
                .finish_metadata_reidentify_job(job_id, "CANCELLED", None)
                .await;
            self.publish_job_finished(job_id);
            return;
        }
        if job.status == "RUNNING"
            && self
                .database
                .requeue_running_metadata_reidentify_items(job_id)
                .await
                .is_err()
        {
            tracing::error!(
                job_id,
                "metadata refresh could not requeue interrupted items"
            );
            return;
        }
        if job.status == "QUEUED"
            && !self
                .database
                .claim_metadata_reidentify_job(job_id)
                .await
                .unwrap_or(false)
        {
            if self
                .database
                .metadata_reidentify_job_cancel_requested(job_id)
                .await
                .unwrap_or(true)
            {
                let _ = self
                    .database
                    .finish_metadata_reidentify_job(job_id, "CANCELLED", None)
                    .await;
            }
            return;
        }
        let mode = match job.mode.as_str() {
            "FILL_MISSING" => MetadataRefreshMode::FillMissing,
            "FULL_REFRESH" => MetadataRefreshMode::FullRefresh,
            _ => MetadataRefreshMode::Reidentify,
        };
        let job_library_name =
            if self.webhooks.is_some() && !matches!(mode, MetadataRefreshMode::Reidentify) {
                match job.library_id.as_deref() {
                    Some(library_id) => Some(
                        self.notification_library_name_for_enabled_id(library_id)
                            .await,
                    ),
                    None => None,
                }
            } else {
                None
            };
        if matches!(mode, MetadataRefreshMode::FullRefresh) {
            self.scraper.clear_response_cache().await;
            if let Some(resolver) = &self.resolver {
                // The production assembly scrapes through the resolver, so the placeholder
                // `self.scraper` above has no cache to clear.
                resolver.clear_response_cache().await;
            }
        }
        let mut workers = JoinSet::new();
        let mut last_concurrency = None;
        let mut claim_failed = false;
        loop {
            let configured_concurrency =
                self.worker_concurrency_limit(self.database.supports_concurrent_writers(), mode);
            let concurrency = metadata_worker_concurrency(
                self.resources
                    .metadata_concurrency(configured_concurrency)
                    .await,
            );
            if last_concurrency != Some(concurrency) {
                tracing::info!(
                    job_id,
                    concurrency,
                    "metadata refresh worker concurrency adjusted"
                );
                last_concurrency = Some(concurrency);
            }
            let mut queue_exhausted = false;
            while workers.len() < concurrency {
                let queue_wait_started = Instant::now();
                let available_slots = concurrency.saturating_sub(workers.len());
                let mut worker_permits = Vec::with_capacity(available_slots);
                let Some(first_worker_permit) = acquire_metadata_worker_permit_or_cancel(
                    owner.cancellation(),
                    &self.worker_permits,
                    &self.fill_missing_worker_permits,
                    mode,
                )
                .await
                else {
                    queue_exhausted = true;
                    break;
                };
                worker_permits.push(first_worker_permit);
                for _ in 1..available_slots {
                    let Some(worker_permit) = try_acquire_metadata_worker_permit(
                        &self.worker_permits,
                        &self.fill_missing_worker_permits,
                        mode,
                    ) else {
                        break;
                    };
                    worker_permits.push(worker_permit);
                }
                let claim_started = Instant::now();
                let item_ids_result = self
                    .database
                    .claim_next_metadata_reidentify_items(job_id, worker_permits.len())
                    .await;
                self.resources
                    .record_metadata_stage("queue_claim", claim_started.elapsed());
                let item_ids = match item_ids_result {
                    Ok(item_ids) => item_ids,
                    Err(error) => {
                        tracing::error!(
                            job_id,
                            %error,
                            "metadata refresh could not claim the next items; stopping the job"
                        );
                        drop(worker_permits);
                        claim_failed = true;
                        queue_exhausted = true;
                        break;
                    }
                };
                if item_ids.is_empty() {
                    drop(worker_permits);
                    queue_exhausted = true;
                    break;
                }
                let queue_wait = queue_wait_started.elapsed();
                for _ in 0..item_ids.len() {
                    self.resources
                        .record_metadata_stage("queue_wait", queue_wait);
                }
                // Batch-read scraper configuration, attempt history, active metadata, image
                // policies, indexed images, and writeback contexts once per claimed batch instead
                // of repeating keyed queries for every claimed item.
                let prefetch = self.prefetch_claimed_items_expanded(&item_ids, mode).await;
                for (item_id, worker_permit) in item_ids.into_iter().zip(worker_permits) {
                    let service = self.clone();
                    let job_id = job_id.to_owned();
                    let job_library_name = job_library_name.clone();
                    let item_prefetch = prefetch.for_item(&item_id);
                    workers.spawn(async move {
                        let _worker_permit = worker_permit;
                        service
                            .process_item_with_expanded_prefetch(
                                &job_id,
                                &item_id,
                                mode,
                                job_library_name,
                                &item_prefetch,
                            )
                            .await;
                    });
                }
            }
            if workers.is_empty() && queue_exhausted {
                break;
            }
            let Some(worker_result) = workers.join_next().await else {
                break;
            };
            if let Err(error) = worker_result {
                tracing::error!(
                    job_id,
                    worker_cancelled = error.is_cancelled(),
                    worker_panicked = error.is_panic(),
                    "metadata refresh worker stopped before recording its result"
                );
            }
            while let Some(worker_result) = workers.try_join_next() {
                if let Err(error) = worker_result {
                    tracing::error!(
                        job_id,
                        worker_cancelled = error.is_cancelled(),
                        worker_panicked = error.is_panic(),
                        "metadata refresh worker stopped before recording its result"
                    );
                }
            }
        }
        let reconciliation_failed = match self
            .database
            .fail_running_metadata_reidentify_items(job_id, "WORKER_FAILED")
            .await
        {
            Ok(0) => false,
            Ok(count) => {
                tracing::error!(
                    job_id,
                    item_count = count,
                    "metadata refresh reconciled items left running by workers"
                );
                false
            }
            Err(_) => {
                tracing::error!(job_id, "metadata refresh could not reconcile running items");
                true
            }
        };
        let cancel_requested = self
            .database
            .metadata_reidentify_job_cancel_requested(job_id)
            .await
            .unwrap_or(true);
        let queue_incomplete = !cancel_requested
            && (claim_failed
                || self
                    .database
                    .metadata_reidentify_job_has_pending_items(job_id)
                    .await
                    .unwrap_or(true));
        let (has_scraper_unavailable, has_item_issues, has_completed_items) =
            if cancel_requested || reconciliation_failed || queue_incomplete {
                (Ok(false), Ok(false), Ok(false))
            } else {
                (
                    self.database
                        .metadata_reidentify_job_has_item_error(job_id, "SCRAPER_UNAVAILABLE")
                        .await,
                    self.metadata_reidentify_job_has_item_issues(job_id).await,
                    self.database
                        .metadata_reidentify_job_has_completed_items(job_id)
                        .await,
                )
            };
        let (status, error) = metadata_job_outcome(MetadataJobOutcomeInput {
            cancel_requested,
            reconciliation_failed,
            queue_incomplete,
            has_scraper_unavailable: has_scraper_unavailable.ok(),
            has_item_issues: has_item_issues.ok(),
            has_completed_items: has_completed_items.ok(),
        });
        let finish_result = self
            .database
            .finish_metadata_reidentify_job(job_id, status, error)
            .await;
        if let Err(error) = finish_result {
            tracing::error!(job_id, %error, "metadata refresh job status could not be recorded");
            return;
        }
        if status == "FAILED"
            && let Some(webhooks) = self.webhooks.as_ref()
            && webhooks
                .has_subscribers(WebhookEventType::JobFailed.as_str())
                .await
        {
            let library_name = self
                .notification_library_name_for_id(job.library_id.as_deref())
                .await;
            let (failed_count, failed_samples) = self
                .database
                .summarize_metadata_reidentify_job_failures(job_id, 5)
                .await
                .unwrap_or_default();
            let mut payload = json!({
                "jobId": job_id,
                "jobType": "METADATA_REIDENTIFY",
                "libraryName": library_name,
                "mode": job.mode,
                "status": status,
                "totalCount": job.total_count,
                "processedCount": job.processed_count,
                "durationSeconds": job
                    .started_at
                    .map(|started_at| unix_now().saturating_sub(started_at)),
                "errorCode": error,
            });
            if let Some(object) = payload.as_object_mut() {
                if failed_count > 0 {
                    object.insert("failedCount".to_owned(), json!(failed_count));
                }
                if !failed_samples.is_empty() {
                    object.insert("failedSamples".to_owned(), json!(failed_samples));
                }
            }
            self.publish_webhook(
                WebhookEventType::JobFailed,
                &format!("job-failed:{job_id}"),
                payload,
            )
            .await;
        }
        self.publish_job_finished(job_id);
    }

    pub(super) async fn metadata_reidentify_job_has_item_issues(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        if self
            .database
            .metadata_reidentify_job_has_failed_items(job_id)
            .await?
        {
            return Ok(true);
        }
        for error in ["NO_CANDIDATE", "LOW_CONFIDENCE"] {
            if self
                .database
                .metadata_reidentify_job_has_item_error(job_id, error)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(test)]
    pub(super) async fn process_item(
        &self,
        job_id: &str,
        item_id: &str,
        mode: MetadataRefreshMode,
        job_library_name: Option<Option<String>>,
        prefetch: &ItemPrefetch,
    ) {
        let expanded = ExpandedItemPrefetch {
            base: ItemPrefetch {
                scraper_configuration: prefetch.scraper_configuration.clone(),
                metadata_attempts: prefetch.metadata_attempts.clone(),
            },
            ..ExpandedItemPrefetch::default()
        };
        self.process_item_with_expanded_prefetch(
            job_id,
            item_id,
            mode,
            job_library_name,
            &expanded,
        )
        .await;
    }

    async fn process_item_with_expanded_prefetch(
        &self,
        job_id: &str,
        item_id: &str,
        mode: MetadataRefreshMode,
        job_library_name: Option<Option<String>>,
        prefetch: &ExpandedItemPrefetch,
    ) {
        let item_started = Instant::now();
        let mut item_title = None;
        let item_lookup = match prefetch.active_metadata.clone() {
            Some(item) => Ok(Some((item, true))),
            None => {
                self.database
                    .find_media_item_metadata_with_active_state(item_id)
                    .await
            }
        };
        let mut before_metadata_snapshot: Option<StoredMediaMetadata> = None;
        let result = match item_lookup {
            Ok(Some((item, false))) => {
                item_title = Some(bounded_display_text(&item.title));
                Ok(RefreshItemOutcome::SkippedInactive(0))
            }
            Ok(Some((item, true))) => {
                item_title = Some(bounded_display_text(&item.title));
                before_metadata_snapshot = Some(item.clone());
                if !matches!(
                    item.item_type.as_str(),
                    "MOVIE" | "SERIES" | "SEASON" | "EPISODE"
                ) {
                    Ok(RefreshItemOutcome::Confirmed(0))
                } else if item.title.trim().is_empty() {
                    Err(MetadataReidentifyError::InvalidSearch)
                } else {
                    let resolved_plan = if matches!(mode, MetadataRefreshMode::FillMissing) {
                        if let Some(selection) = self.selection.as_ref() {
                            selection
                                .fill_missing_request_plan_for_current_with_prefetch(
                                    item_id,
                                    &item,
                                    FillMissingPlanPrefetch {
                                        metadata_attempts: prefetch.base.metadata_attempts.as_ref(),
                                        image_policy: prefetch.image_policy,
                                        indexed_images: prefetch.indexed_images.as_deref(),
                                        writeback_context: prefetch.writeback_context.as_ref(),
                                    },
                                )
                                .await
                                .map_err(MetadataReidentifyError::Selection)
                                .map(Some)
                        } else {
                            Ok(None)
                        }
                    } else {
                        Ok(None)
                    };
                    match resolved_plan {
                        Ok(Some(resolved))
                            if matches!(mode, MetadataRefreshMode::FillMissing)
                                && metadata_request_plan_is_complete(resolved.plan.requestable) =>
                        {
                            Ok(RefreshItemOutcome::Confirmed(0))
                        }
                        Ok(resolved_plan) => {
                            match self
                                .providers_for_item(
                                    item_id,
                                    !matches!(mode, MetadataRefreshMode::Reidentify),
                                    prefetch.base.scraper_configuration.as_ref(),
                                )
                                .await
                            {
                                Ok(Some(providers)) => {
                                    let (
                                        request_plan,
                                        local_image_types,
                                        checked_primary_images,
                                        nfo_projection,
                                    ) = match resolved_plan {
                                        Some(resolved) => {
                                            if matches!(mode, MetadataRefreshMode::FillMissing) {
                                                self.schedule_thumbnail_scraper_retry_if_needed(
                                                    item_id,
                                                    resolved.plan,
                                                )
                                                .await;
                                            }
                                            (
                                                Some(resolved.plan.requestable),
                                                Some(resolved.local_image_types),
                                                resolved.checked_primary_images,
                                                resolved.nfo_projection,
                                            )
                                        }
                                        None => (None, None, false, None),
                                    };
                                    self.refresh_with_scraper_roles_with_prefetch(
                                        job_id,
                                        item_id,
                                        &item,
                                        mode,
                                        &providers,
                                        request_plan,
                                        RoleRefreshPrefetch {
                                            image_policy: request_plan
                                                .and_then(|plan| plan.image_policy)
                                                .or(prefetch.image_policy),
                                            writeback_context: prefetch.writeback_context.as_ref(),
                                            local_image_types,
                                            checked_primary_images,
                                            nfo_projection,
                                        },
                                    )
                                    .await
                                }
                                Ok(None) if !matches!(mode, MetadataRefreshMode::Reidentify) => {
                                    tracing::warn!(
                                        event = "metadata_reidentify_item_skipped",
                                        job_id,
                                        item_id,
                                        mode = mode.as_str(),
                                        reason_code = "NO_SCRAPER_SELECTED",
                                        "metadata reidentify item was skipped"
                                    );
                                    Ok(RefreshItemOutcome::Confirmed(0))
                                }
                                Ok(None) => Ok(RefreshItemOutcome::Confirmed(0)),
                                Err(error) => Err(MetadataReidentifyError::Scraper(error)),
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            Ok(None) => Err(MetadataReidentifyError::ItemNotFound(item_id.to_owned())),
            Err(error) => Err(MetadataReidentifyError::Storage(error)),
        };
        let item_elapsed = item_started.elapsed();
        self.resources
            .record_metadata_stage("item_total", item_elapsed);
        #[cfg(feature = "performance-benchmarks")]
        if let Some(samples) = &self.benchmark_item_timings
            && let Ok(mut samples) = samples.lock()
        {
            samples.push((item_id.to_owned(), item_elapsed.as_nanos()));
        }
        match result {
            Ok(outcome) => {
                let (candidate_count, issue, emit_webhook) = match outcome {
                    RefreshItemOutcome::Confirmed(candidate_count) => {
                        (candidate_count, None, candidate_count > 0)
                    }
                    RefreshItemOutcome::NeedsReview(candidate_count) => (
                        candidate_count,
                        Some(MetadataReidentifyError::LowConfidence),
                        candidate_count > 0,
                    ),
                    RefreshItemOutcome::SkippedInactive(candidate_count) => {
                        (candidate_count, None, false)
                    }
                };
                let recorded = self
                    .database
                    .finish_metadata_reidentify_item(
                        job_id,
                        item_id,
                        "COMPLETED",
                        candidate_count,
                        issue.as_ref().map(MetadataReidentifyError::code),
                    )
                    .await;
                if let Some(error) = issue.as_ref() {
                    self.log_metadata_reidentify_item_issue(
                        job_id,
                        item_id,
                        mode,
                        "COMPLETED",
                        error,
                        recorded.is_ok(),
                    );
                    if recorded.is_err() {
                        tracing::error!(
                            job_id,
                            item_id,
                            error_code = error.code(),
                            "metadata refresh item result could not be recorded"
                        );
                    }
                }
                self.publish_job_progress(job_id);
                if emit_webhook
                    && !matches!(mode, MetadataRefreshMode::Reidentify)
                    && let Some(webhooks) = self.webhooks.as_ref()
                    && webhooks
                        .has_subscribers(WebhookEventType::MetadataUpdated.as_str())
                        .await
                {
                    let metadata = self
                        .database
                        .find_media_item_metadata(item_id)
                        .await
                        .ok()
                        .flatten();
                    let metadata_changed =
                        match (before_metadata_snapshot.as_ref(), metadata.as_ref()) {
                            (Some(before), Some(after)) => {
                                metadata_fields_changed_for_webhook(before, after)
                            }
                            _ => true,
                        };
                    if metadata_changed {
                        let library_name = match job_library_name {
                            Some(library_name) => library_name,
                            None => self.notification_library_name_for_item(item_id).await,
                        };
                        let item_title = metadata
                            .as_ref()
                            .map(|item| bounded_display_text(&item.title))
                            .filter(|value| !value.is_empty())
                            .or(item_title);
                        let item_type = metadata.as_ref().map(|item| item.item_type.as_str());
                        let production_year = metadata
                            .as_ref()
                            .and_then(|item| item.production_year)
                            .filter(|year| *year > 0);
                        let series_title = metadata
                            .as_ref()
                            .and_then(|item| item.series_title.as_deref())
                            .map(bounded_display_text)
                            .filter(|value| !value.is_empty());
                        let season_number = metadata
                            .as_ref()
                            .and_then(|item| item.season_number)
                            .filter(|number| *number >= 0);
                        let episode_number = metadata
                            .as_ref()
                            .and_then(|item| item.episode_number)
                            .filter(|number| *number > 0);
                        let rating = metadata
                            .as_ref()
                            .and_then(|item| item.rating)
                            .filter(|value| value.is_finite() && *value > 0.0);
                        let identification_status = metadata
                            .as_ref()
                            .map(|item| item.identification_status.as_str());
                        let overview = metadata
                            .as_ref()
                            .and_then(|item| item.overview.as_deref())
                            .map(bounded_display_text)
                            .filter(|value| !value.is_empty());
                        let provider_ids = metadata
                            .as_ref()
                            .and_then(|item| item.provider_ids_json.as_deref())
                            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                            .filter(|value| value.is_object());
                        let provider_summary =
                            provider_ids.as_ref().and_then(format_provider_ids_summary);
                        let series_id = metadata
                            .as_ref()
                            .and_then(|item| item.series_item_id.as_deref());
                        let (image_url, detail_url) =
                            webhooks.resolve_item_media_urls(item_id, series_id).await;
                        self.publish_webhook(
                            WebhookEventType::MetadataUpdated,
                            &format!("metadata-updated:{job_id}:{item_id}"),
                            json!({
                                "jobId": job_id,
                                "itemId": item_id,
                                "seriesId": series_id,
                                "itemTitle": item_title,
                                "itemType": item_type,
                                "productionYear": production_year,
                                "seriesTitle": series_title,
                                "seasonNumber": season_number,
                                "episodeNumber": episode_number,
                                "rating": rating,
                                "identificationStatus": identification_status,
                                "providerSummary": provider_summary,
                                "providerIds": provider_ids,
                                "overview": overview,
                                "imageUrl": image_url,
                                "detailUrl": detail_url,
                                "libraryName": library_name,
                                "mode": mode.as_str(),
                                "status": "COMPLETED",
                                "candidateCount": candidate_count,
                            }),
                        )
                        .await;
                    }
                }
            }
            Err(
                error @ (MetadataReidentifyError::LowConfidence
                | MetadataReidentifyError::NoCandidate),
            ) => {
                self.record_item_error_outcome(job_id, item_id, mode, "COMPLETED", &error)
                    .await;
            }
            Err(error) => {
                self.record_item_error_outcome(job_id, item_id, mode, "FAILED", &error)
                    .await;
            }
        }
    }

    async fn record_item_error_outcome(
        &self,
        job_id: &str,
        item_id: &str,
        mode: MetadataRefreshMode,
        item_status: &str,
        error: &MetadataReidentifyError,
    ) {
        let code = error.code();
        let recorded = self
            .database
            .finish_metadata_reidentify_item(job_id, item_id, item_status, 0, Some(code))
            .await;
        self.log_metadata_reidentify_item_issue(
            job_id,
            item_id,
            mode,
            item_status,
            error,
            recorded.is_ok(),
        );
        if recorded.is_err() {
            tracing::error!(
                job_id,
                item_id,
                error_code = code,
                "metadata refresh item result could not be recorded"
            );
        }
        self.publish_job_progress(job_id);
    }

    pub(super) fn log_metadata_reidentify_item_issue(
        &self,
        job_id: &str,
        item_id: &str,
        mode: MetadataRefreshMode,
        item_status: &str,
        error: &MetadataReidentifyError,
        item_result_recorded: bool,
    ) {
        let diagnostic = metadata_reidentify_issue_diagnostic(error);
        tracing::warn!(
            event = "metadata_reidentify_item_issue",
            job_id,
            item_id,
            mode = mode.as_str(),
            item_status,
            error_code = error.code(),
            failure_stage = diagnostic.stage,
            failure_reason = diagnostic.reason_code,
            upstream_status_known = diagnostic.upstream_status.is_some(),
            upstream_status = diagnostic.upstream_status,
            item_result_recorded,
            "metadata reidentify item needs attention"
        );
    }

    pub(super) async fn schedule_thumbnail_scraper_retry_if_needed(
        &self,
        item_id: &str,
        request_plan: FillMissingRequestPlan,
    ) {
        if !MetadataSelectionService::should_schedule_thumbnail_scraper_retry(request_plan) {
            return;
        }
        let first_attempt_at = unix_now();
        let Some(next_retry_at) = thumbnail_scraper_retry_at(first_attempt_at, 1) else {
            return;
        };
        if let Err(error) = self
            .database
            .ensure_thumbnail_scraper_retry(item_id, first_attempt_at, next_retry_at)
            .await
        {
            tracing::warn!(item_id, %error, "thumbnail scraper retry state could not be saved");
        }
    }

    pub(super) async fn notification_library_name_for_item(&self, item_id: &str) -> Option<String> {
        let library_id = self
            .database
            .find_item_library_id(item_id)
            .await
            .ok()
            .flatten();
        self.notification_library_name_for_id(library_id.as_deref())
            .await
    }

    pub(super) async fn notification_library_name_for_enabled_id(
        &self,
        library_id: &str,
    ) -> Option<String> {
        self.database
            .find_library(library_id)
            .await
            .ok()
            .flatten()
            .filter(|library| library.is_enabled)
            .map(|library| bounded_display_text(&library.name))
    }

    pub(super) async fn notification_library_name_for_id(
        &self,
        library_id: Option<&str>,
    ) -> Option<String> {
        let library_id = library_id?;
        self.database
            .find_library(library_id)
            .await
            .ok()
            .flatten()
            .map(|library| bounded_display_text(&library.name))
    }

    pub(super) async fn publish_webhook(
        &self,
        event_type: WebhookEventType,
        dedupe_key: &str,
        data: Value,
    ) {
        let Some(webhooks) = self.webhooks.as_ref() else {
            return;
        };
        if let Err(_error) = webhooks
            .publish(event_type, dedupe_key, unix_now(), data)
            .await
        {
            tracing::warn!(
                event_type = event_type.as_str(),
                "failed to enqueue webhook event"
            );
        }
    }

    pub(super) fn publish_job_progress(&self, job_id: &str) {
        if self.progress_events.should_publish(job_id) {
            self.admin_events.publish_jobs_progress();
        }
    }

    pub(super) fn publish_job_finished(&self, job_id: &str) {
        self.progress_events.clear(job_id);
        self.admin_events.publish(AdminEventScope::Jobs);
    }

    /// Reads the claimed batch's scraper configurations and retry history once per batch.
    ///
    /// Every read is best effort: a failed batch read leaves that snapshot empty, so the affected
    /// workers keep the per-item read (and its per-item error handling) they had before
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4.
    pub(super) async fn prefetch_claimed_items(
        &self,
        item_ids: &[String],
        mode: MetadataRefreshMode,
    ) -> ClaimBatchPrefetch {
        let mut prefetch = ClaimBatchPrefetch::default();
        if item_ids.is_empty() {
            return prefetch;
        }
        if self.resolver.is_some() {
            match self
                .database
                .list_item_scraper_configurations_by_ids(item_ids)
                .await
            {
                Ok(configurations) => prefetch.scraper_configurations = Some(configurations),
                Err(error) => tracing::warn!(
                    item_count = item_ids.len(),
                    %error,
                    "metadata refresh could not prefetch scraper configurations; reading them per item"
                ),
            }
        }
        if matches!(mode, MetadataRefreshMode::FillMissing) && self.selection.is_some() {
            match self
                .database
                .list_metadata_attempts_by_item_ids(item_ids)
                .await
            {
                Ok(attempts) => prefetch.metadata_attempts = Some(attempts),
                Err(error) => tracing::warn!(
                    item_count = item_ids.len(),
                    %error,
                    "metadata refresh could not prefetch attempt history; reading it per item"
                ),
            }
        }
        prefetch
    }

    /// Reads the full per-batch metadata prefetch snapshot for claimed items: scraper
    /// configurations, attempt history, active item metadata rows, library image policies,
    /// indexed item images, and writeback contexts.
    async fn prefetch_claimed_items_expanded(
        &self,
        item_ids: &[String],
        mode: MetadataRefreshMode,
    ) -> ExpandedClaimBatchPrefetch {
        let mut prefetch = ExpandedClaimBatchPrefetch {
            base: self.prefetch_claimed_items(item_ids, mode).await,
            ..ExpandedClaimBatchPrefetch::default()
        };
        if item_ids.is_empty() {
            return prefetch;
        }
        match self
            .database
            .list_active_media_item_metadata_by_ids(item_ids)
            .await
        {
            Ok(rows) => prefetch.active_metadata = Some(rows),
            Err(error) => tracing::warn!(
                item_count = item_ids.len(),
                %error,
                "metadata refresh could not prefetch item metadata; reading it per item"
            ),
        }
        if self.selection.is_some() {
            match self
                .database
                .list_item_media_strategy_settings_by_ids(item_ids)
                .await
            {
                Ok(strategies) => {
                    let mut policy_cache = HashMap::new();
                    let policies = strategies
                        .iter()
                        .map(|(item_id, (library_strategy, global_strategy))| {
                            (
                                item_id.clone(),
                                ImageSelectionPolicy::from_json_cached(
                                    &mut policy_cache,
                                    library_strategy.as_deref(),
                                    global_strategy.as_deref(),
                                ),
                            )
                        })
                        .collect();
                    prefetch.image_policies = Some(policies);
                }
                Err(error) => tracing::warn!(
                    item_count = item_ids.len(),
                    %error,
                    "metadata refresh could not prefetch media strategies; reading them per item"
                ),
            }
            match self
                .database
                .list_media_item_writeback_contexts_by_ids(item_ids)
                .await
            {
                Ok(contexts) => prefetch.writeback_contexts = Some(contexts),
                Err(error) => tracing::warn!(
                    item_count = item_ids.len(),
                    %error,
                    "metadata refresh could not prefetch writeback contexts; reading them per item"
                ),
            }
            if matches!(mode, MetadataRefreshMode::FillMissing) {
                match self.database.list_item_images_by_ids(item_ids).await {
                    Ok(images) => prefetch.indexed_images = Some(images),
                    Err(error) => tracing::warn!(
                        item_count = item_ids.len(),
                        %error,
                        "metadata refresh could not prefetch item images; reading them per item"
                    ),
                }
            }
        }
        prefetch
    }

    fn default_resolved_scrapers(&self) -> Vec<ResolvedScraper> {
        vec![ResolvedScraper {
            scraper_id: self
                .scraper
                .plugin_id()
                .unwrap_or(self.scraper.provider_key())
                .to_owned(),
            role: crate::library::LibraryScraperRole::Primary,
            provider: self.scraper.clone(),
        }]
    }

    pub(super) async fn providers_for_item(
        &self,
        item_id: &str,
        require_selected_scraper: bool,
        prefetched_configuration: Option<&StoredItemScraperConfiguration>,
    ) -> Result<Option<Vec<ResolvedScraper>>, ScraperError> {
        let Some(resolver) = &self.resolver else {
            return Ok(Some(self.default_resolved_scrapers()));
        };
        let clients = match prefetched_configuration {
            // The claim batch read this item's configuration together with the rest of the batch
            // (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4).
            Some((configured, legacy_scraper_id)) => {
                resolver
                    .for_prefetched_configuration(configured, legacy_scraper_id.as_deref())
                    .await?
            }
            None => resolver.for_item_ordered(item_id).await?,
        };
        if require_selected_scraper && clients.is_empty() {
            return Ok(None);
        }
        if clients.is_empty() {
            return Ok(Some(self.default_resolved_scrapers()));
        }
        Ok(Some(clients))
    }

    pub(crate) async fn has_selected_scrapers_for_items(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Result<bool, MetadataReidentifyError>>, MetadataReidentifyError>
    {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut available = HashMap::with_capacity(item_ids.len());
        if self.selection.is_none() {
            available.extend(item_ids.iter().cloned().map(|item_id| (item_id, Ok(false))));
            return Ok(available);
        }
        let Some(resolver) = &self.resolver else {
            let value = !self.scraper.provider_key().trim().is_empty();
            available.extend(item_ids.iter().cloned().map(|item_id| (item_id, Ok(value))));
            return Ok(available);
        };
        let resolved = resolver
            .has_selected_scrapers_for_items(item_ids)
            .await
            .map_err(MetadataReidentifyError::Scraper)?;
        for (item_id, result) in resolved {
            available.insert(item_id, result.map_err(MetadataReidentifyError::Scraper));
        }
        Ok(available)
    }

    #[cfg(test)]
    pub(super) async fn refresh_with_scraper_roles(
        &self,
        job_id: &str,
        item_id: &str,
        item: &crate::storage::StoredMediaMetadata,
        mode: MetadataRefreshMode,
        scrapers: &[ResolvedScraper],
        request_plan: Option<MetadataRequestPlan>,
    ) -> Result<RefreshItemOutcome, MetadataReidentifyError> {
        self.refresh_with_scraper_roles_with_prefetch(
            job_id,
            item_id,
            item,
            mode,
            scrapers,
            request_plan,
            RoleRefreshPrefetch {
                image_policy: request_plan.and_then(|plan| plan.image_policy),
                writeback_context: None,
                local_image_types: None,
                checked_primary_images: false,
                nfo_projection: None,
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn refresh_with_scraper_roles_with_prefetch(
        &self,
        job_id: &str,
        item_id: &str,
        item: &crate::storage::StoredMediaMetadata,
        mode: MetadataRefreshMode,
        scrapers: &[ResolvedScraper],
        request_plan: Option<MetadataRequestPlan>,
        prefetch: RoleRefreshPrefetch<'_>,
    ) -> Result<RefreshItemOutcome, MetadataReidentifyError> {
        let mut candidate_count = 0_i64;
        let already_confirmed = item_identity_is_confirmed(item, mode);
        let mut selected_scraper_id = already_confirmed.then(|| {
            item.metadata_scraper_id
                .as_deref()
                .or(item.scraper_id.as_deref())
                .unwrap_or_default()
                .to_owned()
        });
        let mut last_recoverable_error = None;
        let mut saw_needs_review = false;
        // Nothing rewrites the item row until an attempt reaches selection, but a failed or
        // needs-review attempt may already have rewritten the NFO projection, so the caller's
        // snapshot is only reusable for the first primary attempt.
        let mut current_snapshot = Some(item);
        let mut primary_local_image_types = prefetch.local_image_types;
        let mut primary_nfo_projection = prefetch.nfo_projection;
        let primary_checked_images = prefetch.checked_primary_images;
        let prefetched_image_policy = prefetch.image_policy;
        let prefetched_writeback_context = prefetch.writeback_context;
        let should_refresh_primary = !already_confirmed
            || request_plan.is_none_or(|plan| !metadata_request_plan_is_complete(plan));
        if should_refresh_primary {
            for scraper in scrapers.iter().filter(|scraper| {
                if !scraper.supports_item_type(&item.item_type) {
                    return false;
                }
                if already_confirmed {
                    scraper.role == crate::library::LibraryScraperRole::Primary
                } else {
                    matches!(
                        scraper.role,
                        crate::library::LibraryScraperRole::Primary
                            | crate::library::LibraryScraperRole::Backup
                            | crate::library::LibraryScraperRole::Both
                    )
                }
            }) {
                let attempt_local_images = primary_local_image_types.take();
                let attempt_nfo_projection = primary_nfo_projection.take();
                let attempt_checked_primary =
                    attempt_local_images.is_some() && primary_checked_images;
                match self
                    .refresh_item(
                        item_id,
                        item,
                        mode,
                        &scraper.provider,
                        RefreshItemCall {
                            options: RefreshItemOptions {
                                scraper_id: Some(scraper.scraper_id.clone()),
                                supplemental: false,
                                preserve_identity: false,
                                request_plan,
                                image_policy: request_plan
                                    .and_then(|plan| plan.image_policy)
                                    .or(prefetched_image_policy),
                                current: current_snapshot.take(),
                            },
                            selection_prefetch: SelectionPrefetch {
                                writeback_context: prefetched_writeback_context,
                                local_image_types: attempt_local_images.as_ref(),
                                local_image_types_checked_primary: attempt_checked_primary,
                                nfo_projection: attempt_nfo_projection.as_ref(),
                                scraper: Some(&scraper.provider),
                                request_plan,
                            },
                        },
                    )
                    .await
                {
                    Ok(RefreshItemOutcome::Confirmed(count)) => {
                        candidate_count = candidate_count.saturating_add(count);
                        selected_scraper_id = Some(scraper.scraper_id.clone());
                        break;
                    }
                    Ok(RefreshItemOutcome::SkippedInactive(count)) => {
                        return Ok(if candidate_count > 0 {
                            RefreshItemOutcome::Confirmed(candidate_count.saturating_add(count))
                        } else {
                            RefreshItemOutcome::SkippedInactive(0)
                        });
                    }
                    Ok(RefreshItemOutcome::NeedsReview(count)) => {
                        log_metadata_scraper_attempt_issue(
                            job_id,
                            item_id,
                            mode,
                            scraper,
                            &MetadataReidentifyError::LowConfidence,
                            "NEEDS_REVIEW",
                        );
                        candidate_count = candidate_count.saturating_add(count);
                        last_recoverable_error = Some(MetadataReidentifyError::LowConfidence);
                        saw_needs_review = true;
                    }
                    Err(error) if recoverable_scraper_attempt(&error) => {
                        log_metadata_scraper_attempt_issue(
                            job_id,
                            item_id,
                            mode,
                            scraper,
                            &error,
                            "RECOVERABLE",
                        );
                        last_recoverable_error = Some(error);
                    }
                    Err(error) => {
                        log_metadata_scraper_attempt_issue(
                            job_id, item_id, mode, scraper, &error, "FAILED",
                        );
                        return Err(error);
                    }
                }
            }
        }
        if selected_scraper_id.is_none() {
            if saw_needs_review {
                return Ok(RefreshItemOutcome::NeedsReview(candidate_count));
            }
            return Err(last_recoverable_error.unwrap_or(MetadataReidentifyError::LowConfidence));
        }
        if !matches!(mode, MetadataRefreshMode::Reidentify) {
            if let Some(selection) = self.selection.as_ref() {
                // The caller's `item` predates the primary attempts, which may have rewritten the
                // row, so the first fallback reads it. A fallback attempt that misses before
                // selection writes nothing, so the next backup reuses that snapshot instead of
                // re-reading the same row (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S2).
                // Any other outcome -- a selection, or an error raised after a partial write --
                // invalidates the snapshot and forces the next backup to re-read.
                let mut reusable_snapshot: Option<crate::storage::StoredMediaMetadata> = None;
                for scraper in scrapers.iter().filter(|scraper| {
                    scraper.supports_item_type(&item.item_type)
                        && matches!(
                            scraper.role,
                            crate::library::LibraryScraperRole::Backup
                                | crate::library::LibraryScraperRole::Both
                        )
                }) {
                    let current = match reusable_snapshot.take() {
                        Some(current) => current,
                        None => match self
                            .database
                            .find_media_item_metadata_with_active_state(item_id)
                            .await?
                        {
                            Some((current, true)) => current,
                            Some((_, false)) => {
                                return Ok(if candidate_count > 0 {
                                    RefreshItemOutcome::Confirmed(candidate_count)
                                } else {
                                    RefreshItemOutcome::SkippedInactive(0)
                                });
                            }
                            None => {
                                return Err(MetadataReidentifyError::ItemNotFound(
                                    item_id.to_owned(),
                                ));
                            }
                        },
                    };
                    let fallback_plan = selection
                        .fallback_request_plan_for_current_with_prefetch(
                            item_id,
                            &current,
                            prefetched_image_policy,
                            prefetched_writeback_context,
                        )
                        .await
                        .map_err(MetadataReidentifyError::Selection)?;
                    if metadata_request_plan_is_complete(fallback_plan) {
                        break;
                    }
                    let outcome = self
                        .refresh_item(
                            item_id,
                            &current,
                            mode,
                            &scraper.provider,
                            RefreshItemCall {
                                options: RefreshItemOptions {
                                    scraper_id: Some(scraper.scraper_id.clone()),
                                    supplemental: false,
                                    preserve_identity: true,
                                    request_plan: Some(fallback_plan),
                                    image_policy: fallback_plan
                                        .image_policy
                                        .or(prefetched_image_policy),
                                    current: Some(&current),
                                },
                                selection_prefetch: SelectionPrefetch {
                                    writeback_context: prefetched_writeback_context,
                                    local_image_types: None,
                                    local_image_types_checked_primary: false,
                                    nfo_projection: None,
                                    scraper: Some(&scraper.provider),
                                    request_plan: Some(fallback_plan),
                                },
                            },
                        )
                        .await;
                    let row_untouched =
                        matches!(
                            outcome,
                            Err(MetadataReidentifyError::NoCandidate)
                                | Err(MetadataReidentifyError::LowConfidence)
                        ) || outcome.as_ref().is_err_and(is_provider_not_found_attempt);
                    if row_untouched {
                        reusable_snapshot = Some(current);
                    }
                    match outcome {
                        Ok(
                            RefreshItemOutcome::Confirmed(count)
                            | RefreshItemOutcome::NeedsReview(count),
                        ) => candidate_count = candidate_count.saturating_add(count),
                        Ok(RefreshItemOutcome::SkippedInactive(count)) => {
                            return Ok(if candidate_count > 0 {
                                RefreshItemOutcome::Confirmed(candidate_count.saturating_add(count))
                            } else {
                                RefreshItemOutcome::SkippedInactive(0)
                            });
                        }
                        Err(error) if is_provider_not_found_attempt(&error) => {
                            tracing::debug!(
                                job_id,
                                item_id,
                                scraper_id = %scraper.scraper_id,
                                scraper_role = scraper.role.as_str(),
                                "backup scraper reported item not found; skipping"
                            );
                        }
                        Err(error) if recoverable_scraper_attempt(&error) => {
                            log_metadata_scraper_attempt_issue(
                                job_id,
                                item_id,
                                mode,
                                scraper,
                                &error,
                                "RECOVERABLE",
                            );
                        }
                        Err(error) => {
                            log_metadata_scraper_attempt_issue(
                                job_id, item_id, mode, scraper, &error, "FAILED",
                            );
                            return Err(error);
                        }
                    }
                }
            }
            for scraper in scrapers.iter().filter(|scraper| {
                scraper.supports_item_type(&item.item_type)
                    && matches!(
                        scraper.role,
                        crate::library::LibraryScraperRole::Supplement
                            | crate::library::LibraryScraperRole::Both
                    )
            }) {
                let supplemental_plan = if let Some(selection) = self.selection.as_ref() {
                    Some(
                        selection
                            .supplemental_request_plan_with_policy(item_id, prefetched_image_policy)
                            .await
                            .map_err(MetadataReidentifyError::Selection)?,
                    )
                } else {
                    None
                };
                match self
                    .refresh_item(
                        item_id,
                        item,
                        mode,
                        &scraper.provider,
                        RefreshItemCall {
                            options: RefreshItemOptions {
                                scraper_id: Some(scraper.scraper_id.clone()),
                                supplemental: true,
                                preserve_identity: false,
                                request_plan: supplemental_plan,
                                image_policy: supplemental_plan
                                    .and_then(|plan| plan.image_policy)
                                    .or(prefetched_image_policy),
                                // Supplemental attempts run after earlier writers, so `item` is stale
                                // here; the selection must re-read the row.
                                current: None,
                            },
                            selection_prefetch: SelectionPrefetch {
                                writeback_context: prefetched_writeback_context,
                                local_image_types: None,
                                local_image_types_checked_primary: false,
                                nfo_projection: None,
                                scraper: Some(&scraper.provider),
                                request_plan: supplemental_plan,
                            },
                        },
                    )
                    .await
                {
                    Ok(
                        RefreshItemOutcome::Confirmed(count)
                        | RefreshItemOutcome::NeedsReview(count),
                    ) => candidate_count = candidate_count.saturating_add(count),
                    Ok(RefreshItemOutcome::SkippedInactive(_)) => {}
                    Err(error) if is_provider_not_found_attempt(&error) => {
                        tracing::debug!(
                            job_id,
                            item_id,
                            scraper_id = %scraper.scraper_id,
                            scraper_role = scraper.role.as_str(),
                            "supplemental scraper reported item not found; skipping"
                        );
                    }
                    Err(error) if recoverable_scraper_attempt(&error) => {
                        log_metadata_scraper_attempt_issue(
                            job_id,
                            item_id,
                            mode,
                            scraper,
                            &error,
                            "RECOVERABLE",
                        );
                    }
                    Err(error) => log_metadata_scraper_attempt_issue(
                        job_id, item_id, mode, scraper, &error, "FAILED",
                    ),
                }
            }
        }
        Ok(RefreshItemOutcome::Confirmed(candidate_count))
    }

    async fn refresh_item(
        &self,
        item_id: &str,
        item: &crate::storage::StoredMediaMetadata,
        mode: MetadataRefreshMode,
        provider: &ScraperProvider,
        call: RefreshItemCall<'_>,
    ) -> Result<RefreshItemOutcome, MetadataReidentifyError> {
        let RefreshItemCall {
            options,
            selection_prefetch,
        } = call;
        let page = if matches!(mode, MetadataRefreshMode::FillMissing)
            || options.supplemental
            || options.preserve_identity
        {
            let plan = options
                .request_plan
                .unwrap_or_else(MetadataRequestPlan::full);
            let result = if options.supplemental {
                // Earlier provider writes may have filled fields since the job loaded `item`.
                self.candidates
                    .search_and_store_for_automatic_match_with_plan(
                        item_id,
                        &item.title,
                        item.production_year
                            .and_then(|year| i32::try_from(year).ok()),
                        provider,
                        plan,
                    )
                    .await
            } else {
                self.candidates
                    .search_and_store_for_automatic_match_with_plan_for_current(
                        item_id,
                        &item.title,
                        item.production_year
                            .and_then(|year| i32::try_from(year).ok()),
                        provider,
                        plan,
                        item,
                    )
                    .await
            };
            result.map_err(MetadataReidentifyError::Candidate)?
        } else {
            self.candidates
                .search_and_store_for_automatic_match_fresh_for_current(
                    item_id,
                    &item.title,
                    item.production_year
                        .and_then(|year| i32::try_from(year).ok()),
                    provider,
                    item,
                )
                .await
                .map_err(MetadataReidentifyError::Candidate)?
        };
        let candidate_count = candidate_count_for_page(&page);
        if candidate_count == 0 {
            return Err(MetadataReidentifyError::NoCandidate);
        }
        if matches!(mode, MetadataRefreshMode::Reidentify) {
            return Ok(RefreshItemOutcome::Confirmed(candidate_count));
        }
        let Some(selection) = self.selection.as_ref() else {
            return Err(MetadataReidentifyError::SelectionUnavailable);
        };
        let Some(candidate) = best_pending_candidate(&page) else {
            return Err(MetadataReidentifyError::LowConfidence);
        };
        let needs_review = best_automatic_candidate(&page).is_none();
        if (options.supplemental || options.preserve_identity) && needs_review {
            return Err(MetadataReidentifyError::LowConfidence);
        }
        let selection_mode = if options.supplemental || options.preserve_identity {
            MetadataSelectionMode::FillMissing
        } else {
            match mode {
                MetadataRefreshMode::FillMissing => MetadataSelectionMode::FillMissing,
                MetadataRefreshMode::FullRefresh => MetadataSelectionMode::RefreshUnlocked,
                MetadataRefreshMode::Reidentify => return Ok(RefreshItemOutcome::Confirmed(0)),
            }
        };
        let inputs = SelectionInputs {
            image_policy: options.image_policy,
            current: options.current,
        };
        let report = if options.preserve_identity {
            selection
                .select_fallback_with_scraper_and_prefetch(
                    item_id,
                    &candidate.id,
                    options.scraper_id.as_deref().unwrap_or_default(),
                    inputs,
                    selection_prefetch,
                )
                .await
        } else if needs_review {
            selection
                .select_for_review_with_scraper_and_prefetch(
                    item_id,
                    &candidate.id,
                    selection_mode,
                    options.scraper_id.as_deref(),
                    options.supplemental,
                    inputs,
                    selection_prefetch,
                )
                .await
        } else {
            selection
                .select_with_scraper_and_prefetch(
                    item_id,
                    &candidate.id,
                    selection_mode,
                    options.scraper_id.as_deref(),
                    options.supplemental,
                    inputs,
                    selection_prefetch,
                )
                .await
        }
        .map_err(MetadataReidentifyError::Selection)?;
        if should_enqueue_actor_enrichment(&item.item_type, report.actor_count)
            && !self
                .actor_enrichment
                .enqueue(item_id, &candidate.id, selection.clone(), provider.clone())
                .await
        {
            return Err(MetadataReidentifyError::SelectionUnavailable);
        }
        let candidate_count = candidate_count_for_page(&page);
        Ok(if needs_review {
            RefreshItemOutcome::NeedsReview(candidate_count)
        } else {
            RefreshItemOutcome::Confirmed(candidate_count)
        })
    }

    pub async fn get_job(
        &self,
        job_id: &str,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        let Some(job) = self.database.find_metadata_reidentify_job(job_id).await? else {
            return Err(MetadataReidentifyError::JobNotFound);
        };
        let items = self
            .database
            .list_metadata_reidentify_items(job_id, 0, METADATA_JOB_ITEM_PAGE_SIZE)
            .await?;
        Ok(MetadataReidentifyJob {
            id: job.id,
            status: job.status,
            mode: job.mode,
            processed_count: job.processed_count,
            total_count: job.total_count,
            error: job.error,
            created_at: job.created_at,
            updated_at: job.updated_at,
            started_at: job.started_at,
            finished_at: job.finished_at,
            items: items.into_iter().map(metadata_reidentify_item).collect(),
            cancel_requested: job.cancel_requested,
            library_id: job.library_id,
            job_scope: job.job_scope,
            pending_count: job.pending_count,
        })
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), MetadataReidentifyError> {
        let Some(job) = self.database.find_metadata_reidentify_job(job_id).await? else {
            return Err(MetadataReidentifyError::JobNotFound);
        };
        if !matches!(job.status.as_str(), "QUEUED" | "RUNNING") {
            return Err(MetadataReidentifyError::JobNotCancelable);
        }
        if !self
            .database
            .request_metadata_reidentify_job_cancel(job_id)
            .await?
        {
            return Err(MetadataReidentifyError::JobNotCancelable);
        }
        self.running_jobs.notify_cancel_requested(job_id);
        self.admin_events.publish(AdminEventScope::Jobs);
        Ok(())
    }

    pub async fn retry_job(
        &self,
        job_id: &str,
    ) -> Result<MetadataReidentifyJob, MetadataReidentifyError> {
        let job = self.get_job(job_id).await?;
        if !matches!(
            job.status.as_str(),
            "FAILED" | "CANCELLED" | "COMPLETED_WITH_ISSUES" | "DEFERRED"
        ) {
            return Err(MetadataReidentifyError::JobNotRetryable);
        }
        let retried = if job.job_scope == "LIBRARY" {
            let _creation_guard = self.library_job_creation.lock().await;
            if let Some(active_job_id) = self
                .database
                .active_library_metadata_reidentify_job_id()
                .await?
            {
                return Err(MetadataReidentifyError::LibraryJobAlreadyActive(
                    active_job_id,
                ));
            }
            self.database.retry_metadata_reidentify_job(job_id).await?
        } else {
            self.database.retry_metadata_reidentify_job(job_id).await?
        };
        if !retried {
            return Err(MetadataReidentifyError::JobNotRetryable);
        }
        self.admin_events.publish(AdminEventScope::Jobs);
        self.get_job(job_id).await
    }

    /// Resumes metadata jobs interrupted by a server shutdown. The method runs
    /// in a background task because recovered jobs may take a long time to drain.
    /// Returns how many original jobs were dispatched.
    pub async fn resume_interrupted_metadata_jobs(&self) -> Result<usize, MetadataReidentifyError> {
        let mut automatic_library_cursor: Option<String> = None;
        loop {
            let library_ids = self
                .database
                .list_queued_automatic_fill_missing_library_ids(
                    automatic_library_cursor.as_deref(),
                    METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE,
                )
                .await?;
            if library_ids.is_empty() {
                break;
            }
            if let Some(dispatchers) = self.fill_missing_dispatchers.as_ref() {
                for library_id in &library_ids {
                    match dispatchers.wake_automatic(self.clone(), library_id).await {
                        Ok(()) => {}
                        Err(error) => tracing::warn!(
                            library_id,
                            %error,
                            "persisted automatic metadata queue could not be woken"
                        ),
                    }
                }
            }
            automatic_library_cursor = library_ids.last().cloned();
            if library_ids.len() < METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize {
                break;
            }
        }

        let mut dispatched = 0;
        let mut shutdown_job_cursor: Option<String> = None;
        loop {
            let job_ids = self
                .database
                .list_shutdown_interrupted_metadata_reidentify_job_ids(
                    shutdown_job_cursor.as_deref(),
                    METADATA_SHUTDOWN_RECOVERY_PAGE_SIZE,
                )
                .await?;
            if job_ids.is_empty() {
                break;
            }
            shutdown_job_cursor = job_ids.last().cloned();
            for job_id in job_ids {
                let Some(job) = self.database.find_metadata_reidentify_job(&job_id).await? else {
                    continue;
                };
                if !self
                    .has_selected_scraper_for_shutdown_recovery(&job)
                    .await?
                {
                    continue;
                }
                if !self
                    .database
                    .resume_metadata_reidentify_job_after_shutdown(&job_id)
                    .await?
                {
                    continue;
                }
                self.admin_events.publish(AdminEventScope::Jobs);
                let resumed = self.get_job(&job_id).await?;
                if resumed.mode == MetadataRefreshMode::FillMissing.as_str() {
                    match self.enqueue_fill_missing_job(&resumed).await {
                        Ok(completion) => {
                            dispatched += 1;
                            if let Some(completion) = completion {
                                let _ = completion.await;
                            }
                        }
                        Err(error) => tracing::warn!(
                            job_id,
                            %error,
                            "interrupted metadata job could not be dispatched"
                        ),
                    }
                } else {
                    dispatched += 1;
                    self.run(&job_id).await;
                }
            }
        }
        if dispatched > 0 {
            tracing::info!(
                jobs = dispatched,
                "resumed metadata identification interrupted by the previous shutdown"
            );
        }
        Ok(dispatched)
    }

    /// Requeues due automatic provider failures without requiring a library scan.
    /// The storage flow preserves request-snapshot deduplication and backoff state.
    pub async fn retry_due_automatic_fill_missing_jobs(
        &self,
    ) -> Result<usize, MetadataReidentifyError> {
        let mut library_cursor: Option<String> = None;
        let mut dispatched_jobs = 0;
        loop {
            let library_ids = self
                .database
                .list_due_automatic_fill_missing_library_ids(
                    library_cursor.as_deref(),
                    METADATA_AUTOMATIC_RETRY_PAGE_SIZE,
                )
                .await?;
            if library_ids.is_empty() {
                break;
            }
            library_cursor = library_ids.last().cloned();
            for library_id in &library_ids {
                if !self.enabled_library_has_scraper(library_id).await? {
                    continue;
                }
                let job_ids = self
                    .database
                    .enqueue_due_automatic_fill_missing_retries(
                        library_id,
                        METADATA_AUTOMATIC_RETRY_PAGE_SIZE,
                    )
                    .await?;
                if job_ids.is_empty() {
                    continue;
                }
                dispatched_jobs += job_ids.len();
                self.admin_events.publish(AdminEventScope::Jobs);
                let Some(dispatchers) = self.fill_missing_dispatchers.as_ref() else {
                    tracing::warn!(
                        library_id,
                        jobs = job_ids.len(),
                        "due automatic metadata retries remain queued without a dispatcher"
                    );
                    continue;
                };
                if let Err(error) = dispatchers.wake_automatic(self.clone(), library_id).await {
                    tracing::warn!(
                        library_id,
                        %error,
                        "due automatic metadata retries could not be dispatched"
                    );
                }
            }
            if library_ids.len() < METADATA_AUTOMATIC_RETRY_PAGE_SIZE as usize {
                break;
            }
        }
        if dispatched_jobs > 0 {
            tracing::info!(
                jobs = dispatched_jobs,
                "retried due automatic metadata provider failures"
            );
        }
        Ok(dispatched_jobs)
    }

    async fn enabled_library_has_scraper(&self, library_id: &str) -> Result<bool, StorageError> {
        Ok(self
            .database
            .find_library(library_id)
            .await?
            .is_some_and(|library| {
                library.is_enabled
                    && library
                        .scraper_id
                        .as_deref()
                        .is_some_and(|scraper_id| !scraper_id.trim().is_empty())
            }))
    }

    pub(super) async fn has_selected_scraper_for_shutdown_recovery(
        &self,
        job: &StoredMetadataReidentifyJob,
    ) -> Result<bool, MetadataReidentifyError> {
        if !matches!(job.mode.as_str(), "FILL_MISSING" | "FULL_REFRESH") {
            return Ok(true);
        }
        if let Some(library_id) = job.library_id.as_deref() {
            return Ok(self.enabled_library_has_scraper(library_id).await?);
        }

        let mut offset = 0;
        while offset < job.total_count {
            let items = self
                .database
                .list_metadata_reidentify_items(
                    job.id.as_str(),
                    offset,
                    METADATA_JOB_ITEM_PAGE_SIZE,
                )
                .await?;
            if items.is_empty() {
                break;
            }
            let item_ids = items
                .iter()
                .filter(|item| item.status != "COMPLETED")
                .map(|item| item.item_id.clone())
                .collect::<Vec<_>>();
            let selected = self.has_selected_scrapers_for_items(&item_ids).await?;
            if selected.values().any(|result| matches!(result, Ok(true))) {
                return Ok(true);
            }
            offset += items.len() as i64;
        }
        Ok(false)
    }

    pub async fn active_job_ids(&self) -> Result<Vec<String>, StorageError> {
        self.database
            .list_active_metadata_reidentify_job_ids()
            .await
    }
}

fn format_provider_ids_summary(provider_ids: &serde_json::Value) -> Option<String> {
    let map = provider_ids.as_object()?;
    let mut ordered = Vec::new();
    let preferred = [
        ("tmdb", "TMDb"),
        ("imdb", "IMDb"),
        ("tvdb", "TVDb"),
        ("bangumi", "Bangumi"),
        ("douban", "豆瓣"),
    ];
    for (needle, label) in preferred {
        if let Some((_, value)) = map.iter().find(|(key, _)| key.eq_ignore_ascii_case(needle))
            && let Some(id) = value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            ordered.push(format!("{label} {id}"));
        }
    }
    if ordered.is_empty() {
        for (key, value) in map {
            if let Some(id) = value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                ordered.push(format!("{} {id}", bounded_display_text(key)));
            }
            if ordered.len() >= 3 {
                break;
            }
        }
    }
    (!ordered.is_empty()).then(|| ordered.into_iter().take(3).collect::<Vec<_>>().join(" · "))
}

fn metadata_fields_changed_for_webhook(
    before: &StoredMediaMetadata,
    after: &StoredMediaMetadata,
) -> bool {
    before.title != after.title
        || before.original_title != after.original_title
        || before.overview != after.overview
        || before.production_year != after.production_year
        || before.premiere_date != after.premiere_date
        || before.last_air_date != after.last_air_date
        || before.status != after.status
        || before.original_language != after.original_language
        || before.rating.map(f64::to_bits) != after.rating.map(f64::to_bits)
        || before.provider_ids_json != after.provider_ids_json
        || before.identification_status != after.identification_status
        || before.metadata_fingerprint != after.metadata_fingerprint
}

#[cfg(test)]
mod notification_helper_tests {
    use serde_json::json;

    use super::{
        MetadataReidentifyService, candidate_json_has_actors, format_provider_ids_summary,
        should_enqueue_actor_enrichment,
    };
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, scanner::LibraryScanner, scraper::ScraperProvider,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    #[test]
    fn format_provider_ids_summary_prefers_standard_ids_in_order() {
        let value = json!({
            "Imdb": "tt1375666",
            "tmdb": "27205",
            "Tvdb": "999",
            "Douban": "3541415",
        });
        assert_eq!(
            format_provider_ids_summary(&value).as_deref(),
            Some("TMDb 27205 · IMDb tt1375666 · TVDb 999")
        );
        assert_eq!(format_provider_ids_summary(&json!({})), None);
    }

    #[test]
    fn actor_enrichment_gate_skips_zero_actor_and_child_items() {
        assert!(should_enqueue_actor_enrichment("MOVIE", 1));
        assert!(should_enqueue_actor_enrichment("SERIES", 5));
        assert!(!should_enqueue_actor_enrichment("MOVIE", 0));
        assert!(!should_enqueue_actor_enrichment("SERIES", 0));
        assert!(!should_enqueue_actor_enrichment("SEASON", 3));
        assert!(!should_enqueue_actor_enrichment("EPISODE", 3));

        assert!(!candidate_json_has_actors(
            r#"{"title":"Movie","actors":[]}"#
        ));
        assert!(!candidate_json_has_actors(r#"{"title":"Movie"}"#));
        assert!(candidate_json_has_actors(
            r#"{"title":"Movie","actors":[{"id":"1","name":"Actor"}]}"#
        ));
    }

    #[tokio::test]
    async fn expanded_claim_batch_prefetch_batches_metadata_policies_images_and_contexts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        for index in 0..3 {
            let movie_dir = root.join(format!("Batch Movie {index} (2020)"));
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(
                movie_dir.join(format!("Batch.Movie.{index}.2020.mkv")),
                b"movie",
            )
            .await?;
        }
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' ORDER BY id")
                .fetch_all(database.pool())
                .await?;
        assert_eq!(item_ids.len(), 3);

        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir.clone(),
        );
        let service = MetadataReidentifyService::with_selection(
            database.clone(),
            ScraperProvider::unconfigured(),
            Some(selection),
        );

        database.reset_query_count();
        let prefetch = service
            .prefetch_claimed_items_expanded(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;
        let batch_queries = database.query_count();
        // 1 attempt history + 1 active metadata + 1 media strategies + 1 writeback contexts + 1 item images = 5 batch queries regardless of batch size.
        assert_eq!(batch_queries, 5);
        for item_id in &item_ids {
            let item = prefetch.for_item(item_id);
            assert!(item.active_metadata.is_some());
            assert!(item.image_policy.is_some());
            assert!(item.indexed_images.is_some());
            assert!(item.writeback_context.is_some());
        }

        database.close().await;
        Ok(())
    }
}
