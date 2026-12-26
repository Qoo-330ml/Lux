use crate::application::library_deletion::LibraryDeletionService;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

use time::OffsetDateTime;
use tokio::sync::{Mutex, Semaphore};

use crate::{
    application::{
        chapter_detector::{
            ChapterDetectionError, ChapterDetectionJob, ChapterDetectionOptions,
            ChapterDetectionService,
        },
        danmaku::{DanmakuMatchJob, DanmakuService, DanmakuServiceError},
        library_covers::{
            AUTO_LIBRARY_COVER_TASK_TYPE, LibraryCoverError, LibraryCoverJob, LibraryCoverService,
        },
        plugin_protocol::{PLUGIN_TASK_TYPE_PREFIX, is_plugin_custom_task_type},
        plugins::{PluginService, PluginTaskStartError},
        probe::MediaProbeService,
        ratings_sync::{RatingsSyncError, RatingsSyncService},
        reidentify::{
            MetadataDispatchError, MetadataRefreshMode, MetadataReidentifyError,
            MetadataReidentifyJob, MetadataReidentifyService,
        },
        scanner::{BACKGROUND_SCAN_BATCH_SIZE, ScanJob, ScanJobError, ScanJobService},
        schedule::{
            CHAPTER_DETECTION_TASK_TYPE, CronSchedule, DANMAKU_MATCH_TASK_TYPE,
            RATINGS_SYNC_TASK_TYPE, STRM_MEDIA_INFO_TASK_TYPE, parse_cron,
        },
        strm_probe::{StrmProbeError, StrmProbeJob, StrmProbeService},
        thumbnails::ThumbnailService,
    },
    domain::ids::LibraryId,
    storage::{
        Database, StorageError, StoredScheduledTaskConfig, StoredScheduledTaskPlan,
        StoredThumbnailScraperRetry,
    },
};

pub const RECONCILIATION_TASK_TYPE: &str = "RECONCILIATION_SCAN";
pub const METADATA_TASK_TYPE: &str = "METADATA_PARSE";

const IDLE_MAX_SLEEP_SQLITE: Duration = Duration::from_secs(300);
const IDLE_MAX_SLEEP_POSTGRES: Duration = Duration::from_secs(60);
const POSTGRES_PLAN_CACHE_TTL: Duration = Duration::from_secs(60);
const DEFERRED_WAKE_COALESCE_DELAY: Duration = Duration::from_millis(150);
const BUSY_RETRY_SLEEP: Duration = Duration::from_secs(15);
const MIN_WAKE_SLEEP: Duration = Duration::from_secs(1);
const SCHEDULER_PAGE_SIZE: i64 = 100;
const THUMBNAIL_SCRAPER_RETRY_BATCH_SIZE: i64 = 4;
const THUMBNAIL_SCRAPER_RETRY_LEASE_SECONDS: i64 = 15 * 60;
const THUMBNAIL_SCRAPER_RETRY_INTERNAL_FAILURE_DELAY_SECONDS: i64 = 5 * 60;
const THUMBNAIL_METADATA_JOB_STATUS_FALLBACK: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct ScheduledTaskService {
    database: Database,
    plugins: PluginService,
    strm_probe: StrmProbeService,
    chapter_detection: Option<ChapterDetectionService>,
    scan_jobs: Option<ScanJobService>,
    metadata_reidentify: Option<MetadataReidentifyService>,
    probe: Option<MediaProbeService>,
    thumbnails: Option<ThumbnailService>,
    library_covers: Option<LibraryCoverService>,
    danmaku: Option<DanmakuService>,
    ratings_sync: Option<RatingsSyncService>,
    cursors: Arc<Mutex<HashMap<String, TaskCursor>>>,
    cached_schedules: Arc<Mutex<CachedScheduleSnapshot>>,
    last_checked_recommendation_batch_key: Arc<AtomicI64>,
    last_cron_minute: Arc<AtomicI64>,
    plans_dirty: Arc<AtomicBool>,
    thumbnail_retry_semaphore: Arc<Semaphore>,
    worker: super::background_loop::BackgroundLoopHandle,
    library_deletion: Option<LibraryDeletionService>,
}

struct TaskCursor {
    schedule: String,
    last_run_minute: i64,
}

#[derive(Default)]
struct CachedScheduleSnapshot {
    loaded: bool,
    loaded_at: Option<Instant>,
    plans: Vec<CachedScheduledPlan>,
    standalone_tasks: Vec<CachedStandaloneTask>,
}

struct CachedScheduledPlan {
    key: String,
    schedule_text: String,
    schedule: CronSchedule,
    plan: StoredScheduledTaskPlan,
}

struct CachedStandaloneTask {
    key: String,
    schedule_text: String,
    schedule: CronSchedule,
    task: StoredScheduledTaskConfig,
}

#[derive(Debug)]
pub enum ScheduledTaskRun {
    Reconciliation {
        job: ScanJob,
    },
    Metadata {
        job: MetadataReidentifyJob,
    },
    StrmMediaInfo {
        operation_id: String,
        jobs: Vec<StrmProbeJob>,
    },
    ChapterDetection {
        job: ChapterDetectionJob,
    },
    AutoLibraryCover {
        job: LibraryCoverJob,
    },
    DanmakuMatch {
        jobs: Vec<DanmakuMatchJob>,
    },
    RatingsSync {
        run_id: String,
        library_id: String,
    },
    PluginTask {
        run_id: String,
        plugin_id: String,
        task_type: String,
        owner_id: String,
    },
}

impl ScheduledTaskRun {
    pub fn task_type(&self) -> &str {
        match self {
            Self::Reconciliation { .. } => RECONCILIATION_TASK_TYPE,
            Self::Metadata { .. } => METADATA_TASK_TYPE,
            Self::StrmMediaInfo { .. } => STRM_MEDIA_INFO_TASK_TYPE,
            Self::ChapterDetection { .. } => CHAPTER_DETECTION_TASK_TYPE,
            Self::AutoLibraryCover { .. } => AUTO_LIBRARY_COVER_TASK_TYPE,
            Self::DanmakuMatch { .. } => DANMAKU_MATCH_TASK_TYPE,
            Self::RatingsSync { .. } => RATINGS_SYNC_TASK_TYPE,
            Self::PluginTask { task_type, .. } => task_type.as_str(),
        }
    }
}

#[derive(Debug)]
pub enum ScheduledTaskError {
    InvalidOwner,
    UnsupportedTask,
    NotRegistered,
    Disabled,
    ServiceUnavailable,
    Scan(ScanJobError),
    Metadata(MetadataReidentifyError),
    MetadataDispatch(MetadataDispatchError),
    Strm(StrmProbeError),
    Chapter(ChapterDetectionError),
    Cover(LibraryCoverError),
    Danmaku(DanmakuServiceError),
    RatingsSync(RatingsSyncError),
    PluginTask(PluginTaskStartError),
    Storage(StorageError),
}

impl_display_error! {
    ScheduledTaskError {
        Self::InvalidOwner => "scheduled task owner is invalid";
        Self::UnsupportedTask => "scheduled task is unsupported";
        Self::NotRegistered => "scheduled task is not registered";
        Self::Disabled => "scheduled task is disabled";
        Self::ServiceUnavailable => "scheduled task service is unavailable";
        Self::Scan(error) => delegate(error);
        Self::Metadata(error) => delegate(error);
        Self::MetadataDispatch(error) => delegate(error);
        Self::Strm(error) => delegate(error);
        Self::Chapter(error) => delegate(error);
        Self::Cover(error) => delegate(error);
        Self::Danmaku(error) => delegate(error);
        Self::RatingsSync(error) => delegate(error);
        Self::PluginTask(error) => delegate(error);
        Self::Storage(error) => delegate(error);
    }
    from {
        StorageError => Storage,
    }
}

async fn run_scheduled_task_worker(
    service: ScheduledTaskService,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let signals = service.database.outbox_signals();
    loop {
        if *shutdown.borrow() {
            return;
        }
        let next_delay = service.run_once_and_next_delay().await;
        if *shutdown.borrow() {
            return;
        }
        let woken_by_signal = tokio::select! {
            () = signals.notified_scheduled_tasks() => true,
            () = tokio::time::sleep(next_delay) => false,
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    return;
                }
                false
            }
        };
        if woken_by_signal && signals.take_scheduled_tasks_deferred() {
            // Give an in-flight storage write (such as `request_library_deletion` or retry
            // enqueue) a brief window to commit before the scheduler probes the database.
            tokio::select! {
                () = tokio::time::sleep(DEFERRED_WAKE_COALESCE_DELAY) => {}
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    }
}

impl ScheduledTaskService {
    pub fn new(
        database: Database,
        plugins: PluginService,
        strm_probe: StrmProbeService,
        chapter_detection: Option<ChapterDetectionService>,
    ) -> Self {
        Self {
            database,
            plugins,
            strm_probe,
            chapter_detection,
            scan_jobs: None,
            metadata_reidentify: None,
            probe: None,
            thumbnails: None,
            library_covers: None,
            danmaku: None,
            ratings_sync: None,
            cursors: Arc::new(Mutex::new(HashMap::new())),
            cached_schedules: Arc::new(Mutex::new(CachedScheduleSnapshot::default())),
            last_checked_recommendation_batch_key: Arc::new(AtomicI64::new(i64::MIN)),
            last_cron_minute: Arc::new(AtomicI64::new(i64::MIN)),
            plans_dirty: Arc::new(AtomicBool::new(true)),
            thumbnail_retry_semaphore: Arc::new(Semaphore::new(
                THUMBNAIL_SCRAPER_RETRY_BATCH_SIZE as usize,
            )),
            library_deletion: None,
            worker: super::background_loop::BackgroundLoopHandle::empty(),
        }
    }

    pub fn with_library_services(
        mut self,
        scan_jobs: ScanJobService,
        metadata_reidentify: Option<MetadataReidentifyService>,
        probe: Option<MediaProbeService>,
        thumbnails: Option<ThumbnailService>,
    ) -> Self {
        self.scan_jobs = Some(scan_jobs);
        self.metadata_reidentify = metadata_reidentify;
        self.probe = probe;
        self.thumbnails = thumbnails;
        self
    }

    pub fn with_library_covers(mut self, library_covers: Option<LibraryCoverService>) -> Self {
        self.library_covers = library_covers;
        self
    }

    pub(crate) fn with_library_deletion(
        mut self,
        library_deletion: LibraryDeletionService,
    ) -> Self {
        self.library_deletion = Some(library_deletion);
        self
    }

    pub fn with_danmaku(mut self, danmaku: DanmakuService) -> Self {
        self.danmaku = Some(danmaku);
        self
    }

    pub fn with_ratings_sync(mut self, ratings_sync: RatingsSyncService) -> Self {
        self.ratings_sync = Some(ratings_sync);
        self
    }

    /// Starts the scheduler loop once and records its stop handle.
    pub async fn spawn(&self) {
        let service = self.clone();
        self.worker
            .spawn_if_idle("scheduled_tasks", move |shutdown| {
                let service = service.clone();
                async move { run_scheduled_task_worker(service, shutdown).await }
            });
    }

    /// Starts queued library deletions once at startup instead of waiting for the
    /// first scheduler tick. The loop's first tick is immediate today, but it is an
    /// implicit dependency of `tokio::time::interval`, and `run_once` returns early on
    /// a plan read failure, so a queued deletion could otherwise sit until the next
    /// pass. Best effort: a storage error only logs.
    pub(crate) async fn drain_queued_library_deletions(&self) {
        let Some(deletion) = &self.library_deletion else {
            return;
        };
        deletion.drain_pending().await;
    }

    /// Stops the scheduler loop, the in-flight rating syncs and the current pass.
    ///
    /// The syncs are stopped before this returns because the caller closes the plugin processes
    /// and the database right afterwards.
    pub async fn shutdown(&self) {
        self.worker.shutdown().await;
        if let Some(ratings_sync) = self.ratings_sync.as_ref() {
            ratings_sync.shutdown().await;
        }
    }

    fn mark_plans_dirty(&self) {
        self.plans_dirty.store(true, Ordering::Release);
        self.database.outbox_signals().notify_scheduled_tasks(true);
    }

    pub async fn run_once(&self) {
        let _ = self.run_once_and_next_delay().await;
    }

    async fn run_once_and_next_delay(&self) -> Duration {
        let now = OffsetDateTime::now_utc();
        let now_unix = now.unix_timestamp();
        let max_sleep = if self.database.is_postgres() {
            IDLE_MAX_SLEEP_POSTGRES
        } else {
            IDLE_MAX_SLEEP_SQLITE
        };
        let current_batch_key = crate::storage::recommendation_batch_key_at(now_unix);
        if self
            .last_checked_recommendation_batch_key
            .load(Ordering::Acquire)
            != current_batch_key
        {
            match self
                .database
                .refresh_recommendation_stats_if_needed(
                    crate::application::recommendations::RECOMMENDATION_COOLDOWN_BATCHES,
                )
                .await
            {
                Ok(_) => {
                    self.last_checked_recommendation_batch_key
                        .store(current_batch_key, Ordering::Release);
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to refresh recommendation statistics");
                }
            }
        }

        let current_minute = now_unix.div_euclid(60);
        let external_dirty = self
            .database
            .outbox_signals()
            .take_scheduled_tasks_plans_dirty();
        let was_dirty = self.plans_dirty.swap(false, Ordering::AcqRel) || external_dirty;
        let need_reload = {
            let cached = self.cached_schedules.lock().await;
            !cached.loaded
                || was_dirty
                || (self.database.is_postgres()
                    && cached
                        .loaded_at
                        .is_none_or(|at| at.elapsed() >= POSTGRES_PLAN_CACHE_TTL))
        };
        if need_reload && !self.reload_cached_schedules().await {
            self.plans_dirty.store(true, Ordering::Release);
            return BUSY_RETRY_SLEEP.min(max_sleep);
        }

        let cron_check_due =
            was_dirty || self.last_cron_minute.load(Ordering::Acquire) != current_minute;
        let mut due_plans: Vec<(StoredScheduledTaskPlan, String, String)> = Vec::new();
        let mut due_tasks: Vec<(StoredScheduledTaskConfig, String, String)> = Vec::new();
        let next_cron_unix: Option<i64>;
        {
            let cached = self.cached_schedules.lock().await;
            if cron_check_due {
                for entry in &cached.plans {
                    if entry.schedule.matches(now) {
                        due_plans.push((
                            entry.plan.clone(),
                            entry.key.clone(),
                            entry.schedule_text.clone(),
                        ));
                    }
                }
                for entry in &cached.standalone_tasks {
                    if entry.schedule.matches(now) {
                        due_tasks.push((
                            entry.task.clone(),
                            entry.key.clone(),
                            entry.schedule_text.clone(),
                        ));
                    }
                }
            }
            next_cron_unix = next_cached_cron_unix(&cached, now_unix, max_sleep);
        }
        if cron_check_due {
            for (plan, key, schedule_text) in due_plans {
                if self
                    .claim_minute(&key, &schedule_text, current_minute)
                    .await
                {
                    self.dispatch_plan(&plan, &key).await;
                }
            }
            for (task, key, schedule_text) in due_tasks {
                if !self
                    .claim_minute(&key, &schedule_text, current_minute)
                    .await
                {
                    continue;
                }
                let result = match normalize_scheduled_task_request(
                    &task.owner_type,
                    &task.owner_id,
                    &task.task_type,
                ) {
                    Ok((owner_type, owner_id, task_type)) => {
                        self.run_task_with_config(&owner_type, &owner_id, &task_type, &task)
                            .await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    self.log_dispatch_error(&key, error);
                }
            }
            self.last_cron_minute
                .store(current_minute, Ordering::Release);
        }

        let mut next_wakeup_unix = now_unix.saturating_add(max_sleep.as_secs() as i64);
        let next_rec_batch_unix = current_batch_key
            .saturating_add(1)
            .saturating_mul(86_400)
            .saturating_add(2 * 60 * 60);
        if next_rec_batch_unix > now_unix {
            next_wakeup_unix = next_wakeup_unix.min(next_rec_batch_unix);
        }
        if let Some(cron_unix) = next_cron_unix {
            next_wakeup_unix = next_wakeup_unix.min(cron_unix);
        }

        let watches_metadata = self.metadata_reidentify.is_some();
        let watches_thumbnails = self.metadata_reidentify.is_some() && self.thumbnails.is_some();
        let watches_deletion = self.library_deletion.is_some();
        if watches_metadata || watches_thumbnails || watches_deletion {
            let mut ran_work = false;
            match self.database.next_scheduled_work_wakeup().await {
                Ok((next_thumb_at, next_meta_at, has_pending_deletion)) => {
                    if watches_metadata {
                        if next_meta_at.is_some_and(|at| at <= now_unix) {
                            ran_work = true;
                            if let Some(metadata) = self.metadata_reidentify.as_ref()
                                && let Err(error) =
                                    metadata.retry_due_automatic_fill_missing_jobs().await
                            {
                                tracing::warn!(
                                    %error,
                                    "due automatic metadata retries could not be scheduled"
                                );
                            }
                        } else if let Some(at) = next_meta_at {
                            next_wakeup_unix = next_wakeup_unix.min(at);
                        }
                    }
                    if watches_thumbnails {
                        if next_thumb_at.is_some_and(|at| at <= now_unix) {
                            ran_work = true;
                            self.run_due_thumbnail_scraper_retries().await;
                        } else if let Some(at) = next_thumb_at {
                            next_wakeup_unix = next_wakeup_unix.min(at);
                        }
                    }
                    if watches_deletion && has_pending_deletion {
                        ran_work = true;
                        if let Some(deletion) = &self.library_deletion {
                            deletion.drain_pending().await;
                        }
                    }
                    if ran_work {
                        next_wakeup_unix = next_wakeup_unix
                            .min(now_unix.saturating_add(BUSY_RETRY_SLEEP.as_secs() as i64));
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to probe scheduled work wakeup timestamps");
                    if let Some(metadata) = self.metadata_reidentify.as_ref()
                        && let Err(error) = metadata.retry_due_automatic_fill_missing_jobs().await
                    {
                        tracing::warn!(
                            %error,
                            "due automatic metadata retries could not be scheduled"
                        );
                    }
                    self.run_due_thumbnail_scraper_retries().await;
                    if let Some(deletion) = &self.library_deletion {
                        deletion.drain_pending().await;
                    }
                    next_wakeup_unix = next_wakeup_unix
                        .min(now_unix.saturating_add(BUSY_RETRY_SLEEP.as_secs() as i64));
                }
            }
        }

        let sleep_secs = u64::try_from(next_wakeup_unix.saturating_sub(now_unix)).unwrap_or(1);
        Duration::from_secs(sleep_secs).clamp(MIN_WAKE_SLEEP, max_sleep)
    }

    async fn reload_cached_schedules(&self) -> bool {
        let mut cached_plans = Vec::new();
        let mut cached_standalone_tasks = Vec::new();
        let mut active_keys = HashSet::new();

        let mut offset = 0;
        loop {
            let (plans, total) = match self
                .database
                .list_scheduled_task_plans(offset, SCHEDULER_PAGE_SIZE, None, None)
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    tracing::error!(%error, "failed to read scheduled task plans");
                    return false;
                }
            };
            let page_len = plans.len();
            for plan in plans {
                let Some(schedule) = scheduler_plan_schedule(&plan) else {
                    continue;
                };
                let key = plan_key(&plan);
                let schedule_text = plan.cron_or_interval.clone().unwrap_or_default();
                active_keys.insert(key.clone());
                cached_plans.push(CachedScheduledPlan {
                    key,
                    schedule_text,
                    schedule,
                    plan,
                });
            }
            let Some(next_offset) =
                next_scheduler_page_offset(offset, page_len, SCHEDULER_PAGE_SIZE, total)
            else {
                break;
            };
            offset = next_offset;
        }

        let mut offset = 0;
        loop {
            let (tasks, total) = match self
                .database
                .list_scheduled_task_configs(offset, SCHEDULER_PAGE_SIZE)
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    tracing::error!(%error, "failed to read scheduled tasks");
                    return false;
                }
            };
            let page_len = tasks.len();
            for task in tasks {
                if task.plan_id.is_some() {
                    continue;
                }
                let Some(schedule_text) = task.cron_or_interval.clone() else {
                    continue;
                };
                let Some(schedule) = scheduler_schedule(&task) else {
                    continue;
                };
                let key = task_key(&task);
                active_keys.insert(key.clone());
                cached_standalone_tasks.push(CachedStandaloneTask {
                    key,
                    schedule_text,
                    schedule,
                    task,
                });
            }
            let Some(next_offset) =
                next_scheduler_page_offset(offset, page_len, SCHEDULER_PAGE_SIZE, total)
            else {
                break;
            };
            offset = next_offset;
        }

        {
            let mut cached = self.cached_schedules.lock().await;
            cached.loaded = true;
            cached.loaded_at = Some(Instant::now());
            cached.plans = cached_plans;
            cached.standalone_tasks = cached_standalone_tasks;
        }
        self.cursors
            .lock()
            .await
            .retain(|key, _| active_keys.contains(key));
        true
    }

    async fn dispatch_plan(&self, plan: &StoredScheduledTaskPlan, key: &str) {
        if plan.scope_type == "GLOBAL" {
            if let Err(error) = self.run_task("GLOBAL", "global", &plan.task_type).await {
                self.log_dispatch_error(key, error);
            }
            return;
        }
        let task_type = plan.task_type.trim().to_ascii_uppercase();
        let owner_ids = plan
            .libraries
            .iter()
            .map(|library| library.id.clone())
            .collect::<Vec<_>>();
        let configs = match self
            .database
            .list_scheduled_task_configs_by_owner_ids("LIBRARY", &owner_ids, &task_type)
            .await
        {
            Ok(configs) => configs,
            Err(error) => {
                self.log_dispatch_error(key, ScheduledTaskError::Storage(error));
                return;
            }
        };
        for library in &plan.libraries {
            let result = match normalize_scheduled_task_request("LIBRARY", &library.id, &task_type)
            {
                Ok((owner_type, owner_id, normalized_task_type)) => match configs.get(&owner_id) {
                    Some(task) => {
                        self.run_task_with_config(
                            &owner_type,
                            &owner_id,
                            &normalized_task_type,
                            task,
                        )
                        .await
                    }
                    None => Err(ScheduledTaskError::NotRegistered),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.log_dispatch_error(key, error);
            }
        }
    }

    fn log_dispatch_error(&self, key: &str, error: ScheduledTaskError) {
        match error {
            ScheduledTaskError::Scan(ScanJobError::AlreadyActive(_))
            | ScheduledTaskError::Strm(StrmProbeError::AlreadyActive)
            | ScheduledTaskError::RatingsSync(RatingsSyncError::AlreadyActive)
            | ScheduledTaskError::PluginTask(PluginTaskStartError::AlreadyActive) => {}
            error => tracing::warn!(task = %key, %error, "scheduled task did not start"),
        }
    }

    async fn claim_minute(&self, key: &str, schedule_text: &str, minute: i64) -> bool {
        let mut cursors = self.cursors.lock().await;
        let due = cursors.get(key).is_none_or(|cursor| {
            cursor.schedule != schedule_text || cursor.last_run_minute != minute
        });
        if due {
            cursors.insert(
                key.to_owned(),
                TaskCursor {
                    schedule: schedule_text.to_owned(),
                    last_run_minute: minute,
                },
            );
        }
        due
    }

    async fn run_due_thumbnail_scraper_retries(&self) {
        let (Some(metadata), Some(thumbnails)) =
            (self.metadata_reidentify.clone(), self.thumbnails.clone())
        else {
            return;
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let available = self.thumbnail_retry_semaphore.available_permits();
        if available == 0 {
            return;
        }
        let retries = match self
            .database
            .claim_due_thumbnail_scraper_retries(
                now,
                now.saturating_add(THUMBNAIL_SCRAPER_RETRY_LEASE_SECONDS),
                THUMBNAIL_SCRAPER_RETRY_BATCH_SIZE.min(available as i64),
            )
            .await
        {
            Ok(retries) => retries,
            Err(error) => {
                tracing::error!(%error, "failed to claim due thumbnail scraper retries");
                return;
            }
        };
        for retry in retries {
            let Ok(permit) = self.thumbnail_retry_semaphore.clone().try_acquire_owned() else {
                break;
            };
            let database = self.database.clone();
            let metadata = metadata.clone();
            let thumbnails = thumbnails.clone();
            tokio::spawn(async move {
                run_thumbnail_scraper_retry(database, metadata, thumbnails, retry).await;
                drop(permit);
            });
        }
    }

    pub async fn run_task(
        &self,
        owner_type: &str,
        owner_id: &str,
        task_type: &str,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let (owner_type, owner_id, task_type) =
            normalize_scheduled_task_request(owner_type, owner_id, task_type)?;
        let task = self
            .database
            .find_scheduled_task_config(&owner_type, &owner_id, &task_type)
            .await?
            .ok_or(ScheduledTaskError::NotRegistered)?;
        let result = self
            .run_task_with_config(&owner_type, &owner_id, &task_type, &task)
            .await;
        self.mark_plans_dirty();
        result
    }

    async fn run_task_with_config(
        &self,
        owner_type: &str,
        owner_id: &str,
        task_type: &str,
        task: &StoredScheduledTaskConfig,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        match (owner_type, task_type) {
            ("LIBRARY", RECONCILIATION_TASK_TYPE) => self.run_reconciliation(owner_id).await,
            ("LIBRARY", METADATA_TASK_TYPE) => self.run_metadata(owner_id).await,
            ("GLOBAL", STRM_MEDIA_INFO_TASK_TYPE) => self.run_strm_media_info().await,
            ("GLOBAL", DANMAKU_MATCH_TASK_TYPE) => self.run_danmaku_match().await,
            ("LIBRARY", CHAPTER_DETECTION_TASK_TYPE) => {
                self.run_chapter_detection(owner_id, task.plugin_id.as_deref())
                    .await
            }
            ("LIBRARY", AUTO_LIBRARY_COVER_TASK_TYPE) => {
                self.run_auto_library_cover(owner_id).await
            }
            ("LIBRARY", RATINGS_SYNC_TASK_TYPE) => {
                self.run_ratings_sync(owner_id, task.plugin_id.as_deref())
                    .await
            }
            (owner_type, task_type) if is_plugin_custom_task_type(task_type) => {
                self.run_plugin_task(owner_type, owner_id, task_type, task.plugin_id.as_deref())
                    .await
            }
            _ => Err(ScheduledTaskError::UnsupportedTask),
        }
    }

    async fn run_reconciliation(
        &self,
        library_id: &str,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let library_id = library_id
            .parse::<LibraryId>()
            .map_err(|_| ScheduledTaskError::InvalidOwner)?;
        let scan_jobs = self
            .scan_jobs
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let job = scan_jobs
            .create_movie_scan_job(library_id)
            .await
            .map_err(ScheduledTaskError::Scan)?;
        let worker = scan_jobs.clone();
        let job_id = job.id.clone();
        let probe = self.probe.clone();
        let metadata = self.metadata_reidentify.clone();
        let thumbnails = self.thumbnails.clone();
        tokio::spawn(async move {
            if let Err(error) = worker
                .run_to_completion_with_metadata_and_thumbnails(
                    &job_id,
                    BACKGROUND_SCAN_BATCH_SIZE,
                    probe,
                    metadata,
                    thumbnails,
                )
                .await
            {
                tracing::error!(job_id = %job_id, %error, "scheduled reconciliation task stopped");
            }
        });
        Ok(ScheduledTaskRun::Reconciliation { job })
    }

    async fn run_metadata(&self, library_id: &str) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let service = self
            .metadata_reidentify
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let job = service
            .create_library_refresh_job(library_id, MetadataRefreshMode::FillMissing)
            .await
            .map_err(ScheduledTaskError::Metadata)?;
        service
            .enqueue_fill_missing_job(&job)
            .await
            .map_err(ScheduledTaskError::MetadataDispatch)?;
        Ok(ScheduledTaskRun::Metadata { job })
    }

    async fn run_strm_media_info(&self) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let jobs = self
            .strm_probe
            .create_configured_jobs()
            .await
            .map_err(ScheduledTaskError::Strm)?;
        for job in &jobs {
            let worker = self.strm_probe.clone();
            let job_id = job.id.clone();
            tokio::spawn(async move {
                if let Err(error) = worker.run(&job_id).await {
                    tracing::error!(job_id = %job_id, %error, "scheduled STRM task stopped");
                }
            });
        }
        let operation_id = jobs
            .first()
            .map(|job| job.operation_id.clone())
            .unwrap_or_default();
        Ok(ScheduledTaskRun::StrmMediaInfo { operation_id, jobs })
    }

    async fn run_danmaku_match(&self) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let service = self
            .danmaku
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let jobs = service
            .create_configured_jobs()
            .await
            .map_err(ScheduledTaskError::Danmaku)?;
        let job_ids: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
        if !job_ids.is_empty() {
            let worker = service.clone();
            tokio::spawn(async move {
                for job_id in job_ids {
                    if let Err(error) = worker.run(&job_id).await {
                        tracing::error!(%error, job_id = %job_id, "scheduled danmaku match stopped");
                    }
                }
            });
        }
        Ok(ScheduledTaskRun::DanmakuMatch { jobs })
    }

    async fn run_chapter_detection(
        &self,
        library_id: &str,
        plugin_id: Option<&str>,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let service = self
            .chapter_detection
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let plugin_id = plugin_id.ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let settings = self
            .plugins
            .enabled_chapter_detector_settings(plugin_id)
            .await
            .map_err(|error| ScheduledTaskError::Chapter(ChapterDetectionError::from(error)))?
            .ok_or(ScheduledTaskError::Disabled)?;
        let library_id = library_id
            .parse::<LibraryId>()
            .map_err(|_| ScheduledTaskError::InvalidOwner)?;
        let library = self
            .database
            .find_library(&library_id.to_string())
            .await?
            .ok_or(ScheduledTaskError::InvalidOwner)?;
        if library.chapter_source_id.as_deref() != Some(plugin_id) {
            return Err(ScheduledTaskError::Disabled);
        }
        let job = service
            .create_library_job(
                library_id,
                plugin_id,
                ChapterDetectionOptions {
                    concurrency: settings.concurrency,
                    intro_window_seconds: settings.intro_window_seconds,
                    credits_window_seconds: settings.credits_window_seconds,
                    match_threshold: settings.match_threshold,
                    force_refresh: false,
                },
            )
            .await
            .map_err(ScheduledTaskError::Chapter)?;
        let worker = service.clone();
        let job_id = job.id.clone();
        tokio::spawn(async move {
            if let Err(error) = worker.run(&job_id).await {
                tracing::error!(job_id = %job_id, %error, "scheduled chapter detection task stopped");
            }
        });
        Ok(ScheduledTaskRun::ChapterDetection { job })
    }

    async fn run_ratings_sync(
        &self,
        library_id: &str,
        plugin_id: Option<&str>,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let service = self
            .ratings_sync
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let plugin_id = plugin_id.ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let run = service
            .start(library_id, plugin_id)
            .await
            .map_err(ScheduledTaskError::RatingsSync)?;
        Ok(ScheduledTaskRun::RatingsSync {
            run_id: run.id,
            library_id: run.library_id,
        })
    }

    async fn run_plugin_task(
        &self,
        owner_type: &str,
        owner_id: &str,
        task_type: &str,
        plugin_id: Option<&str>,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let plugin_id = plugin_id.ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let handle = self
            .plugins
            .start_plugin_task(plugin_id, task_type, owner_type, owner_id, "SCHEDULED")
            .await
            .map_err(ScheduledTaskError::PluginTask)?;
        Ok(ScheduledTaskRun::PluginTask {
            run_id: handle.run_id,
            plugin_id: handle.plugin_id,
            task_type: handle.task_type,
            owner_id: handle.owner_id,
        })
    }

    async fn run_auto_library_cover(
        &self,
        library_id: &str,
    ) -> Result<ScheduledTaskRun, ScheduledTaskError> {
        let service = self
            .library_covers
            .as_ref()
            .ok_or(ScheduledTaskError::ServiceUnavailable)?;
        let library_id = library_id
            .parse::<LibraryId>()
            .map_err(|_| ScheduledTaskError::InvalidOwner)?;
        let job = service
            .create_manual_job(library_id)
            .await
            .map_err(ScheduledTaskError::Cover)?;
        let worker = service.clone();
        let job_id = job.id.clone();
        tokio::spawn(async move {
            if let Err(error) = worker.run_job(&job_id).await {
                tracing::warn!(
                    job_id = %job_id,
                    %error,
                    "scheduled library cover generation stopped"
                );
            }
        });
        Ok(ScheduledTaskRun::AutoLibraryCover { job })
    }
}

fn normalize_scheduled_task_request(
    owner_type: &str,
    owner_id: &str,
    task_type: &str,
) -> Result<(String, String, String), ScheduledTaskError> {
    let owner_type = owner_type.trim().to_ascii_uppercase();
    let owner_id = owner_id.trim().to_owned();
    let trimmed_task_type = task_type.trim();
    let task_type = if trimmed_task_type.len() > PLUGIN_TASK_TYPE_PREFIX.len()
        && trimmed_task_type[..PLUGIN_TASK_TYPE_PREFIX.len()]
            .eq_ignore_ascii_case(PLUGIN_TASK_TYPE_PREFIX)
    {
        format!(
            "{PLUGIN_TASK_TYPE_PREFIX}{}",
            trimmed_task_type[PLUGIN_TASK_TYPE_PREFIX.len()..].to_ascii_lowercase()
        )
    } else {
        trimmed_task_type.to_ascii_uppercase()
    };
    if !matches!(owner_type.as_str(), "GLOBAL" | "LIBRARY") || owner_id.is_empty() {
        return Err(ScheduledTaskError::InvalidOwner);
    }
    if owner_type == "GLOBAL" && owner_id != "global" {
        return Err(ScheduledTaskError::InvalidOwner);
    }
    if owner_type == "LIBRARY" && owner_id.parse::<LibraryId>().is_err() {
        return Err(ScheduledTaskError::InvalidOwner);
    }
    if is_plugin_custom_task_type(&task_type) {
        return Ok((owner_type, owner_id, task_type));
    }
    if owner_type == "GLOBAL"
        && !matches!(
            task_type.as_str(),
            STRM_MEDIA_INFO_TASK_TYPE | DANMAKU_MATCH_TASK_TYPE
        )
    {
        return Err(ScheduledTaskError::UnsupportedTask);
    }
    if owner_type == "LIBRARY"
        && !matches!(
            task_type.as_str(),
            RECONCILIATION_TASK_TYPE
                | METADATA_TASK_TYPE
                | CHAPTER_DETECTION_TASK_TYPE
                | AUTO_LIBRARY_COVER_TASK_TYPE
                | RATINGS_SYNC_TASK_TYPE
        )
    {
        return Err(ScheduledTaskError::UnsupportedTask);
    }
    Ok((owner_type, owner_id, task_type))
}

async fn run_thumbnail_scraper_retry(
    database: Database,
    metadata: MetadataReidentifyService,
    thumbnails: ThumbnailService,
    retry: StoredThumbnailScraperRetry,
) {
    let item_id = retry.item_id.clone();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if retry.next_retry_at.is_none() {
        finish_thumbnail_scraper_retry(&database, &retry, retry.attempt_count, None, now).await;
        return;
    }
    let retry_state = match thumbnails.scraper_first_retry_state(&item_id).await {
        Ok(retry_state) => retry_state,
        Err(error) => {
            release_thumbnail_scraper_retry(&database, &retry, now).await;
            tracing::warn!(item_id, %error, "thumbnail scraper retry state could not be checked");
            return;
        }
    };
    if !retry_state.applicable {
        finish_thumbnail_scraper_retry(&database, &retry, retry.attempt_count, None, now).await;
        return;
    }

    if !retry_state.images_missing {
        finish_thumbnail_scraper_retry(&database, &retry, retry.attempt_count, None, now).await;
        return;
    }

    if retry.attempt_count >= 3 {
        if let Err(error) = thumbnails.generate_item(&item_id).await {
            tracing::warn!(item_id, %error, "thumbnail screenshot generation failed after scraper retries");
        }
        finish_thumbnail_scraper_retry(&database, &retry, 3, None, now).await;
        return;
    }

    if let Err(error) = database
        .clear_metadata_image_attempt_history_for_thumbnail_retry(&item_id)
        .await
    {
        release_thumbnail_scraper_retry(&database, &retry, now).await;
        tracing::warn!(item_id, %error, "thumbnail scraper retry history could not be cleared");
        return;
    }
    let job = match metadata
        .create_fill_missing_job(vec![item_id.clone()])
        .await
    {
        Ok(job) => job,
        Err(error) => {
            release_thumbnail_scraper_retry(&database, &retry, now).await;
            tracing::warn!(item_id, %error, "thumbnail scraper retry refresh could not be queued");
            return;
        }
    };
    let completion = match metadata.enqueue_fill_missing_job(&job).await {
        Ok(completion) => completion,
        Err(error) => {
            release_thumbnail_scraper_retry(&database, &retry, now).await;
            tracing::warn!(item_id, %error, "thumbnail scraper retry metadata job could not be dispatched");
            return;
        }
    };
    if let Some(completion) = completion {
        if completion.await.is_err()
            && let Err(error) = wait_for_metadata_job_terminal(&metadata, &job.id).await
        {
            release_thumbnail_scraper_retry(&database, &retry, now).await;
            tracing::warn!(item_id, %error, "thumbnail scraper retry metadata job status could not be checked");
            return;
        }
    } else if let Err(error) = wait_for_metadata_job_terminal(&metadata, &job.id).await {
        release_thumbnail_scraper_retry(&database, &retry, now).await;
        tracing::warn!(item_id, %error, "thumbnail scraper retry metadata job status could not be checked");
        return;
    }

    let attempted_at = OffsetDateTime::now_utc().unix_timestamp();
    let attempt_count = retry.attempt_count.saturating_add(1).min(3);
    let still_missing = match thumbnails.scraper_first_images_missing(&item_id).await {
        Ok(still_missing) => still_missing,
        Err(error) => {
            tracing::warn!(item_id, %error, "thumbnail scraper retry result could not be checked");
            true
        }
    };
    if !still_missing {
        finish_thumbnail_scraper_retry(&database, &retry, attempt_count, None, attempted_at).await;
    } else if attempt_count >= 3 {
        if let Err(error) = thumbnails.generate_item(&item_id).await {
            tracing::warn!(item_id, %error, "thumbnail screenshot generation failed after scraper retries");
        }
        finish_thumbnail_scraper_retry(&database, &retry, attempt_count, None, attempted_at).await;
    } else {
        let next_retry_at = crate::application::thumbnail_policy::thumbnail_scraper_retry_at(
            retry.first_attempt_at,
            attempt_count,
        );
        finish_thumbnail_scraper_retry(
            &database,
            &retry,
            attempt_count,
            next_retry_at,
            attempted_at,
        )
        .await;
    }
}

async fn wait_for_metadata_job_terminal(
    metadata: &MetadataReidentifyService,
    job_id: &str,
) -> Result<(), MetadataReidentifyError> {
    loop {
        let job = metadata.get_job(job_id).await?;
        if !matches!(job.status.as_str(), "QUEUED" | "RUNNING") {
            return Ok(());
        }
        tokio::time::sleep(THUMBNAIL_METADATA_JOB_STATUS_FALLBACK).await;
    }
}

async fn finish_thumbnail_scraper_retry(
    database: &Database,
    retry: &StoredThumbnailScraperRetry,
    attempt_count: u32,
    next_retry_at: Option<i64>,
    now: i64,
) {
    match database
        .finish_thumbnail_scraper_retry(&retry.item_id, attempt_count, next_retry_at, now)
        .await
    {
        Ok(_) => {
            if next_retry_at.is_some() {
                database.outbox_signals().notify_scheduled_tasks(false);
            }
        }
        Err(error) => {
            tracing::error!(item_id = %retry.item_id, %error, "thumbnail scraper retry state could not be updated");
        }
    }
}

async fn release_thumbnail_scraper_retry(
    database: &Database,
    retry: &StoredThumbnailScraperRetry,
    now: i64,
) {
    let next_retry_at = now.saturating_add(THUMBNAIL_SCRAPER_RETRY_INTERNAL_FAILURE_DELAY_SECONDS);
    finish_thumbnail_scraper_retry(
        database,
        retry,
        retry.attempt_count,
        Some(next_retry_at),
        now,
    )
    .await;
}

fn scheduler_schedule(task: &StoredScheduledTaskConfig) -> Option<CronSchedule> {
    scheduler_schedule_values(
        &task.task_type,
        task.cron_or_interval.as_deref(),
        task.is_enabled,
    )
}

fn scheduler_plan_schedule(plan: &StoredScheduledTaskPlan) -> Option<CronSchedule> {
    scheduler_schedule_values(
        &plan.task_type,
        plan.cron_or_interval.as_deref(),
        plan.is_enabled,
    )
}

fn scheduler_schedule_values(
    task_type: &str,
    schedule: Option<&str>,
    is_enabled: bool,
) -> Option<CronSchedule> {
    if !is_enabled
        || (!is_plugin_custom_task_type(task_type)
            && !matches!(
                task_type,
                RECONCILIATION_TASK_TYPE
                    | METADATA_TASK_TYPE
                    | STRM_MEDIA_INFO_TASK_TYPE
                    | CHAPTER_DETECTION_TASK_TYPE
                    | AUTO_LIBRARY_COVER_TASK_TYPE
                    | DANMAKU_MATCH_TASK_TYPE
                    | RATINGS_SYNC_TASK_TYPE
            ))
    {
        return None;
    }
    let schedule = schedule?;
    match parse_cron(schedule) {
        Ok(schedule) => Some(schedule),
        Err(error) => {
            tracing::warn!(task_type = %task_type, ?error, "ignoring invalid scheduled task cron expression");
            None
        }
    }
}

fn next_cached_cron_unix(
    cached: &CachedScheduleSnapshot,
    now_unix: i64,
    max_sleep: Duration,
) -> Option<i64> {
    if cached.plans.is_empty() && cached.standalone_tasks.is_empty() {
        return None;
    }
    let limit_unix = now_unix.saturating_add(max_sleep.as_secs() as i64);
    let mut candidate_unix = now_unix.div_euclid(60).saturating_add(1).saturating_mul(60);
    while candidate_unix < limit_unix {
        let Ok(candidate_dt) = OffsetDateTime::from_unix_timestamp(candidate_unix) else {
            break;
        };
        if cached
            .plans
            .iter()
            .any(|entry| entry.schedule.matches(candidate_dt))
            || cached
                .standalone_tasks
                .iter()
                .any(|entry| entry.schedule.matches(candidate_dt))
        {
            return Some(candidate_unix);
        }
        candidate_unix = candidate_unix.saturating_add(60);
    }
    None
}

fn next_scheduler_page_offset(
    offset: i64,
    page_len: usize,
    page_size: i64,
    total: i64,
) -> Option<i64> {
    if page_len == 0 || page_size <= 0 {
        return None;
    }
    let next_offset = offset.saturating_add(page_size);
    (next_offset < total).then_some(next_offset)
}

fn task_key(task: &StoredScheduledTaskConfig) -> String {
    format!("{}:{}:{}", task.owner_type, task.owner_id, task.task_type)
}

fn plan_key(plan: &StoredScheduledTaskPlan) -> String {
    format!("PLAN:{}", plan.id)
}

impl ScheduledTaskService {
    pub(crate) async fn list_admin_task_activity(
        &self,
    ) -> Result<Vec<crate::application::admin_task_activity::AdminTaskActivity>, StorageError> {
        crate::application::admin_task_activity::list_admin_task_activity(&self.database).await
    }

    pub(crate) async fn list_admin_library_pipeline_activity(
        &self,
        page: i64,
        page_size: i64,
    ) -> Result<
        crate::application::admin_task_activity::AdminLibraryPipelineActivityPage,
        StorageError,
    > {
        crate::application::admin_task_activity::list_admin_library_pipeline_activity(
            &self.database,
            page,
            page_size,
        )
        .await
    }

    pub(crate) async fn list_scheduled_task_configs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredScheduledTaskConfig>, i64), StorageError> {
        self.database
            .list_scheduled_task_configs(offset, limit)
            .await
    }

    pub(crate) async fn list_scheduled_task_plans(
        &self,
        offset: i64,
        limit: i64,
        task_type: Option<&str>,
        search: Option<&str>,
    ) -> Result<(Vec<StoredScheduledTaskPlan>, i64), StorageError> {
        self.database
            .list_scheduled_task_plans(offset, limit, task_type, search)
            .await
    }

    pub(crate) async fn create_scheduled_task_plan(
        &self,
        request: crate::application::admin_scheduled_tasks::ScheduledTaskPlanCreate,
    ) -> Result<
        Option<StoredScheduledTaskPlan>,
        crate::application::admin_scheduled_tasks::ScheduledTaskPlanCreateError,
    > {
        let result = crate::application::admin_scheduled_tasks::create_scheduled_task_plan(
            &self.database,
            request,
        )
        .await;
        if result.is_ok() {
            self.mark_plans_dirty();
        }
        result
    }

    pub(crate) async fn update_scheduled_task_plan(
        &self,
        plan_id: &str,
        update: crate::application::admin_scheduled_tasks::ScheduledTaskPlanUpdate,
    ) -> Result<
        Option<StoredScheduledTaskPlan>,
        crate::application::admin_scheduled_tasks::ScheduledTaskPlanUpdateError,
    > {
        let result = crate::application::admin_scheduled_tasks::update_scheduled_task_plan(
            &self.database,
            plan_id,
            update,
        )
        .await;
        if result.is_ok() {
            self.mark_plans_dirty();
        }
        result
    }

    pub(crate) async fn delete_scheduled_task_plan(
        &self,
        plan_id: &str,
    ) -> Result<bool, StorageError> {
        let deleted = self.database.delete_scheduled_task_plan(plan_id).await?;
        if deleted {
            self.mark_plans_dirty();
        }
        Ok(deleted)
    }

    pub(crate) async fn run_scheduled_task_plan(
        &self,
        plan_id: &str,
    ) -> Result<
        crate::application::admin_scheduled_tasks::ScheduledTaskPlanRun,
        crate::application::admin_scheduled_tasks::ScheduledTaskPlanRunError,
    > {
        let result = crate::application::admin_scheduled_tasks::run_scheduled_task_plan(
            &self.database,
            Some(self),
            plan_id,
        )
        .await;
        self.mark_plans_dirty();
        result
    }

    pub(crate) async fn update_scheduled_task_config(
        &self,
        libraries: &crate::application::libraries::LibraryService,
        plugins: &PluginService,
        update: crate::application::admin_scheduled_tasks::ScheduledTaskConfigUpdate,
    ) -> Result<
        StoredScheduledTaskConfig,
        crate::application::admin_scheduled_tasks::ScheduledTaskConfigUpdateError,
    > {
        let result = crate::application::admin_scheduled_tasks::update_scheduled_task_config(
            Some(&self.database),
            Some(libraries),
            Some(plugins),
            update,
        )
        .await;
        if result.is_ok() {
            self.mark_plans_dirty();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{SCHEDULER_PAGE_SIZE, next_scheduler_page_offset, task_key};
    use crate::storage::StoredScheduledTaskConfig;

    #[test]
    fn scheduler_pagination_stops_without_extra_empty_page() {
        assert_eq!(
            next_scheduler_page_offset(0, 0, SCHEDULER_PAGE_SIZE, 0),
            None
        );
        assert_eq!(
            next_scheduler_page_offset(0, 3, SCHEDULER_PAGE_SIZE, 3),
            None
        );
        assert_eq!(
            next_scheduler_page_offset(
                0,
                usize::try_from(SCHEDULER_PAGE_SIZE).expect("page size fits usize"),
                SCHEDULER_PAGE_SIZE,
                SCHEDULER_PAGE_SIZE,
            ),
            None
        );
        assert_eq!(
            next_scheduler_page_offset(
                0,
                usize::try_from(SCHEDULER_PAGE_SIZE).expect("page size fits usize"),
                SCHEDULER_PAGE_SIZE,
                SCHEDULER_PAGE_SIZE + 1,
            ),
            Some(SCHEDULER_PAGE_SIZE)
        );
        assert_eq!(
            next_scheduler_page_offset(
                SCHEDULER_PAGE_SIZE,
                1,
                SCHEDULER_PAGE_SIZE,
                SCHEDULER_PAGE_SIZE + 1,
            ),
            None
        );
        // Empty page terminates even if `total` exceeded the next offset due to concurrent deletes.
        assert_eq!(
            next_scheduler_page_offset(0, 0, SCHEDULER_PAGE_SIZE, SCHEDULER_PAGE_SIZE + 10),
            None
        );
    }

    #[test]
    fn task_key_contains_owner_and_type() {
        let task = StoredScheduledTaskConfig {
            owner_type: "LIBRARY".to_owned(),
            owner_id: "library".to_owned(),
            task_type: "RECONCILIATION_SCAN".to_owned(),
            plan_id: None,
            task_name: String::new(),
            task_description: String::new(),
            source_type: String::new(),
            plugin_id: None,
            cron_or_interval: None,
            is_enabled: false,
            resource_limit_json: String::new(),
            created_at: 0,
            updated_at: 0,
            library_name: None,
        };
        assert_eq!(task_key(&task), "LIBRARY:library:RECONCILIATION_SCAN");
    }

    #[tokio::test]
    async fn idle_run_once_skips_repeat_recommendation_and_cron_queries_within_same_minute()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering;

        let (temp, database) = crate::storage::test_database().await?;
        let plugins = crate::application::plugins::PluginService::new(
            database.clone(),
            temp.path().join("config"),
        );
        let strm_probe = crate::application::strm_probe::StrmProbeService::new(
            database.clone(),
            plugins.clone(),
        );
        let service = super::ScheduledTaskService::new(database.clone(), plugins, strm_probe, None);

        // First tick checks recommendation stats and loads scheduled task plans/configs.
        database.reset_query_count();
        service.run_once().await;
        assert!(database.query_count() > 0);
        let checked_batch = service
            .last_checked_recommendation_batch_key
            .load(Ordering::Acquire);
        assert_ne!(checked_batch, i64::MIN);
        assert!(!service.plans_dirty.load(Ordering::Acquire));

        // Second tick within the same UTC minute skips both DB paths completely.
        let before_minute = time::OffsetDateTime::now_utc()
            .unix_timestamp()
            .div_euclid(60);
        database.reset_query_count();
        service.run_once().await;
        let after_minute = time::OffsetDateTime::now_utc()
            .unix_timestamp()
            .div_euclid(60);
        if before_minute == after_minute {
            assert_eq!(database.query_count(), 0);
        }

        // Marking plans dirty re-runs plan/config queries while still skipping recommendation stats.
        service.mark_plans_dirty();
        database.reset_query_count();
        service.run_once().await;
        assert!(database.query_count() > 0);
        assert_eq!(
            service
                .last_checked_recommendation_batch_key
                .load(Ordering::Acquire),
            checked_batch
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_schedules_avoid_minute_boundary_reloads_and_worker_wakes_on_notify()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{sync::atomic::Ordering, time::Duration};

        let (temp, database) = crate::storage::test_database().await?;
        let plugins = crate::application::plugins::PluginService::new(
            database.clone(),
            temp.path().join("config"),
        );
        let strm_probe = crate::application::strm_probe::StrmProbeService::new(
            database.clone(),
            plugins.clone(),
        );
        let deletion = crate::application::library_deletion::LibraryDeletionService::new(
            database.clone(),
            None,
            None,
            None,
        );
        let service = super::ScheduledTaskService::new(database.clone(), plugins, strm_probe, None)
            .with_library_deletion(deletion.clone());

        // Populate cache on initial run.
        service.run_once().await;

        // Even when the minute rolls over, cached plans/configs are evaluated purely in memory
        // (1 lightweight wakeup probe, zero plan/config reloads).
        service.last_cron_minute.store(i64::MIN, Ordering::Release);
        database.reset_query_count();
        let idle_delay = service.run_once_and_next_delay().await;
        assert_eq!(
            database.query_count(),
            1,
            "minute boundary with clean schedule cache must only run the single wakeup probe"
        );
        assert!(
            idle_delay >= super::MIN_WAKE_SLEEP && idle_delay <= super::IDLE_MAX_SLEEP_SQLITE,
            "idle scheduler delay must stay within bounds, got {idle_delay:?}"
        );

        // Spawn the background worker: while idle it executes zero queries, and requesting a
        // library deletion wakes it promptly via Notify rather than waiting for the idle cap.
        service.spawn().await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        database.reset_query_count();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            database.query_count(),
            0,
            "idle scheduled task worker must not poll on a short timer"
        );

        let library_id: crate::domain::ids::LibraryId =
            "018f0000-0000-7000-8000-0000000000aa".parse()?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, 'Notify Delete', 'MOVIE')")
            .bind(library_id.to_string())
            .execute(database.pool())
            .await?;
        let job = deletion.request(library_id).await?;
        assert_eq!(job.status, "PENDING");

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let remaining: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM libraries WHERE id = ?")
                        .bind(library_id.to_string())
                        .fetch_one(database.pool())
                        .await?;
                if remaining == 0 {
                    break Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;

        service.shutdown().await;
        Ok(())
    }

    #[test]
    fn next_cached_cron_unix_finds_exact_next_minute_within_window() {
        use std::time::Duration;
        use time::{Date, Month, Time};

        let base = Date::from_calendar_date(2026, Month::August, 10)
            .expect("valid date")
            .with_time(Time::from_hms(2, 57, 25).expect("valid time"))
            .assume_utc()
            .unix_timestamp();
        let expected_3am = Date::from_calendar_date(2026, Month::August, 10)
            .expect("valid date")
            .with_time(Time::from_hms(3, 0, 0).expect("valid time"))
            .assume_utc()
            .unix_timestamp();

        let mut snapshot = super::CachedScheduleSnapshot::default();
        let schedule = crate::application::schedule::parse_cron("0 3 * * *").expect("valid cron");
        snapshot.standalone_tasks.push(super::CachedStandaloneTask {
            key: "GLOBAL:global:STRM_MEDIA_INFO".to_owned(),
            schedule_text: "0 3 * * *".to_owned(),
            schedule,
            task: StoredScheduledTaskConfig {
                owner_type: "GLOBAL".to_owned(),
                owner_id: "global".to_owned(),
                task_type: "STRM_MEDIA_INFO".to_owned(),
                plan_id: None,
                task_name: String::new(),
                task_description: String::new(),
                source_type: "SYSTEM".to_owned(),
                plugin_id: None,
                cron_or_interval: Some("0 3 * * *".to_owned()),
                is_enabled: true,
                resource_limit_json: "{}".to_owned(),
                created_at: 0,
                updated_at: 0,
                library_name: None,
            },
        });

        assert_eq!(
            super::next_cached_cron_unix(&snapshot, base, Duration::from_secs(300)),
            Some(expected_3am)
        );
        assert_eq!(
            super::next_cached_cron_unix(&snapshot, base, Duration::from_secs(60)),
            None,
            "cron outside the sleep cap must not pull the deadline forward"
        );
    }
}
