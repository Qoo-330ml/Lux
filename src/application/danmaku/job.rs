//! Danmaku match job lifecycle: creation, execution, cancellation, retry and
//! the bounded worker pool that turns a stored source into a sidecar track.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Serialize;
use time::OffsetDateTime;
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
    time::Instant,
};
use uuid::Uuid;

use super::{
    DanmakuService, danmaku_sidecar_path,
    matching::{danmaku_plugin_error_code, match_file_name_candidates},
    path::safe_danmaku_source_paths,
    sidecar::{atomic_write_danmaku_xml, fingerprint, read_danmaku_file},
    validate_danmaku_xml,
};
use crate::{
    application::{
        job_runner::{BoundedTaskPool, CancelToken, ProgressThrottle, run_supervised_result},
        plugin_protocol::DanmakuMatchStatus,
        plugins::{DanmakuSettings, PluginService, PluginServiceError},
    },
    domain::ids::LibraryId,
    storage::{
        NewDanmakuMatchJob, NewDanmakuSingleItemJob, NewDanmakuTrack, StorageError,
        StoredDanmakuMatchItem, StoredDanmakuMatchJob, StoredDanmakuSource,
    },
};

pub const DEFAULT_DANMAKU_CONCURRENCY: i64 = 2;
pub(super) const MAX_CONCURRENCY: i64 = 64;
const MAX_EFFECTIVE_CONCURRENCY: usize = 4;
pub(super) const MAX_GLOBAL_DANMAKU_PLUGIN_CONCURRENCY: usize = 4;
pub(super) const MAX_CONCURRENT_DANMAKU_SWEEP_JOBS: usize = 2;
const SWEEP_SLOT_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);
const NO_MATCH_COOLDOWN_SECONDS: i64 = 7 * 24 * 60 * 60;
const UPSTREAM_BACKOFF_FAILURE_THRESHOLD: u32 = 3;
const UPSTREAM_BACKOFF_BASE: Duration = Duration::from_secs(2);
const UPSTREAM_BACKOFF_MAX: Duration = Duration::from_secs(30);
const WORK_PAGE_SIZE: i64 = 100;
const DANMAKU_CANCEL_CHECK_INTERVAL: usize = 8;

pub(super) struct DanmakuUpstreamBackoff {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    base_delay: Duration,
    max_delay: Duration,
}

impl DanmakuUpstreamBackoff {
    pub(super) fn new() -> Self {
        Self::with_delays(UPSTREAM_BACKOFF_BASE, UPSTREAM_BACKOFF_MAX)
    }

    fn with_delays(base_delay: Duration, max_delay: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            cooldown_until: None,
            base_delay,
            max_delay,
        }
    }

    fn pending_wait(&mut self, now: Instant) -> Option<Duration> {
        let until = self.cooldown_until?;
        if now >= until {
            self.cooldown_until = None;
            return None;
        }
        Some(until.saturating_duration_since(now))
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.cooldown_until = None;
    }

    fn record_runtime_failure(&mut self, now: Instant) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures < UPSTREAM_BACKOFF_FAILURE_THRESHOLD {
            return None;
        }
        let shift = (self.consecutive_failures - UPSTREAM_BACKOFF_FAILURE_THRESHOLD).min(4);
        let multiplier = 1_u32.checked_shl(shift).unwrap_or(16);
        let delay = self
            .base_delay
            .saturating_mul(multiplier)
            .min(self.max_delay);
        let until = now + delay;
        if self.cooldown_until.is_none_or(|existing| until > existing) {
            self.cooldown_until = Some(until);
        }
        Some(delay)
    }
}

impl DanmakuService {
    pub async fn create_job(
        &self,
        library_id: LibraryId,
        concurrency: i64,
        overwrite: bool,
    ) -> Result<DanmakuMatchJob, DanmakuServiceError> {
        if !(0..=MAX_CONCURRENCY).contains(&concurrency) {
            return Err(DanmakuServiceError::InvalidConcurrency);
        }
        let Some(plugins) = &self.plugins else {
            return Err(DanmakuServiceError::ProviderNotConfigured);
        };
        let settings = plugins
            .danmaku_settings()
            .await
            .map_err(|_| DanmakuServiceError::ProviderNotConfigured)?;
        let mut available = None;
        self.create_job_with_settings(
            library_id,
            concurrency,
            overwrite,
            &settings,
            plugins,
            &mut available,
        )
        .await
    }

    async fn create_job_with_settings(
        &self,
        library_id: LibraryId,
        concurrency: i64,
        overwrite: bool,
        settings: &DanmakuSettings,
        plugins: &PluginService,
        available: &mut Option<bool>,
    ) -> Result<DanmakuMatchJob, DanmakuServiceError> {
        let library_id = library_id.to_string();
        self.database
            .find_library(&library_id)
            .await?
            .ok_or(DanmakuServiceError::LibraryNotFound)?;
        if self
            .database
            .has_active_danmaku_match_jobs(&library_id)
            .await?
        {
            return Err(DanmakuServiceError::AlreadyActive);
        }
        if !settings.library_ids.iter().any(|id| id == &library_id) {
            return Err(DanmakuServiceError::LibraryNotSelected);
        }
        let is_available = match *available {
            Some(value) => value,
            None => {
                let value = plugins
                    .has_available_danmaku()
                    .await
                    .map_err(|_| DanmakuServiceError::ProviderNotConfigured)?;
                *available = Some(value);
                value
            }
        };
        if !is_available {
            return Err(DanmakuServiceError::ProviderNotConfigured);
        }
        let id = Uuid::now_v7().to_string();
        self.database
            .create_danmaku_match_job(NewDanmakuMatchJob {
                id: &id,
                library_id: &library_id,
                overwrite,
                concurrency,
            })
            .await?;
        self.get(&id).await
    }

    pub async fn create_configured_jobs(
        &self,
    ) -> Result<Vec<DanmakuMatchJob>, DanmakuServiceError> {
        let Some(plugins) = &self.plugins else {
            return Err(DanmakuServiceError::ProviderNotConfigured);
        };
        let settings = plugins
            .danmaku_settings()
            .await
            .map_err(|_| DanmakuServiceError::ProviderNotConfigured)?;
        let concurrency = settings.concurrency;
        let overwrite = settings.overwrite;
        let mut jobs = Vec::with_capacity(settings.library_ids.len());
        let mut available = None;
        for library_id in &settings.library_ids {
            let library_id = library_id
                .parse::<LibraryId>()
                .map_err(|_| DanmakuServiceError::LibraryNotFound)?;
            match self
                .create_job_with_settings(
                    library_id,
                    concurrency,
                    overwrite,
                    &settings,
                    plugins,
                    &mut available,
                )
                .await
            {
                Ok(job) => jobs.push(job),
                Err(DanmakuServiceError::AlreadyActive) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(jobs)
    }

    pub async fn run(&self, job_id: &str) -> Result<(), DanmakuServiceError> {
        let job = self
            .database
            .find_danmaku_match_job(job_id)
            .await?
            .ok_or(DanmakuServiceError::JobNotFound)?;
        if job.status == "PENDING" && !self.database.claim_danmaku_match_job(job_id).await? {
            return Ok(());
        }
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING") {
            return Ok(());
        }
        let cancel_guard = self.cancellations.register(job.id.clone());
        let cancel_token = cancel_guard.token();
        let worker = self.clone();
        let panic_database = self.database.clone();
        let panic_job_id = job.id.clone();
        let supervised_job_id = job.id.clone();
        let result = run_supervised_result(
            "danmaku_match",
            &supervised_job_id,
            async move { worker.run_claimed(job, cancel_token).await },
            move |_reason| async move {
                let _ = panic_database
                    .finish_danmaku_match_job(&panic_job_id, "FAILED", Some("WORKER_PANICKED"))
                    .await;
            },
        )
        .await;
        drop(cancel_guard);
        match result {
            Ok(outcome) => outcome,
            Err(_) => Err(DanmakuServiceError::WorkerFailed),
        }
    }

    pub async fn active_job_ids(&self) -> Result<Vec<String>, DanmakuServiceError> {
        Ok(self.database.list_active_danmaku_match_job_ids().await?)
    }

    pub async fn get(&self, job_id: &str) -> Result<DanmakuMatchJob, DanmakuServiceError> {
        self.database
            .find_danmaku_match_job(job_id)
            .await?
            .map(danmaku_match_job)
            .ok_or(DanmakuServiceError::JobNotFound)
    }

    pub async fn list(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<DanmakuMatchJob>, DanmakuServiceError> {
        Ok(self
            .database
            .list_danmaku_match_jobs(status, offset, limit)
            .await?
            .into_iter()
            .map(danmaku_match_job)
            .collect())
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), DanmakuServiceError> {
        if self
            .database
            .find_danmaku_match_job(job_id)
            .await?
            .is_none()
        {
            return Err(DanmakuServiceError::JobNotFound);
        }
        self.database
            .request_danmaku_match_job_cancel(job_id)
            .await?;
        self.cancellations.cancel(job_id);
        Ok(())
    }

    pub async fn retry(&self, job_id: &str) -> Result<DanmakuMatchJob, DanmakuServiceError> {
        let job = self
            .database
            .find_danmaku_match_job(job_id)
            .await?
            .ok_or(DanmakuServiceError::JobNotFound)?;
        if !matches!(job.status.as_str(), "FAILED" | "CANCELLED") {
            return Err(DanmakuServiceError::NotRetryable);
        }
        let library_id = job
            .library_id
            .parse::<LibraryId>()
            .map_err(|_| DanmakuServiceError::LibraryNotFound)?;
        let items = self.database.list_danmaku_match_items(job_id).await?;
        // A manual match is retried as that same single episode; it must never turn into a library
        // sweep. If its item is gone (for example the media file was removed and rescanned) there is
        // nothing to retry.
        if job.kind == "MANUAL" {
            return match items.as_slice() {
                [item] => self.retry_single_item(&job, item, true).await,
                _ => Err(DanmakuServiceError::NotRetryable),
            };
        }
        // A sweep that only had one target is retried as one target too, but it keeps matching:
        // identifiers a sweep wrote on its item are results, not an administrator's choice.
        if job.total_count == 1
            && let [item] = items.as_slice()
        {
            return self.retry_single_item(&job, item, false).await;
        }
        self.create_job(library_id, job.concurrency, job.overwrite)
            .await
    }

    /// Queues a new one-target job for the single item of a failed/cancelled job.
    ///
    /// A manual match copies the administrator's episode and provider from the old item, so it
    /// keeps fetching the same episode; a sweep retry copies nothing and runs `danmaku.match`
    /// again. Nothing in `danmaku_tracks` is rewritten here.
    async fn retry_single_item(
        &self,
        job: &StoredDanmakuMatchJob,
        item: &StoredDanmakuMatchItem,
        manual: bool,
    ) -> Result<DanmakuMatchJob, DanmakuServiceError> {
        if item.relative_path.is_none() {
            return Err(DanmakuServiceError::SourceNotFound);
        }
        if manual && item.provider_episode_id.is_none() {
            return Err(DanmakuServiceError::NotRetryable);
        }
        if self
            .database
            .has_active_danmaku_match_jobs(&job.library_id)
            .await?
        {
            return Err(DanmakuServiceError::AlreadyActive);
        }
        let job_id = Uuid::now_v7().to_string();
        let item_row_id = format!("{job_id}:{}", item.media_source_id);
        self.database
            .create_danmaku_single_item_job(
                NewDanmakuMatchJob {
                    id: &job_id,
                    library_id: &job.library_id,
                    overwrite: job.overwrite,
                    concurrency: job.concurrency,
                },
                NewDanmakuSingleItemJob {
                    id: &item_row_id,
                    media_source_id: &item.media_source_id,
                    manual,
                    provider_anime_id: manual
                        .then_some(item.provider_anime_id.as_deref())
                        .flatten(),
                    provider_episode_id: manual
                        .then_some(item.provider_episode_id.as_deref())
                        .flatten(),
                    provider: manual.then_some(item.provider.as_deref()).flatten(),
                },
            )
            .await?;
        self.get(&job_id).await
    }

    async fn run_claimed(
        &self,
        job: StoredDanmakuMatchJob,
        cancel_token: CancelToken,
    ) -> Result<(), DanmakuServiceError> {
        let Some(plugins) = self.plugins.clone() else {
            self.database
                .finish_danmaku_match_job(&job.id, "FAILED", Some("PLUGIN_NOT_CONFIGURED"))
                .await?;
            return Ok(());
        };
        let settings = match plugins.danmaku_settings().await {
            Ok(settings) => settings,
            Err(_) => {
                self.database
                    .finish_danmaku_match_job(&job.id, "FAILED", Some("PLUGIN_NOT_CONFIGURED"))
                    .await?;
                return Ok(());
            }
        };
        // A library sweep may only run for a library the administrator selected in the plugin
        // configuration. A manual match names one item explicitly and is exempt (ADR-052 P5,
        // `docs/LUX-DEVELOPMENT.md` §3.7); only the job kind decides, never the item contents.
        let manual_job = job.kind == "MANUAL";
        if !manual_job && !settings.library_ids.contains(&job.library_id) {
            self.database
                .finish_danmaku_match_job(&job.id, "FAILED", Some("LIBRARY_NOT_SELECTED"))
                .await?;
            return Ok(());
        }
        // Bound concurrent library-wide sweeps so scheduled multi-library runs do not thrash one
        // upstream danmaku API or SQLite simultaneously. Manual single-item matches bypass this
        // gate so administrator-triggered fetches stay immediate.
        let _sweep_permit = if manual_job {
            None
        } else {
            match self.acquire_sweep_permit(&job.id, &cancel_token).await? {
                Some(permit) => Some(permit),
                None => {
                    self.database
                        .cancel_pending_danmaku_match_items(&job.id)
                        .await?;
                    self.database
                        .finish_danmaku_match_job(&job.id, "CANCELLED", None)
                        .await?;
                    return Ok(());
                }
            }
        };
        self.database
            .reset_running_danmaku_match_items(&job.id)
            .await?;
        let concurrency = self
            .resources
            .background_concurrency(effective_danmaku_concurrency(job.concurrency))
            .await;
        let mut workers: BoundedTaskPool<Result<Option<WorkerResult>, StorageError>> =
            BoundedTaskPool::new(concurrency);
        let mut cancelled = false;
        let mut cancel_check = ProgressThrottle::count_only_due(DANMAKU_CANCEL_CHECK_INTERVAL);
        let mut progress = DanmakuProgressBatch::default();

        loop {
            let items = self
                .database
                .list_pending_danmaku_match_items(&job.id, WORK_PAGE_SIZE)
                .await?;
            if items.is_empty() {
                break;
            }
            let recent_no_match = if !manual_job && !job.overwrite && job.total_count > 1 {
                let source_ids = items
                    .iter()
                    .map(|item| item.media_source_id.clone())
                    .collect::<Vec<_>>();
                let cutoff = OffsetDateTime::now_utc()
                    .unix_timestamp()
                    .saturating_sub(NO_MATCH_COOLDOWN_SECONDS);
                self.database
                    .list_recently_no_match_danmaku_sources(&job.id, &source_ids, cutoff)
                    .await?
            } else {
                HashSet::new()
            };
            for item in items {
                if cancel_token.is_cancelled() {
                    cancelled = true;
                    break;
                }
                if cancel_check.should_flush() {
                    if self
                        .database
                        .danmaku_match_job_cancel_requested(&job.id)
                        .await?
                    {
                        cancelled = true;
                        break;
                    }
                    cancel_check.mark_flushed();
                }
                while let Some(result) = workers.wait_for_slot().await {
                    self.finish_worker(&job.id, result, &mut progress).await?;
                }
                let in_no_match_cooldown = recent_no_match.contains(&item.media_source_id);
                let source = match (item.root_path, item.relative_path) {
                    (Some(root_path), Some(relative_path)) => Some(StoredDanmakuSource {
                        source_id: item.media_source_id,
                        root_path,
                        relative_path,
                        item_type: item.item_type.clone(),
                        season_number: item.season_number,
                        episode_number: item.episode_number,
                        title: item.title.clone(),
                        original_title: item.original_title.clone(),
                        series_title: item.series_title.clone(),
                        series_original_title: item.series_original_title.clone(),
                    }),
                    _ => None,
                };
                // Only a MANUAL job fetches the administrator's episode; every other job asks the
                // plugin to match a title, whatever identifiers its items carry.
                let manual = manual_job.then(|| ManualItemTarget {
                    provider: item.provider.clone(),
                    provider_anime_id: item.provider_anime_id.clone(),
                    episode_id: item.provider_episode_id.clone(),
                });
                let database = self.database.clone();
                let plugins = plugins.clone();
                let settings = settings.clone();
                let plugin_concurrency = self.plugin_concurrency.clone();
                let upstream_backoff = self.upstream_backoff.clone();
                let overwrite = job.overwrite;
                workers.spawn(async move {
                    if !database.claim_danmaku_match_item(&item.id).await? {
                        return Ok::<_, StorageError>(None);
                    }
                    let Some(source) = source else {
                        return Ok(Some(WorkerResult::failed(
                            item.id,
                            "SOURCE_NOT_FOUND",
                            "media source is no longer available",
                        )));
                    };
                    let result = match manual {
                        Some(manual) => {
                            process_manual_danmaku_source(
                                source, plugins, manual, overwrite, item.id,
                            )
                            .await
                        }
                        None => {
                            process_danmaku_source_with_plugin(
                                source,
                                plugins,
                                settings,
                                overwrite,
                                item.id,
                                in_no_match_cooldown,
                                plugin_concurrency,
                                upstream_backoff,
                            )
                            .await
                        }
                    };
                    Ok(Some(result))
                });
                cancel_check.record();
            }
            while let Some(result) = workers.join_next().await {
                self.finish_worker(&job.id, result, &mut progress).await?;
            }
            self.flush_danmaku_progress(&job.id, &mut progress).await?;
            if cancelled {
                break;
            }
        }
        self.flush_danmaku_progress(&job.id, &mut progress).await?;
        if cancelled
            || cancel_token.is_cancelled()
            || self
                .database
                .danmaku_match_job_cancel_requested(&job.id)
                .await?
        {
            self.database
                .cancel_pending_danmaku_match_items(&job.id)
                .await?;
            self.database
                .finish_danmaku_match_job(&job.id, "CANCELLED", None)
                .await?;
        } else {
            let completed = self
                .database
                .find_danmaku_match_job(&job.id)
                .await?
                .ok_or(DanmakuServiceError::JobNotFound)?;
            let status = if completed.failed_count > 0 {
                "FAILED"
            } else {
                "COMPLETED"
            };
            let error = (status == "FAILED").then_some("ONE_OR_MORE_ITEMS_FAILED");
            self.database
                .finish_danmaku_match_job(&job.id, status, error)
                .await?;
        }
        Ok(())
    }

    async fn finish_worker(
        &self,
        job_id: &str,
        result: Result<Result<Option<WorkerResult>, StorageError>, tokio::task::JoinError>,
        progress: &mut DanmakuProgressBatch,
    ) -> Result<(), DanmakuServiceError> {
        let result = match result {
            Ok(Ok(Some(result))) => result,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(error)) => return Err(DanmakuServiceError::Storage(error)),
            Err(_) => {
                return Err(DanmakuServiceError::WorkerFailed);
            }
        };
        if let Some(track) = result.track.as_ref() {
            self.database
                .upsert_danmaku_track(NewDanmakuTrack {
                    id: &track.id,
                    media_source_id: &track.media_source_id,
                    relative_path: &track.relative_path,
                    provider: track.provider.as_deref(),
                    provider_anime_id: track.provider_anime_id.as_deref(),
                    provider_episode_id: track.provider_episode_id.as_deref(),
                    fingerprint: Some(&track.fingerprint),
                    status: "READY",
                    error_code: None,
                })
                .await
                .map_err(DanmakuServiceError::Storage)?;
        }
        self.database
            .finish_danmaku_match_item(
                &result.item_id,
                result.status,
                result.provider_anime_id.as_deref(),
                result.provider_episode_id.as_deref(),
                result.error_code,
                result.error_message,
            )
            .await?;
        progress.record(
            result.success,
            result.skipped,
            !result.success && !result.skipped,
        );
        if progress.should_flush() {
            self.flush_danmaku_progress(job_id, progress).await?;
        }
        Ok(())
    }

    async fn acquire_sweep_permit(
        &self,
        job_id: &str,
        cancel_token: &CancelToken,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, DanmakuServiceError> {
        loop {
            if cancel_token.is_cancelled()
                || self
                    .database
                    .danmaku_match_job_cancel_requested(job_id)
                    .await?
            {
                return Ok(None);
            }
            match tokio::time::timeout(
                SWEEP_SLOT_CANCEL_POLL_INTERVAL,
                self.sweep_job_concurrency.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => return Ok(Some(permit)),
                Ok(Err(_)) => return Err(DanmakuServiceError::WorkerFailed),
                Err(_) => continue,
            }
        }
    }

    async fn flush_danmaku_progress(
        &self,
        job_id: &str,
        progress: &mut DanmakuProgressBatch,
    ) -> Result<(), DanmakuServiceError> {
        if !progress.has_pending() {
            return Ok(());
        }
        let (success, skipped, failed) = progress.take_counts();
        self.database
            .increment_danmaku_match_progress_batch(job_id, success, skipped, failed)
            .await?;
        Ok(())
    }
}

const DANMAKU_PROGRESS_FLUSH_BATCH: usize = 16;

struct DanmakuProgressBatch {
    success: i64,
    skipped: i64,
    failed: i64,
    throttle: ProgressThrottle,
}

impl Default for DanmakuProgressBatch {
    fn default() -> Self {
        Self {
            success: 0,
            skipped: 0,
            failed: 0,
            throttle: ProgressThrottle::count_only(DANMAKU_PROGRESS_FLUSH_BATCH),
        }
    }
}

impl DanmakuProgressBatch {
    fn record(&mut self, success: bool, skipped: bool, failed: bool) {
        self.success = self.success.saturating_add(i64::from(success));
        self.skipped = self.skipped.saturating_add(i64::from(skipped));
        self.failed = self.failed.saturating_add(i64::from(failed));
        self.throttle.record();
    }

    fn has_pending(&self) -> bool {
        self.throttle.has_pending()
    }

    fn should_flush(&self) -> bool {
        self.throttle.should_flush()
    }

    fn take_counts(&mut self) -> (i64, i64, i64) {
        let counts = (self.success, self.skipped, self.failed);
        self.success = 0;
        self.skipped = 0;
        self.failed = 0;
        self.throttle.mark_flushed();
        counts
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DanmakuMatchJob {
    pub id: String,
    pub library_id: String,
    pub status: String,
    pub overwrite: bool,
    pub concurrency: i64,
    pub total_count: i64,
    pub processed_count: i64,
    pub success_count: i64,
    pub skipped_count: i64,
    pub failed_count: i64,
    pub cancel_requested: bool,
    pub error: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

fn danmaku_match_job(job: StoredDanmakuMatchJob) -> DanmakuMatchJob {
    DanmakuMatchJob {
        id: job.id,
        library_id: job.library_id,
        status: job.status,
        overwrite: job.overwrite,
        concurrency: job.concurrency,
        total_count: job.total_count,
        processed_count: job.processed_count,
        success_count: job.success_count,
        skipped_count: job.skipped_count,
        failed_count: job.failed_count,
        cancel_requested: job.cancel_requested,
        error: job.error,
        created_at: job.created_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
    }
}

#[derive(Debug)]
pub enum DanmakuServiceError {
    InvalidConcurrency,
    LibraryNotFound,
    LibraryNotSelected,
    SourceNotFound,
    ProviderNotConfigured,
    AlreadyActive,
    JobNotFound,
    NotRetryable,
    WorkerFailed,
    /// The administrator's search query or page bound is outside the documented limits.
    InvalidManualSearch,
    /// The item exists but is not a movie/episode backed by a matchable media source.
    UnsupportedItemType,
    /// No enabled, configured danmaku plugin can serve a manual match.
    ManualMatchUnavailable,
    /// The enabled danmaku plugin only declares `danmaku.match` (ADR-052 P4/P5).
    ManualMatchUnsupported,
    /// The selected provider/anime/episode identifiers are missing or malformed.
    InvalidManualTarget,
    /// No `danmaku_tracks` row is registered for the requested media source.
    SidecarNotFound,
    /// A track without a provider was written next to the media file by the user.
    UserSidecarConfirmationRequired,
    /// The sidecar path leaves the media root or is not a regular file.
    InvalidSidecarPath,
    /// Removing the sidecar file failed for an IO reason.
    SidecarDeleteFailed,
    /// A plugin call for a manual match failed; the handler maps it without echoing its text.
    Plugin(PluginServiceError),
    Storage(StorageError),
}

impl_display_error! {
    DanmakuServiceError {
        Self::InvalidConcurrency => "invalid danmaku match concurrency";
        Self::LibraryNotFound => "danmaku library was not found";
        Self::LibraryNotSelected => "danmaku library is not selected in plugin configuration";
        Self::SourceNotFound => "danmaku media source was not found";
        Self::ProviderNotConfigured => "danmaku provider is not configured";
        Self::AlreadyActive => "a danmaku match job is already active";
        Self::JobNotFound => "danmaku match job was not found";
        Self::NotRetryable => "danmaku match job cannot be retried";
        Self::WorkerFailed => "danmaku match worker failed";
        Self::InvalidManualSearch => "danmaku search request is invalid";
        Self::UnsupportedItemType => "item is not a matchable local danmaku video";
        Self::ManualMatchUnavailable => "danmaku manual match is not available";
        Self::ManualMatchUnsupported => "danmaku plugin does not support manual matching";
        Self::InvalidManualTarget => "danmaku manual match target is invalid";
        Self::SidecarNotFound => "danmaku sidecar is not registered";
        Self::UserSidecarConfirmationRequired => "user-provided danmaku sidecar needs explicit confirmation";
        Self::InvalidSidecarPath => "danmaku sidecar path is invalid";
        Self::SidecarDeleteFailed => "danmaku sidecar could not be removed";
        Self::Plugin(error) => delegate(error);
        Self::Storage(error) => delegate(error);
    }
    from {
        StorageError => Storage,
    }
}

fn effective_danmaku_concurrency(configured: i64) -> usize {
    if configured == 0 {
        return MAX_EFFECTIVE_CONCURRENCY;
    }
    usize::try_from(configured)
        .unwrap_or(1)
        .clamp(1, MAX_EFFECTIVE_CONCURRENCY)
}

#[cfg(test)]
fn danmaku_cancel_check_count(item_count: usize) -> usize {
    let mut throttle = ProgressThrottle::count_only_due(DANMAKU_CANCEL_CHECK_INTERVAL);
    let mut checks = 0;
    for _ in 0..item_count {
        if throttle.should_flush() {
            checks += 1;
            throttle.mark_flushed();
        }
        throttle.record();
    }
    checks
}

struct TrackWrite {
    id: String,
    media_source_id: String,
    relative_path: String,
    provider: Option<String>,
    provider_anime_id: Option<String>,
    provider_episode_id: Option<String>,
    fingerprint: Vec<u8>,
}

struct WorkerResult {
    item_id: String,
    status: &'static str,
    success: bool,
    skipped: bool,
    provider_anime_id: Option<String>,
    provider_episode_id: Option<String>,
    error_code: Option<&'static str>,
    error_message: Option<&'static str>,
    track: Option<TrackWrite>,
}

impl WorkerResult {
    fn failed(item_id: String, code: &'static str, message: &'static str) -> Self {
        Self {
            item_id,
            status: "FAILED",
            success: false,
            skipped: false,
            provider_anime_id: None,
            provider_episode_id: None,
            error_code: Some(code),
            error_message: Some(message),
            track: None,
        }
    }
}

/// Paths and sidecar name a worker needs before it can decide what to do with one source.
struct PreparedSource {
    media_path: PathBuf,
    target_path: PathBuf,
    relative_sidecar_path: String,
}

/// Provider identity a worker records on the track row it writes.
///
/// The automatic path fills it from the `danmaku.match` answer; a manual match already knows the
/// administrator's choice, so it fills the same fields from the job item and the track row.
struct TrackIdentity<'a> {
    provider: Option<&'a str>,
    provider_anime_id: Option<&'a str>,
    provider_episode_id: Option<&'a str>,
}

/// The episode an administrator selected for one media source (ADR-052 P5).
struct ManualItemTarget {
    provider: Option<String>,
    provider_anime_id: Option<String>,
    /// `None` only if the row is corrupt; the worker then fails the item instead of guessing.
    episode_id: Option<String>,
}

async fn prepare_worker_source(
    source: &StoredDanmakuSource,
    item_id: &str,
) -> Result<PreparedSource, Box<WorkerResult>> {
    let invalid_path = || {
        Box::new(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SOURCE_PATH",
            "media source path is invalid",
        ))
    };
    let (media_path, target_path) =
        safe_danmaku_source_paths(&source.root_path, &source.relative_path)
            .await
            .map_err(|_| invalid_path())?;
    let relative_sidecar_path = danmaku_sidecar_path(Path::new(&source.relative_path))
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|_| invalid_path())?;
    Ok(PreparedSource {
        media_path,
        target_path,
        relative_sidecar_path,
    })
}

/// Applies the "an existing sidecar wins unless the caller asked to overwrite" rule.
///
/// `None` means the worker may fetch and write; `Some(result)` is the final answer for the item, so
/// both the automatic and the manual path share the skip and invalid-sidecar behaviour.
async fn existing_sidecar_result(
    prepared: &PreparedSource,
    source: &StoredDanmakuSource,
    identity: &TrackIdentity<'_>,
    overwrite: bool,
    item_id: &str,
) -> Option<WorkerResult> {
    let metadata = fs::symlink_metadata(&prepared.target_path).await.ok()?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Some(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SIDECAR",
            "danmaku sidecar is not a regular file",
        ));
    }
    match read_danmaku_file(&prepared.target_path).await {
        Ok(bytes) if !overwrite && validate_danmaku_xml(&bytes).is_ok() => Some(WorkerResult {
            item_id: item_id.to_owned(),
            status: "SKIPPED",
            success: false,
            skipped: true,
            provider_anime_id: identity.provider_anime_id.map(str::to_owned),
            provider_episode_id: identity.provider_episode_id.map(str::to_owned),
            error_code: None,
            error_message: None,
            track: Some(TrackWrite {
                id: Uuid::now_v7().to_string(),
                media_source_id: source.source_id.clone(),
                relative_path: prepared.relative_sidecar_path.clone(),
                // A skipped item did not write the file, so the registration must not claim it for
                // Lux: no provider, so a user's own sidecar still needs `confirmUserSidecar` to be
                // deleted (ADR-052 P5).
                provider: None,
                provider_anime_id: None,
                provider_episode_id: None,
                fingerprint: fingerprint(&bytes),
            }),
        }),
        Ok(_) if !overwrite => Some(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SIDECAR",
            "existing danmaku sidecar is invalid",
        )),
        Ok(_) | Err(_) => None,
    }
}

async fn write_worker_sidecar(
    source: &StoredDanmakuSource,
    prepared: &PreparedSource,
    identity: &TrackIdentity<'_>,
    xml: &[u8],
    overwrite: bool,
    item_id: String,
) -> WorkerResult {
    if atomic_write_danmaku_xml(&prepared.target_path, xml, overwrite)
        .await
        .is_err()
    {
        return WorkerResult::failed(
            item_id,
            "WRITE_FAILED",
            "danmaku sidecar could not be written",
        );
    }
    WorkerResult {
        item_id,
        status: "WRITTEN",
        success: true,
        skipped: false,
        provider_anime_id: identity.provider_anime_id.map(str::to_owned),
        provider_episode_id: identity.provider_episode_id.map(str::to_owned),
        error_code: None,
        error_message: None,
        track: Some(TrackWrite {
            id: Uuid::now_v7().to_string(),
            media_source_id: source.source_id.clone(),
            relative_path: prepared.relative_sidecar_path.clone(),
            provider: identity.provider.map(str::to_owned),
            provider_anime_id: identity.provider_anime_id.map(str::to_owned),
            provider_episode_id: identity.provider_episode_id.map(str::to_owned),
            fingerprint: fingerprint(xml),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_danmaku_source_with_plugin(
    source: StoredDanmakuSource,
    plugins: PluginService,
    settings: DanmakuSettings,
    overwrite: bool,
    item_id: String,
    in_no_match_cooldown: bool,
    plugin_concurrency: Arc<Semaphore>,
    upstream_backoff: Arc<Mutex<DanmakuUpstreamBackoff>>,
) -> WorkerResult {
    let identity = TrackIdentity {
        provider: None,
        provider_anime_id: None,
        provider_episode_id: None,
    };
    let prepared = match prepare_worker_source(&source, &item_id).await {
        Ok(prepared) => prepared,
        Err(result) => return *result,
    };
    if let Some(result) =
        existing_sidecar_result(&prepared, &source, &identity, overwrite, &item_id).await
    {
        return result;
    }
    if in_no_match_cooldown {
        return WorkerResult {
            item_id,
            status: "SKIPPED",
            success: false,
            skipped: true,
            provider_anime_id: None,
            provider_episode_id: None,
            error_code: Some("NO_MATCH_COOLDOWN"),
            error_message: Some("recently returned no match; skipped during cooldown"),
            track: None,
        };
    }
    let Some(file_name) = prepared
        .media_path
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return WorkerResult::failed(item_id, "INVALID_SOURCE_PATH", "media filename is invalid");
    };
    let candidates = match_file_name_candidates(file_name, &source, &settings);
    let Some((primary, alternate)) = candidates.split_first() else {
        return WorkerResult::failed(item_id, "NO_MATCH", "no danmaku match title candidate");
    };
    let _permit = loop {
        if let Some(delay) = upstream_backoff.lock().await.pending_wait(Instant::now()) {
            tokio::time::sleep(delay).await;
            continue;
        }
        let Ok(permit) = plugin_concurrency.clone().acquire_owned().await else {
            return WorkerResult::failed(
                item_id,
                "PLUGIN_RUNTIME_ERROR",
                "danmaku plugin request failed",
            );
        };
        if let Some(delay) = upstream_backoff.lock().await.pending_wait(Instant::now()) {
            drop(permit);
            tokio::time::sleep(delay).await;
            continue;
        }
        break permit;
    };
    let matched = match plugins
        .match_danmaku_with_candidates(primary, alternate)
        .await
    {
        Ok(value) => {
            upstream_backoff.lock().await.record_success();
            value
        }
        Err(error) => {
            let code = danmaku_plugin_error_code(&error);
            if code == "PLUGIN_RUNTIME_ERROR" {
                upstream_backoff
                    .lock()
                    .await
                    .record_runtime_failure(Instant::now());
            }
            return WorkerResult::failed(item_id, code, "danmaku plugin request failed");
        }
    };
    drop(_permit);
    if matched.status == DanmakuMatchStatus::NoMatch {
        return WorkerResult::failed(item_id, "NO_MATCH", "danmaku plugin returned no match");
    }
    let Some(episode_id) = matched.episode_id.as_deref() else {
        return WorkerResult::failed(
            item_id,
            "PLUGIN_INVALID_RESPONSE",
            "danmaku plugin response has no episode",
        );
    };
    let Some(xml_base64) = matched.xml_base64.as_deref() else {
        return WorkerResult::failed(
            item_id,
            "PLUGIN_INVALID_RESPONSE",
            "danmaku plugin response has no XML",
        );
    };
    let xml = match BASE64.decode(xml_base64) {
        Ok(bytes) => bytes,
        Err(_) => {
            return WorkerResult::failed(
                item_id,
                "PLUGIN_INVALID_RESPONSE",
                "danmaku plugin XML is not valid base64",
            );
        }
    };
    if validate_danmaku_xml(&xml).is_err() {
        return WorkerResult::failed(
            item_id,
            "PLUGIN_INVALID_RESPONSE",
            "danmaku plugin XML is invalid",
        );
    }
    let identity = TrackIdentity {
        provider: matched.provider.as_deref(),
        provider_anime_id: matched.anime_id.as_deref(),
        provider_episode_id: Some(episode_id),
    };
    write_worker_sidecar(&source, &prepared, &identity, &xml, overwrite, item_id).await
}

/// Runs one administrator-selected episode: no `danmaku.match`, only `danmaku.fetch`.
///
/// The chosen provider, anime and episode are stored on the job item, so a queued job keeps its
/// target across restarts and never depends on a `danmaku_tracks` row. The XML still goes through the same host decode,
/// `validate_danmaku_xml` and atomic write as the automatic path.
async fn process_manual_danmaku_source(
    source: StoredDanmakuSource,
    plugins: PluginService,
    manual: ManualItemTarget,
    overwrite: bool,
    item_id: String,
) -> WorkerResult {
    let Some(episode_id) = manual.episode_id.as_deref() else {
        return WorkerResult::failed(
            item_id,
            "INVALID_MANUAL_TARGET",
            "manual match job item has no episode",
        );
    };
    let identity = TrackIdentity {
        provider: manual.provider.as_deref(),
        provider_anime_id: manual.provider_anime_id.as_deref(),
        provider_episode_id: Some(episode_id),
    };
    let prepared = match prepare_worker_source(&source, &item_id).await {
        Ok(prepared) => prepared,
        Err(result) => return *result,
    };
    if let Some(result) =
        existing_sidecar_result(&prepared, &source, &identity, overwrite, &item_id).await
    {
        return result;
    }
    let fetched = match plugins.fetch_danmaku(identity.provider, episode_id).await {
        Ok(value) => value,
        Err(error) => {
            return WorkerResult::failed(
                item_id,
                danmaku_plugin_error_code(&error),
                "danmaku plugin request failed",
            );
        }
    };
    let xml = match fetched.decode_xml() {
        Ok(bytes) => bytes,
        Err(_) => {
            return WorkerResult::failed(
                item_id,
                "PLUGIN_INVALID_RESPONSE",
                "danmaku plugin XML is invalid",
            );
        }
    };
    write_worker_sidecar(&source, &prepared, &identity, &xml, overwrite, item_id).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::{
        DanmakuUpstreamBackoff, danmaku_cancel_check_count, effective_danmaku_concurrency,
    };
    use crate::application::{libraries::LibraryService, plugins::DANMAKU_PLUGIN_ID};
    use crate::{config::Config, library::LibraryKind, storage::Database};

    #[test]
    fn worker_concurrency_has_a_memory_safe_ceiling() {
        assert_eq!(effective_danmaku_concurrency(0), 4);
        assert_eq!(effective_danmaku_concurrency(1), 1);
        assert_eq!(effective_danmaku_concurrency(2), 2);
        assert_eq!(effective_danmaku_concurrency(64), 4);
    }

    #[test]
    fn cancellation_checks_start_immediately_and_repeat_every_eight_items() {
        assert_eq!(danmaku_cancel_check_count(0), 0);
        assert_eq!(danmaku_cancel_check_count(1), 1);
        assert_eq!(danmaku_cancel_check_count(8), 1);
        assert_eq!(danmaku_cancel_check_count(9), 2);
        assert_eq!(danmaku_cancel_check_count(100), 13);
    }

    #[test]
    fn upstream_backoff_triggers_after_consecutive_failures_and_resets_on_success() {
        let mut backoff =
            DanmakuUpstreamBackoff::with_delays(Duration::from_secs(2), Duration::from_secs(10));
        let now = Instant::now();
        assert_eq!(backoff.record_runtime_failure(now), None);
        assert_eq!(backoff.record_runtime_failure(now), None);
        assert_eq!(backoff.pending_wait(now), None);

        assert_eq!(
            backoff.record_runtime_failure(now),
            Some(Duration::from_secs(2))
        );
        assert_eq!(backoff.pending_wait(now), Some(Duration::from_secs(2)));
        assert_eq!(
            backoff.record_runtime_failure(now),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            backoff.record_runtime_failure(now),
            Some(Duration::from_secs(8))
        );
        assert_eq!(
            backoff.record_runtime_failure(now),
            Some(Duration::from_secs(10))
        );

        backoff.record_success();
        assert_eq!(backoff.pending_wait(now), None);
        assert_eq!(backoff.record_runtime_failure(now), None);
    }

    #[tokio::test]
    async fn configured_jobs_reuse_plugin_settings_across_libraries()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = DANMAKU_PLUGIN_ID;
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&serde_json::json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test danmaku",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "danmaku",
                "category": "MEDIA",
                "capabilities": ["danmaku.match"],
                "configFields": [
                    {"key": "providerBaseUrl", "label": "Provider", "type": "text", "required": true},
                    {"key": "libraryIds", "label": "Libraries", "type": "select", "multiple": true, "optionsSource": "media-libraries"},
                    {"key": "matchOriginalFilename", "label": "Original", "type": "toggle", "defaultValue": true},
                    {"key": "matchSimplifiedTraditionalTitles", "label": "CJK", "type": "toggle", "defaultValue": true},
                    {"key": "matchEnglishTitle", "label": "English", "type": "toggle", "defaultValue": false},
                    {"key": "concurrency", "label": "Concurrency", "type": "number", "defaultValue": 2, "minimum": 0, "maximum": 64},
                    {"key": "overwrite", "label": "Overwrite", "type": "toggle", "defaultValue": false},
                    {"key": "schedule", "label": "Schedule", "type": "text", "required": true, "defaultValue": "0 6 * * *"}
                ],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let first = libraries
            .create_library("Danmaku one", LibraryKind::Series, false)
            .await?;
        let second = libraries
            .create_library("Danmaku two", LibraryKind::Series, false)
            .await?;
        tokio::fs::create_dir_all(config_dir.join("plugin-config")).await?;
        tokio::fs::write(
            config_dir.join(format!("plugin-config/{PLUGIN_ID}.json")),
            serde_json::to_vec(&serde_json::json!({
                "providerBaseUrl": "https://danmu.example",
                "libraryIds": [first.id.to_string(), second.id.to_string()],
                "matchOriginalFilename": true,
                "matchSimplifiedTraditionalTitles": true,
                "matchEnglishTitle": false,
                "concurrency": 2,
                "overwrite": false,
                "schedule": "0 6 * * *"
            }))?,
        )
        .await?;
        let plugins = crate::application::plugins::PluginService::new_without_login_background_worker_for_test(database.clone(), config_dir);
        plugins.install(PLUGIN_ID).await?;

        let service = super::DanmakuService::new(database.clone()).with_plugins(plugins);
        database.reset_query_count();
        let jobs = service.create_configured_jobs().await?;
        assert_eq!(jobs.len(), 2);
        // 3 queries for `danmaku_settings` (capability lookup + `list_libraries`), 0 for
        // `has_available_danmaku` (served from the cached plugin availability state), and 7 per
        // library.
        assert_eq!(database.query_count(), 17);
        Ok(())
    }
}
