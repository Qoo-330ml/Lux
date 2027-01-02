use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    sync::{Mutex, Semaphore},
};
use uuid::Uuid;

use crate::{
    application::strm_target::{StrmTargetKind, canonical_local_strm_target, classify_strm_target},
    application::{
        images::{
            acquire_image_write_lock, canonical_thumbnail_path, first_available_thumbnail_path,
            read_image_dimensions_from_bytes, write_image_atomically,
        },
        job_runner::{
            BoundedTaskPool, CancelRegistry, CancelToken, ProgressThrottle, run_supervised_job,
            run_supervised_result, spawn_supervised_job,
        },
        plugin_runtime::PluginRuntimeError,
        plugins::{
            MAX_STRM_THUMBNAIL_POSITION_PERCENT, MIN_STRM_THUMBNAIL_POSITION_PERCENT,
            MediaProbeOutput, PluginService, PluginServiceError,
        },
        probe::{
            MediaInfoSidecarContext, safe_media_path, save_media_probe_result,
            write_media_info_sidecar_with_context,
        },
        strm_probe_policy::validate_remote_media_url,
        thumbnail_policy::ThumbnailScrapingMode,
    },
    domain::ids::LibraryId,
    observability::resources::ResourceMetrics,
    storage::{
        Database, ItemImageBatchInsert, ItemImageInsert, StorageError, StoredStrmMediaSource,
        StoredStrmProbeJob,
    },
};

/// Upper bound for concurrent STRM probes across all operations.
const MAX_GLOBAL_STRM_PROBES: usize = 8;
const MAX_LIBRARY_COUNT: usize = 64;
const MAX_CONCURRENCY: i64 = 256;
const SOURCE_PAGE_SIZE: i64 = 500;
const JOB_ERROR: &str = "one or more STRM media sources failed";
const MAX_STRM_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;
const PROGRESS_UPDATE_EVERY: usize = 32;
const CANCEL_CHECK_EVERY: usize = 32;
const PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_PENDING_PLAYBACK_PROBES: usize = 128;
const PLAYBACK_PROBE_TRANSIENT_COOLDOWN: Duration = Duration::from_secs(300);
const PLAYBACK_PROBE_PERMANENT_COOLDOWN: Duration = Duration::from_secs(1800);
const HOST_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);
const HOST_SERVER_ERROR_BACKOFF: Duration = Duration::from_secs(1);
const MAX_HOST_COOLDOWN_WAIT: Duration = Duration::from_secs(15);
const MAX_TRANSIENT_PROBE_RETRIES: usize = 1;

#[derive(Clone, Copy, Debug)]
pub struct StrmProbeOptions {
    pub concurrency: i64,
    pub include_ready: bool,
    pub write_sidecars: bool,
    pub media_info_enabled: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_position_percent: i64,
}

impl StrmProbeOptions {
    fn from_media_info_settings(settings: &crate::application::plugins::MediaInfoSettings) -> Self {
        Self {
            concurrency: settings.concurrency,
            include_ready: settings.include_ready,
            write_sidecars: settings.write_sidecars,
            media_info_enabled: settings.media_info_enabled,
            thumbnail_enabled: settings.thumbnail_enabled,
            thumbnail_position_percent: settings.thumbnail_position_percent,
        }
    }
}

#[derive(Clone)]
struct CooldownMap {
    entries: Arc<StdMutex<HashMap<String, Instant>>>,
    prune_threshold: usize,
}

impl CooldownMap {
    fn new(prune_threshold: usize) -> Self {
        Self {
            entries: Arc::new(StdMutex::new(HashMap::new())),
            prune_threshold,
        }
    }

    fn is_active(&self, key: &str, now: Instant) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        entries.retain(|_, until| *until > now);
        entries.get(key).is_some_and(|until| *until > now)
    }

    fn insert_deadline(&self, key: &str, duration: Duration, extend_only: bool) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        let now = Instant::now();
        if entries.len() >= self.prune_threshold {
            entries.retain(|_, until| *until > now);
        }
        let deadline = now + duration;
        if extend_only {
            entries
                .entry(key.to_owned())
                .and_modify(|existing| {
                    if deadline > *existing {
                        *existing = deadline;
                    }
                })
                .or_insert(deadline);
        } else {
            entries.insert(key.to_owned(), deadline);
        }
    }

    fn clear(&self, key: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(key);
        }
    }

    fn remaining(&self, key: &str, max_wait: Duration) -> Option<Duration> {
        let entries = self.entries.lock().ok()?;
        let deadline = *entries.get(key)?;
        let now = Instant::now();
        (deadline > now).then(|| (deadline - now).min(max_wait))
    }
}

#[derive(Clone, Copy)]
struct ProbeSourceOptions {
    include_ready: bool,
    media_info_enabled: bool,
    thumbnail_enabled: bool,
    thumbnail_position_percent: i64,
    thumbnail_mode: ThumbnailScrapingMode,
}

/// Where a probe job points: a whole library, one incremental-scan path set, or one source.
#[derive(Clone, Copy, Default)]
struct ProbeJobTarget<'a> {
    scan_job_id: Option<&'a str>,
    source_id: Option<&'a str>,
    /// Exact client User-Agent for a playback-triggered source probe.
    user_agent: Option<&'a str>,
}

#[derive(Clone)]
pub struct StrmProbeService {
    database: Database,
    plugins: PluginService,
    operations: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    /// Caps total concurrent STRM probes across every operation and library.
    global: Arc<Semaphore>,
    incremental_creation_lock: Arc<Mutex<()>>,
    configured_start_scheduled: Arc<AtomicBool>,
    playback_probe_sources: Arc<StdMutex<HashSet<String>>>,
    /// Per-source failure cooldown for playback-triggered probes so repeated HTTP Range
    /// requests on a broken STRM never spin up infinite jobs and ffprobe processes.
    playback_probe_cooldowns: CooldownMap,
    /// Per-host rate-limit cooldown shared across bulk and playback probes.
    host_cooldowns: CooldownMap,
    /// Serializes playback-triggered probes so a burst of plays adds at most one extra plugin
    /// process to whatever bulk job is running.
    playback_probe_slot: Arc<Semaphore>,
    cancellations: CancelRegistry,
    resources: ResourceMetrics,
}

impl StrmProbeService {
    pub fn new(database: Database, plugins: PluginService) -> Self {
        Self {
            database,
            plugins,
            operations: Arc::new(Mutex::new(HashMap::new())),
            global: Arc::new(Semaphore::new(MAX_GLOBAL_STRM_PROBES)),
            incremental_creation_lock: Arc::new(Mutex::new(())),
            configured_start_scheduled: Arc::new(AtomicBool::new(false)),
            playback_probe_sources: Arc::new(StdMutex::new(HashSet::new())),
            playback_probe_cooldowns: CooldownMap::new(1024),
            host_cooldowns: CooldownMap::new(256),
            playback_probe_slot: Arc::new(Semaphore::new(1)),
            cancellations: CancelRegistry::new(),
            resources: ResourceMetrics::new(),
        }
    }

    pub fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.resources = resources;
        self
    }

    pub async fn create_jobs(
        &self,
        library_ids: &[LibraryId],
        options: StrmProbeOptions,
    ) -> Result<Vec<StrmProbeJob>, StrmProbeError> {
        let _creation_guard = self.incremental_creation_lock.lock().await;
        if library_ids.is_empty() || library_ids.len() > MAX_LIBRARY_COUNT {
            return Err(StrmProbeError::InvalidLibraryCount);
        }
        if !(1..=MAX_CONCURRENCY).contains(&options.concurrency) {
            return Err(StrmProbeError::InvalidConcurrency);
        }
        if !(MIN_STRM_THUMBNAIL_POSITION_PERCENT..=MAX_STRM_THUMBNAIL_POSITION_PERCENT)
            .contains(&options.thumbnail_position_percent)
        {
            return Err(StrmProbeError::InvalidThumbnailPosition);
        }
        if self.database.has_active_bulk_strm_probe_jobs().await? {
            return Err(StrmProbeError::AlreadyActive);
        }
        let mut unique_ids = HashSet::new();
        let mut unique_library_ids = Vec::with_capacity(library_ids.len());
        for library_id in library_ids {
            let library_id = library_id.to_string();
            if !unique_ids.insert(library_id.clone()) {
                continue;
            }
            unique_library_ids.push(library_id);
        }
        let source_counts = self
            .database
            .list_strm_media_source_counts_for_libraries(&unique_library_ids)
            .await?;
        let mut libraries = Vec::with_capacity(unique_library_ids.len());
        for library_id in unique_library_ids {
            let Some(total_count) = source_counts.get(&library_id).copied() else {
                return Err(StrmProbeError::LibraryNotFound);
            };
            libraries.push((library_id, total_count));
        }
        if libraries.is_empty() {
            return Err(StrmProbeError::InvalidLibraryCount);
        }
        let operation_id = Uuid::now_v7().to_string();
        let mut jobs = Vec::with_capacity(libraries.len());
        for (library_id, total_count) in libraries {
            jobs.push(
                self.create_job_record(
                    &operation_id,
                    &library_id,
                    ProbeJobTarget::default(),
                    total_count,
                    options,
                )
                .await?,
            );
        }
        Ok(jobs)
    }

    pub async fn create_configured_incremental_job(
        &self,
        scan_job_id: &str,
        library_id: LibraryId,
    ) -> Result<Option<StrmProbeJob>, StrmProbeError> {
        let Some(settings) = self.plugins.enabled_media_info_settings().await? else {
            return Ok(None);
        };
        if !settings.library_ids.contains(&library_id)
            || (!settings.media_info_enabled && !settings.thumbnail_enabled)
        {
            return Ok(None);
        }
        let library_id_text = library_id.to_string();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(StrmProbeError::LibraryNotFound)?;
        let global_strategy = self.database.media_strategy_settings().await?;
        let thumbnail_mode = ThumbnailScrapingMode::from_strategy_json(
            library.media_strategy_json.as_deref(),
            global_strategy.as_deref(),
        );
        if !settings.media_info_enabled
            && (!settings.thumbnail_enabled || !thumbnail_mode.allows_screenshots())
        {
            return Ok(None);
        }
        if !library.is_enabled {
            return Ok(None);
        }
        let _creation_guard = self.incremental_creation_lock.lock().await;
        if self.database.has_active_bulk_strm_probe_jobs().await? {
            return Err(StrmProbeError::AlreadyActive);
        }
        let total_count = self
            .database
            .count_strm_media_sources_for_incremental_scan(scan_job_id)
            .await?;
        if total_count == 0 {
            return Ok(None);
        }
        let operation_id = Uuid::now_v7().to_string();
        let job = self
            .create_job_record(
                &operation_id,
                &library_id_text,
                ProbeJobTarget {
                    scan_job_id: Some(scan_job_id),
                    ..ProbeJobTarget::default()
                },
                total_count,
                StrmProbeOptions::from_media_info_settings(&settings),
            )
            .await?;
        Ok(Some(job))
    }

    async fn create_job_record(
        &self,
        operation_id: &str,
        library_id: &str,
        target: ProbeJobTarget<'_>,
        total_count: i64,
        options: StrmProbeOptions,
    ) -> Result<StrmProbeJob, StrmProbeError> {
        let id = Uuid::now_v7().to_string();
        self.database
            .create_strm_probe_job(crate::storage::NewStrmProbeJob {
                id: &id,
                operation_id,
                library_id,
                concurrency: options.concurrency,
                include_ready: options.include_ready,
                write_sidecars: options.write_sidecars,
                media_info_enabled: options.media_info_enabled,
                thumbnail_enabled: options.thumbnail_enabled,
                thumbnail_position_percent: options.thumbnail_position_percent,
                target_scan_job_id: target.scan_job_id,
                target_source_id: target.source_id,
                target_user_agent: target.user_agent,
                total_count,
            })
            .await?;
        let job = self
            .database
            .find_strm_probe_job(&id)
            .await?
            .ok_or(StrmProbeError::JobNotFound)?;
        Ok(strm_probe_job(job))
    }

    pub fn schedule_playback_probe(
        &self,
        item_id: &str,
        source_id: &str,
        user_agent: Option<&str>,
    ) -> bool {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let now = Instant::now();
        if self.playback_probe_cooldowns.is_active(source_id, now) {
            return false;
        }
        let Ok(mut pending_sources) = self.playback_probe_sources.lock() else {
            return false;
        };
        if pending_sources.len() >= MAX_PENDING_PLAYBACK_PROBES
            || !pending_sources.insert(source_id.to_owned())
        {
            return false;
        }
        drop(pending_sources);

        let service = self.clone();
        let item_id = item_id.to_owned();
        let source_id = source_id.to_owned();
        // Keep the exact client UA bytes: providers that bind a link to the UA compare it as-is.
        let user_agent = user_agent
            .filter(|value| crate::application::plugins::valid_media_probe_user_agent(value))
            .map(str::to_owned);
        runtime.spawn(async move {
            let run_service = service.clone();
            let run_item_id = item_id.clone();
            let run_source_id = source_id.clone();
            let panic_source_id = source_id.clone();
            run_supervised_job(
                "strm_playback_probe",
                &source_id,
                async move {
                    let result = async {
                        // Playback is the strongest interest signal, so this probe does not queue
                        // behind a bulk job. One slot keeps a burst of plays to at most one extra
                        // plugin process next to whatever scheduled or incremental job is running.
                        let Ok(_slot) = run_service
                            .playback_probe_slot
                            .clone()
                            .acquire_owned()
                            .await
                        else {
                            return Ok(());
                        };
                        if let Some(job_id) = run_service
                            .enqueue_playback_probe(
                                &run_item_id,
                                &run_source_id,
                                user_agent.as_deref(),
                            )
                            .await?
                        {
                            run_service.run(&job_id).await?;
                        }
                        Ok::<(), StrmProbeError>(())
                    }
                    .await;
                    if result.is_err() {
                        tracing::debug!(
                            event = "playback_strm_probe_not_completed",
                            "playback-triggered STRM metadata probe did not complete"
                        );
                    }
                },
                move |_reason| async move {
                    tracing::error!(
                        source_id = %panic_source_id,
                        "playback-triggered STRM metadata probe panicked"
                    );
                },
            )
            .await;
            if let Ok(mut pending_sources) = service.playback_probe_sources.lock() {
                pending_sources.remove(&source_id);
            }
        });
        true
    }

    /// Queues the single-source probe for a played item.
    ///
    /// A bulk job never blocks this path: the source the user just played is probed right away,
    /// independently of the scheduled and incremental scopes. The plugin's library selection
    /// stays the scope of those bulk jobs; playback only requires the plugin to be installed and
    /// enabled, media-info extraction to be on, the library to be enabled, and the source to
    /// still lack media information.
    async fn enqueue_playback_probe(
        &self,
        item_id: &str,
        source_id: &str,
        user_agent: Option<&str>,
    ) -> Result<Option<String>, StrmProbeError> {
        let creation_guard = self.incremental_creation_lock.lock().await;
        let Some((library_id, settings)) = self
            .playback_probe_settings_for_source(item_id, source_id)
            .await?
        else {
            drop(creation_guard);
            return Ok(None);
        };

        let operation_id = Uuid::now_v7().to_string();
        let job = self
            .create_job_record(
                &operation_id,
                &library_id,
                ProbeJobTarget {
                    source_id: Some(source_id),
                    user_agent,
                    ..ProbeJobTarget::default()
                },
                1,
                StrmProbeOptions {
                    concurrency: 1,
                    include_ready: false,
                    write_sidecars: settings.write_sidecars,
                    media_info_enabled: true,
                    thumbnail_enabled: false,
                    thumbnail_position_percent: settings.thumbnail_position_percent,
                },
            )
            .await?;
        drop(creation_guard);
        Ok(Some(job.id))
    }

    async fn playback_probe_settings_for_source(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<Option<(String, crate::application::plugins::MediaInfoSettings)>, StrmProbeError>
    {
        let Some(library_id) = self.database.find_item_library_id(item_id).await? else {
            return Ok(None);
        };
        let Some(settings) = self.plugins.enabled_media_info_settings().await? else {
            return Ok(None);
        };
        // The plugin's library selection scopes the scheduled and incremental jobs; playback
        // probes the one source the user actually started, in whichever library it lives.
        if !settings.media_info_enabled {
            return Ok(None);
        }
        let Some(library) = self.database.find_library(&library_id).await? else {
            return Ok(None);
        };
        if !library.is_enabled {
            return Ok(None);
        }
        if !self
            .database
            .media_source_belongs_to_item(source_id, item_id)
            .await?
        {
            return Ok(None);
        }
        let Some(source) = self
            .database
            .find_strm_media_source_for_library(&library_id, source_id)
            .await?
        else {
            return Ok(None);
        };
        let target_probeable = source.external_url.as_deref().is_some_and(|target| {
            validate_remote_media_url(target)
                && matches!(
                    classify_strm_target(target).kind,
                    StrmTargetKind::Url | StrmTargetKind::Path | StrmTargetKind::Ftp
                )
        });
        if source.has_media_info || !target_probeable {
            return Ok(None);
        }
        Ok(Some((library_id, settings)))
    }

    pub async fn create_configured_jobs(&self) -> Result<Vec<StrmProbeJob>, StrmProbeError> {
        let Some(settings) = self.plugins.enabled_media_info_settings().await? else {
            return Ok(Vec::new());
        };
        let configured_library_ids = settings
            .library_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let source_counts = self
            .database
            .list_strm_media_source_counts_for_libraries(&configured_library_ids)
            .await?;
        if configured_library_ids
            .iter()
            .any(|library_id| !source_counts.contains_key(library_id))
        {
            return Err(StrmProbeError::LibraryNotFound);
        }
        let options = StrmProbeOptions::from_media_info_settings(&settings);
        let selected_library_ids = settings
            .library_ids
            .into_iter()
            .filter(|library_id| {
                source_counts
                    .get(&library_id.to_string())
                    .is_some_and(|count| *count > 0)
            })
            .collect::<Vec<_>>();
        if selected_library_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.create_jobs(&selected_library_ids, options).await
    }

    pub async fn cancel_active_jobs(&self) -> Result<(), StrmProbeError> {
        for job_id in self.database.list_active_strm_probe_job_ids().await? {
            self.database.request_strm_probe_job_cancel(&job_id).await?;
            self.cancellations.cancel(&job_id);
        }
        Ok(())
    }

    pub fn schedule_configured_jobs_when_available(&self) {
        if self.configured_start_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                match service.create_configured_jobs().await {
                    Ok(jobs) => {
                        service
                            .configured_start_scheduled
                            .store(false, Ordering::Release);
                        for job in jobs {
                            let worker = service.clone();
                            let run_job_id = job.id.clone();
                            let panic_database = service.database.clone();
                            let panic_job_id = job.id.clone();
                            spawn_supervised_job(
                                "strm_probe",
                                job.id,
                                None,
                                move |_cancel| async move {
                                    if let Err(error) = worker.run(&run_job_id).await {
                                        tracing::error!(
                                            job_id = %run_job_id,
                                            %error,
                                            "configured STRM probe job stopped"
                                        );
                                    }
                                },
                                move |_reason| async move {
                                    let _ = panic_database
                                        .finish_strm_probe_job(
                                            &panic_job_id,
                                            "FAILED",
                                            Some("STRM probe worker panicked"),
                                        )
                                        .await;
                                },
                            );
                        }
                        return;
                    }
                    Err(StrmProbeError::AlreadyActive) => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    Err(error) => {
                        service
                            .configured_start_scheduled
                            .store(false, Ordering::Release);
                        tracing::error!(%error, "configured STRM probe jobs could not be queued");
                        return;
                    }
                }
            }
        });
    }

    pub async fn run(&self, job_id: &str) -> Result<(), StrmProbeError> {
        let job = self
            .database
            .find_strm_probe_job(job_id)
            .await?
            .ok_or(StrmProbeError::JobNotFound)?;
        if job.status == "PENDING" && !self.database.claim_strm_probe_job(job_id).await? {
            return Ok(());
        }
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING") {
            self.cleanup_operation(&job.operation_id).await?;
            return Ok(());
        }
        let operation_id = job.operation_id.clone();
        let cancel_guard = self.cancellations.register(job.id.clone());
        let cancel_token = cancel_guard.token();
        let worker = self.clone();
        let panic_database = self.database.clone();
        let panic_job_id = job.id.clone();
        let supervised_job_id = job.id.clone();
        let result = run_supervised_result(
            "strm_probe",
            &supervised_job_id,
            async move { worker.run_claimed(job, cancel_token).await },
            move |_reason| async move {
                let _ = panic_database
                    .finish_strm_probe_job(
                        &panic_job_id,
                        "FAILED",
                        Some("STRM probe worker panicked"),
                    )
                    .await;
            },
        )
        .await;
        drop(cancel_guard);
        let cleanup_result = self.cleanup_operation(&operation_id).await;
        let run_result = match result {
            Ok(outcome) => outcome,
            Err(_) => Err(StrmProbeError::WorkerFailed),
        };
        match (run_result, cleanup_result) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    pub async fn active_job_ids(&self) -> Result<Vec<String>, StrmProbeError> {
        Ok(self.database.list_active_strm_probe_job_ids().await?)
    }

    pub async fn get(&self, job_id: &str) -> Result<StrmProbeJob, StrmProbeError> {
        self.database
            .find_strm_probe_job(job_id)
            .await?
            .map(strm_probe_job)
            .ok_or(StrmProbeError::JobNotFound)
    }

    pub async fn list(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StrmProbeJob>, StrmProbeError> {
        Ok(self
            .database
            .list_strm_probe_jobs(status, offset, limit)
            .await?
            .into_iter()
            .map(strm_probe_job)
            .collect())
    }

    pub async fn cancel(&self, job_id: &str) -> Result<(), StrmProbeError> {
        if self.database.find_strm_probe_job(job_id).await?.is_none() {
            return Err(StrmProbeError::JobNotFound);
        }
        self.database.request_strm_probe_job_cancel(job_id).await?;
        self.cancellations.cancel(job_id);
        Ok(())
    }

    pub async fn retry(&self, job_id: &str) -> Result<StrmProbeJob, StrmProbeError> {
        let job = self
            .database
            .find_strm_probe_job(job_id)
            .await?
            .ok_or(StrmProbeError::JobNotFound)?;
        if !matches!(job.status.as_str(), "FAILED" | "CANCELLED") {
            return Err(StrmProbeError::NotRetryable);
        }
        let library_id = job
            .library_id
            .parse::<LibraryId>()
            .map_err(|_| StrmProbeError::LibraryNotFound)?;
        let options = StrmProbeOptions {
            concurrency: job.concurrency,
            include_ready: job.include_ready,
            write_sidecars: job.write_sidecars,
            media_info_enabled: job.media_info_enabled,
            thumbnail_enabled: job.thumbnail_enabled,
            thumbnail_position_percent: job.thumbnail_position_percent,
        };
        let retry_scope = if let Some(source_id) = job.target_source_id.as_deref() {
            Some((
                ProbeJobTarget {
                    source_id: Some(source_id),
                    user_agent: job.target_user_agent.as_deref(),
                    ..ProbeJobTarget::default()
                },
                None,
            ))
        } else {
            job.target_scan_job_id.as_deref().map(|scan_job_id| {
                (
                    ProbeJobTarget {
                        scan_job_id: Some(scan_job_id),
                        ..ProbeJobTarget::default()
                    },
                    Some(scan_job_id),
                )
            })
        };
        if let Some((target, scan_job_id)) = retry_scope {
            let _creation_guard = self.incremental_creation_lock.lock().await;
            if self.database.has_active_bulk_strm_probe_jobs().await? {
                return Err(StrmProbeError::AlreadyActive);
            }
            let total_count = match scan_job_id {
                Some(scan_job_id) => {
                    self.database
                        .count_strm_media_sources_for_incremental_scan(scan_job_id)
                        .await?
                }
                None => 1,
            };
            let operation_id = Uuid::now_v7().to_string();
            self.create_job_record(
                &operation_id,
                &library_id.to_string(),
                target,
                total_count,
                options,
            )
            .await
        } else {
            self.create_jobs(&[library_id], options)
                .await?
                .into_iter()
                .next()
                .ok_or(StrmProbeError::JobNotFound)
        }
    }

    async fn run_claimed(
        &self,
        job: StoredStrmProbeJob,
        cancel_token: CancelToken,
    ) -> Result<(), StrmProbeError> {
        let library = self
            .database
            .find_library(&job.library_id)
            .await?
            .ok_or(StrmProbeError::LibraryNotFound)?;
        let global_strategy = self.database.media_strategy_settings().await?;
        let thumbnail_mode = ThumbnailScrapingMode::from_strategy_json(
            library.media_strategy_json.as_deref(),
            global_strategy.as_deref(),
        );
        let per_library = match usize::try_from(library.probe_concurrency) {
            Ok(value) => value.clamp(1, MAX_CONCURRENCY as usize),
            Err(_) => 1,
        };
        let requested = match usize::try_from(job.concurrency) {
            Ok(value) => value.clamp(1, MAX_CONCURRENCY as usize),
            Err(_) => 1,
        };
        let concurrency = self
            .resources
            .background_concurrency(per_library.min(requested).max(1))
            .await;
        let operation_semaphore = self
            .operation_semaphore(&job.operation_id, concurrency)
            .await;
        let mut pending: BoundedTaskPool<SourceOutcome> = BoundedTaskPool::new(concurrency);
        // A restarted RUNNING job re-enumerates sources. READY sources can be
        // skipped by probe_source, while failed/incomplete sources are retried;
        // restarting the counter keeps progress bounded by total_count.
        let mut processed = 0_i64;
        let mut failed = 0_usize;
        let mut cancelled = false;
        let mut after_source_id = None::<String>;
        let mut source_scope_pending = job.target_source_id.is_some();
        let mut progress = ProbeProgress::new(Instant::now());

        loop {
            let sources = if source_scope_pending {
                source_scope_pending = false;
                let Some(source_id) = job.target_source_id.as_deref() else {
                    continue;
                };
                self.database
                    .find_strm_media_source_for_library(&job.library_id, source_id)
                    .await?
                    .into_iter()
                    .collect()
            } else if job.target_source_id.is_some() {
                Vec::new()
            } else if let Some(scan_job_id) = job.target_scan_job_id.as_deref() {
                self.database
                    .list_strm_media_sources_for_incremental_scan_page(
                        scan_job_id,
                        after_source_id.as_deref(),
                        SOURCE_PAGE_SIZE,
                    )
                    .await?
            } else {
                self.database
                    .list_strm_media_sources_for_library_page(
                        &job.library_id,
                        after_source_id.as_deref(),
                        SOURCE_PAGE_SIZE,
                    )
                    .await?
            };
            let Some(last_source_id) = sources.last().map(|source| source.source_id.clone()) else {
                break;
            };
            after_source_id = Some(last_source_id);
            for source in sources {
                if cancel_token.is_cancelled() {
                    cancelled = true;
                    break;
                }
                progress.note_source_started();
                let now = Instant::now();
                if progress.should_check_cancel(now) {
                    let cancel_requested = self
                        .database
                        .strm_probe_job_cancel_requested(&job.id)
                        .await?;
                    progress.mark_cancel_checked(now);
                    if cancel_requested {
                        cancelled = true;
                        break;
                    }
                }
                while let Some(result) = pending.wait_for_slot().await {
                    let outcome = result.map_err(|_| StrmProbeError::WorkerFailed)?;
                    self.finish_probe_outcome(
                        &job,
                        outcome,
                        &mut failed,
                        &mut processed,
                        &mut progress,
                    )
                    .await?;
                }
                let service = self.clone();
                let semaphore = operation_semaphore.clone();
                let user_agent = job.target_user_agent.clone();
                let options = ProbeSourceOptions {
                    include_ready: job.target_source_id.is_none() && job.include_ready,
                    media_info_enabled: job.media_info_enabled,
                    thumbnail_enabled: job.thumbnail_enabled,
                    thumbnail_position_percent: job.thumbnail_position_percent,
                    thumbnail_mode,
                };
                pending.spawn(async move {
                    service
                        .probe_source(source, semaphore, options, user_agent)
                        .await
                });
            }
            if cancelled {
                break;
            }
        }
        while let Some(result) = pending.join_next().await {
            let outcome = result.map_err(|_| StrmProbeError::WorkerFailed)?;
            self.finish_probe_outcome(&job, outcome, &mut failed, &mut processed, &mut progress)
                .await?;
        }
        if progress.has_pending_progress() {
            self.flush_probe_progress(&job, processed, &mut progress)
                .await?;
        }
        if cancel_token.is_cancelled()
            || self
                .database
                .strm_probe_job_cancel_requested(&job.id)
                .await?
        {
            cancelled = true;
        }
        let (status, error) = if cancelled {
            ("CANCELLED", None)
        } else if failed > 0 {
            ("FAILED", Some(JOB_ERROR))
        } else {
            ("COMPLETED", None)
        };
        self.database
            .finish_strm_probe_job(&job.id, status, error)
            .await?;
        Ok(())
    }

    async fn operation_semaphore(
        &self,
        operation_id: &str,
        effective_concurrency: usize,
    ) -> Arc<Semaphore> {
        let mut operations = self.operations.lock().await;
        operations
            .entry(operation_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(effective_concurrency.max(1))))
            .clone()
    }

    async fn cleanup_operation(&self, operation_id: &str) -> Result<(), StrmProbeError> {
        if self
            .database
            .has_active_strm_probe_jobs_for_operation(operation_id)
            .await?
        {
            return Ok(());
        }
        self.operations.lock().await.remove(operation_id);
        Ok(())
    }

    async fn probe_source(
        &self,
        source: StoredStrmMediaSource,
        semaphore: Arc<Semaphore>,
        options: ProbeSourceOptions,
        user_agent: Option<String>,
    ) -> SourceOutcome {
        let relative_path = source.relative_path.clone();
        let target_kind = source.external_url.as_deref().map_or("none", |target| {
            target_kind_label(classify_strm_target(target).kind)
        });
        let started = Instant::now();
        let mut outcome = self
            .probe_source_inner(source, semaphore, options, user_agent.as_deref())
            .await;
        outcome.relative_path = relative_path;
        outcome.target_kind = target_kind;
        outcome.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        outcome
    }

    async fn probe_source_inner(
        &self,
        source: StoredStrmMediaSource,
        semaphore: Arc<Semaphore>,
        options: ProbeSourceOptions,
        user_agent: Option<&str>,
    ) -> SourceOutcome {
        let path = match safe_media_path(&source.root_path, &source.relative_path) {
            Ok(path) => path,
            Err(error) => {
                return SourceOutcome::failed(&source.source_id, "FAILED", error.to_string());
            }
        };
        let media_info_needed =
            options.media_info_enabled && (options.include_ready || !source.has_media_info);
        let thumbnail_enabled =
            options.thumbnail_enabled && options.thumbnail_mode.allows_screenshots();
        let thumbnail_needed = if thumbnail_enabled {
            let Ok(canonical_root) = fs::canonicalize(&source.root_path).await else {
                return SourceOutcome::failed(
                    &source.source_id,
                    "FAILED",
                    "STRM thumbnail path is outside the library root".to_owned(),
                );
            };
            let Some((expected_thumbnail, canonical_parent)) =
                safe_strm_thumbnail_target_with_root(&path, &canonical_root).await
            else {
                return SourceOutcome::failed(
                    &source.source_id,
                    "FAILED",
                    "STRM thumbnail path is outside the library root".to_owned(),
                );
            };
            if options.thumbnail_mode.prefers_screenshots() {
                !(source.has_strm_thumbnail
                    && usable_strm_thumbnail_with_root(
                        &expected_thumbnail,
                        &canonical_root,
                        &canonical_parent,
                        source.thumbnail_path.as_deref(),
                    )
                    .await
                    .is_some())
            } else {
                source.poster_fallback_required
                    && usable_strm_thumbnail_with_root(
                        &expected_thumbnail,
                        &canonical_root,
                        &canonical_parent,
                        source.thumbnail_path.as_deref(),
                    )
                    .await
                    .is_none()
            }
        } else {
            false
        };
        if !media_info_needed && !thumbnail_needed {
            return SourceOutcome::skipped(source.source_id, source.has_media_info);
        }
        let Some(url) = source.external_url else {
            return SourceOutcome::failed(
                &source.source_id,
                "FAILED",
                "STRM file has no stored target; rescan the library to read it again".to_owned(),
            );
        };
        if classify_strm_target(&url).kind == StrmTargetKind::Plugin {
            if media_info_needed && let Some(sha1) = source.content_sha1.as_deref() {
                let _op_permit = semaphore.clone().acquire_owned().await;
                let _global_permit = self.global.clone().acquire_owned().await;
                if let Ok(Some(result)) = self
                    .plugins
                    .probe_media_cache_only(sha1, source.source_size)
                    .await
                {
                    self.clear_playback_cooldown(&source.source_id);
                    let mut outcome = SourceOutcome::ready(
                        source.source_id,
                        source.item_id,
                        source.root_path,
                        path,
                        result,
                        media_info_needed,
                        false,
                    );
                    outcome.sidecar_context = Some(sidecar_context_for_target(&url));
                    return outcome;
                }
            }
            return SourceOutcome::skipped(source.source_id, source.has_media_info);
        }
        let url = match probe_target(&url, &source.root_path, &source.relative_path).await {
            Ok(target) => target,
            Err(message) => {
                return SourceOutcome::failed(&source.source_id, "FAILED", message.to_owned());
            }
        };
        if !validate_remote_media_url(&url) {
            return SourceOutcome::failed(
                &source.source_id,
                "FAILED",
                "STRM source URL is not allowed".to_owned(),
            );
        }
        let target_host = extract_url_host(&url);
        let result = self
            .run_probe_attempt_with_permits(
                &semaphore,
                target_host.as_deref(),
                HOST_RATE_LIMIT_COOLDOWN,
                HOST_SERVER_ERROR_BACKOFF,
                || {
                    self.plugins.probe_media_with_hints(
                        &url,
                        media_info_needed,
                        thumbnail_needed,
                        options.thumbnail_position_percent,
                        user_agent,
                        source.content_sha1.as_deref(),
                        source.source_size,
                    )
                },
            )
            .await;
        match result {
            Ok(result) => {
                self.clear_playback_cooldown(&source.source_id);
                let mut outcome = SourceOutcome::ready(
                    source.source_id,
                    source.item_id,
                    source.root_path,
                    path,
                    result,
                    media_info_needed,
                    thumbnail_needed,
                );
                outcome.sidecar_context = Some(sidecar_context_for_target(&url));
                outcome
            }
            Err(ProbeAttemptError::ConcurrencyUnavailable) => SourceOutcome::failed(
                &source.source_id,
                "FAILED",
                "STRM probe concurrency is unavailable".to_owned(),
            ),
            Err(ProbeAttemptError::Plugin(error)) => {
                self.record_playback_cooldown(&source.source_id, is_permanent_probe_error(&error));
                SourceOutcome::failed(&source.source_id, failure_status(&error), error.to_string())
            }
        }
    }

    async fn run_probe_attempt_with_permits<F, Fut, T>(
        &self,
        operation_semaphore: &Arc<Semaphore>,
        target_host: Option<&str>,
        rate_limit_backoff: Duration,
        server_error_backoff: Duration,
        mut execute: F,
    ) -> Result<T, ProbeAttemptError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, PluginServiceError>>,
    {
        let mut attempt = 0_usize;
        loop {
            if let Some(host) = target_host {
                self.wait_for_host_cooldown(host).await;
            }
            let permit = operation_semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ProbeAttemptError::ConcurrencyUnavailable)?;
            // Per-operation limits do not bound the server: many operations could each start a
            // full batch, so the shared budget is acquired as well.
            let global_permit = match self.global.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    drop(permit);
                    return Err(ProbeAttemptError::ConcurrencyUnavailable);
                }
            };
            // Another worker may have recorded a 429 cooldown while this task waited on the
            // semaphores; drop both permits before sleeping so healthy hosts keep making progress.
            if let Some(host) = target_host
                && self
                    .host_cooldowns
                    .remaining(host, MAX_HOST_COOLDOWN_WAIT)
                    .is_some()
            {
                drop(global_permit);
                drop(permit);
                continue;
            }
            let call_result = execute().await;
            // Release both permits before sleeping on 429/5xx backoff retries so one rate-limited
            // host never starves all global slots for healthy hosts.
            drop(global_permit);
            drop(permit);
            match call_result {
                Ok(output) => return Ok(output),
                Err(error) => {
                    let is_rate_limited = is_probe_rate_limited(&error);
                    let is_server_error = is_probe_server_error(&error);
                    if is_rate_limited && let Some(host) = target_host {
                        self.record_host_cooldown(host, rate_limit_backoff);
                    }
                    if attempt < MAX_TRANSIENT_PROBE_RETRIES && (is_rate_limited || is_server_error)
                    {
                        attempt += 1;
                        let backoff = if is_rate_limited {
                            rate_limit_backoff
                        } else {
                            server_error_backoff
                        };
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(ProbeAttemptError::Plugin(error));
                }
            }
        }
    }

    /// Persists a failed probe and logs why. The error text is already free of targets: plugin
    /// errors carry fixed messages and local errors are static strings.
    async fn record_probe_failure(
        &self,
        job: &StoredStrmProbeJob,
        context: &ProbeLogContext,
        source_id: &str,
        status: &str,
        error: &str,
    ) -> Result<(), StorageError> {
        tracing::warn!(
            job_id = %job.id,
            source_id,
            file = %context.relative_path,
            target_kind = context.target_kind,
            elapsed_ms = context.elapsed_ms,
            status,
            error,
            "STRM media probe failed"
        );
        self.database
            .mark_media_probe_failed(source_id, status, error)
            .await
    }

    async fn finish_source(
        &self,
        job: &StoredStrmProbeJob,
        outcome: SourceOutcome,
    ) -> Result<usize, StrmProbeError> {
        if outcome.skipped {
            if outcome.has_media_info {
                self.database
                    .mark_media_probe_ready(&outcome.source_id)
                    .await?;
            }
            return Ok(0);
        }
        let log_context = ProbeLogContext {
            relative_path: outcome.relative_path.clone(),
            target_kind: outcome.target_kind,
            elapsed_ms: outcome.elapsed_ms,
        };
        let Some(result) = outcome.result else {
            self.record_probe_failure(
                job,
                &log_context,
                &outcome.source_id,
                &outcome.failure_status,
                &outcome.error,
            )
            .await?;
            return Ok(1);
        };
        if outcome.media_info_needed {
            save_media_probe_result(
                &self.database,
                &outcome.source_id,
                &result.media,
                &[],
                &[],
                true,
            )
            .await?;
            let sidecar_result = if job.write_sidecars {
                write_media_info_sidecar_with_context(
                    &outcome.path,
                    &result.media,
                    outcome.sidecar_context,
                )
                .await
            } else {
                Ok(())
            };
            if let Err(error) = sidecar_result {
                self.record_probe_failure(
                    job,
                    &log_context,
                    &outcome.source_id,
                    "FAILED",
                    &format!("media info was saved but the mediainfo.json sidecar could not be written: {error}"),
                )
                .await?;
                return Ok(1);
            }
        }
        if outcome.thumbnail_needed {
            let Some(thumbnail) = result.thumbnail_jpeg.as_deref() else {
                self.record_probe_failure(
                    job,
                    &log_context,
                    &outcome.source_id,
                    "FAILED",
                    "plugin returned no thumbnail image although one was requested",
                )
                .await?;
                return Ok(1);
            };
            if !is_valid_jpeg(thumbnail) {
                self.record_probe_failure(
                    job,
                    &log_context,
                    &outcome.source_id,
                    "FAILED",
                    "plugin returned thumbnail data that is not a valid JPEG",
                )
                .await?;
                return Ok(1);
            }
            let _image_write_lock = acquire_image_write_lock(&outcome.item_id).await;
            let indexed_images = self.database.list_item_images(&outcome.item_id).await?;
            let target = match first_available_thumbnail_path(&outcome.path, &indexed_images) {
                Some(path) if safe_strm_thumbnail_target_path(&path, &outcome.root_path).await => {
                    path
                }
                _ => {
                    self.record_probe_failure(
                        job,
                        &log_context,
&outcome.source_id,
                        "FAILED",
                        "no safe thumbnail path next to the STRM file (invalid name or outside the library root)",
                    )
                    .await?;
                    return Ok(1);
                }
            };
            if let Err(error) = write_image_atomically(&target, thumbnail).await {
                self.record_probe_failure(
                    job,
                    &log_context,
                    &outcome.source_id,
                    "FAILED",
                    &format!("thumbnail could not be written next to the STRM file: {error}"),
                )
                .await?;
                return Ok(1);
            }
            let file_size =
                i64::try_from(thumbnail.len()).map_err(|_| StrmProbeError::WorkerFailed)?;
            let content_tag = hex_sha256(thumbnail);
            let dimensions = read_image_dimensions_from_bytes(thumbnail).await;
            let image_batch = strm_thumbnail_image_batch(
                &outcome.item_id,
                &target,
                file_size,
                dimensions.map(|(width, _)| width),
                dimensions.map(|(_, height)| height),
                &content_tag,
            );
            if let Err(error) = self
                .database
                .insert_item_images_batch_at_indices(&[image_batch])
                .await
            {
                self.record_probe_failure(
                    job,
                    &log_context,
                    &outcome.source_id,
                    "FAILED",
                    &format!(
                        "thumbnail was written but could not be registered in the database: {error}"
                    ),
                )
                .await?;
                return Ok(1);
            }
        }
        Ok(0)
    }

    async fn finish_probe_outcome(
        &self,
        job: &StoredStrmProbeJob,
        outcome: SourceOutcome,
        failed: &mut usize,
        processed: &mut i64,
        progress: &mut ProbeProgress,
    ) -> Result<(), StrmProbeError> {
        let next_cursor = outcome.source_id.clone();
        *failed += self.finish_source(job, outcome).await?;
        *processed += 1;
        let now = Instant::now();
        progress.record_completion(next_cursor);
        if progress.should_flush_progress(now) {
            self.flush_probe_progress(job, *processed, progress).await?;
        }
        Ok(())
    }

    async fn flush_probe_progress(
        &self,
        job: &StoredStrmProbeJob,
        processed: i64,
        progress: &mut ProbeProgress,
    ) -> Result<(), StrmProbeError> {
        if let Some(cursor) = progress.latest_cursor.as_deref() {
            self.database
                .update_strm_probe_job_progress(&job.id, Some(cursor), processed)
                .await?;
            progress.mark_progress_updated(Instant::now());
        }
        Ok(())
    }

    fn record_playback_cooldown(&self, source_id: &str, permanent: bool) {
        let duration = if permanent {
            PLAYBACK_PROBE_PERMANENT_COOLDOWN
        } else {
            PLAYBACK_PROBE_TRANSIENT_COOLDOWN
        };
        self.playback_probe_cooldowns
            .insert_deadline(source_id, duration, false);
    }

    fn clear_playback_cooldown(&self, source_id: &str) {
        self.playback_probe_cooldowns.clear(source_id);
    }

    fn record_host_cooldown(&self, host: &str, duration: Duration) {
        self.host_cooldowns.insert_deadline(host, duration, true);
    }

    async fn wait_for_host_cooldown(&self, host: &str) {
        if let Some(duration) = self.host_cooldowns.remaining(host, MAX_HOST_COOLDOWN_WAIT) {
            tokio::time::sleep(duration).await;
        }
    }
}

fn extract_url_host(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()))
}

fn is_probe_rate_limited(error: &PluginServiceError) -> bool {
    matches!(
        error,
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. })
            if code == "MEDIA_PROBE_HTTP_429"
    )
}

fn is_probe_server_error(error: &PluginServiceError) -> bool {
    matches!(
        error,
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. })
            if code == "MEDIA_PROBE_HTTP_5XX"
    )
}

fn is_permanent_probe_error(error: &PluginServiceError) -> bool {
    matches!(
        error,
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. })
            if matches!(
                code.as_str(),
                "MEDIA_PROBE_HTTP_401"
                    | "MEDIA_PROBE_HTTP_403"
                    | "MEDIA_PROBE_HTTP_404"
                    | "MEDIA_PROBE_INVALID_URL"
                    | "MEDIA_PROBE_UNSUPPORTED_PROTOCOL"
                    | "MEDIA_PROBE_INVALID_MEDIA"
            )
    )
}

struct ProbeProgress {
    cancel_check: ProgressThrottle,
    progress_flush: ProgressThrottle,
    latest_cursor: Option<String>,
}

impl ProbeProgress {
    fn new(now: Instant) -> Self {
        Self {
            cancel_check: ProgressThrottle::new_due_at(
                CANCEL_CHECK_EVERY,
                PROGRESS_UPDATE_INTERVAL,
                now,
            ),
            progress_flush: ProgressThrottle::new_at(
                PROGRESS_UPDATE_EVERY,
                PROGRESS_UPDATE_INTERVAL,
                now,
            ),
            latest_cursor: None,
        }
    }

    fn note_source_started(&mut self) {
        self.cancel_check.record();
    }

    fn should_check_cancel(&self, now: Instant) -> bool {
        self.cancel_check.should_flush_at(now)
    }

    fn mark_cancel_checked(&mut self, now: Instant) {
        self.cancel_check.mark_flushed_at(now);
    }

    fn record_completion(&mut self, cursor: String) {
        self.progress_flush.record();
        self.latest_cursor = Some(cursor);
    }

    fn should_flush_progress(&self, now: Instant) -> bool {
        self.progress_flush.should_flush_at(now)
    }

    fn mark_progress_updated(&mut self, now: Instant) {
        self.progress_flush.mark_flushed_at(now);
    }

    fn has_pending_progress(&self) -> bool {
        self.progress_flush.has_pending()
    }
}

fn is_valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes.len() <= MAX_STRM_THUMBNAIL_BYTES
        && bytes.starts_with(&[0xff, 0xd8])
        && bytes.ends_with(&[0xff, 0xd9])
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn strm_thumbnail_path(path: &Path) -> Option<PathBuf> {
    canonical_thumbnail_path(path)
}

fn strm_thumbnail_image_batch(
    item_id: &str,
    target: &Path,
    file_size: i64,
    width: Option<i32>,
    height: Option<i32>,
    content_tag: &str,
) -> ItemImageBatchInsert {
    let local_path = target.to_string_lossy().into_owned();
    let images = ["POSTER", "THUMB"]
        .into_iter()
        .map(|image_type| ItemImageInsert {
            image_type: image_type.to_owned(),
            image_index: 0,
            local_path: local_path.clone(),
            file_size,
            width,
            height,
            content_tag: content_tag.to_owned(),
            source: "STRM_FFMPEG".to_owned(),
            source_url: None,
        })
        .collect();
    ItemImageBatchInsert {
        item_id: item_id.to_owned(),
        images,
        clear_poster_fallback: true,
    }
}

#[derive(Debug)]
enum ProbeAttemptError {
    ConcurrencyUnavailable,
    Plugin(PluginServiceError),
}

async fn safe_strm_thumbnail_target_with_root(
    media_path: &Path,
    canonical_root: &Path,
) -> Option<(PathBuf, PathBuf)> {
    let target = strm_thumbnail_path(media_path)?;
    let parent = target.parent()?;
    let canonical_parent = fs::canonicalize(parent).await.ok()?;
    canonical_parent
        .starts_with(canonical_root)
        .then_some((target, canonical_parent))
}

async fn safe_strm_thumbnail_target_path(target: &Path, root_path: &str) -> bool {
    let Ok(root) = fs::canonicalize(root_path).await else {
        return false;
    };
    let Some(parent) = target.parent() else {
        return false;
    };
    let Ok(canonical_parent) = fs::canonicalize(parent).await else {
        return false;
    };
    canonical_parent.starts_with(root)
}

#[cfg(test)]
async fn usable_strm_thumbnail(
    media_path: &Path,
    root_path: &str,
    registered_path: Option<&str>,
) -> Option<PathBuf> {
    let canonical_root = fs::canonicalize(root_path).await.ok()?;
    let (expected_thumbnail, canonical_parent) =
        safe_strm_thumbnail_target_with_root(media_path, &canonical_root).await?;
    usable_strm_thumbnail_with_root(
        &expected_thumbnail,
        &canonical_root,
        &canonical_parent,
        registered_path,
    )
    .await
}

async fn usable_strm_thumbnail_with_root(
    expected_thumbnail: &Path,
    canonical_root: &Path,
    canonical_parent: &Path,
    registered_path: Option<&str>,
) -> Option<PathBuf> {
    let expected_name = expected_thumbnail.file_name()?;
    let canonical_expected = canonical_parent.join(expected_name);
    let mut candidates = Vec::with_capacity(2);
    if let Some(registered_path) = registered_path {
        let registered = PathBuf::from(registered_path);
        if registered != expected_thumbnail && registered != canonical_expected {
            candidates.push((registered, false));
        }
    }
    candidates.push((expected_thumbnail.to_path_buf(), true));

    for (candidate, is_expected) in candidates {
        let Ok(metadata) = fs::symlink_metadata(&candidate).await else {
            continue;
        };
        let file_type = metadata.file_type();
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let size = metadata.len();
        if size < 4 || size > MAX_STRM_THUMBNAIL_BYTES as u64 {
            continue;
        }
        let canonical = if is_expected {
            canonical_expected.clone()
        } else if candidate.parent() == expected_thumbnail.parent()
            || candidate.parent() == Some(canonical_parent)
        {
            let Some(file_name) = candidate.file_name() else {
                continue;
            };
            canonical_parent.join(file_name)
        } else {
            let Ok(canonical) = fs::canonicalize(&candidate).await else {
                continue;
            };
            if !canonical.starts_with(canonical_root) {
                continue;
            }
            canonical
        };
        if has_valid_jpeg_markers(&canonical).await {
            return Some(canonical);
        }
    }
    None
}

async fn has_valid_jpeg_markers(path: &Path) -> bool {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || has_valid_jpeg_markers_sync(&path))
        .await
        .unwrap_or(false)
}

fn has_valid_jpeg_markers_sync(path: &Path) -> bool {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let size = metadata.len();
    if size < 4 || size > MAX_STRM_THUMBNAIL_BYTES as u64 {
        return false;
    }
    let mut head = [0_u8; 2];
    if file.read_exact(&mut head).is_err() || head != [0xff, 0xd8] {
        return false;
    }
    if file.seek(SeekFrom::End(-2)).is_err() {
        return false;
    }
    let mut tail = [0_u8; 2];
    file.read_exact(&mut tail).is_ok() && tail == [0xff, 0xd9]
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrmProbeJob {
    pub id: String,
    pub operation_id: String,
    pub library_id: String,
    pub status: String,
    pub concurrency: i64,
    pub include_ready: bool,
    pub write_sidecars: bool,
    pub media_info_enabled: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_position_percent: i64,
    pub cursor: Option<String>,
    pub processed_count: i64,
    pub total_count: i64,
    pub cancel_requested: bool,
    pub error: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

fn strm_probe_job(job: StoredStrmProbeJob) -> StrmProbeJob {
    StrmProbeJob {
        id: job.id,
        operation_id: job.operation_id,
        library_id: job.library_id,
        status: job.status,
        concurrency: job.concurrency,
        include_ready: job.include_ready,
        write_sidecars: job.write_sidecars,
        media_info_enabled: job.media_info_enabled,
        thumbnail_enabled: job.thumbnail_enabled,
        thumbnail_position_percent: job.thumbnail_position_percent,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn probe_target_resolves_relative_paths_and_rejects_unreadable_protocols() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("lib");
        tokio::fs::create_dir_all(root.join("nested"))
            .await
            .expect("dirs");
        tokio::fs::write(root.join("movie.mkv"), b"x")
            .await
            .expect("media");
        tokio::fs::write(root.join("nested/a.strm"), b"../movie.mkv")
            .await
            .expect("strm");
        let root_str = root.to_str().expect("utf8");

        let resolved = super::probe_target("../movie.mkv", root_str, "nested/a.strm").await;
        assert_eq!(
            resolved.map(std::path::PathBuf::from),
            Ok(root.join("movie.mkv").canonicalize().expect("canonical"))
        );
        assert_eq!(
            super::probe_target("https://h/v.mkv", root_str, "nested/a.strm").await,
            Ok("https://h/v.mkv".to_owned())
        );
        assert!(
            super::probe_target("smb://nas/v.mkv", root_str, "nested/a.strm")
                .await
                .is_err()
        );
        assert!(
            super::probe_target("magnet:?xt=1", root_str, "nested/a.strm")
                .await
                .is_err()
        );
        assert!(
            super::probe_target("missing.mkv", root_str, "nested/a.strm")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn completed_operation_is_removed_from_registry() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);
        assert_eq!(
            service.global.available_permits(),
            super::MAX_GLOBAL_STRM_PROBES,
            "the service must start with one shared probe budget"
        );
        service
            .operations
            .lock()
            .await
            .insert("operation".to_owned(), Arc::new(Semaphore::new(1)));

        service
            .cleanup_operation("operation")
            .await
            .expect("cleanup operation");

        assert!(service.operations.lock().await.is_empty());
        database.close().await;
    }

    #[tokio::test]
    async fn retrying_scan_scoped_job_waits_for_strm_job_creation_lock() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await
            .expect("library");
        let scan_job_id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'INCREMENTAL_SCAN', 'COMPLETED', 'retry-generation', 'IDLE')",
        )
        .bind(&scan_job_id)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await
        .expect("scan job");
        sqlx::query(
            "INSERT INTO strm_probe_jobs
             (id, operation_id, library_id, status, concurrency, target_scan_job_id)
             VALUES ('failed-retry', 'failed-operation', ?, 'FAILED', 1, ?)",
        )
        .bind(library.id.to_string())
        .bind(scan_job_id)
        .execute(database.pool())
        .await
        .expect("failed STRM job");

        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);
        let creation_guard = service.incremental_creation_lock.lock().await;
        let retry_service = service.clone();
        let mut retry_task = tokio::spawn(async move { retry_service.retry("failed-retry").await });

        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut retry_task)
                .await
                .is_err(),
            "scan-scoped retries must wait for the shared STRM job creation lock"
        );

        drop(creation_guard);
        let retried_job = retry_task
            .await
            .expect("retry task")
            .expect("retry STRM job");
        assert_eq!(retried_job.status, "PENDING");
        database.close().await;
    }

    #[tokio::test]
    async fn create_jobs_reads_selected_libraries_and_counts_in_one_batch() {
        const LIBRARY_COUNT: usize = MAX_LIBRARY_COUNT;

        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let library_ids = (0..LIBRARY_COUNT)
            .map(|_| Uuid::now_v7().to_string())
            .collect::<Vec<_>>();
        for library_id in &library_ids {
            sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
                .bind(library_id)
                .bind(library_id)
                .execute(database.pool())
                .await
                .expect("library");
        }
        let library_ids = library_ids
            .iter()
            .map(|library_id| library_id.parse::<LibraryId>().expect("library id"))
            .collect::<Vec<_>>();
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);

        database.reset_query_count();
        let jobs = service
            .create_jobs(
                &library_ids,
                StrmProbeOptions {
                    concurrency: 1,
                    include_ready: false,
                    write_sidecars: false,
                    media_info_enabled: true,
                    thumbnail_enabled: false,
                    thumbnail_position_percent: 30,
                },
            )
            .await
            .expect("STRM jobs");

        assert_eq!(jobs.len(), LIBRARY_COUNT);
        assert_eq!(database.query_count(), 131);
        database.close().await;
    }

    #[tokio::test]
    async fn create_jobs_rejects_a_missing_library_after_batch_lookup() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);

        let error = service
            .create_jobs(
                &[Uuid::now_v7()
                    .to_string()
                    .parse::<LibraryId>()
                    .expect("library id")],
                StrmProbeOptions {
                    concurrency: 1,
                    include_ready: false,
                    write_sidecars: false,
                    media_info_enabled: true,
                    thumbnail_enabled: false,
                    thumbnail_position_percent: 30,
                },
            )
            .await
            .expect_err("missing library should be rejected");
        assert!(matches!(error, StrmProbeError::LibraryNotFound));
        database.close().await;
    }

    #[tokio::test]
    async fn operation_semaphore_uses_the_effective_worker_limit() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);
        let effective_limit: usize = 2;

        let semaphore = service
            .operation_semaphore("operation", effective_limit)
            .await;

        assert_eq!(semaphore.available_permits(), effective_limit);
        database.close().await;
    }

    #[tokio::test]
    async fn failed_probe_outcome_names_the_file_target_kind_and_reason() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let root = temp_dir.path().join("library");
        tokio::fs::create_dir_all(&root)
            .await
            .expect("library root");
        tokio::fs::write(root.join("Movie.strm"), b"gone.mkv")
            .await
            .expect("strm file");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let plugins = PluginService::new(database.clone(), config.config_dir.clone());
        let service = StrmProbeService::new(database.clone(), plugins);

        let outcome = service
            .probe_source(
                StoredStrmMediaSource {
                    source_id: "source-1".to_owned(),
                    item_id: "item-1".to_owned(),
                    poster_fallback_required: false,
                    has_media_info: false,
                    external_url: Some("gone.mkv".to_owned()),
                    content_sha1: None,
                    source_size: None,
                    root_path: root.to_string_lossy().into_owned(),
                    relative_path: "Movie.strm".to_owned(),
                    thumbnail_path: None,
                    has_strm_thumbnail: false,
                },
                Arc::new(Semaphore::new(1)),
                ProbeSourceOptions {
                    include_ready: false,
                    media_info_enabled: true,
                    thumbnail_enabled: false,
                    thumbnail_position_percent: 30,
                    thumbnail_mode: ThumbnailScrapingMode::default(),
                },
                None,
            )
            .await;

        assert_eq!(outcome.relative_path, "Movie.strm");
        assert_eq!(outcome.target_kind, "local_path");
        assert_eq!(outcome.failure_status, "FAILED");
        assert_eq!(outcome.error, "STRM local target is missing or not a file");
        database.close().await;
    }

    #[test]
    fn probe_progress_batches_updates_and_cancel_checks() {
        let start = Instant::now();
        let mut progress = ProbeProgress::new(start);

        assert!(progress.should_check_cancel(start));
        progress.mark_cancel_checked(start);
        assert!(!progress.should_check_cancel(start));

        for index in 0..(PROGRESS_UPDATE_EVERY - 1) {
            progress.record_completion(format!("source-{index}"));
            assert!(!progress.should_flush_progress(start));
        }
        progress.record_completion("source-last".to_owned());
        assert!(progress.should_flush_progress(start));
        progress.mark_progress_updated(start);
        assert!(!progress.should_flush_progress(start));
        assert!(!progress.has_pending_progress());

        let later = start + PROGRESS_UPDATE_INTERVAL;
        progress.record_completion("source-timed".to_owned());
        assert!(progress.should_flush_progress(later));
        assert!(progress.has_pending_progress());

        for _ in 0..(CANCEL_CHECK_EVERY - 1) {
            progress.note_source_started();
        }
        assert!(!progress.should_check_cancel(start));
        progress.note_source_started();
        assert!(progress.should_check_cancel(start));
    }

    #[test]
    fn generated_strm_thumbnail_uses_a_dedicated_suffix() {
        assert_eq!(
            strm_thumbnail_path(Path::new("/library/Example.S01E01.strm")),
            Some(PathBuf::from("/library/Example.S01E01-thumbnail.jpg"))
        );
    }

    #[test]
    fn strm_thumbnail_image_batch_registers_both_types_and_clears_fallback() {
        let batch = strm_thumbnail_image_batch(
            "item-1",
            Path::new("/library/Example-thumbnail.jpg"),
            128,
            Some(1280),
            Some(720),
            "sha256",
        );

        assert_eq!(batch.item_id, "item-1");
        assert!(batch.clear_poster_fallback);
        assert_eq!(
            batch
                .images
                .iter()
                .map(|image| image.image_type.as_str())
                .collect::<Vec<_>>(),
            vec!["POSTER", "THUMB"]
        );
        assert!(
            batch
                .images
                .iter()
                .all(|image| image.local_path == "/library/Example-thumbnail.jpg")
        );
    }

    #[tokio::test]
    async fn semaphore_permits_are_released_before_cooldown_and_429_backoff_sleeps() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse().expect("test address"),
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await.expect("database");
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config.config_dir.clone(),
        );
        let mut service = StrmProbeService::new(database.clone(), plugins);
        // Restrict global slots to 1 so holding a slot across sleep would starve a healthy host.
        service.global = Arc::new(Semaphore::new(1));
        let operation_sem = Arc::new(Semaphore::new(1));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (entered_backoff_tx, entered_backoff_rx) = tokio::sync::oneshot::channel();
        let entered_backoff_tx = Arc::new(StdMutex::new(Some(entered_backoff_tx)));

        let backoff_service = service.clone();
        let backoff_op = Arc::clone(&operation_sem);
        let backoff_attempts = Arc::clone(&attempts);
        let rate_limited_task = tokio::spawn(async move {
            backoff_service
                .run_probe_attempt_with_permits(
                    &backoff_op,
                    Some("throttled.example.invalid"),
                    Duration::from_millis(250),
                    Duration::from_millis(50),
                    || {
                        let attempt = backoff_attempts.fetch_add(1, Ordering::AcqRel);
                        let notify = Arc::clone(&entered_backoff_tx);
                        async move {
                            if attempt == 0 {
                                if let Some(tx) = notify.lock().expect("lock").take() {
                                    let _ = tx.send(());
                                }
                                Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                                    code: "MEDIA_PROBE_HTTP_429".to_owned(),
                                    message: "rate limited".to_owned(),
                                }))
                            } else {
                                Ok("retried-ok")
                            }
                        }
                    },
                )
                .await
        });

        entered_backoff_rx.await.expect("first attempt ran");
        // Yield briefly so the rate-limited task drops both permits and enters its 250ms backoff sleep.
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            service.global.available_permits(),
            1,
            "global permit must be released before 429 backoff sleep"
        );
        assert_eq!(
            operation_sem.available_permits(),
            1,
            "operation permit must be released before 429 backoff sleep"
        );

        // A healthy host must be able to acquire both slots and finish immediately while the
        // throttled host is sleeping in backoff.
        let healthy = tokio::time::timeout(
            Duration::from_millis(100),
            service.run_probe_attempt_with_permits(
                &operation_sem,
                Some("healthy.example.invalid"),
                Duration::from_millis(250),
                Duration::from_millis(50),
                || async { Ok::<_, PluginServiceError>("healthy-ok") },
            ),
        )
        .await
        .expect("healthy host must not be starved by throttled host")
        .expect("healthy probe should succeed");
        assert_eq!(healthy, "healthy-ok");

        let retried = rate_limited_task
            .await
            .expect("retry task join")
            .expect("rate-limited host should succeed on retry");
        assert_eq!(retried, "retried-ok");
        assert_eq!(attempts.load(Ordering::Acquire), 2);
        database.close().await;
    }

    #[tokio::test]
    async fn usable_strm_thumbnail_checks_4_byte_jpeg_markers_without_full_read() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let root = temp_dir.path().join("lib");
        tokio::fs::create_dir_all(&root).await.expect("root");
        let strm_path = root.join("Movie.strm");
        tokio::fs::write(&strm_path, b"https://example.invalid/v.mkv")
            .await
            .expect("strm");
        let thumb_path = root.join("Movie-thumbnail.jpg");

        // Large valid JPEG (2 MiB payload between SOI and EOI markers).
        let mut large_jpeg = vec![0x42_u8; 2 * 1024 * 1024];
        large_jpeg[0] = 0xff;
        large_jpeg[1] = 0xd8;
        let len = large_jpeg.len();
        large_jpeg[len - 2] = 0xff;
        large_jpeg[len - 1] = 0xd9;
        tokio::fs::write(&thumb_path, &large_jpeg)
            .await
            .expect("write valid large jpeg");
        let root_str = root.to_string_lossy().into_owned();
        assert!(
            usable_strm_thumbnail(&strm_path, &root_str, None)
                .await
                .is_some(),
            "valid large JPEG must be accepted via 4-byte marker check"
        );

        // Corrupt EOI marker must be rejected.
        large_jpeg[len - 1] = 0x00;
        tokio::fs::write(&thumb_path, &large_jpeg)
            .await
            .expect("write bad eoi");
        assert!(
            usable_strm_thumbnail(&strm_path, &root_str, None)
                .await
                .is_none()
        );

        // Truncated (< 4 bytes) file must be rejected.
        tokio::fs::write(&thumb_path, b"\xff\xd8\xff")
            .await
            .expect("write short");
        assert!(
            usable_strm_thumbnail(&strm_path, &root_str, None)
                .await
                .is_none()
        );

        // Minimal 4-byte JPEG markers must be accepted.
        tokio::fs::write(&thumb_path, b"\xff\xd8\xff\xd9")
            .await
            .expect("write minimal");
        assert!(
            usable_strm_thumbnail(&strm_path, &root_str, None)
                .await
                .is_some()
        );

        // Symlink must be rejected even if its target is a valid JPEG.
        #[cfg(unix)]
        {
            let real = temp_dir.path().join("outside.jpg");
            tokio::fs::write(&real, b"\xff\xd8\xff\xd9")
                .await
                .expect("write real");
            tokio::fs::remove_file(&thumb_path)
                .await
                .expect("remove thumb");
            std::os::unix::fs::symlink(&real, &thumb_path).expect("symlink");
            assert!(
                usable_strm_thumbnail(&strm_path, &root_str, None)
                    .await
                    .is_none()
            );
        }
    }
}

struct SourceOutcome {
    source_id: String,
    item_id: String,
    root_path: String,
    path: PathBuf,
    sidecar_context: Option<MediaInfoSidecarContext>,
    result: Option<MediaProbeOutput>,
    media_info_needed: bool,
    thumbnail_needed: bool,
    has_media_info: bool,
    skipped: bool,
    failure_status: String,
    error: String,
    relative_path: String,
    target_kind: &'static str,
    elapsed_ms: u64,
}

impl SourceOutcome {
    fn ready(
        source_id: String,
        item_id: String,
        root_path: String,
        path: PathBuf,
        result: MediaProbeOutput,
        media_info_needed: bool,
        thumbnail_needed: bool,
    ) -> Self {
        Self {
            source_id,
            item_id,
            root_path,
            path,
            sidecar_context: None,
            result: Some(result),
            skipped: false,
            media_info_needed,
            thumbnail_needed,
            has_media_info: true,
            failure_status: String::new(),
            error: String::new(),
            relative_path: String::new(),
            target_kind: "unknown",
            elapsed_ms: 0,
        }
    }

    fn skipped(source_id: String, has_media_info: bool) -> Self {
        Self {
            source_id,
            item_id: String::new(),
            root_path: String::new(),
            path: PathBuf::new(),
            sidecar_context: None,
            result: None,
            skipped: true,
            media_info_needed: false,
            thumbnail_needed: false,
            has_media_info,
            failure_status: String::new(),
            error: String::new(),
            relative_path: String::new(),
            target_kind: "unknown",
            elapsed_ms: 0,
        }
    }

    fn failed(source_id: &str, status: &str, error: String) -> Self {
        Self {
            source_id: source_id.to_owned(),
            item_id: String::new(),
            root_path: String::new(),
            path: PathBuf::new(),
            sidecar_context: None,
            result: None,
            skipped: false,
            media_info_needed: false,
            thumbnail_needed: false,
            has_media_info: false,
            failure_status: status.to_owned(),
            error,
            relative_path: String::new(),
            target_kind: "unknown",
            elapsed_ms: 0,
        }
    }
}

struct ProbeLogContext {
    relative_path: String,
    target_kind: &'static str,
    elapsed_ms: u64,
}

fn target_kind_label(kind: StrmTargetKind) -> &'static str {
    match kind {
        StrmTargetKind::Url => "http",
        StrmTargetKind::Path => "local_path",
        StrmTargetKind::Smb => "smb",
        StrmTargetKind::Ftp => "ftp",
        StrmTargetKind::Plugin => "plugin",
        StrmTargetKind::Empty => "empty",
        StrmTargetKind::Unsupported => "unsupported",
    }
}

/// Turns the stored STRM target into something `ffprobe` can open from the plugin process, whose
/// working directory is the plugin root. Relative local paths are resolved against the `.strm`
/// file; protocols `ffprobe` cannot read are rejected here with a clear reason.
async fn probe_target(
    target: &str,
    root_path: &str,
    strm_relative_path: &str,
) -> Result<String, &'static str> {
    let classified = classify_strm_target(target);
    let value = classified.value.as_deref().unwrap_or(target.trim());
    match classified.kind {
        StrmTargetKind::Url | StrmTargetKind::Ftp => Ok(value.to_owned()),
        StrmTargetKind::Path => canonical_local_strm_target(root_path, strm_relative_path, value)
            .await
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|_| "STRM local target is missing or not a file"),
        StrmTargetKind::Smb => Err("STRM SMB targets cannot be probed"),
        StrmTargetKind::Plugin => Err("STRM plugin targets cannot be probed"),
        StrmTargetKind::Empty | StrmTargetKind::Unsupported => {
            Err("STRM target protocol is not supported for probing")
        }
    }
}

fn failure_status(error: &PluginServiceError) -> &'static str {
    match error {
        PluginServiceError::Runtime(PluginRuntimeError::Timeout) => "TIMEOUT",
        PluginServiceError::Runtime(PluginRuntimeError::Plugin { code, .. })
            if matches!(
                code.as_str(),
                "MEDIA_PROBE_TIMEOUT" | "MEDIA_THUMBNAIL_TIMEOUT"
            ) =>
        {
            "TIMEOUT"
        }
        _ => "FAILED",
    }
}

fn sidecar_context_for_target(target: &str) -> MediaInfoSidecarContext {
    match classify_strm_target(target).kind {
        StrmTargetKind::Url => MediaInfoSidecarContext {
            protocol: "Http",
            is_remote: true,
            supports_transcoding: true,
        },
        StrmTargetKind::Plugin => MediaInfoSidecarContext {
            protocol: "Http",
            is_remote: true,
            supports_transcoding: false,
        },
        StrmTargetKind::Path => MediaInfoSidecarContext {
            protocol: "File",
            is_remote: false,
            supports_transcoding: true,
        },
        _ => MediaInfoSidecarContext {
            protocol: "File",
            is_remote: false,
            supports_transcoding: false,
        },
    }
}

#[derive(Debug)]
pub enum StrmProbeError {
    InvalidLibraryCount,
    InvalidConcurrency,
    InvalidThumbnailPosition,
    AlreadyActive,
    LibraryNotFound,
    JobNotFound,
    NotRetryable,
    WorkerFailed,
    Plugin(PluginServiceError),
    Storage(StorageError),
}

impl_display_error! {
    StrmProbeError {
        Self::InvalidLibraryCount => "invalid STRM library selection";
        Self::InvalidConcurrency => "invalid STRM probe concurrency";
        Self::InvalidThumbnailPosition => "invalid STRM thumbnail position percent";
        Self::AlreadyActive => "a STRM probe operation is already active";
        Self::LibraryNotFound => "library not found";
        Self::JobNotFound => "STRM probe job not found";
        Self::NotRetryable => "STRM probe job is not retryable";
        Self::WorkerFailed => "STRM probe worker failed";
        Self::Plugin(error) => delegate(error);
        Self::Storage(error) => delegate(error);
    }
    from {
        StorageError => Storage,
        PluginServiceError => Plugin,
    }
}
