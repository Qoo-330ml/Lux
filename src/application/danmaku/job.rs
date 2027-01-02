//! Danmaku match job lifecycle: creation, execution, cancellation, retry and
//! the bounded worker pool that turns a stored source into a sidecar track.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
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
    DanmakuService, MAX_DANMAKU_XML_BYTES, danmaku_sidecar_path,
    matching::{danmaku_plugin_error_code, match_file_name_candidates},
    path::safe_danmaku_source_paths,
    sidecar::{
        DanmakuValidationCache, DanmakuValidationKey, SidecarFileInspection,
        atomic_write_validated_danmaku_xml, fingerprint, inspect_and_fingerprint_sidecar_file,
        record_written_sidecar_valid,
    },
    validate_danmaku_xml,
};
use crate::{
    application::{
        job_runner::{BoundedTaskPool, CancelToken, ProgressThrottle, run_supervised_result},
        metadata_paths::{
            ensure_safe_metadata_write_target, is_metadata_managed_path,
            metadata_managed_danmaku_path,
        },
        metadata_writeback::{
            MetadataWriteTarget, resolve_metadata_write_target_with_library_json,
        },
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
const WORK_BATCH_SIZE: i64 = 16;
const DANMAKU_COMMIT_BATCH_SIZE: usize = 16;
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
        let library_strategy = self
            .database
            .find_library(&job.library_id)
            .await?
            .and_then(|library| library.media_strategy_json);
        let write_target = resolve_metadata_write_target_with_library_json(
            &self.database,
            library_strategy.as_deref(),
        )
        .await?;
        let metadata_dir = self.metadata_dir.clone();
        let concurrency = self
            .resources
            .background_concurrency(effective_danmaku_concurrency(job.concurrency))
            .await;
        let mut workers: BoundedTaskPool<WorkerResult> = BoundedTaskPool::new(concurrency);
        let mut cancelled = false;
        let mut cancel_check = ProgressThrottle::count_only_due(DANMAKU_CANCEL_CHECK_INTERVAL);
        let mut commit_batch = DanmakuCommitBatch::default();

        loop {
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
            let mut ready_tracks = HashMap::new();
            let items = self
                .database
                .claim_danmaku_match_items_batch(
                    &job.id,
                    WORK_BATCH_SIZE,
                    (!job.overwrite).then_some(&mut ready_tracks),
                )
                .await?;
            if items.is_empty() {
                break;
            }
            let recent_no_match = if !manual_job && !job.overwrite && job.total_count > 1 {
                let source_ids = items
                    .iter()
                    .filter(|item| !ready_tracks.contains_key(&item.media_source_id))
                    .map(|item| item.media_source_id.clone())
                    .collect::<Vec<_>>();
                if source_ids.is_empty() {
                    HashSet::new()
                } else {
                    let cutoff = OffsetDateTime::now_utc()
                        .unix_timestamp()
                        .saturating_sub(NO_MATCH_COOLDOWN_SECONDS);
                    self.database
                        .list_recently_no_match_danmaku_sources(&job.id, &source_ids, cutoff)
                        .await?
                }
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
                    self.collect_worker_result(&job.id, result, &mut commit_batch)
                        .await?;
                }
                let in_no_match_cooldown = recent_no_match.contains(&item.media_source_id);
                let existing_track = ready_tracks.remove(&item.media_source_id).map(
                    |(relative_path, fingerprint, checked_at)| ExistingReadyTrack {
                        relative_path,
                        fingerprint,
                        checked_at,
                    },
                );
                let source = match (item.item_id, item.root_path, item.relative_path) {
                    (Some(item_id), Some(root_path), Some(relative_path)) => {
                        Some(StoredDanmakuSource {
                            source_id: item.media_source_id,
                            item_id,
                            root_path,
                            relative_path,
                            track_relative_path: existing_track
                                .as_ref()
                                .map(|track| track.relative_path.clone()),
                            item_type: item.item_type.clone(),
                            season_number: item.season_number,
                            episode_number: item.episode_number,
                            title: item.title.clone(),
                            original_title: item.original_title.clone(),
                            series_title: item.series_title.clone(),
                            series_original_title: item.series_original_title.clone(),
                        })
                    }
                    _ => None,
                };
                // Only a MANUAL job fetches the administrator's episode; every other job asks the
                // plugin to match a title, whatever identifiers its items carry.
                let manual = manual_job.then(|| ManualItemTarget {
                    provider: item.provider.clone(),
                    provider_anime_id: item.provider_anime_id.clone(),
                    episode_id: item.provider_episode_id.clone(),
                });
                let plugins = plugins.clone();
                let settings = settings.clone();
                let validation_cache = self.validation_cache.clone();
                let plugin_concurrency = self.plugin_concurrency.clone();
                let upstream_backoff = self.upstream_backoff.clone();
                let metadata_dir = metadata_dir.clone();
                let overwrite = job.overwrite;
                workers.spawn(async move {
                    let Some(source) = source else {
                        return WorkerResult::failed(
                            item.id,
                            "SOURCE_NOT_FOUND",
                            "media source is no longer available",
                        );
                    };
                    match manual {
                        Some(manual) => {
                            process_manual_danmaku_source(
                                source,
                                plugins,
                                manual,
                                existing_track,
                                validation_cache,
                                overwrite,
                                item.id,
                                write_target,
                                metadata_dir,
                            )
                            .await
                        }
                        None => {
                            process_danmaku_source_with_plugin(
                                source,
                                plugins,
                                settings,
                                existing_track,
                                validation_cache,
                                overwrite,
                                item.id,
                                in_no_match_cooldown,
                                plugin_concurrency,
                                upstream_backoff,
                                write_target,
                                metadata_dir,
                            )
                            .await
                        }
                    }
                });
                cancel_check.record();
            }
            while let Some(result) = workers.join_next().await {
                self.collect_worker_result(&job.id, result, &mut commit_batch)
                    .await?;
            }
            self.flush_danmaku_commit_batch(&job.id, &mut commit_batch)
                .await?;
            if cancelled {
                break;
            }
        }
        self.flush_danmaku_commit_batch(&job.id, &mut commit_batch)
            .await?;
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

    async fn collect_worker_result(
        &self,
        job_id: &str,
        result: Result<WorkerResult, tokio::task::JoinError>,
        batch: &mut DanmakuCommitBatch,
    ) -> Result<(), DanmakuServiceError> {
        let result = result.map_err(|_| DanmakuServiceError::WorkerFailed)?;
        batch.push(result);
        if batch.should_flush() {
            self.flush_danmaku_commit_batch(job_id, batch).await?;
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

    async fn flush_danmaku_commit_batch(
        &self,
        job_id: &str,
        batch: &mut DanmakuCommitBatch,
    ) -> Result<(), DanmakuServiceError> {
        if batch.is_empty() {
            return Ok(());
        }
        let tracks: Vec<NewDanmakuTrack<'_>> = batch
            .results
            .iter()
            .filter_map(|result| result.track.as_ref())
            .map(|track| NewDanmakuTrack {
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
            .collect();
        let items: Vec<_> = batch
            .results
            .iter()
            .map(|result| {
                (
                    result.item_id.as_str(),
                    result.status,
                    result.provider_anime_id.as_deref(),
                    result.provider_episode_id.as_deref(),
                    result.error_code,
                    result.error_message,
                )
            })
            .collect();
        self.database
            .commit_danmaku_match_batch(
                job_id,
                &tracks,
                &items,
                (batch.success, batch.skipped, batch.failed),
            )
            .await?;
        batch.clear();
        Ok(())
    }
}

#[derive(Default)]
struct DanmakuCommitBatch {
    results: Vec<WorkerResult>,
    success: i64,
    skipped: i64,
    failed: i64,
}

impl DanmakuCommitBatch {
    fn push(&mut self, result: WorkerResult) {
        self.success = self.success.saturating_add(i64::from(result.success));
        self.skipped = self.skipped.saturating_add(i64::from(result.skipped));
        let failed = !result.success && !result.skipped;
        self.failed = self.failed.saturating_add(i64::from(failed));
        self.results.push(result);
    }

    fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    fn should_flush(&self) -> bool {
        self.results.len() >= DANMAKU_COMMIT_BATCH_SIZE
    }

    fn clear(&mut self) {
        self.results.clear();
        self.success = 0;
        self.skipped = 0;
        self.failed = 0;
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
    metadata_root: Option<PathBuf>,
    mirror_target_path: Option<PathBuf>,
    fallback_existing_sidecar: Option<(PathBuf, String)>,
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
    write_target: MetadataWriteTarget,
    metadata_dir: Option<&Path>,
) -> Result<PreparedSource, Box<WorkerResult>> {
    let invalid_path = || {
        Box::new(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SOURCE_PATH",
            "media source path is invalid",
        ))
    };
    let (media_path, media_sidecar_path) =
        safe_danmaku_source_paths(&source.root_path, &source.relative_path)
            .await
            .map_err(|_| invalid_path())?;
    let media_sidecar_rel = danmaku_sidecar_path(Path::new(&source.relative_path))
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|_| invalid_path())?;
    match write_target {
        MetadataWriteTarget::MetadataOnly => {
            let Some(metadata_root) = metadata_dir else {
                return Err(Box::new(WorkerResult::failed(
                    item_id.to_owned(),
                    "METADATA_DIR_UNAVAILABLE",
                    "metadata directory is not configured",
                )));
            };
            let (target_path, relative_sidecar_path) =
                metadata_managed_danmaku_path(metadata_root, &source.item_id, &source.source_id)
                    .map_err(|_| invalid_path())?;
            Ok(PreparedSource {
                media_path,
                target_path,
                relative_sidecar_path,
                metadata_root: Some(metadata_root.to_path_buf()),
                mirror_target_path: None,
                fallback_existing_sidecar: Some((media_sidecar_path, media_sidecar_rel)),
            })
        }
        MetadataWriteTarget::MediaDirAndMetadata => {
            let mirror_target_path = metadata_dir.and_then(|root| {
                metadata_managed_danmaku_path(root, &source.item_id, &source.source_id)
                    .ok()
                    .map(|(abs, _)| abs)
            });
            Ok(PreparedSource {
                media_path,
                target_path: media_sidecar_path,
                relative_sidecar_path: media_sidecar_rel,
                metadata_root: metadata_dir.map(Path::to_path_buf),
                mirror_target_path,
                fallback_existing_sidecar: None,
            })
        }
        MetadataWriteTarget::MediaDir => Ok(PreparedSource {
            media_path,
            target_path: media_sidecar_path,
            relative_sidecar_path: media_sidecar_rel,
            metadata_root: None,
            mirror_target_path: None,
            fallback_existing_sidecar: None,
        }),
    }
}

/// Already-registered `READY` track state loaded alongside a claimed batch item.
struct ExistingReadyTrack {
    relative_path: String,
    fingerprint: Vec<u8>,
    checked_at: i64,
}

fn file_mtime_secs(metadata: &std::fs::Metadata) -> Option<i64> {
    let duration = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_secs()).ok()
}

fn skipped_worker_result(
    item_id: &str,
    identity: &TrackIdentity<'_>,
    track: Option<TrackWrite>,
) -> WorkerResult {
    WorkerResult {
        item_id: item_id.to_owned(),
        status: "SKIPPED",
        success: false,
        skipped: true,
        provider_anime_id: identity.provider_anime_id.map(str::to_owned),
        provider_episode_id: identity.provider_episode_id.map(str::to_owned),
        error_code: None,
        error_message: None,
        track,
    }
}

/// Applies the "an existing sidecar wins unless the caller asked to overwrite" rule.
///
/// `None` means the worker may fetch and write; `Some(result)` is the final answer for the item, so
/// both the automatic and the manual path share the skip and invalid-sidecar behaviour.
async fn existing_sidecar_result(
    prepared: &PreparedSource,
    source: &StoredDanmakuSource,
    identity: &TrackIdentity<'_>,
    existing_track: Option<&ExistingReadyTrack>,
    validation_cache: &DanmakuValidationCache,
    overwrite: bool,
    item_id: &str,
) -> Option<WorkerResult> {
    if let Some(result) = check_existing_sidecar_at(
        &prepared.target_path,
        &prepared.relative_sidecar_path,
        source,
        identity,
        existing_track,
        validation_cache,
        overwrite,
        item_id,
    )
    .await
    {
        return Some(result);
    }
    if !overwrite
        && let Some((fallback_path, fallback_rel)) = prepared.fallback_existing_sidecar.as_ref()
    {
        return check_existing_sidecar_at(
            fallback_path,
            fallback_rel,
            source,
            identity,
            existing_track,
            validation_cache,
            false,
            item_id,
        )
        .await;
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn check_existing_sidecar_at(
    target_path: &Path,
    relative_sidecar_path: &str,
    source: &StoredDanmakuSource,
    identity: &TrackIdentity<'_>,
    existing_track: Option<&ExistingReadyTrack>,
    validation_cache: &DanmakuValidationCache,
    overwrite: bool,
    item_id: &str,
) -> Option<WorkerResult> {
    let metadata = fs::symlink_metadata(target_path).await.ok()?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Some(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SIDECAR",
            "danmaku sidecar is not a regular file",
        ));
    }
    if overwrite {
        return None;
    }
    let key = DanmakuValidationKey::from_metadata(target_path.to_path_buf(), &metadata);
    let track_matches_path =
        existing_track.is_some_and(|track| track.relative_path == relative_sidecar_path);
    if let Some(valid) = validation_cache.get(&key) {
        if !valid {
            return Some(WorkerResult::failed(
                item_id.to_owned(),
                "INVALID_SIDECAR",
                "existing danmaku sidecar is invalid",
            ));
        }
        if track_matches_path {
            return Some(skipped_worker_result(item_id, identity, None));
        }
    }
    if track_matches_path
        && metadata.len() > 0
        && metadata.len() <= MAX_DANMAKU_XML_BYTES as u64
        && existing_track.is_some_and(|track| {
            file_mtime_secs(&metadata).is_some_and(|mtime| mtime < track.checked_at)
        })
    {
        return Some(skipped_worker_result(item_id, identity, None));
    }
    match inspect_and_fingerprint_sidecar_file(target_path.to_path_buf(), key, validation_cache)
        .await
    {
        SidecarFileInspection::Valid {
            fingerprint: digest,
        } => {
            let track = if existing_track.is_some_and(|track| {
                track.relative_path == relative_sidecar_path && track.fingerprint == digest
            }) {
                None
            } else {
                Some(TrackWrite {
                    id: Uuid::now_v7().to_string(),
                    media_source_id: source.source_id.clone(),
                    relative_path: relative_sidecar_path.to_owned(),
                    // A skipped item did not write the file, so the registration must not claim it
                    // for Lux: no provider, so a user's own sidecar still needs
                    // `confirmUserSidecar` to be deleted (ADR-052 P5).
                    provider: None,
                    provider_anime_id: None,
                    provider_episode_id: None,
                    fingerprint: digest,
                })
            };
            Some(skipped_worker_result(item_id, identity, track))
        }
        SidecarFileInspection::InvalidXml => Some(WorkerResult::failed(
            item_id.to_owned(),
            "INVALID_SIDECAR",
            "existing danmaku sidecar is invalid",
        )),
        SidecarFileInspection::TooLarge | SidecarFileInspection::Io => None,
    }
}

async fn write_worker_sidecar_validated(
    source: &StoredDanmakuSource,
    prepared: &PreparedSource,
    identity: &TrackIdentity<'_>,
    validated_xml: (&[u8], Vec<u8>),
    validation_cache: &DanmakuValidationCache,
    overwrite: bool,
    item_id: String,
) -> WorkerResult {
    let (xml, digest) = validated_xml;
    if is_metadata_managed_path(&prepared.relative_sidecar_path) {
        let Some(metadata_root) = prepared.metadata_root.as_deref() else {
            return WorkerResult::failed(
                item_id,
                "METADATA_DIR_UNAVAILABLE",
                "metadata directory is not configured",
            );
        };
        if ensure_safe_metadata_write_target(metadata_root, &prepared.target_path)
            .await
            .is_err()
        {
            return WorkerResult::failed(
                item_id,
                "WRITE_FAILED",
                "danmaku sidecar could not be written",
            );
        }
    }
    if atomic_write_validated_danmaku_xml(&prepared.target_path, xml, overwrite)
        .await
        .is_err()
    {
        return WorkerResult::failed(
            item_id,
            "WRITE_FAILED",
            "danmaku sidecar could not be written",
        );
    }
    record_written_sidecar_valid(&prepared.target_path, validation_cache).await;
    if let (Some(metadata_root), Some(mirror_path)) = (
        prepared.metadata_root.as_deref(),
        prepared.mirror_target_path.as_deref(),
    ) && ensure_safe_metadata_write_target(metadata_root, mirror_path)
        .await
        .is_ok()
    {
        let _ = atomic_write_validated_danmaku_xml(mirror_path, xml, true).await;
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
            fingerprint: digest,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_danmaku_source_with_plugin(
    source: StoredDanmakuSource,
    plugins: PluginService,
    settings: DanmakuSettings,
    existing_track: Option<ExistingReadyTrack>,
    validation_cache: Arc<DanmakuValidationCache>,
    overwrite: bool,
    item_id: String,
    in_no_match_cooldown: bool,
    plugin_concurrency: Arc<Semaphore>,
    upstream_backoff: Arc<Mutex<DanmakuUpstreamBackoff>>,
    write_target: MetadataWriteTarget,
    metadata_dir: Option<PathBuf>,
) -> WorkerResult {
    let identity = TrackIdentity {
        provider: None,
        provider_anime_id: None,
        provider_episode_id: None,
    };
    let prepared =
        match prepare_worker_source(&source, &item_id, write_target, metadata_dir.as_deref()).await
        {
            Ok(prepared) => prepared,
            Err(result) => return *result,
        };
    if let Some(result) = existing_sidecar_result(
        &prepared,
        &source,
        &identity,
        existing_track.as_ref(),
        &validation_cache,
        overwrite,
        &item_id,
    )
    .await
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
    let Some(xml_base64) = matched.xml_base64 else {
        return WorkerResult::failed(
            item_id,
            "PLUGIN_INVALID_RESPONSE",
            "danmaku plugin response has no XML",
        );
    };
    let decoded = tokio::task::spawn_blocking(move || {
        let xml = BASE64.decode(&xml_base64).map_err(|_| "base64")?;
        validate_danmaku_xml(&xml).map_err(|_| "xml")?;
        let digest = fingerprint(&xml);
        Ok::<_, &'static str>((xml, digest))
    })
    .await;
    let (xml, digest) = match decoded {
        Ok(Ok(pair)) => pair,
        Ok(Err("base64")) => {
            return WorkerResult::failed(
                item_id,
                "PLUGIN_INVALID_RESPONSE",
                "danmaku plugin XML is not valid base64",
            );
        }
        Ok(Err(_)) | Err(_) => {
            return WorkerResult::failed(
                item_id,
                "PLUGIN_INVALID_RESPONSE",
                "danmaku plugin XML is invalid",
            );
        }
    };
    let identity = TrackIdentity {
        provider: matched.provider.as_deref(),
        provider_anime_id: matched.anime_id.as_deref(),
        provider_episode_id: Some(episode_id),
    };
    write_worker_sidecar_validated(
        &source,
        &prepared,
        &identity,
        (&xml, digest),
        &validation_cache,
        overwrite,
        item_id,
    )
    .await
}

/// Runs one administrator-selected episode: no `danmaku.match`, only `danmaku.fetch`.
///
/// The chosen provider, anime and episode are stored on the job item, so a queued job keeps its
/// target across restarts and never depends on a `danmaku_tracks` row. The XML still goes through
/// one host decode, `validate_danmaku_xml`, fingerprint, and atomic write on a blocking worker.
#[allow(clippy::too_many_arguments)]
async fn process_manual_danmaku_source(
    source: StoredDanmakuSource,
    plugins: PluginService,
    manual: ManualItemTarget,
    existing_track: Option<ExistingReadyTrack>,
    validation_cache: Arc<DanmakuValidationCache>,
    overwrite: bool,
    item_id: String,
    write_target: MetadataWriteTarget,
    metadata_dir: Option<PathBuf>,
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
    let prepared =
        match prepare_worker_source(&source, &item_id, write_target, metadata_dir.as_deref()).await
        {
            Ok(prepared) => prepared,
            Err(result) => return *result,
        };
    if let Some(result) = existing_sidecar_result(
        &prepared,
        &source,
        &identity,
        existing_track.as_ref(),
        &validation_cache,
        overwrite,
        &item_id,
    )
    .await
    {
        return result;
    }
    let (xml, digest) = match plugins
        .fetch_danmaku_xml_and_fingerprint(identity.provider, episode_id)
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            return WorkerResult::failed(
                item_id,
                danmaku_plugin_error_code(&error),
                "danmaku plugin request failed",
            );
        }
    };
    write_worker_sidecar_validated(
        &source,
        &prepared,
        &identity,
        (&xml, digest),
        &validation_cache,
        overwrite,
        item_id,
    )
    .await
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

    #[tokio::test]
    async fn non_overwrite_sidecar_skip_reuses_validation_cache_and_ready_track_state()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            DanmakuValidationCache, ExistingReadyTrack, PreparedSource, TrackIdentity,
            existing_sidecar_result, fingerprint,
        };
        use crate::storage::StoredDanmakuSource;

        let dir = tempfile::tempdir()?;
        let media_path = dir.path().join("Episode.01.mkv");
        let sidecar_path = dir.path().join("Episode.01.xml");
        let valid_xml = br#"<i><d p="1.5,1,25,16777215,0,0,0,0">hello</d></i>"#;
        tokio::fs::write(&media_path, b"video").await?;
        tokio::fs::write(&sidecar_path, valid_xml).await?;

        let source = StoredDanmakuSource {
            source_id: "src-1".to_owned(),
            item_id: "item-1".to_owned(),
            root_path: dir.path().to_string_lossy().into_owned(),
            relative_path: "Episode.01.mkv".to_owned(),
            track_relative_path: None,
            item_type: Some("EPISODE".to_owned()),
            season_number: Some(1),
            episode_number: Some(1),
            title: Some("Ep 1".to_owned()),
            original_title: None,
            series_title: None,
            series_original_title: None,
        };
        let prepared = PreparedSource {
            media_path,
            target_path: sidecar_path.clone(),
            relative_sidecar_path: "Episode.01.xml".to_owned(),
            metadata_root: None,
            mirror_target_path: None,
            fallback_existing_sidecar: None,
        };
        let identity = TrackIdentity {
            provider: None,
            provider_anime_id: None,
            provider_episode_id: None,
        };
        let cache = DanmakuValidationCache::default();

        // 1. Unregistered user sidecar: validates once on blocking worker and emits a user track
        //    write (`provider: None`).
        let first =
            existing_sidecar_result(&prepared, &source, &identity, None, &cache, false, "item-1")
                .await
                .expect("existing sidecar skipped");
        assert_eq!(first.status, "SKIPPED");
        assert_eq!(cache.validation_pass_count(), 1);
        let registered = first.track.expect("unregistered sidecar registers track");
        assert_eq!(registered.provider, None);
        assert_eq!(registered.fingerprint, fingerprint(valid_xml));

        // 2. Warm cache + matching READY track: skips without re-validating or rewriting the track.
        let ready_track = ExistingReadyTrack {
            relative_path: "Episode.01.xml".to_owned(),
            fingerprint: fingerprint(valid_xml),
            checked_at: 0,
        };
        let cached_skip = existing_sidecar_result(
            &prepared,
            &source,
            &identity,
            Some(&ready_track),
            &cache,
            false,
            "item-1",
        )
        .await
        .expect("cached sidecar skipped");
        assert_eq!(cached_skip.status, "SKIPPED");
        assert!(
            cached_skip.track.is_none(),
            "unchanged READY track must not be rewritten"
        );
        assert_eq!(
            cache.validation_pass_count(),
            1,
            "warm validation cache must not re-parse unchanged sidecar"
        );

        // 3. Cold cache + READY track whose `checked_at` is strictly newer than file mtime: skips
        //    without reading or hashing the file at all.
        let cold_cache = DanmakuValidationCache::default();
        let future_track = ExistingReadyTrack {
            relative_path: "Episode.01.xml".to_owned(),
            fingerprint: fingerprint(valid_xml),
            checked_at: i64::MAX,
        };
        let cold_skip = existing_sidecar_result(
            &prepared,
            &source,
            &identity,
            Some(&future_track),
            &cold_cache,
            false,
            "item-1",
        )
        .await
        .expect("cold-cache READY sidecar skipped");
        assert_eq!(cold_skip.status, "SKIPPED");
        assert!(cold_skip.track.is_none());
        assert_eq!(cold_cache.validation_pass_count(), 0);

        // 4. Overwriting the file with invalid XML invalidates the cached key and reports
        //    `INVALID_SIDECAR`.
        tokio::fs::write(&sidecar_path, b"<html>broken</html>").await?;
        let invalid = existing_sidecar_result(
            &prepared,
            &source,
            &identity,
            Some(&ready_track),
            &cache,
            false,
            "item-1",
        )
        .await
        .expect("invalid sidecar reported");
        assert_eq!(invalid.status, "FAILED");
        assert_eq!(invalid.error_code, Some("INVALID_SIDECAR"));
        assert_eq!(cache.validation_pass_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_only_writes_plays_and_deletes_danmaku_in_custom_metadata_dir_on_readonly_media()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            DanmakuValidationCache, TrackIdentity, existing_sidecar_result, fingerprint,
            prepare_worker_source, write_worker_sidecar_validated,
        };
        use crate::{
            application::{
                danmaku::{DanmakuService, DanmakuSidecarScope},
                metadata_paths::is_metadata_managed_path,
                metadata_writeback::MetadataWriteTarget,
            },
            storage::{NewDanmakuTrack, StoredDanmakuSource},
        };
        use tokio::io::AsyncReadExt;

        #[cfg(unix)]
        struct RestoreModeOnDrop(std::path::PathBuf);
        #[cfg(unix)]
        impl Drop for RestoreModeOnDrop {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let (temp_dir, database) = crate::storage::test_database().await?;
        let media_root = temp_dir.path().join("media");
        let custom_metadata_dir = temp_dir.path().join("custom-metadata");
        tokio::fs::create_dir_all(&media_root).await?;
        tokio::fs::create_dir_all(&custom_metadata_dir).await?;
        tokio::fs::write(media_root.join("Episode.01.mkv"), b"video").await?;

        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled)
             VALUES ('danmaku-ro-lib', 'Readonly Danmaku', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await?;
        let root_str = media_root.to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('danmaku-ro-root', 'danmaku-ro-lib', ?, ?, 1, 0)",
        )
        .bind(&root_str)
        .bind(&root_str)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('danmaku-ro-entry', 'danmaku-ro-root', 'Episode.01.mkv', 'FILE', 5, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('danmaku-ro-item', 'danmaku-ro-lib', 'MOVIE', 'Episode 01', 'episode 01',
                       'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
             VALUES ('danmaku-ro-source', 'danmaku-ro-item', 'LOCAL_FILE', 'danmaku-ro-entry', 1)",
        )
        .execute(database.pool())
        .await?;

        #[cfg(unix)]
        let _restore_guard = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o555))?;
            RestoreModeOnDrop(media_root.clone())
        };

        let source = StoredDanmakuSource {
            source_id: "danmaku-ro-source".to_owned(),
            item_id: "danmaku-ro-item".to_owned(),
            root_path: root_str.clone(),
            relative_path: "Episode.01.mkv".to_owned(),
            track_relative_path: None,
            item_type: Some("MOVIE".to_owned()),
            season_number: None,
            episode_number: None,
            title: Some("Episode 01".to_owned()),
            original_title: None,
            series_title: None,
            series_original_title: None,
        };
        let prepared = prepare_worker_source(
            &source,
            "danmaku-ro-item",
            MetadataWriteTarget::MetadataOnly,
            Some(&custom_metadata_dir),
        )
        .await
        .map_err(|err| format!("prepare_worker_source failed: {:?}", err.error_code))?;
        assert!(is_metadata_managed_path(&prepared.relative_sidecar_path));
        assert!(prepared.target_path.starts_with(&custom_metadata_dir));

        let xml = br#"<i><d p="2.5,1,25,16777215,0,0,0,0">metadata-only danmaku</d></i>"#;
        let digest = fingerprint(xml);
        let identity = TrackIdentity {
            provider: Some("test-danmaku"),
            provider_anime_id: Some("anime-1"),
            provider_episode_id: Some("ep-1"),
        };
        let cache = DanmakuValidationCache::default();
        let written = write_worker_sidecar_validated(
            &source,
            &prepared,
            &identity,
            (xml, digest.clone()),
            &cache,
            false,
            "danmaku-ro-item".to_owned(),
        )
        .await;
        assert_eq!(written.status, "WRITTEN");
        let track = written.track.expect("written track");
        assert!(is_metadata_managed_path(&track.relative_path));
        assert!(tokio::fs::try_exists(&prepared.target_path).await?);
        assert!(!tokio::fs::try_exists(media_root.join("Episode.01.xml")).await?);

        database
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
            .await?;

        let service =
            DanmakuService::new(database.clone()).with_metadata_dir(custom_metadata_dir.clone());
        for scope in [
            DanmakuSidecarScope::RegisteredTrack,
            DanmakuSidecarScope::AnySource,
        ] {
            assert!(
                service
                    .has_for_playback("danmaku-ro-item", None, scope)
                    .await?
            );
            let mut stream = service
                .open_for_playback("danmaku-ro-item", None, scope)
                .await?
                .expect("metadata-managed danmaku stream should open");
            let mut streamed = Vec::new();
            stream.file.read_to_end(&mut streamed).await?;
            assert_eq!(streamed, xml);
        }

        let deleted_source = service
            .delete_for_source("danmaku-ro-item", None, false)
            .await?;
        assert_eq!(deleted_source, "danmaku-ro-source");
        assert!(!tokio::fs::try_exists(&prepared.target_path).await?);
        assert!(
            !service
                .has_for_playback(
                    "danmaku-ro-item",
                    None,
                    DanmakuSidecarScope::RegisteredTrack
                )
                .await?
        );
        assert!(
            !service
                .has_for_playback("danmaku-ro-item", None, DanmakuSidecarScope::AnySource)
                .await?
        );

        // Existing read-only media-dir sidecar still wins when overwrite=false (local-first).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o755))?;
        }
        let local_xml = br#"<i><d p="1.0,1,25,16777215,0,0,0,0">local readonly</d></i>"#;
        tokio::fs::write(media_root.join("Episode.01.xml"), local_xml).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o555))?;
        }
        let skipped = existing_sidecar_result(
            &prepared,
            &source,
            &identity,
            None,
            &cache,
            false,
            "danmaku-ro-item",
        )
        .await
        .expect("readonly media-dir sidecar should trigger skip");
        assert_eq!(skipped.status, "SKIPPED");
        assert_eq!(
            skipped.track.as_ref().map(|t| t.relative_path.as_str()),
            Some("Episode.01.xml")
        );
        Ok(())
    }
}
