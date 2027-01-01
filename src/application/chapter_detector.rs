use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
};
use uuid::Uuid;

use crate::{
    application::{
        background_work::{
            BackgroundWorkStage, process_background_child_cleanup_pending,
            run_process_background_supervised,
        },
        job_runner::{CancelRegistry, CancelToken, run_bounded_stream, run_supervised_result},
        plugin_protocol::{
            CHAPTER_FINGERPRINT_POINT_DURATION_TICKS, CHAPTER_FINGERPRINT_SAMPLE_RATE,
            ChapterDetectRpcMarker, ChapterDetectRpcRequest, ChapterFingerprintRpcEpisode,
            ChapterLookupRpcEpisode, ChapterLookupRpcRequest,
        },
        plugin_runtime::PluginRuntimeError,
        plugins::{PluginService, PluginServiceError},
    },
    domain::ids::LibraryId,
    storage::{
        ChapterDetectionOutcomeUpdate, ChapterDetectionSourceStateUpdate, Database,
        NewChapterDetectionJob, NewChapterDetectionJobItem, NewMediaChapterMarker,
        StoredChapterDetectionItem, StoredChapterDetectionJob, StoredChapterDetectionSource,
    },
};

pub const DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID: &str = "org.lux.intro-outro-detector";
const SOURCE_PAGE_SIZE: i64 = 500;
const MAX_EPISODES_PER_RPC: usize = 64;
const MAX_REMOTE_EPISODES_PER_RPC: usize = 6;
const MAX_CONCURRENCY: i64 = 16;
const MIN_WINDOW_SECONDS: i64 = 15;
const MAX_INTRO_WINDOW_SECONDS: i64 = 300;
const MAX_CREDITS_WINDOW_SECONDS: i64 = 600;
const MIN_MATCH_DURATION_TICKS: i64 = 10_000_000;
const MAX_FINGERPRINT_BYTES: usize = 384 * 1024;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(90);
const JOB_ERROR: &str = "one or more chapter detection sources failed";
const NO_FINGERPRINT: &[u8] = &[];
const LOCAL_MIN_EPISODES_PER_SEASON: usize = 3;
const REMOTE_MIN_EPISODES_PER_SEASON: usize = 1;
const FOUND_REFRESH_INTERVAL_SECONDS: i64 = 180 * 24 * 60 * 60;
const NOT_FOUND_RETRY_INTERVAL_SECONDS: i64 = 7 * 24 * 60 * 60;
const FAILED_RETRY_INTERVAL_SECONDS: i64 = 24 * 60 * 60;
const CHAPTER_LOOKUP_RATE_LIMITED_CODE: &str = "CHAPTER_LOOKUP_RATE_LIMITED";
const MIN_REMOTE_RATE_LIMIT_SECONDS: i64 = 60;
const DEFAULT_REMOTE_RATE_LIMIT_SECONDS: i64 = 60 * 60;
const MAX_REMOTE_RATE_LIMIT_SECONDS: i64 = 7 * 24 * 60 * 60;
const RATE_LIMIT_KV_PREFIX: &str = "_host.chapter_rate_limit:";
const RATE_LIMIT_KV_KEY: &str = "until";
const RATE_LIMIT_KV_MAX_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChapterDetectionOptions {
    pub concurrency: i64,
    pub intro_window_seconds: i64,
    pub credits_window_seconds: i64,
    pub match_threshold: u32,
    pub force_refresh: bool,
}

impl Default for ChapterDetectionOptions {
    fn default() -> Self {
        Self {
            concurrency: 2,
            intro_window_seconds: 180,
            credits_window_seconds: 180,
            match_threshold: 80,
            force_refresh: false,
        }
    }
}

impl ChapterDetectionOptions {
    fn validate(self) -> Result<Self, ChapterDetectionError> {
        if !(1..=MAX_CONCURRENCY).contains(&self.concurrency)
            || !(MIN_WINDOW_SECONDS..=MAX_INTRO_WINDOW_SECONDS).contains(&self.intro_window_seconds)
            || !(MIN_WINDOW_SECONDS..=MAX_CREDITS_WINDOW_SECONDS)
                .contains(&self.credits_window_seconds)
            || !(1..=100).contains(&self.match_threshold)
        {
            return Err(ChapterDetectionError::InvalidOptions);
        }
        Ok(self)
    }

    fn threshold(self) -> f64 {
        f64::from(self.match_threshold) / 100.0
    }
}

/// Adds one already-detected episode as context for every season that has fewer than two
/// candidates of its own.
///
/// `context_by_season` holds at most two state-matching sources per season, collected while the
/// source pages were streamed. Such a season contributes at most one candidate, so at least one
/// kept source is never a candidate and can serve as the context donor.
fn append_context_candidates(
    candidates: &mut Vec<EligibleChapterDetectionSource>,
    context_by_season: &HashMap<String, Vec<StoredChapterDetectionSource>>,
    options: ChapterDetectionOptions,
) {
    let candidate_ids = candidates
        .iter()
        .map(|source| source.source_id.clone())
        .collect::<HashSet<_>>();
    let candidate_seasons = candidates.iter().filter(|source| !source.is_context).fold(
        HashMap::<String, usize>::new(),
        |mut counts, source| {
            *counts.entry(source.season_id.clone()).or_default() += 1;
            counts
        },
    );
    for (season_id, count) in candidate_seasons {
        if count >= 2 {
            continue;
        }
        let Some(context) = context_by_season.get(&season_id).and_then(|sources| {
            sources
                .iter()
                .find(|source| !candidate_ids.contains(&source.source_id))
        }) else {
            continue;
        };
        let Some(input_fingerprint) = chapter_input_fingerprint(context, false, options) else {
            continue;
        };
        candidates.push(EligibleChapterDetectionSource {
            source_id: context.source_id.clone(),
            item_id: context.item_id.clone(),
            season_id: context.season_id.clone(),
            fingerprint: context.fingerprint.clone(),
            input_fingerprint,
            is_context: true,
        });
    }
}

#[derive(Clone)]
pub struct ChapterDetectionService {
    database: Database,
    plugins: PluginService,
    ffmpeg_binary: PathBuf,
    ffmpeg_timeout: Duration,
    ffmpeg_disabled: bool,
    remote_rate_limits: Arc<tokio::sync::RwLock<HashMap<String, i64>>>,
    remote_lookup_locks: crate::application::keyed_lock::KeyedAsyncLocks<String>,
    cancellations: CancelRegistry,
}

impl ChapterDetectionService {
    pub fn new(database: Database, plugins: PluginService) -> Self {
        Self {
            database,
            plugins,
            ffmpeg_binary: crate::config::ffmpeg_executable_path(),
            ffmpeg_timeout: FFMPEG_TIMEOUT,
            // Zero-FFmpeg build: local chromaprint fingerprinting is disabled; use Hexgate MediaSegments / remote plugins instead.
            ffmpeg_disabled: true,
            remote_rate_limits: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            remote_lookup_locks: crate::application::keyed_lock::KeyedAsyncLocks::new(),
            cancellations: CancelRegistry::new(),
        }
    }

    async fn active_remote_rate_limit(&self, plugin_id: &str) -> Option<i64> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let cached = {
            let limits = self.remote_rate_limits.read().await;
            limits.get(plugin_id).copied()
        };
        if let Some(until) = cached {
            if until > now {
                return Some((until - now).max(1));
            }
            self.remote_rate_limits.write().await.remove(plugin_id);
            let _ = self
                .database
                .plugin_kv_delete(&rate_limit_kv_namespace(plugin_id), RATE_LIMIT_KV_KEY)
                .await;
            return None;
        }
        let persisted = self
            .database
            .plugin_kv_get(&rate_limit_kv_namespace(plugin_id), RATE_LIMIT_KV_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|entry| entry.value_json.trim().parse::<i64>().ok())?;
        if persisted <= now {
            let _ = self
                .database
                .plugin_kv_delete(&rate_limit_kv_namespace(plugin_id), RATE_LIMIT_KV_KEY)
                .await;
            return None;
        }
        self.remote_rate_limits
            .write()
            .await
            .insert(plugin_id.to_owned(), persisted);
        Some((persisted - now).max(1))
    }

    async fn record_remote_rate_limit(&self, plugin_id: &str, retry_after_secs: i64) -> i64 {
        let clamped =
            retry_after_secs.clamp(MIN_REMOTE_RATE_LIMIT_SECONDS, MAX_REMOTE_RATE_LIMIT_SECONDS);
        let until = OffsetDateTime::now_utc()
            .unix_timestamp()
            .saturating_add(clamped);
        let stored_until = {
            let mut limits = self.remote_rate_limits.write().await;
            let entry = limits.entry(plugin_id.to_owned()).or_insert(until);
            if until > *entry {
                *entry = until;
            }
            *entry
        };
        let _ = self
            .database
            .plugin_kv_set(
                &rate_limit_kv_namespace(plugin_id),
                RATE_LIMIT_KV_KEY,
                &stored_until.to_string(),
                RATE_LIMIT_KV_MAX_BYTES,
            )
            .await;
        clamped
    }

    async fn remote_lookup_lock(&self, plugin_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.remote_lookup_locks.lock_for(plugin_id).await
    }

    pub fn with_ffmpeg(mut self, binary: impl Into<PathBuf>, timeout: Duration) -> Self {
        self.ffmpeg_binary = binary.into();
        self.ffmpeg_timeout = timeout;
        self.ffmpeg_disabled = false;
        self
    }

    pub async fn create_library_job(
        &self,
        library_id: LibraryId,
        plugin_id: &str,
        options: ChapterDetectionOptions,
    ) -> Result<ChapterDetectionJob, ChapterDetectionError> {
        let options = options.validate()?;
        let library_id_text = library_id.to_string();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(ChapterDetectionError::LibraryNotFound)?;
        if !library.is_enabled {
            return Err(ChapterDetectionError::LibraryNotFound);
        }
        if library.kind == "MOVIE" {
            return Err(ChapterDetectionError::LibraryNotSupported);
        }
        if library.chapter_source_id.as_deref() != Some(plugin_id) {
            return Err(ChapterDetectionError::PluginUnavailable(
                plugin_id.to_owned(),
            ));
        }
        if !self
            .plugins
            .has_available_chapter_detector(plugin_id)
            .await?
        {
            return Err(ChapterDetectionError::PluginUnavailable(
                plugin_id.to_owned(),
            ));
        }
        if self
            .database
            .has_active_chapter_detection_job_for_library(&library_id_text)
            .await?
        {
            return Err(ChapterDetectionError::AlreadyActive);
        }
        let remote_lookup = self.plugins.is_chapter_lookup_plugin(plugin_id).await?;
        let supported_media_source_kinds = self
            .plugins
            .chapter_source_media_source_kinds(plugin_id)
            .await?;
        let candidates = self
            .eligible_sources(
                &library_id_text,
                plugin_id,
                remote_lookup,
                &supported_media_source_kinds,
                options,
                options.force_refresh,
            )
            .await?;
        let total_count = i64::try_from(
            candidates
                .iter()
                .filter(|source| !source.is_context)
                .count(),
        )
        .unwrap_or(i64::MAX);
        let id = Uuid::now_v7().to_string();
        let created = self
            .database
            .create_chapter_detection_job(NewChapterDetectionJob {
                id: &id,
                library_id: &library_id_text,
                plugin_id,
                concurrency: options.concurrency,
                intro_window_seconds: options.intro_window_seconds,
                credits_window_seconds: options.credits_window_seconds,
                match_threshold: options.threshold(),
                total_count,
            })
            .await?;
        if !created {
            return Err(ChapterDetectionError::AlreadyActive);
        }
        for page in candidates.chunks(SOURCE_PAGE_SIZE as usize) {
            let items = page
                .iter()
                .map(|source| NewChapterDetectionJobItem {
                    job_id: &id,
                    source_id: &source.source_id,
                    item_id: &source.item_id,
                    season_id: &source.season_id,
                    source_fingerprint: source.fingerprint.as_deref().unwrap_or(NO_FINGERPRINT),
                    input_fingerprint: &source.input_fingerprint,
                    is_context: source.is_context,
                })
                .collect::<Vec<_>>();
            if let Err(error) = self
                .database
                .insert_chapter_detection_job_items(&items)
                .await
            {
                let _ = self.database.delete_chapter_detection_job(&id).await;
                return Err(error.into());
            }
        }
        self.get(&id).await
    }

    async fn eligible_sources(
        &self,
        library_id: &str,
        plugin_id: &str,
        remote_lookup: bool,
        supported_media_source_kinds: &[String],
        options: ChapterDetectionOptions,
        force_refresh: bool,
    ) -> Result<Vec<EligibleChapterDetectionSource>, ChapterDetectionError> {
        let minimum = minimum_episode_count(remote_lookup);
        // Only the per-season source totals are needed to reject seasons that are too small, so
        // they come from one aggregate query instead of accumulating every source row in memory.
        let season_counts = self
            .database
            .chapter_detection_source_season_counts(
                library_id,
                !remote_lookup,
                supported_media_source_kinds,
            )
            .await?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let mut candidates = Vec::new();
        // A season with fewer than two candidates may borrow one already-detected episode as
        // context. Two state-matching sources per season are enough to find it: such a season
        // contributes at most one candidate, so at least one kept source stays available.
        let mut context_by_season = HashMap::<String, Vec<StoredChapterDetectionSource>>::new();
        let mut after_source_id = None;
        loop {
            let page = self
                .database
                .list_chapter_detection_sources_page(
                    library_id,
                    plugin_id,
                    after_source_id.as_deref(),
                    SOURCE_PAGE_SIZE,
                    !remote_lookup,
                    supported_media_source_kinds,
                )
                .await?;
            let Some(last_source_id) = page.last().map(|source| source.source_id.clone()) else {
                break;
            };
            for source in page {
                if !remote_lookup
                    && source.state.as_ref().is_some_and(|state| {
                        state.intro_fingerprint.is_some()
                            && state.credits_fingerprint.is_some()
                            && chapter_source_state_matches(
                                &source,
                                false,
                                options,
                                &state.input_fingerprint,
                            )
                    })
                {
                    let season_sources = context_by_season
                        .entry(source.season_id.clone())
                        .or_default();
                    if season_sources.len() < 2 {
                        season_sources.push(source.clone());
                    }
                }
                if season_counts.get(&source.season_id).copied().unwrap_or(0) < minimum as i64 {
                    continue;
                }
                let Some(input_fingerprint) =
                    chapter_input_fingerprint(&source, remote_lookup, options)
                else {
                    continue;
                };
                let state = source.state.as_ref();
                let input_changed = state.is_none_or(|value| {
                    !chapter_source_state_matches(
                        &source,
                        remote_lookup,
                        options,
                        &value.input_fingerprint,
                    )
                });
                let retry_blocked = !force_refresh
                    && !input_changed
                    && state
                        .is_some_and(|value| value.next_retry_at.is_some_and(|retry| retry > now));
                if retry_blocked
                    || (!input_changed
                        && !should_refresh_source(
                            state.map(|value| value.status.as_str()),
                            state.map(|value| value.last_checked_at),
                            now,
                            force_refresh,
                        ))
                {
                    continue;
                }
                candidates.push(EligibleChapterDetectionSource {
                    source_id: source.source_id,
                    item_id: source.item_id,
                    season_id: source.season_id,
                    fingerprint: source.fingerprint,
                    input_fingerprint,
                    is_context: false,
                });
            }
            after_source_id = Some(last_source_id);
        }

        if !remote_lookup {
            append_context_candidates(&mut candidates, &context_by_season, options);
        }
        candidates.sort_by(|left, right| {
            left.season_id
                .cmp(&right.season_id)
                .then_with(|| left.source_id.cmp(&right.source_id))
        });
        Ok(candidates)
    }

    pub async fn get(&self, job_id: &str) -> Result<ChapterDetectionJob, ChapterDetectionError> {
        self.database
            .find_chapter_detection_job(job_id)
            .await?
            .map(chapter_detection_job)
            .ok_or(ChapterDetectionError::JobNotFound)
    }

    pub async fn list(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<ChapterDetectionJob>, ChapterDetectionError> {
        Ok(self
            .database
            .list_chapter_detection_jobs(status, offset, limit)
            .await?
            .into_iter()
            .map(chapter_detection_job)
            .collect())
    }

    pub async fn active_job_ids(&self) -> Result<Vec<String>, ChapterDetectionError> {
        Ok(self
            .database
            .list_active_chapter_detection_job_ids()
            .await?)
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), ChapterDetectionError> {
        let job = self
            .database
            .find_chapter_detection_job(job_id)
            .await?
            .ok_or(ChapterDetectionError::JobNotFound)?;
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING") {
            return Err(ChapterDetectionError::NotCancellable);
        }
        self.database
            .request_chapter_detection_job_cancel(job_id)
            .await?;
        self.cancellations.cancel(job_id);
        Ok(())
    }

    pub async fn retry(&self, job_id: &str) -> Result<ChapterDetectionJob, ChapterDetectionError> {
        let job = self
            .database
            .find_chapter_detection_job(job_id)
            .await?
            .ok_or(ChapterDetectionError::JobNotFound)?;
        if !matches!(job.status.as_str(), "FAILED" | "CANCELLED") {
            return Err(ChapterDetectionError::NotRetryable);
        }
        let options = ChapterDetectionOptions {
            concurrency: job.concurrency,
            intro_window_seconds: job.intro_window_seconds,
            credits_window_seconds: job.credits_window_seconds,
            match_threshold: (job.match_threshold * 100.0).round() as u32,
            force_refresh: true,
        };
        self.create_library_job(
            job.library_id
                .parse()
                .map_err(|_| ChapterDetectionError::LibraryNotFound)?,
            &job.plugin_id,
            options,
        )
        .await
    }

    pub async fn run(&self, job_id: &str) -> Result<(), ChapterDetectionError> {
        let job = self
            .database
            .find_chapter_detection_job(job_id)
            .await?
            .ok_or(ChapterDetectionError::JobNotFound)?;
        if job.status == "PENDING" && !self.database.claim_chapter_detection_job(job_id).await? {
            return Ok(());
        }
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING") {
            return Ok(());
        }
        if job.status == "RUNNING" {
            self.database
                .requeue_running_chapter_detection_items(job_id)
                .await?;
        }
        let cancel_guard = self.cancellations.register(job.id.clone());
        let cancel_token = cancel_guard.token();
        let worker = self.clone();
        let panic_database = self.database.clone();
        let panic_job_id = job.id.clone();
        let supervised_job_id = job.id.clone();
        let result = run_supervised_result(
            "chapter_detection",
            &supervised_job_id,
            async move { worker.run_claimed(job, cancel_token).await },
            move |_reason| async move {
                let _ = panic_database
                    .finish_chapter_detection_job(
                        &panic_job_id,
                        "FAILED",
                        Some("chapter detection worker panicked"),
                    )
                    .await;
            },
        )
        .await;
        drop(cancel_guard);
        match result {
            Ok(outcome) => outcome,
            Err(_) => Err(ChapterDetectionError::WorkerFailed),
        }
    }

    async fn run_claimed(
        &self,
        job: StoredChapterDetectionJob,
        cancel_token: CancelToken,
    ) -> Result<(), ChapterDetectionError> {
        let concurrency = usize::try_from(job.concurrency)
            .unwrap_or(1)
            .clamp(1, MAX_CONCURRENCY as usize);
        let mut processed = job.processed_count.max(0).min(job.total_count.max(0));
        let mut failed = false;
        let mut cancelled = false;
        let mut rate_limit_error: Option<String> = None;
        let remote_lookup = self
            .plugins
            .is_chapter_lookup_plugin(&job.plugin_id)
            .await?;
        let supported_media_source_kinds = self
            .plugins
            .chapter_source_media_source_kinds(&job.plugin_id)
            .await?;
        let mut processed_source_ids = HashSet::new();
        let mut season_contexts = HashMap::<String, StoredChapterDetectionItem>::new();
        let canonical_roots = CanonicalRootCache::default();
        loop {
            if cancel_token.is_cancelled()
                || self
                    .database
                    .chapter_detection_job_cancel_requested(&job.id)
                    .await?
            {
                cancelled = true;
                break;
            }
            if remote_lookup
                && let Some(remaining) = self.active_remote_rate_limit(&job.plugin_id).await
            {
                rate_limit_error = Some(format_rate_limit_job_error(remaining));
                break;
            }
            let pending = self
                .database
                .list_pending_chapter_detection_items(
                    &job.id,
                    SOURCE_PAGE_SIZE,
                    &supported_media_source_kinds,
                    remote_lookup,
                )
                .await?;
            if pending.is_empty() {
                break;
            }
            let mut by_season = Vec::<(String, Vec<StoredChapterDetectionItem>)>::new();
            let mut season_indices = HashMap::<String, usize>::new();
            for item in pending {
                if let Some(&index) = season_indices.get(&item.season_id) {
                    by_season[index].1.push(item);
                } else {
                    let index = by_season.len();
                    season_indices.insert(item.season_id.clone(), index);
                    by_season.push((item.season_id.clone(), vec![item]));
                }
            }
            for (season_id, mut season_items) in by_season {
                if !remote_lookup && let Some(context) = season_contexts.get(&season_id).cloned() {
                    season_items.insert(0, context);
                }
                let next_context = (!remote_lookup)
                    .then(|| season_items.last().cloned())
                    .flatten();
                let batch_ranges = if remote_lookup {
                    chapter_remote_batch_ranges(season_items.len(), MAX_REMOTE_EPISODES_PER_RPC)
                } else {
                    chapter_batch_ranges_with_limit(season_items.len(), MAX_EPISODES_PER_RPC)
                };
                for (start, end) in batch_ranges {
                    let items = &season_items[start..end];
                    if cancel_token.is_cancelled()
                        || self
                            .database
                            .chapter_detection_job_cancel_requested(&job.id)
                            .await?
                    {
                        cancelled = true;
                        break;
                    }
                    if remote_lookup
                        && let Some(remaining) = self.active_remote_rate_limit(&job.plugin_id).await
                    {
                        rate_limit_error = Some(format_rate_limit_job_error(remaining));
                        break;
                    }
                    let (outcomes, season_failed, batch_rate_limit) = self
                        .process_season(
                            &job,
                            items.to_vec(),
                            concurrency,
                            remote_lookup,
                            &processed_source_ids,
                            &canonical_roots,
                            &cancel_token,
                        )
                        .await?;
                    if cancel_token.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    failed |= season_failed;
                    let mut updates = Vec::with_capacity(outcomes.len());
                    let mut batch_cursor = None;
                    for outcome in outcomes {
                        if !processed_source_ids.insert(outcome.source_id.clone()) {
                            continue;
                        }
                        let status = if outcome.failed {
                            "FAILED"
                        } else if outcome.skipped {
                            "SKIPPED"
                        } else {
                            "COMPLETED"
                        };
                        let source_state = chapter_detection_source_state(&outcome);
                        updates.push(ChapterDetectionOutcomeUpdate {
                            source_id: outcome.source_id,
                            status: status.to_owned(),
                            error: outcome.error,
                            source_state,
                        });
                        if !outcome.is_context {
                            processed = processed.saturating_add(1);
                            batch_cursor = updates.last().map(|update| update.source_id.clone());
                        }
                    }
                    if !updates.is_empty() {
                        self.database
                            .apply_chapter_detection_outcomes(
                                &job.id,
                                &job.plugin_id,
                                &updates,
                                batch_cursor.as_deref(),
                                processed,
                            )
                            .await?;
                    }
                    if let Some(message) = batch_rate_limit {
                        rate_limit_error = Some(message);
                        break;
                    }
                }
                if cancelled || rate_limit_error.is_some() {
                    break;
                }
                if let Some(context) = next_context {
                    season_contexts.insert(season_id, context);
                }
            }
            if cancelled || rate_limit_error.is_some() {
                break;
            }
        }
        if cancel_token.is_cancelled()
            || self
                .database
                .chapter_detection_job_cancel_requested(&job.id)
                .await?
        {
            cancelled = true;
        }
        let (status, error) = if cancelled {
            ("CANCELLED", None)
        } else if let Some(message) = rate_limit_error.as_deref() {
            ("FAILED", Some(message))
        } else if failed {
            ("FAILED", Some(JOB_ERROR))
        } else {
            ("COMPLETED", None)
        };
        self.database
            .finish_chapter_detection_job(&job.id, status, error)
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_season(
        &self,
        job: &StoredChapterDetectionJob,
        items: Vec<StoredChapterDetectionItem>,
        concurrency: usize,
        remote_lookup: bool,
        protected_source_ids: &HashSet<String>,
        canonical_roots: &CanonicalRootCache,
        cancel_token: &CancelToken,
    ) -> Result<(Vec<SourceOutcome>, bool, Option<String>), ChapterDetectionError> {
        if remote_lookup {
            return self
                .process_remote_season(job, items, protected_source_ids)
                .await;
        }
        if items.len() < 2 {
            return Ok((
                items.into_iter().map(SourceOutcome::skipped).collect(),
                false,
                None,
            ));
        }
        let job_template = job.clone();
        let mut outcomes = run_bounded_stream(items, concurrency, Some(cancel_token), |item| {
            let service = self.clone();
            let detector_job = job_template.clone();
            let roots = canonical_roots.clone();
            async move { service.fingerprint_item(item, &detector_job, &roots).await }
        })
        .await
        .map_err(|_| ChapterDetectionError::WorkerFailed)?;
        if cancel_token.is_cancelled() {
            return Ok((Vec::new(), false, None));
        }
        let successful = outcomes
            .iter()
            .filter(|outcome| outcome.fingerprint_available)
            .collect::<Vec<_>>();
        let mut season_failed = outcomes
            .iter()
            .filter(|outcome| !protected_source_ids.contains(&outcome.source_id))
            .any(|outcome| outcome.failed);
        if successful.len() < 2 {
            for outcome in &mut outcomes {
                if outcome.fingerprint_available {
                    outcome.skipped = true;
                }
            }
        } else {
            let request = ChapterDetectRpcRequest {
                episodes: successful
                    .iter()
                    .map(|outcome| outcome.rpc_episode.clone())
                    .collect(),
                intro_window_ticks: job.intro_window_seconds.saturating_mul(10_000_000),
                credits_window_ticks: job.credits_window_seconds.saturating_mul(10_000_000),
                minimum_match_duration_ticks: MIN_MATCH_DURATION_TICKS,
                match_threshold: job.match_threshold,
            };
            match self.plugins.detect_chapters(&job.plugin_id, request).await {
                Ok(result) => {
                    let mut markers_by_key = HashMap::<String, Vec<ChapterDetectRpcMarker>>::new();
                    for marker in result.markers {
                        markers_by_key
                            .entry(marker.key.clone())
                            .or_default()
                            .push(marker);
                    }
                    for outcome in &mut outcomes {
                        if !outcome.fingerprint_available
                            || outcome.is_context
                            || protected_source_ids.contains(&outcome.source_id)
                        {
                            continue;
                        }
                        let markers = markers_by_key
                            .remove(&outcome.rpc_episode.key)
                            .unwrap_or_default();
                        match self
                            .persist_markers(outcome, markers, job.match_threshold, &job.plugin_id)
                            .await
                        {
                            Ok(found) => outcome.markers_found = found,
                            Err(error) => {
                                outcome.failed = true;
                                outcome.error = Some(error.to_string());
                                season_failed = true;
                            }
                        }
                    }
                }
                Err(error) => {
                    season_failed = true;
                    let message = sanitize_error(error.to_string());
                    for outcome in &mut outcomes {
                        if outcome.fingerprint_available {
                            outcome.failed = true;
                            outcome.error = Some(message.clone());
                        }
                    }
                }
            }
        }
        Ok((outcomes, season_failed, None))
    }

    async fn process_remote_season(
        &self,
        job: &StoredChapterDetectionJob,
        items: Vec<StoredChapterDetectionItem>,
        protected_source_ids: &HashSet<String>,
    ) -> Result<(Vec<SourceOutcome>, bool, Option<String>), ChapterDetectionError> {
        let mut outcomes = Vec::with_capacity(items.len());
        let mut episodes = Vec::new();
        for item in items {
            if protected_source_ids.contains(&item.source_id) {
                outcomes.push(SourceOutcome::skipped(item));
                continue;
            }
            let key = Uuid::now_v7().to_string();
            let Some(episode) = remote_lookup_episode(&item, key.clone()) else {
                outcomes.push(SourceOutcome::skipped(item));
                continue;
            };
            episodes.push(episode);
            outcomes.push(SourceOutcome::remote(item, key));
        }
        if episodes.is_empty() {
            return Ok((outcomes, false, None));
        }
        let request = ChapterLookupRpcRequest { episodes };
        let lock = self.remote_lookup_lock(&job.plugin_id).await;
        let _guard = lock.lock().await;
        if let Some(remaining) = self.active_remote_rate_limit(&job.plugin_id).await {
            return Ok((
                Vec::new(),
                true,
                Some(format_rate_limit_job_error(remaining)),
            ));
        }
        let result = match self.plugins.lookup_chapters(&job.plugin_id, request).await {
            Ok(result) => result,
            Err(error) => {
                if let Some(retry_after_secs) = remote_rate_limit_retry_after_seconds(&error) {
                    let cooldown = self
                        .record_remote_rate_limit(&job.plugin_id, retry_after_secs)
                        .await;
                    return Ok((
                        Vec::new(),
                        true,
                        Some(format_rate_limit_job_error(cooldown)),
                    ));
                }
                let message = sanitize_error(error.to_string());
                for outcome in &mut outcomes {
                    if outcome.fingerprint_available {
                        outcome.failed = true;
                        outcome.error = Some(message.clone());
                    }
                }
                return Ok((outcomes, true, None));
            }
        };
        drop(_guard);
        let batch_rate_limit =
            if let Some(retry_after_secs) = result.rate_limited_retry_after_seconds {
                let cooldown = self
                    .record_remote_rate_limit(&job.plugin_id, retry_after_secs)
                    .await;
                Some(format_rate_limit_job_error(cooldown))
            } else {
                None
            };
        let failed_keys = result
            .failed_keys
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let unprocessed_keys = result
            .unprocessed_keys
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let mut markers_by_key = HashMap::<String, Vec<ChapterDetectRpcMarker>>::new();
        for marker in result.markers {
            markers_by_key
                .entry(marker.key.clone())
                .or_default()
                .push(marker);
        }
        let mut season_failed = false;
        for outcome in &mut outcomes {
            if !outcome.fingerprint_available {
                continue;
            }
            if unprocessed_keys.contains(outcome.rpc_episode.key.as_str()) {
                outcome.skipped = true;
                continue;
            }
            if failed_keys.contains(outcome.rpc_episode.key.as_str()) {
                outcome.failed = true;
                outcome.error = Some("remote chapter lookup failed".to_owned());
                season_failed = true;
                continue;
            }
            let markers = markers_by_key
                .remove(&outcome.rpc_episode.key)
                .unwrap_or_default();
            match self
                .persist_markers(outcome, markers, job.match_threshold, &job.plugin_id)
                .await
            {
                Ok(found) => outcome.markers_found = found,
                Err(error) => {
                    outcome.failed = true;
                    outcome.error = Some(error.to_string());
                    season_failed = true;
                }
            }
        }
        Ok((outcomes, season_failed, batch_rate_limit))
    }

    async fn fingerprint_item(
        &self,
        item: StoredChapterDetectionItem,
        job: &StoredChapterDetectionJob,
        canonical_roots: &CanonicalRootCache,
    ) -> SourceOutcome {
        if item.is_context {
            let Some(intro) = item.intro_fingerprint.clone() else {
                return SourceOutcome::failed_with_input(
                    &item.source_id,
                    &item.input_fingerprint,
                    "stored intro fingerprint is unavailable",
                );
            };
            let Some(credits) = item.credits_fingerprint.clone() else {
                return SourceOutcome::failed_with_input(
                    &item.source_id,
                    &item.input_fingerprint,
                    "stored credits fingerprint is unavailable",
                );
            };
            let Some(duration_ticks) = item.duration_ticks.filter(|duration| *duration > 0) else {
                return SourceOutcome::failed_with_input(
                    &item.source_id,
                    &item.input_fingerprint,
                    "media duration is unavailable",
                );
            };
            let intro_window_ticks = job
                .intro_window_seconds
                .saturating_mul(10_000_000)
                .min(duration_ticks);
            let credits_window_ticks = job
                .credits_window_seconds
                .saturating_mul(10_000_000)
                .min(duration_ticks);
            return SourceOutcome {
                source_id: item.source_id,
                source_fingerprint: item.source_fingerprint.unwrap_or_default(),
                input_fingerprint: item.input_fingerprint,
                rpc_episode: ChapterFingerprintRpcEpisode {
                    key: Uuid::now_v7().to_string(),
                    sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                    fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                    intro_fingerprint_base64: BASE64.encode(intro),
                    credits_fingerprint_base64: BASE64.encode(credits),
                    intro_window_start_ticks: 0,
                    credits_window_start_ticks: duration_ticks.saturating_sub(credits_window_ticks),
                    intro_window_duration_ticks: intro_window_ticks,
                    credits_window_duration_ticks: credits_window_ticks,
                },
                fingerprint_available: true,
                failed: false,
                skipped: false,
                is_context: true,
                markers_found: false,
                intro_fingerprint: None,
                credits_fingerprint: None,
                error: None,
            };
        }
        let key = Uuid::now_v7().to_string();
        let path = match safe_local_media_path_with_cache(
            &item.root_path,
            &item.relative_path,
            canonical_roots,
        )
        .await
        {
            Ok(path) => path,
            Err(error) => {
                return SourceOutcome::failed_for_item(item, &error.to_string());
            }
        };
        let Some(duration_ticks) = item.duration_ticks.filter(|duration| *duration > 0) else {
            return SourceOutcome::failed_for_item(item, "media duration is unavailable");
        };
        let intro_window_ticks = job
            .intro_window_seconds
            .saturating_mul(10_000_000)
            .min(duration_ticks);
        let credits_window_ticks = job
            .credits_window_seconds
            .saturating_mul(10_000_000)
            .min(duration_ticks);
        let credits_start_ticks = duration_ticks.saturating_sub(credits_window_ticks);
        // Extract intro and credits fingerprints serially per episode to avoid two concurrent
        // ffmpeg seeks against the same media file and keep process fanout bounded.
        let intro = match self
            .run_ffmpeg_fingerprint(&path, 0, intro_window_ticks)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => return SourceOutcome::failed_for_item(item, &error.to_string()),
        };
        let credits = match self
            .run_ffmpeg_fingerprint(&path, credits_start_ticks, credits_window_ticks)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => return SourceOutcome::failed_for_item(item, &error.to_string()),
        };
        SourceOutcome {
            source_id: item.source_id,
            source_fingerprint: item.source_fingerprint.unwrap_or_default(),
            input_fingerprint: item.input_fingerprint,
            rpc_episode: ChapterFingerprintRpcEpisode {
                key,
                sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                intro_fingerprint_base64: BASE64.encode(&intro),
                credits_fingerprint_base64: BASE64.encode(&credits),
                intro_window_start_ticks: 0,
                credits_window_start_ticks: credits_start_ticks,
                intro_window_duration_ticks: intro_window_ticks,
                credits_window_duration_ticks: credits_window_ticks,
            },
            fingerprint_available: true,
            failed: false,
            skipped: false,
            is_context: false,
            markers_found: false,
            intro_fingerprint: Some(intro),
            credits_fingerprint: Some(credits),
            error: None,
        }
    }

    async fn run_ffmpeg_fingerprint(
        &self,
        path: &Path,
        start_ticks: i64,
        duration_ticks: i64,
    ) -> Result<Vec<u8>, FingerprintError> {
        if self.ffmpeg_disabled {
            return Err(FingerprintError::ProcessIo(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ffmpeg fingerprinting is disabled in zero-ffmpeg build",
            )));
        }
        let binary = self.ffmpeg_binary.clone();
        let args = build_ffmpeg_fingerprint_args(path, start_ticks, duration_ticks);
        let child_timeout = self.ffmpeg_timeout;
        run_process_background_supervised(
            BackgroundWorkStage::Probe,
            move |mut cancellation| async move {
                let mut child = Command::new(binary)
                    .args(args)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(FingerprintError::ProcessIo)?;
                let outcome = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => None,
                    result = timeout(child_timeout, collect_fingerprint_output(&mut child)) => {
                        Some(result)
                    }
                };
                let (read_result, status) = match outcome {
                    None => {
                        terminate_chapter_child(&mut child).await;
                        return Err(FingerprintError::ProcessIo(std::io::Error::other(
                            "chapter detection ffmpeg cancelled",
                        )));
                    }
                    Some(Ok(Ok(pair))) => pair,
                    Some(Ok(Err(error))) => {
                        terminate_chapter_child(&mut child).await;
                        return Err(error);
                    }
                    Some(Err(_)) => {
                        terminate_chapter_child(&mut child).await;
                        return Err(FingerprintError::Timeout);
                    }
                };
                if !status.success() {
                    return Err(FingerprintError::Exit(status.code()));
                }
                if read_result.is_empty() {
                    return Err(FingerprintError::EmptyOutput);
                }
                canonicalize_raw_fingerprint(&read_result)
            },
        )
        .await
        .map_err(|error| FingerprintError::ProcessIo(std::io::Error::other(error.to_string())))?
    }

    async fn persist_markers(
        &self,
        outcome: &SourceOutcome,
        markers: Vec<ChapterDetectRpcMarker>,
        threshold: f64,
        provider_id: &str,
    ) -> Result<bool, ChapterDetectionError> {
        if markers.is_empty() {
            return Ok(false);
        }
        let has_low_confidence = markers.iter().any(|marker| marker.confidence < threshold);
        if has_low_confidence {
            return Ok(false);
        }
        let mut seen = HashSet::new();
        let mut normalized = Vec::new();
        for marker in markers {
            let marker_name = marker.marker_type.name();
            if !seen.insert(marker_name) {
                return Err(ChapterDetectionError::InvalidPluginResult);
            }
            normalized.push(NewMediaChapterMarker {
                start_position_ticks: marker.start_position_ticks,
                name: marker
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                marker_type: marker_name.to_owned(),
                chapter_index: marker.marker_type.index(),
                confidence: marker.confidence,
            });
        }
        normalized.sort_by_key(|marker| marker.chapter_index);
        let intro_start = normalized
            .iter()
            .find(|marker| marker.marker_type == "INTRO_START")
            .map(|marker| marker.start_position_ticks);
        let intro_end = normalized
            .iter()
            .find(|marker| marker.marker_type == "INTRO_END")
            .map(|marker| marker.start_position_ticks);
        let credits_start = normalized
            .iter()
            .find(|marker| marker.marker_type == "CREDITS_START")
            .map(|marker| marker.start_position_ticks);
        if intro_start
            .zip(intro_end)
            .is_some_and(|(start, end)| start >= end)
            || intro_end
                .zip(credits_start)
                .is_some_and(|(end, credits)| end > credits)
        {
            return Err(ChapterDetectionError::InvalidPluginResult);
        }
        let replaced = self
            .database
            .replace_detected_media_chapters(
                &outcome.source_id,
                provider_id,
                &outcome.source_fingerprint,
                &normalized,
            )
            .await
            .map_err(ChapterDetectionError::from)?;
        if !replaced {
            return Err(ChapterDetectionError::SourceChanged);
        }
        Ok(true)
    }
}

#[derive(Debug)]
struct SourceOutcome {
    source_id: String,
    source_fingerprint: Vec<u8>,
    input_fingerprint: Vec<u8>,
    rpc_episode: ChapterFingerprintRpcEpisode,
    fingerprint_available: bool,
    failed: bool,
    skipped: bool,
    is_context: bool,
    markers_found: bool,
    intro_fingerprint: Option<Vec<u8>>,
    credits_fingerprint: Option<Vec<u8>>,
    error: Option<String>,
}

fn chapter_detection_source_state(
    outcome: &SourceOutcome,
) -> Option<ChapterDetectionSourceStateUpdate> {
    if outcome.is_context || outcome.skipped || outcome.input_fingerprint.is_empty() {
        return None;
    }
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let (status, last_success_at, next_retry_at, error) = if outcome.failed {
        (
            "FAILED",
            None,
            Some(now.saturating_add(FAILED_RETRY_INTERVAL_SECONDS)),
            outcome.error.clone(),
        )
    } else if outcome.markers_found {
        (
            "FOUND",
            Some(now),
            Some(now.saturating_add(FOUND_REFRESH_INTERVAL_SECONDS)),
            None,
        )
    } else {
        (
            "NOT_FOUND",
            None,
            Some(now.saturating_add(NOT_FOUND_RETRY_INTERVAL_SECONDS)),
            None,
        )
    };
    Some(ChapterDetectionSourceStateUpdate {
        input_fingerprint: outcome.input_fingerprint.clone(),
        status: status.to_owned(),
        last_checked_at: now,
        last_success_at,
        next_retry_at,
        error,
        intro_fingerprint: outcome.intro_fingerprint.clone(),
        credits_fingerprint: outcome.credits_fingerprint.clone(),
    })
}

struct EligibleChapterDetectionSource {
    source_id: String,
    item_id: String,
    season_id: String,
    fingerprint: Option<Vec<u8>>,
    input_fingerprint: Vec<u8>,
    is_context: bool,
}

impl SourceOutcome {
    fn remote(item: StoredChapterDetectionItem, key: String) -> Self {
        Self {
            source_id: item.source_id,
            source_fingerprint: item.source_fingerprint.unwrap_or_default(),
            input_fingerprint: item.input_fingerprint,
            rpc_episode: ChapterFingerprintRpcEpisode {
                key,
                sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                intro_fingerprint_base64: String::new(),
                credits_fingerprint_base64: String::new(),
                intro_window_start_ticks: 0,
                credits_window_start_ticks: 0,
                intro_window_duration_ticks: 0,
                credits_window_duration_ticks: 0,
            },
            fingerprint_available: true,
            failed: false,
            skipped: false,
            is_context: item.is_context,
            markers_found: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            error: None,
        }
    }

    fn failed_with_input(source_id: &str, input_fingerprint: &[u8], error: &str) -> Self {
        Self {
            source_id: source_id.to_owned(),
            source_fingerprint: Vec::new(),
            input_fingerprint: input_fingerprint.to_vec(),
            rpc_episode: ChapterFingerprintRpcEpisode {
                key: String::new(),
                sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                intro_fingerprint_base64: String::new(),
                credits_fingerprint_base64: String::new(),
                intro_window_start_ticks: 0,
                credits_window_start_ticks: 0,
                intro_window_duration_ticks: 0,
                credits_window_duration_ticks: 0,
            },
            fingerprint_available: false,
            failed: true,
            skipped: false,
            is_context: false,
            markers_found: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            error: Some(error.to_owned()),
        }
    }

    fn failed_for_item(item: StoredChapterDetectionItem, error: &str) -> Self {
        Self {
            source_id: item.source_id,
            source_fingerprint: item.source_fingerprint.unwrap_or_default(),
            input_fingerprint: item.input_fingerprint,
            rpc_episode: ChapterFingerprintRpcEpisode {
                key: String::new(),
                sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                intro_fingerprint_base64: String::new(),
                credits_fingerprint_base64: String::new(),
                intro_window_start_ticks: 0,
                credits_window_start_ticks: 0,
                intro_window_duration_ticks: 0,
                credits_window_duration_ticks: 0,
            },
            fingerprint_available: false,
            failed: true,
            skipped: false,
            is_context: item.is_context,
            markers_found: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            error: Some(error.to_owned()),
        }
    }

    fn skipped(item: StoredChapterDetectionItem) -> Self {
        Self {
            source_id: item.source_id,
            source_fingerprint: item.source_fingerprint.unwrap_or_default(),
            input_fingerprint: item.input_fingerprint,
            rpc_episode: ChapterFingerprintRpcEpisode {
                key: String::new(),
                sample_rate: CHAPTER_FINGERPRINT_SAMPLE_RATE,
                fingerprint_point_duration_ticks: CHAPTER_FINGERPRINT_POINT_DURATION_TICKS,
                intro_fingerprint_base64: String::new(),
                credits_fingerprint_base64: String::new(),
                intro_window_start_ticks: 0,
                credits_window_start_ticks: 0,
                intro_window_duration_ticks: 0,
                credits_window_duration_ticks: 0,
            },
            fingerprint_available: false,
            failed: false,
            skipped: true,
            is_context: item.is_context,
            markers_found: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            error: None,
        }
    }
}

#[derive(Debug)]
enum FingerprintError {
    ProcessIo(std::io::Error),
    Timeout,
    Exit(Option<i32>),
    NoOutput,
    EmptyOutput,
    MalformedOutput,
    OutputTooLarge,
    InvalidPath(String),
}

impl_display_error! {
    FingerprintError {
        Self::ProcessIo(error) => redact(error) => "ffmpeg process failed";
        Self::Timeout => "ffmpeg fingerprint timed out";
        Self::Exit(code) => redact(code) => "ffmpeg fingerprint failed";
        Self::NoOutput | Self::EmptyOutput => "ffmpeg returned no fingerprint";
        Self::MalformedOutput => "ffmpeg returned malformed fingerprint";
        Self::OutputTooLarge => "ffmpeg fingerprint output is too large";
        Self::InvalidPath(error) => redact(error) => "media path is invalid";
    }
}

fn canonicalize_raw_fingerprint(raw: &[u8]) -> Result<Vec<u8>, FingerprintError> {
    if raw.is_empty() {
        return Err(FingerprintError::EmptyOutput);
    }
    let (chunks, remainder) = raw.as_chunks::<{ std::mem::size_of::<u32>() }>();
    if !remainder.is_empty() {
        return Err(FingerprintError::MalformedOutput);
    }
    let mut canonical = Vec::with_capacity(raw.len());
    for &bytes in chunks {
        canonical.extend_from_slice(&u32::from_ne_bytes(bytes).to_le_bytes());
    }
    Ok(canonical)
}

async fn read_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Vec<u8>, FingerprintError> {
    let mut result = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(FingerprintError::ProcessIo)?;
        if count == 0 {
            break;
        }
        if result.len().saturating_add(count) > max {
            return Err(FingerprintError::OutputTooLarge);
        }
        result.extend_from_slice(&buffer[..count]);
    }
    Ok(result)
}

type CachedRootCell = Arc<tokio::sync::OnceCell<Result<PathBuf, String>>>;

#[derive(Clone, Default)]
struct CanonicalRootCache {
    roots: Arc<tokio::sync::Mutex<HashMap<String, CachedRootCell>>>,
    #[cfg(test)]
    canonicalize_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl CanonicalRootCache {
    async fn resolve(&self, root_path: &str) -> Result<PathBuf, FingerprintError> {
        let cell = {
            let mut roots = self.roots.lock().await;
            roots
                .entry(root_path.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone()
        };
        let root_owned = root_path.to_owned();
        #[cfg(test)]
        let calls = Arc::clone(&self.canonicalize_calls);
        let cached = cell
            .get_or_init(|| async move {
                #[cfg(test)]
                calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                fs::canonicalize(&root_owned)
                    .await
                    .map_err(|error| error.to_string())
            })
            .await;
        cached.clone().map_err(FingerprintError::InvalidPath)
    }

    #[cfg(test)]
    fn canonicalize_calls(&self) -> usize {
        self.canonicalize_calls
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

fn build_ffmpeg_fingerprint_args(
    path: &Path,
    start_ticks: i64,
    duration_ticks: i64,
) -> Vec<OsString> {
    let start = format_seconds(start_ticks);
    let duration = format_seconds(duration_ticks);
    let mut args = Vec::with_capacity(28);
    for arg in [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-ss",
        &start,
        "-t",
        &duration,
        "-i",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(path.as_os_str().to_owned());
    for arg in [
        "-threads",
        "1",
        "-map",
        "0:a:0?",
        "-vn",
        "-sn",
        "-dn",
        "-ar",
        "11025",
        "-ac",
        "1",
        "-f",
        "chromaprint",
        "-fp_format",
        "raw",
        "-",
    ] {
        args.push(OsString::from(arg));
    }
    args
}

async fn collect_fingerprint_output(
    child: &mut Child,
) -> Result<(Vec<u8>, std::process::ExitStatus), FingerprintError> {
    let mut stdout = child.stdout.take().ok_or(FingerprintError::NoOutput)?;
    let bytes = read_limited(&mut stdout, MAX_FINGERPRINT_BYTES).await?;
    drop(stdout);
    let status = child.wait().await.map_err(FingerprintError::ProcessIo)?;
    Ok((bytes, status))
}

async fn terminate_chapter_child(child: &mut Child) {
    let cleanup_pending =
        process_background_child_cleanup_pending(BackgroundWorkStage::Probe).await;
    let _ = child.start_kill();
    let mut retry_delay = Duration::from_millis(10);
    loop {
        match child.wait().await {
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(
                    target: "lux::scan_performance",
                    phase = "chapter_child_cleanup_pending",
                    child_cleanup_pending = cleanup_pending.count(),
                    error = %error,
                    "chapter detection ffmpeg child has not been reaped after termination"
                );
                tokio::time::sleep(retry_delay).await;
                retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(1));
            }
        }
    }
}

async fn safe_local_media_path_with_cache(
    root_path: &str,
    relative_path: &str,
    canonical_roots: &CanonicalRootCache,
) -> Result<PathBuf, FingerprintError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(FingerprintError::InvalidPath(relative_path.to_owned()));
    }
    let root = canonical_roots.resolve(root_path).await?;
    let path = fs::canonicalize(root.join(relative))
        .await
        .map_err(|error| FingerprintError::InvalidPath(error.to_string()))?;
    if !path.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &path)
    {
        return Err(FingerprintError::InvalidPath(relative_path.to_owned()));
    }
    let metadata = fs::metadata(&path)
        .await
        .map_err(|error| FingerprintError::InvalidPath(error.to_string()))?;
    if !metadata.is_file() {
        return Err(FingerprintError::InvalidPath(relative_path.to_owned()));
    }
    Ok(path)
}

fn format_seconds(ticks: i64) -> String {
    format!("{:.3}", ticks.max(0) as f64 / 10_000_000.0)
}

fn chapter_detection_job(job: StoredChapterDetectionJob) -> ChapterDetectionJob {
    ChapterDetectionJob {
        id: job.id,
        library_id: job.library_id,
        plugin_id: job.plugin_id,
        status: job.status,
        concurrency: job.concurrency,
        intro_window_seconds: job.intro_window_seconds,
        credits_window_seconds: job.credits_window_seconds,
        match_threshold: (job.match_threshold * 100.0).round() as u32,
        cursor: job.cursor,
        processed_count: job.processed_count,
        total_count: job.total_count,
        cancel_requested: job.cancel_requested,
        error: job.error,
        created_at: job.created_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterDetectionJob {
    pub id: String,
    pub library_id: String,
    pub plugin_id: String,
    pub status: String,
    pub concurrency: i64,
    pub intro_window_seconds: i64,
    pub credits_window_seconds: i64,
    pub match_threshold: u32,
    pub cursor: Option<String>,
    pub processed_count: i64,
    pub total_count: i64,
    pub cancel_requested: bool,
    pub error: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug)]
pub enum ChapterDetectionError {
    InvalidOptions,
    AlreadyActive,
    LibraryNotFound,
    LibraryNotSupported,
    JobNotFound,
    NotCancellable,
    NotRetryable,
    WorkerFailed,
    InvalidPluginResult,
    SourceChanged,
    PluginUnavailable(String),
    Plugin(PluginServiceError),
    Storage(crate::storage::StorageError),
}

impl_display_error! {
    ChapterDetectionError {
        Self::InvalidOptions => "invalid chapter detection options";
        Self::AlreadyActive => "a chapter detection job is already active";
        Self::LibraryNotFound => "library not found";
        Self::LibraryNotSupported => "chapter detection requires a series library";
        Self::JobNotFound => "chapter detection job not found";
        Self::NotCancellable => "chapter detection job is not cancellable";
        Self::NotRetryable => "chapter detection job is not retryable";
        Self::WorkerFailed => "chapter detection worker failed";
        Self::InvalidPluginResult => "chapter detector returned an invalid result";
        Self::SourceChanged => "media source changed during detection";
        Self::PluginUnavailable(plugin_id) => "chapter detector is unavailable: {plugin_id}";
        Self::Plugin(error) => delegate(error);
        Self::Storage(error) => delegate(error);
    }
    from {
        crate::storage::StorageError => Storage,
        PluginServiceError => Plugin,
    }
}

fn sanitize_error(value: String) -> String {
    let value = value.trim();
    if value.is_empty() {
        return JOB_ERROR.to_owned();
    }
    value.chars().take(512).collect()
}

fn remote_rate_limit_retry_after_seconds(error: &PluginServiceError) -> Option<i64> {
    let PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, message }) = error else {
        return None;
    };
    if code != CHAPTER_LOOKUP_RATE_LIMITED_CODE {
        return None;
    }
    let parsed = message
        .split("retry_after_seconds=")
        .nth(1)
        .map(|rest| {
            rest.chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>()
        })
        .and_then(|digits| digits.parse::<i64>().ok())
        .unwrap_or(DEFAULT_REMOTE_RATE_LIMIT_SECONDS);
    Some(parsed.clamp(MIN_REMOTE_RATE_LIMIT_SECONDS, MAX_REMOTE_RATE_LIMIT_SECONDS))
}

fn format_rate_limit_job_error(retry_after_secs: i64) -> String {
    format!("remote chapter source rate limited; retry after {retry_after_secs}s")
}

fn rate_limit_kv_namespace(plugin_id: &str) -> String {
    format!("{RATE_LIMIT_KV_PREFIX}{plugin_id}")
}

fn remote_lookup_episode(
    item: &StoredChapterDetectionItem,
    key: String,
) -> Option<ChapterLookupRpcEpisode> {
    let item_ids = provider_ids(item.provider_ids_json.as_deref());
    let series_ids = provider_ids(item.series_provider_ids_json.as_deref());
    // Online chapter sources (e.g. TheIntroDB) look up episodes by the parent series ID plus
    // season/episode numbers, so prefer series_ids over episode-level provider_ids.
    let tmdb_id = series_ids
        .tmdb
        .or(item_ids.tmdb)
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| (1..=2_000_000_000).contains(value));
    let tvdb_id = series_ids
        .tvdb
        .or(item_ids.tvdb)
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| (1..=2_000_000_000).contains(value));
    let imdb_id = series_ids.imdb.or(item_ids.imdb).filter(|value| {
        value.len() > 2
            && value.len() <= 32
            && value.starts_with("tt")
            && value[2..]
                .chars()
                .all(|character| character.is_ascii_digit())
    });
    let season_number = item
        .season_number
        .filter(|value| (0..=1000).contains(value))?;
    let episode_number = item
        .episode_number
        .filter(|value| (0..=10000).contains(value))?;
    (tmdb_id.is_some() || tvdb_id.is_some() || imdb_id.is_some()).then_some(
        ChapterLookupRpcEpisode {
            key,
            tmdb_id,
            tvdb_id,
            imdb_id,
            season_number,
            episode_number,
            duration_ticks: item
                .duration_ticks
                .filter(|value| (1..=3_600_000_000_000).contains(value)),
        },
    )
}

#[derive(Default)]
struct ProviderIds {
    tmdb: Option<String>,
    tvdb: Option<String>,
    imdb: Option<String>,
}

fn provider_ids(raw: Option<&str>) -> ProviderIds {
    let Some(raw) = raw else {
        return ProviderIds::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw) else {
        return ProviderIds::default();
    };
    let mut ids = ProviderIds::default();
    for (key, value) in value {
        let normalized = key.to_ascii_lowercase();
        let value = match value {
            serde_json::Value::String(value) => value,
            serde_json::Value::Number(value) => value.to_string(),
            _ => continue,
        };
        if value.trim().is_empty() {
            continue;
        }
        match normalized.as_str() {
            "tmdb" | "tmdbid" => ids.tmdb = Some(value),
            "tvdb" | "tvdbid" => ids.tvdb = Some(value),
            "imdb" | "imdbid" => ids.imdb = Some(value),
            _ => {}
        }
    }
    ids
}

fn chapter_input_fingerprint(
    source: &crate::storage::StoredChapterDetectionSource,
    remote_lookup: bool,
    options: ChapterDetectionOptions,
) -> Option<Vec<u8>> {
    chapter_input_fingerprint_with_local_source(
        source,
        remote_lookup,
        options,
        source.fingerprint.as_deref(),
    )
}

fn chapter_source_state_matches(
    source: &crate::storage::StoredChapterDetectionSource,
    remote_lookup: bool,
    options: ChapterDetectionOptions,
    state_fingerprint: &[u8],
) -> bool {
    chapter_input_fingerprint(source, remote_lookup, options)
        .is_some_and(|fingerprint| fingerprint == state_fingerprint)
        || (remote_lookup
            && legacy_remote_chapter_input_fingerprint(source, options)
                .is_some_and(|fingerprint| fingerprint == state_fingerprint))
        || (!remote_lookup
            && legacy_chapter_input_fingerprint(source, options)
                .is_some_and(|fingerprint| fingerprint == state_fingerprint))
}

fn legacy_remote_chapter_input_fingerprint(
    source: &crate::storage::StoredChapterDetectionSource,
    options: ChapterDetectionOptions,
) -> Option<Vec<u8>> {
    chapter_input_fingerprint_inner(source, true, options, None, true)
}

fn legacy_chapter_input_fingerprint(
    source: &crate::storage::StoredChapterDetectionSource,
    options: ChapterDetectionOptions,
) -> Option<Vec<u8>> {
    let (Some(device), Some(inode)) = (source.device, source.inode) else {
        return None;
    };
    if source.size < 0 || source.modified_at <= 0 {
        return None;
    }
    let legacy_source = crate::application::scanner::compute_file_fingerprint(
        &source.relative_path,
        source.size,
        source.modified_at,
        Some(crate::application::scanner::decode_file_identity_u64(
            device,
        )),
        Some(crate::application::scanner::decode_file_identity_u64(inode)),
    );
    chapter_input_fingerprint_with_local_source(source, false, options, Some(&legacy_source))
}

fn chapter_input_fingerprint_with_local_source(
    source: &crate::storage::StoredChapterDetectionSource,
    remote_lookup: bool,
    options: ChapterDetectionOptions,
    local_source_fingerprint: Option<&[u8]>,
) -> Option<Vec<u8>> {
    chapter_input_fingerprint_inner(
        source,
        remote_lookup,
        options,
        local_source_fingerprint,
        false,
    )
}

fn chapter_input_fingerprint_inner(
    source: &crate::storage::StoredChapterDetectionSource,
    remote_lookup: bool,
    options: ChapterDetectionOptions,
    local_source_fingerprint: Option<&[u8]>,
    include_remote_windows: bool,
) -> Option<Vec<u8>> {
    let mut input = Vec::new();
    if remote_lookup {
        let ids = provider_ids(source.provider_ids_json.as_deref());
        let series_ids = provider_ids(source.series_provider_ids_json.as_deref());
        let has_provider = ids.tmdb.is_some()
            || ids.tvdb.is_some()
            || ids.imdb.is_some()
            || series_ids.tmdb.is_some()
            || series_ids.tvdb.is_some()
            || series_ids.imdb.is_some();
        if !has_provider || source.season_number.is_none() || source.episode_number.is_none() {
            return None;
        }
        input.extend_from_slice(b"remote\0");
        for value in [
            ids.tmdb,
            ids.tvdb,
            ids.imdb,
            series_ids.tmdb,
            series_ids.tvdb,
            series_ids.imdb,
        ] {
            input.extend_from_slice(value.as_deref().unwrap_or_default().as_bytes());
            input.push(0);
        }
        input.extend_from_slice(
            source
                .season_number
                .unwrap_or_default()
                .to_string()
                .as_bytes(),
        );
        input.push(0);
        input.extend_from_slice(
            source
                .episode_number
                .unwrap_or_default()
                .to_string()
                .as_bytes(),
        );
        input.push(0);
        input.extend_from_slice(
            source
                .duration_ticks
                .unwrap_or_default()
                .to_string()
                .as_bytes(),
        );
        if include_remote_windows {
            input.extend_from_slice(b"\0chapter-v1\0");
            input.extend_from_slice(options.intro_window_seconds.to_string().as_bytes());
            input.push(0);
            input.extend_from_slice(options.credits_window_seconds.to_string().as_bytes());
        } else {
            input.extend_from_slice(b"\0chapter-remote-v2");
        }
    } else {
        let fingerprint = local_source_fingerprint.filter(|value| !value.is_empty())?;
        input.extend_from_slice(b"local\0");
        input.extend_from_slice(fingerprint);
        input.extend_from_slice(b"\0chapter-v1\0");
        input.extend_from_slice(options.intro_window_seconds.to_string().as_bytes());
        input.push(0);
        input.extend_from_slice(options.credits_window_seconds.to_string().as_bytes());
    }
    Some(Sha256::digest(input).to_vec())
}

#[cfg(test)]
fn chapter_batch_ranges(item_count: usize) -> Vec<(usize, usize)> {
    chapter_batch_ranges_with_limit(item_count, MAX_EPISODES_PER_RPC)
}

fn chapter_remote_batch_ranges(item_count: usize, batch_size: usize) -> Vec<(usize, usize)> {
    let step = batch_size.max(1);
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < item_count {
        let end = start.saturating_add(step).min(item_count);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn chapter_batch_ranges_with_limit(item_count: usize, batch_size: usize) -> Vec<(usize, usize)> {
    if item_count == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < item_count {
        let end = start.saturating_add(batch_size.max(1)).min(item_count);
        ranges.push((start, end));
        if end == item_count {
            break;
        }
        start = end.saturating_sub(1);
    }
    ranges
}

fn minimum_episode_count(remote_lookup: bool) -> usize {
    if remote_lookup {
        REMOTE_MIN_EPISODES_PER_SEASON
    } else {
        LOCAL_MIN_EPISODES_PER_SEASON
    }
}

fn should_refresh_source(
    status: Option<&str>,
    last_checked_at: Option<i64>,
    now: i64,
    force_refresh: bool,
) -> bool {
    if force_refresh || status.is_none() || last_checked_at.is_none() {
        return true;
    }
    let age = now.saturating_sub(last_checked_at.unwrap_or(now));
    let interval = match status {
        Some("FOUND") => FOUND_REFRESH_INTERVAL_SECONDS,
        Some("NOT_FOUND") => NOT_FOUND_RETRY_INTERVAL_SECONDS,
        Some("FAILED") => FAILED_RETRY_INTERVAL_SECONDS,
        _ => 0,
    };
    age >= interval
}

#[cfg(test)]
mod tests {
    use super::{
        ChapterDetectionOptions, EligibleChapterDetectionSource, FingerprintError,
        PluginRuntimeError, PluginServiceError, StoredChapterDetectionItem,
        append_context_candidates, canonicalize_raw_fingerprint, chapter_batch_ranges,
        chapter_batch_ranges_with_limit, chapter_input_fingerprint, chapter_remote_batch_ranges,
        chapter_source_state_matches, legacy_remote_chapter_input_fingerprint,
        minimum_episode_count, provider_ids, remote_lookup_episode,
        remote_rate_limit_retry_after_seconds, should_refresh_source,
    };

    #[test]
    fn canonicalizes_native_raw_chromaprint_points_to_little_endian() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x0102_0304_u32.to_ne_bytes());
        raw.extend_from_slice(&0xa0b0_c0d0_u32.to_ne_bytes());

        assert_eq!(
            canonicalize_raw_fingerprint(&raw).expect("valid raw points"),
            [0x0102_0304_u32.to_le_bytes(), 0xa0b0_c0d0_u32.to_le_bytes()].concat()
        );
    }

    #[test]
    fn rejects_incomplete_raw_chromaprint_point() {
        assert!(matches!(
            canonicalize_raw_fingerprint(&[1, 2, 3]),
            Err(FingerprintError::MalformedOutput)
        ));
    }

    #[test]
    fn chapter_batches_cover_every_episode_without_singletons() {
        for count in [2, 64, 65, 127, 128, 129, 257] {
            let ranges = chapter_batch_ranges(count);
            assert_eq!(ranges.first().map(|range| range.0), Some(0));
            assert_eq!(ranges.last().map(|range| range.1), Some(count));
            assert!(
                ranges
                    .iter()
                    .all(|(start, end)| { end > start && end - start <= 64 })
            );
            assert!(
                ranges
                    .windows(2)
                    .all(|window| window[0].1 - window[1].0 == 1)
            );
        }
        assert_eq!(chapter_batch_ranges(1), vec![(0, 1)]);
    }

    #[test]
    fn online_batches_are_bounded_for_rate_limited_requests() {
        let ranges = chapter_batch_ranges_with_limit(49, 24);
        assert_eq!(ranges, vec![(0, 24), (23, 47), (46, 49)]);
        const {
            assert!(
                super::MAX_REMOTE_EPISODES_PER_RPC <= 6,
                "remote chapter lookups must use small batches to avoid host RPC timeouts"
            );
        }
        let remote_ranges = chapter_remote_batch_ranges(16, super::MAX_REMOTE_EPISODES_PER_RPC);
        assert_eq!(remote_ranges, vec![(0, 6), (6, 12), (12, 16)]);
        assert!(
            remote_ranges
                .iter()
                .all(|(start, end)| end - start <= super::MAX_REMOTE_EPISODES_PER_RPC)
        );
    }

    #[test]
    fn remote_input_fingerprint_ignores_local_windows_and_matches_legacy_v1() {
        let source = crate::storage::StoredChapterDetectionSource {
            source_id: "source".to_owned(),
            item_id: "episode".to_owned(),
            season_id: "season".to_owned(),
            fingerprint: None,
            relative_path: "Show/S01E01.strm".to_owned(),
            size: 0,
            modified_at: 100,
            device: None,
            inode: None,
            duration_ticks: Some(1_800_000_000),
            provider_ids_json: None,
            series_provider_ids_json: Some(r#"{"Tmdb":"1396","Imdb":"tt0903747"}"#.to_owned()),
            season_number: Some(1),
            episode_number: Some(1),
            state: None,
        };
        let default_opts = ChapterDetectionOptions::default();
        let altered_window_opts = ChapterDetectionOptions {
            intro_window_seconds: 240,
            credits_window_seconds: 300,
            ..default_opts
        };
        let fp_default =
            chapter_input_fingerprint(&source, true, default_opts).expect("remote fp default");
        let fp_altered =
            chapter_input_fingerprint(&source, true, altered_window_opts).expect("remote fp alt");
        assert_eq!(
            fp_default, fp_altered,
            "remote fingerprint should not depend on local ffmpeg window seconds"
        );
        let legacy_fp = legacy_remote_chapter_input_fingerprint(&source, default_opts)
            .expect("legacy remote fp");
        assert_ne!(legacy_fp, fp_default);
        assert!(chapter_source_state_matches(
            &source,
            true,
            default_opts,
            &legacy_fp
        ));
    }

    #[test]
    fn refresh_policy_uses_different_episode_gates_and_skips_fresh_results() {
        assert_eq!(minimum_episode_count(false), 3);
        assert_eq!(minimum_episode_count(true), 1);
        assert!(should_refresh_source(None, None, 100, false));
        assert!(!should_refresh_source(Some("FOUND"), Some(100), 200, false));
        assert!(!should_refresh_source(
            Some("FOUND"),
            Some(100),
            30 * 24 * 60 * 60 + 100,
            false
        ));
        assert!(should_refresh_source(
            Some("FOUND"),
            Some(100),
            180 * 24 * 60 * 60 + 100,
            false
        ));
        assert!(should_refresh_source(
            Some("NOT_FOUND"),
            Some(100),
            7 * 24 * 60 * 60 + 100,
            false
        ));
        assert!(!should_refresh_source(
            Some("NOT_FOUND"),
            Some(200),
            100,
            false
        ));
        assert!(should_refresh_source(Some("FOUND"), Some(100), 200, true));
    }

    #[test]
    fn legacy_chapter_cache_matches_after_scan_fingerprint_migration() {
        let relative_path = "Series/S01E01.mkv";
        let size = 1_024;
        let modified_at = 100_000_000;
        let device = 8_u64;
        let inode = 13_u64;
        let legacy_source = crate::application::scanner::compute_file_fingerprint(
            relative_path,
            size,
            modified_at,
            Some(device),
            Some(inode),
        );
        let legacy = crate::storage::StoredChapterDetectionSource {
            source_id: "source".to_owned(),
            item_id: "episode".to_owned(),
            season_id: "season".to_owned(),
            fingerprint: Some(legacy_source),
            relative_path: relative_path.to_owned(),
            size,
            modified_at,
            device: Some(device as i64),
            inode: Some(inode as i64),
            duration_ticks: Some(1_800_000_000),
            provider_ids_json: None,
            series_provider_ids_json: None,
            season_number: Some(1),
            episode_number: Some(1),
            state: None,
        };
        let options = ChapterDetectionOptions::default();
        let old_input = chapter_input_fingerprint(&legacy, false, options)
            .expect("legacy chapter input fingerprint");
        let migrated = crate::storage::StoredChapterDetectionSource {
            fingerprint: Some(crate::application::scanner::compute_scan_fingerprint_v2(
                relative_path,
                size,
                modified_at,
                Some(device),
                Some(inode),
            )),
            ..legacy
        };

        assert!(chapter_source_state_matches(
            &migrated, false, options, &old_input,
        ));
        let changed = crate::storage::StoredChapterDetectionSource {
            modified_at: modified_at + 1,
            ..migrated
        };
        assert!(!chapter_source_state_matches(
            &changed, false, options, &old_input,
        ));
    }

    #[test]
    fn legacy_chapter_cache_matches_with_high_bit_inode() {
        let relative_path = "Series/S01E02.mkv";
        let size = 2_048;
        let modified_at = 200_000_000;
        let device = 8_u64;
        let high_inode = 0x8000_0000_0000_1234_u64;
        let legacy_source = crate::application::scanner::compute_file_fingerprint(
            relative_path,
            size,
            modified_at,
            Some(device),
            Some(high_inode),
        );
        let legacy = crate::storage::StoredChapterDetectionSource {
            source_id: "source-high-inode".to_owned(),
            item_id: "episode".to_owned(),
            season_id: "season".to_owned(),
            fingerprint: Some(legacy_source),
            relative_path: relative_path.to_owned(),
            size,
            modified_at,
            device: Some(crate::application::scanner::encode_file_identity_i64(
                device,
            )),
            inode: Some(crate::application::scanner::encode_file_identity_i64(
                high_inode,
            )),
            duration_ticks: Some(1_800_000_000),
            provider_ids_json: None,
            series_provider_ids_json: None,
            season_number: Some(1),
            episode_number: Some(2),
            state: None,
        };
        let options = ChapterDetectionOptions::default();
        let old_input = chapter_input_fingerprint(&legacy, false, options)
            .expect("legacy chapter input fingerprint");
        let migrated = crate::storage::StoredChapterDetectionSource {
            fingerprint: Some(crate::application::scanner::compute_scan_fingerprint_v2(
                relative_path,
                size,
                modified_at,
                Some(device),
                Some(high_inode),
            )),
            ..legacy
        };

        assert!(chapter_source_state_matches(
            &migrated, false, options, &old_input,
        ));
    }

    #[test]
    fn remote_lookup_uses_series_ids_when_episode_ids_are_missing() {
        let item = StoredChapterDetectionItem {
            source_id: "source".to_owned(),
            season_id: "season".to_owned(),
            source_fingerprint: Some(vec![1]),
            input_fingerprint: vec![1],
            is_context: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            duration_ticks: Some(1_800_000_000),
            root_path: "/media".to_owned(),
            relative_path: "episode.mkv".to_owned(),
            provider_ids_json: Some("{}".to_owned()),
            series_provider_ids_json: Some(
                r#"{"Tmdb":"123","Tvdb":"456","Imdb":"tt1234567"}"#.to_owned(),
            ),
            season_number: Some(1),
            episode_number: Some(2),
        };
        let request = remote_lookup_episode(&item, "key".to_owned()).expect("lookup episode");
        assert_eq!(request.tmdb_id, Some(123));
        assert_eq!(request.season_number, 1);
        assert_eq!(
            provider_ids(Some(r#"{"tmdb":123}"#)).tmdb.as_deref(),
            Some("123")
        );
    }

    #[test]
    fn remote_lookup_prefers_series_ids_over_episode_ids_and_rejects_bare_tt() {
        let item = StoredChapterDetectionItem {
            source_id: "source".to_owned(),
            season_id: "season".to_owned(),
            source_fingerprint: Some(vec![1]),
            input_fingerprint: vec![1],
            is_context: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            duration_ticks: Some(1_800_000_000),
            root_path: "/media".to_owned(),
            relative_path: "episode.mkv".to_owned(),
            provider_ids_json: Some(r#"{"Tmdb":"999999","Imdb":"tt"}"#.to_owned()),
            series_provider_ids_json: Some(r#"{"Tmdb":"1396","Tvdb":"81189"}"#.to_owned()),
            season_number: Some(1),
            episode_number: Some(2),
        };
        let request = remote_lookup_episode(&item, "key".to_owned()).expect("lookup episode");
        assert_eq!(request.tmdb_id, Some(1396));
        assert_eq!(request.tvdb_id, Some(81189));
        assert_eq!(request.imdb_id, None);
    }

    fn context_candidate(source_id: &str, season_id: &str) -> EligibleChapterDetectionSource {
        EligibleChapterDetectionSource {
            source_id: source_id.to_owned(),
            item_id: format!("item-{source_id}"),
            season_id: season_id.to_owned(),
            fingerprint: Some(vec![1]),
            input_fingerprint: vec![7],
            is_context: false,
        }
    }

    fn context_donor(
        source_id: &str,
        season_id: &str,
    ) -> crate::storage::StoredChapterDetectionSource {
        crate::storage::StoredChapterDetectionSource {
            source_id: source_id.to_owned(),
            item_id: format!("item-{source_id}"),
            season_id: season_id.to_owned(),
            fingerprint: Some(vec![2]),
            relative_path: format!("{source_id}.mkv"),
            size: 1_024,
            modified_at: 1_000,
            device: None,
            inode: None,
            duration_ticks: Some(1_800_000_000),
            provider_ids_json: None,
            series_provider_ids_json: None,
            season_number: Some(1),
            episode_number: Some(1),
            state: None,
        }
    }

    #[test]
    fn context_candidates_pair_only_seasons_with_fewer_than_two_candidates() {
        let options = ChapterDetectionOptions::default();
        let mut candidates = vec![
            context_candidate("solo-candidate", "season-solo"),
            context_candidate("pair-one", "season-pair"),
            context_candidate("pair-two", "season-pair"),
            context_candidate("self-only", "season-self"),
            context_candidate("candidate-first", "season-ordered"),
        ];
        let context_by_season = std::collections::HashMap::from([
            (
                "season-solo".to_owned(),
                vec![context_donor("solo-donor", "season-solo")],
            ),
            (
                "season-pair".to_owned(),
                vec![context_donor("pair-donor", "season-pair")],
            ),
            (
                "season-self".to_owned(),
                vec![context_donor("self-only", "season-self")],
            ),
            (
                "season-ordered".to_owned(),
                vec![
                    context_donor("candidate-first", "season-ordered"),
                    context_donor("second-donor", "season-ordered"),
                ],
            ),
        ]);

        append_context_candidates(&mut candidates, &context_by_season, options);

        let mut contexts = candidates
            .iter()
            .filter(|source| source.is_context)
            .map(|source| source.source_id.as_str())
            .collect::<Vec<_>>();
        contexts.sort_unstable();
        assert_eq!(
            contexts,
            vec!["second-donor", "solo-donor"],
            "the first kept source of a one-candidate season is that candidate, so the second \
             kept source donates instead"
        );
        assert!(
            !candidates
                .iter()
                .any(|source| source.source_id == "self-only" && source.is_context),
            "a lone candidate cannot be its own context"
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|source| !source.is_context)
                .count(),
            5
        );
    }

    #[test]
    fn parses_remote_rate_limit_retry_after_and_ignores_generic_errors() {
        let rate_limited = PluginServiceError::Runtime(PluginRuntimeError::Plugin {
            code: "CHAPTER_LOOKUP_RATE_LIMITED".to_owned(),
            message: "TheIntroDB usage limit exceeded; retry_after_seconds=50536".to_owned(),
        });
        assert_eq!(
            remote_rate_limit_retry_after_seconds(&rate_limited),
            Some(50_536)
        );

        let fallback = PluginServiceError::Runtime(PluginRuntimeError::Plugin {
            code: "CHAPTER_LOOKUP_RATE_LIMITED".to_owned(),
            message: "quota exceeded".to_owned(),
        });
        assert_eq!(
            remote_rate_limit_retry_after_seconds(&fallback),
            Some(3_600)
        );

        let generic = PluginServiceError::Runtime(PluginRuntimeError::Plugin {
            code: "CHAPTER_LOOKUP_UPSTREAM_ERROR".to_owned(),
            message: "TheIntroDB request failed".to_owned(),
        });
        assert_eq!(remote_rate_limit_retry_after_seconds(&generic), None);
    }

    #[test]
    fn ffmpeg_fingerprint_args_set_single_thread_and_disable_non_audio_streams() {
        let args = super::build_ffmpeg_fingerprint_args(
            std::path::Path::new("/media/Show/S01E01.mkv"),
            0,
            1_800_000_000,
        );
        let joined = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("-threads 1 -ss 0.000"));
        assert!(
            joined.contains(
                "-threads 1 -map 0:a:0? -vn -sn -dn -ar 11025 -ac 1 -f chromaprint -fp_format raw -"
            ),
            "unexpected ffmpeg args: {joined}"
        );
    }

    #[tokio::test]
    async fn canonical_root_cache_canonicalizes_each_library_root_once_per_job() {
        let root_a = tempfile::tempdir().expect("root a");
        let root_b = tempfile::tempdir().expect("root b");
        tokio::fs::write(root_a.path().join("ep1.mkv"), b"a")
            .await
            .expect("ep1");
        tokio::fs::write(root_a.path().join("ep2.mkv"), b"b")
            .await
            .expect("ep2");
        tokio::fs::write(root_b.path().join("ep3.mkv"), b"c")
            .await
            .expect("ep3");

        let cache = super::CanonicalRootCache::default();
        let root_a_str = root_a.path().to_string_lossy().into_owned();
        let root_b_str = root_b.path().to_string_lossy().into_owned();

        let _ = super::safe_local_media_path_with_cache(&root_a_str, "ep1.mkv", &cache)
            .await
            .expect("ep1 resolves");
        let _ = super::safe_local_media_path_with_cache(&root_a_str, "ep2.mkv", &cache)
            .await
            .expect("ep2 resolves");
        let _ = super::safe_local_media_path_with_cache(&root_b_str, "ep3.mkv", &cache)
            .await
            .expect("ep3 resolves");

        assert_eq!(
            cache.canonicalize_calls(),
            2,
            "each unique root path should be canonicalized once per job"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fingerprint_item_runs_intro_and_credits_serially_under_single_timeout() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let (temp_dir, database) = crate::storage::test_database().await.expect("database");
        let root = tempfile::tempdir().expect("media root");
        tokio::fs::write(root.path().join("ep1.mkv"), b"media")
            .await
            .expect("media file");

        let state_dir = temp_dir.path().join("chapter-state");
        tokio::fs::create_dir_all(&state_dir)
            .await
            .expect("state dir");
        let fake_ffmpeg = temp_dir.path().join("fake-ffmpeg");
        let script = format!(
            r#"#!/bin/sh
set -eu
state_dir='{}'
while ! mkdir "$state_dir/lock" 2>/dev/null; do sleep 0.001; done
current=$(cat "$state_dir/current" 2>/dev/null || printf '0')
current=$((current + 1))
printf '%s' "$current" > "$state_dir/current"
maximum=$(cat "$state_dir/maximum" 2>/dev/null || printf '0')
if [ "$current" -gt "$maximum" ]; then printf '%s' "$current" > "$state_dir/maximum"; fi
rmdir "$state_dir/lock"
sleep 0.08
while ! mkdir "$state_dir/lock" 2>/dev/null; do sleep 0.001; done
current=$(cat "$state_dir/current")
printf '%s' "$((current - 1))" > "$state_dir/current"
rmdir "$state_dir/lock"
printf '\001\000\000\000\002\000\000\000'
"#,
            state_dir.display()
        );
        tokio::fs::write(&fake_ffmpeg, script)
            .await
            .expect("write fake ffmpeg");
        let mut perms = std::fs::metadata(&fake_ffmpeg).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, perms).expect("chmod");

        let plugins =
            crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
                database.clone(),
                temp_dir.path().join("config"),
            );
        let service = super::ChapterDetectionService::new(database.clone(), plugins.clone())
            .with_ffmpeg(&fake_ffmpeg, Duration::from_secs(5));
        let job = crate::storage::StoredChapterDetectionJob {
            id: "job-1".to_owned(),
            library_id: "lib-1".to_owned(),
            plugin_id: super::DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID.to_owned(),
            status: "RUNNING".to_owned(),
            concurrency: 1,
            intro_window_seconds: 180,
            credits_window_seconds: 180,
            match_threshold: 0.8,
            cursor: None,
            processed_count: 0,
            total_count: 1,
            cancel_requested: false,
            error: None,
            created_at: 0,
            started_at: Some(0),
            finished_at: None,
        };
        let item = StoredChapterDetectionItem {
            source_id: "src-1".to_owned(),
            season_id: "season-1".to_owned(),
            source_fingerprint: Some(vec![1]),
            input_fingerprint: vec![2],
            is_context: false,
            intro_fingerprint: None,
            credits_fingerprint: None,
            duration_ticks: Some(1_800_000_000),
            root_path: root.path().to_string_lossy().into_owned(),
            relative_path: "ep1.mkv".to_owned(),
            provider_ids_json: None,
            series_provider_ids_json: None,
            season_number: Some(1),
            episode_number: Some(1),
        };
        let cache = super::CanonicalRootCache::default();
        let outcome = service.fingerprint_item(item, &job, &cache).await;
        assert!(!outcome.failed, "unexpected failure: {:?}", outcome.error);
        assert!(outcome.intro_fingerprint.is_some());
        assert!(outcome.credits_fingerprint.is_some());
        let maximum: usize = tokio::fs::read_to_string(state_dir.join("maximum"))
            .await
            .expect("maximum")
            .trim()
            .parse()
            .expect("parse max");
        assert_eq!(
            maximum, 1,
            "intro and credits ffmpeg invocations for one episode must run serially"
        );

        // Single timeout covers both stdout read and child exit (not 2x timeout).
        let hanging_ffmpeg = temp_dir.path().join("hanging-ffmpeg");
        tokio::fs::write(
            &hanging_ffmpeg,
            "#!/bin/sh\nprintf '\\001\\000\\000\\000'\nsleep 5\n",
        )
        .await
        .expect("write hanging ffmpeg");
        let mut perms = std::fs::metadata(&hanging_ffmpeg)
            .expect("meta")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hanging_ffmpeg, perms).expect("chmod");

        let timeout_service = super::ChapterDetectionService::new(database, plugins)
            .with_ffmpeg(&hanging_ffmpeg, Duration::from_millis(120));
        let started = Instant::now();
        let err = timeout_service
            .run_ffmpeg_fingerprint(&root.path().join("ep1.mkv"), 0, 10_000_000)
            .await
            .expect_err("hanging ffmpeg should time out");
        assert!(matches!(err, FingerprintError::Timeout));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "collapsed single timeout should fire promptly, elapsed={:?}",
            started.elapsed()
        );
    }
}
