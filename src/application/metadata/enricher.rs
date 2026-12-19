use super::*;

mod libraries;
mod local_images;
mod nfo_item;
mod scan_batches;

pub(super) use local_images::{
    LocalImageReadError, PreparedItemImageBatch, PreparedLocalImage, collect_local_image_task,
    local_nfo_defaults_missing, local_nfo_premiere_date, next_local_image_index,
    prepare_local_image, prepare_local_image_batch_item, prepare_local_images,
    prepare_scan_local_movie_image_batch_item,
};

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
}
