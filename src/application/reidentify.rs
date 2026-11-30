use std::{
    collections::{HashMap, HashSet},
    env, fmt,
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};
use uuid::Uuid;

use crate::{
    application::{
        actor_enrichment::ActorEnrichmentQueue,
        admin_events::{AdminEventHub, AdminEventScope},
        candidates::{
            FillMissingRequestPlan, ImageSelectionPolicy, MetadataAttemptHistory,
            MetadataCandidateError, MetadataCandidatePage, MetadataCandidateService,
            MetadataCandidateView, MetadataRequestPlan, MetadataSelectionError,
            MetadataSelectionMode, MetadataSelectionService, ScraperAttemptFailure,
            SelectionInputs, has_selected_provider_id,
        },
        notification_template::bounded_display_text,
        scraper::{
            ResolvedScraper, ScraperError, ScraperFailureCause, ScraperProvider, ScraperResolver,
        },
        thumbnail_policy::thumbnail_scraper_retry_at,
        webhooks::{WebhookEventType, WebhookService},
    },
    observability::resources::ResourceMetrics,
    storage::{Database, StorageError, StoredMetadataReidentifyItem, StoredMetadataReidentifyJob},
};

pub const METADATA_MATCH_CONCURRENCY: usize = 16;
const METADATA_GLOBAL_WORKER_LIMIT: usize = METADATA_MATCH_CONCURRENCY;
const METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT: usize = 4;
const METADATA_FILL_MISSING_MAX_WORKER_LIMIT: usize = 12;
const METADATA_FILL_MISSING_CONCURRENCY_ENV: &str = "LUX_METADATA_CONCURRENCY";
const METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY: usize = 32;
const METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT: usize = 32;
const METADATA_FILL_MISSING_DISPATCH_COALESCE_WINDOW: Duration = Duration::from_secs(1);
const METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE: i64 = 100;
const METADATA_FILL_MISSING_AUTO_DISPATCH_RETRY_DELAY: Duration = Duration::from_secs(1);
const METADATA_AUTOMATIC_RETRY_PAGE_SIZE: i64 = 100;
const METADATA_SHUTDOWN_RECOVERY_PAGE_SIZE: i64 = 100;
const SQLITE_METADATA_DEFAULT_CONCURRENCY: usize = 4;
const POSTGRES_METADATA_DEFAULT_CONCURRENCY: usize = 4;
const METADATA_JOB_ITEM_PAGE_SIZE: i64 = 100;
const METADATA_PROGRESS_EVENT_INTERVAL: Duration = Duration::from_secs(1);
const AUTO_MATCH_MIN_SCORE: f64 = 85.0;

#[cfg(feature = "performance-benchmarks")]
#[doc(hidden)]
pub type MetadataBenchmarkItemTimings = Arc<Mutex<Vec<(String, u128)>>>;

static METADATA_GLOBAL_PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
static METADATA_FILL_MISSING_GLOBAL_PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
static METADATA_FILL_MISSING_CONFIGURED_WORKER_LIMIT: OnceLock<usize> = OnceLock::new();

/// One item's configured library scrapers plus its legacy `libraries.scraper_id`.
///
/// This is one entry of `Database::list_item_scraper_configurations_by_ids`.
type StoredItemScraperConfiguration = (Vec<crate::storage::StoredLibraryScraper>, Option<String>);

/// Rows one claim batch reads for all of its items instead of one read per item.
///
/// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4: a job claims up to
/// `worker_permits.len()` items at once, so the per-item configuration and retry-history reads can
/// be two statements per batch.
///
/// Both snapshots are safe because a worker only writes rows keyed by the item it owns:
///
/// - Scraper configurations come from `media_items`/`libraries`/`library_scrapers`. A metadata job
///   never writes those rows, so the snapshot stays valid for the item's whole lifetime.
/// - Attempt history (`metadata_capability_attempts`/`metadata_image_attempts`) is written by the
///   item's own search/selection. The snapshot is therefore only handed to the request plan that
///   runs before the item's first attempt; every later read (see the backup fallback loop) still
///   goes to the database.
#[derive(Default)]
struct ClaimBatchPrefetch {
    /// `None` when the batch has no resolver or the batch read failed; the worker then falls back
    /// to the per-item read it used before.
    scraper_configurations: Option<HashMap<String, StoredItemScraperConfiguration>>,
    /// `None` when the batch did not prefetch history (other modes, or the read failed).
    metadata_attempts: Option<HashMap<String, MetadataAttemptHistory>>,
}

/// One item's slice of [`ClaimBatchPrefetch`].
#[derive(Default)]
struct ItemPrefetch {
    /// `Some(..)` replaces the per-item configuration read; an empty row set means the item has no
    /// configured scrapers, exactly like a batch read that returned no rows for it.
    scraper_configuration: Option<StoredItemScraperConfiguration>,
    metadata_attempts: Option<MetadataAttemptHistory>,
}

impl ClaimBatchPrefetch {
    fn for_item(&self, item_id: &str) -> ItemPrefetch {
        ItemPrefetch {
            scraper_configuration: self
                .scraper_configurations
                .as_ref()
                .map(|configurations| configurations.get(item_id).cloned().unwrap_or_default()),
            metadata_attempts: self
                .metadata_attempts
                .as_ref()
                .map(|attempts| attempts.get(item_id).cloned().unwrap_or_default()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MetadataConcurrencySettingSource {
    Unset,
    Explicit,
    Clamped,
    Invalid,
}

fn parse_metadata_fill_missing_concurrency(
    configured: Option<&str>,
) -> (usize, MetadataConcurrencySettingSource) {
    let Some(value) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return (
            METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT,
            MetadataConcurrencySettingSource::Unset,
        );
    };
    match value.parse::<i128>() {
        Ok(parsed) => {
            let limit = parsed.clamp(1, METADATA_FILL_MISSING_MAX_WORKER_LIMIT as i128);
            let source = if parsed == limit {
                MetadataConcurrencySettingSource::Explicit
            } else {
                MetadataConcurrencySettingSource::Clamped
            };
            (limit as usize, source)
        }
        Err(_)
            if value.strip_prefix('-').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            }) =>
        {
            (1, MetadataConcurrencySettingSource::Clamped)
        }
        Err(_)
            if {
                let digits = value.strip_prefix('+').unwrap_or(value);
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            } =>
        {
            (
                METADATA_FILL_MISSING_MAX_WORKER_LIMIT,
                MetadataConcurrencySettingSource::Clamped,
            )
        }
        Err(_) => (
            METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT,
            MetadataConcurrencySettingSource::Invalid,
        ),
    }
}

fn metadata_fill_missing_configured_worker_limit() -> usize {
    *METADATA_FILL_MISSING_CONFIGURED_WORKER_LIMIT.get_or_init(|| {
        let configured = env::var(METADATA_FILL_MISSING_CONCURRENCY_ENV).ok();
        metadata_fill_missing_worker_limit_from_setting(configured.as_deref())
    })
}

fn metadata_fill_missing_worker_limit_from_setting(configured: Option<&str>) -> usize {
    let (limit, source) = parse_metadata_fill_missing_concurrency(configured);
    match source {
        MetadataConcurrencySettingSource::Clamped => tracing::warn!(
            worker_limit = limit,
            hard_limit = METADATA_FILL_MISSING_MAX_WORKER_LIMIT,
            "LUX_METADATA_CONCURRENCY was outside the supported range and has been clamped"
        ),
        MetadataConcurrencySettingSource::Invalid => tracing::warn!(
            worker_limit = limit,
            hard_limit = METADATA_FILL_MISSING_MAX_WORKER_LIMIT,
            "LUX_METADATA_CONCURRENCY was invalid and the default worker limit will be used"
        ),
        MetadataConcurrencySettingSource::Unset | MetadataConcurrencySettingSource::Explicit => {}
    }
    limit
}

fn metadata_global_permits() -> Arc<Semaphore> {
    METADATA_GLOBAL_PERMITS
        .get_or_init(|| Arc::new(Semaphore::new(METADATA_GLOBAL_WORKER_LIMIT)))
        .clone()
}

fn metadata_fill_missing_global_permits() -> Arc<Semaphore> {
    METADATA_FILL_MISSING_GLOBAL_PERMITS
        .get_or_init(|| {
            Arc::new(Semaphore::new(
                metadata_fill_missing_configured_worker_limit(),
            ))
        })
        .clone()
}

struct MetadataWorkerPermit {
    _global: OwnedSemaphorePermit,
    _fill_missing: Option<OwnedSemaphorePermit>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetadataRefreshMode {
    Reidentify,
    FillMissing,
    FullRefresh,
}

impl MetadataRefreshMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reidentify => "REIDENTIFY",
            Self::FillMissing => "FILL_MISSING",
            Self::FullRefresh => "FULL_REFRESH",
        }
    }
}

#[derive(Clone)]
pub struct MetadataReidentifyService {
    database: Database,
    candidates: MetadataCandidateService,
    selection: Option<MetadataSelectionService>,
    scraper: ScraperProvider,
    resolver: Option<ScraperResolver>,
    admin_events: AdminEventHub,
    resources: ResourceMetrics,
    webhooks: Option<WebhookService>,
    progress_events: MetadataProgressEventGate,
    worker_permits: Arc<Semaphore>,
    fill_missing_worker_permits: Arc<Semaphore>,
    fill_missing_worker_limit: usize,
    #[cfg(feature = "performance-benchmarks")]
    benchmark_item_timings: Option<MetadataBenchmarkItemTimings>,
    fill_missing_dispatchers: Option<MetadataFillMissingDispatchers>,
    running_jobs: MetadataJobOwners,
    library_job_creation: Arc<AsyncMutex<()>>,
    actor_enrichment: ActorEnrichmentQueue,
}

#[derive(Clone)]
struct MetadataFillMissingDispatchers {
    state: Arc<AsyncMutex<MetadataFillMissingDispatcherState>>,
    shutdown_watch: watch::Sender<bool>,
}

#[derive(Default)]
struct MetadataFillMissingDispatcherState {
    shutting_down: bool,
    by_library: HashMap<String, MetadataFillMissingDispatcher>,
}

struct MetadataFillMissingDispatcher {
    sender: mpsc::Sender<String>,
    pending_jobs: Arc<Mutex<MetadataFillMissingPendingJobs>>,
    automatic_wakeup: mpsc::Sender<()>,
    worker: JoinHandle<()>,
}

#[derive(Default)]
struct MetadataFillMissingPendingJobs {
    job_ids: HashSet<String>,
    completion_senders: HashMap<String, oneshot::Sender<()>>,
}

#[derive(Debug)]
pub enum MetadataDispatchError {
    InvalidJob,
    ShuttingDown,
    QueueClosed,
    StateUnavailable,
    Storage(String),
}

impl fmt::Display for MetadataDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJob => {
                formatter.write_str("metadata job is not a single-library FILL_MISSING job")
            }
            Self::ShuttingDown => formatter.write_str("metadata job dispatcher is shutting down"),
            Self::QueueClosed => formatter.write_str("metadata job dispatcher queue is closed"),
            Self::StateUnavailable => {
                formatter.write_str("metadata dispatcher state lock is unavailable")
            }
            Self::Storage(error) => {
                write!(
                    formatter,
                    "metadata job could not be verified before dispatch: {error}"
                )
            }
        }
    }
}

impl std::error::Error for MetadataDispatchError {}

impl Default for MetadataFillMissingDispatchers {
    fn default() -> Self {
        let (shutdown_watch, _) = watch::channel(false);
        Self {
            state: Arc::new(AsyncMutex::new(
                MetadataFillMissingDispatcherState::default(),
            )),
            shutdown_watch,
        }
    }
}

async fn run_fill_missing_dispatcher_loop<F, Fut, R, RFut, Q, QFut>(
    mut receiver: mpsc::Receiver<String>,
    pending_jobs: Arc<Mutex<MetadataFillMissingPendingJobs>>,
    mut automatic_wakeup_receiver: mpsc::Receiver<()>,
    automatic_wakeup_sender: mpsc::Sender<()>,
    mut run_job: F,
    mut recover_failed_job: R,
    mut list_automatic_jobs: Q,
) where
    F: FnMut(String) -> Fut + Send + 'static,
    Fut: Future<Output = bool> + Send + 'static,
    R: FnMut(String) -> RFut + Send + 'static,
    RFut: Future<Output = ()> + Send + 'static,
    Q: FnMut() -> QFut + Send + 'static,
    QFut: Future<Output = Result<Vec<String>, String>> + Send + 'static,
{
    let mut wait_for_coalescing_window = true;
    loop {
        tokio::select! {
            maybe_job_id = receiver.recv() => {
                let Some(job_id) = maybe_job_id else {
                    break;
                };
                if wait_for_coalescing_window {
                    tokio::time::sleep(METADATA_FILL_MISSING_DISPATCH_COALESCE_WINDOW).await;
                }
                run_fill_missing_dispatcher_job(
                    job_id.clone(),
                    &mut run_job,
                    &mut recover_failed_job,
                )
                .await;
                let completion_sender = take_fill_missing_completion(&pending_jobs, &job_id);
                wait_for_coalescing_window = receiver.is_empty();
                if let Some(completion_sender) = completion_sender {
                    let _ = completion_sender.send(());
                }
            }
            automatic_wakeup = automatic_wakeup_receiver.recv() => {
                if automatic_wakeup.is_none() {
                    break;
                }
                if wait_for_coalescing_window {
                    tokio::time::sleep(METADATA_FILL_MISSING_DISPATCH_COALESCE_WINDOW).await;
                }
                match list_automatic_jobs().await {
                    Ok(job_ids) if job_ids.is_empty() => {
                        wait_for_coalescing_window = true;
                    }
                    Ok(job_ids) => {
                        let page_is_full = job_ids.len() >= METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize;
                        let mut retry = false;
                        for job_id in job_ids {
                            let settled = run_fill_missing_dispatcher_job(
                                job_id.clone(),
                                &mut run_job,
                                &mut recover_failed_job,
                            )
                            .await;
                            if settled {
                                let completion_sender =
                                    take_fill_missing_completion(&pending_jobs, &job_id);
                                if let Some(completion_sender) = completion_sender {
                                    let _ = completion_sender.send(());
                                }
                            }
                            if !settled {
                                retry = true;
                                break;
                            }
                        }
                        if retry {
                            tokio::time::sleep(METADATA_FILL_MISSING_AUTO_DISPATCH_RETRY_DELAY).await;
                            let _ = automatic_wakeup_sender.try_send(());
                            wait_for_coalescing_window = false;
                        } else if page_is_full {
                            let _ = automatic_wakeup_sender.try_send(());
                            wait_for_coalescing_window = false;
                        } else {
                            wait_for_coalescing_window = true;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "automatic FILL_MISSING queue could not be drained");
                        tokio::time::sleep(METADATA_FILL_MISSING_AUTO_DISPATCH_RETRY_DELAY).await;
                        let _ = automatic_wakeup_sender.try_send(());
                        wait_for_coalescing_window = false;
                    }
                }
            }
        }
    }
}

fn signal_automatic_fill_missing_queue(
    sender: &mpsc::Sender<()>,
) -> Result<(), MetadataDispatchError> {
    match sender.try_send(()) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(())) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(())) => Err(MetadataDispatchError::QueueClosed),
    }
}

fn take_fill_missing_completion(
    pending_jobs: &Mutex<MetadataFillMissingPendingJobs>,
    job_id: &str,
) -> Option<oneshot::Sender<()>> {
    let Ok(mut pending_jobs) = pending_jobs.lock() else {
        return None;
    };
    pending_jobs.job_ids.remove(job_id);
    pending_jobs.completion_senders.remove(job_id)
}

async fn run_fill_missing_dispatcher_job<F, Fut, R, RFut>(
    job_id: String,
    run_job: &mut F,
    recover_failed_job: &mut R,
) -> bool
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = bool> + Send + 'static,
    R: FnMut(String) -> RFut,
    RFut: Future<Output = ()> + Send + 'static,
{
    match tokio::spawn(run_job(job_id.clone())).await {
        Ok(settled) => settled,
        Err(error) => {
            tracing::error!(
                job_id,
                worker_panicked = error.is_panic(),
                worker_cancelled = error.is_cancelled(),
                "FILL_MISSING dispatcher job runner stopped unexpectedly"
            );
            recover_failed_job(job_id).await;
            true
        }
    }
}

async fn reserve_fill_missing_queue_capacity<'a>(
    sender: &'a mpsc::Sender<String>,
    shutdown_watch: &mut watch::Receiver<bool>,
) -> Result<mpsc::Permit<'a, String>, MetadataDispatchError> {
    tokio::select! {
        result = sender.reserve() => result.map_err(|_| MetadataDispatchError::QueueClosed),
        changed = shutdown_watch.changed() => {
            let _ = changed;
            Err(MetadataDispatchError::ShuttingDown)
        }
    }
}

/// Whether a dispatch failure leaves a persisted QUEUED job that nothing will
/// ever run. `ShuttingDown` is excluded: the process is exiting and the
/// shutdown/startup cleanup already settles every unfinished job.
fn dispatch_error_strands_queued_job(error: &MetadataDispatchError) -> bool {
    !matches!(
        error,
        MetadataDispatchError::InvalidJob | MetadataDispatchError::ShuttingDown
    )
}

fn dispatch_panic_outcome(cancel_requested: bool) -> (&'static str, Option<&'static str>) {
    if cancel_requested {
        ("CANCELLED", None)
    } else {
        ("FAILED", Some("WORKER_PANICKED"))
    }
}

impl MetadataFillMissingDispatchers {
    async fn dispatcher_for_library(
        &self,
        service: MetadataReidentifyService,
        library_id: &str,
    ) -> Result<
        (
            mpsc::Sender<String>,
            Arc<Mutex<MetadataFillMissingPendingJobs>>,
            mpsc::Sender<()>,
        ),
        MetadataDispatchError,
    > {
        let mut state = self.state.lock().await;
        if state.shutting_down {
            return Err(MetadataDispatchError::ShuttingDown);
        }
        if let Some(dispatcher) = state.by_library.get(library_id) {
            return Ok((
                dispatcher.sender.clone(),
                Arc::clone(&dispatcher.pending_jobs),
                dispatcher.automatic_wakeup.clone(),
            ));
        }

        let (sender, receiver) =
            mpsc::channel::<String>(METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let (automatic_wakeup, automatic_wakeup_receiver) = mpsc::channel(1);
        let worker_pending_jobs = Arc::clone(&pending_jobs);
        let worker_automatic_wakeup = automatic_wakeup.clone();
        let worker_service = service.without_fill_missing_dispatchers();
        let worker_run_service = worker_service.clone();
        let worker_recovery_service = worker_service.clone();
        let worker_queue_service = worker_service.clone();
        let worker_library_id = library_id.to_owned();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            worker_pending_jobs,
            automatic_wakeup_receiver,
            worker_automatic_wakeup,
            move |job_id| {
                let service = worker_run_service.clone();
                async move {
                    service.run(&job_id).await;
                    match service.database.find_metadata_reidentify_job(&job_id).await {
                        Ok(Some(job)) => job.status != "QUEUED",
                        Ok(None) => true,
                        Err(error) => {
                            tracing::error!(job_id, %error, "metadata job status could not be checked after dispatch");
                            false
                        }
                    }
                }
            },
            move |job_id| {
                let service = worker_recovery_service.clone();
                async move { service.fail_panicked_dispatch_job(&job_id).await }
            },
            move || {
                let service = worker_queue_service.clone();
                let library_id = worker_library_id.clone();
                async move {
                    service
                        .database
                        .list_queued_automatic_fill_missing_job_ids(
                            &library_id,
                            None,
                            None,
                            METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE,
                        )
                        .await
                        .map(|jobs| jobs.into_iter().map(|(job_id, _)| job_id).collect())
                        .map_err(|error| error.to_string())
                }
            },
        ));
        state.by_library.insert(
            library_id.to_owned(),
            MetadataFillMissingDispatcher {
                sender: sender.clone(),
                pending_jobs: Arc::clone(&pending_jobs),
                automatic_wakeup: automatic_wakeup.clone(),
                worker,
            },
        );
        Ok((sender, pending_jobs, automatic_wakeup))
    }

    async fn wake_automatic(
        &self,
        service: MetadataReidentifyService,
        library_id: &str,
    ) -> Result<(), MetadataDispatchError> {
        let (sender, _, automatic_wakeup) =
            self.dispatcher_for_library(service, library_id).await?;
        let state = self.state.lock().await;
        if state.shutting_down
            || !state
                .by_library
                .get(library_id)
                .is_some_and(|dispatcher| dispatcher.sender.same_channel(&sender))
        {
            return Err(MetadataDispatchError::ShuttingDown);
        }
        signal_automatic_fill_missing_queue(&automatic_wakeup)?;
        Ok(())
    }

    async fn enqueue(
        &self,
        service: MetadataReidentifyService,
        library_id: &str,
        job_id: &str,
        automatic: bool,
    ) -> Result<Option<oneshot::Receiver<()>>, MetadataDispatchError> {
        let (sender, pending_jobs, automatic_wakeup) =
            self.dispatcher_for_library(service, library_id).await?;
        if automatic {
            let state = self.state.lock().await;
            if state.shutting_down
                || !state
                    .by_library
                    .get(library_id)
                    .is_some_and(|dispatcher| dispatcher.sender.same_channel(&sender))
            {
                return Err(MetadataDispatchError::ShuttingDown);
            }
            let completion_receiver = {
                let mut pending = pending_jobs
                    .lock()
                    .map_err(|_| MetadataDispatchError::StateUnavailable)?;
                if pending.job_ids.len() >= METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT
                    || !pending.job_ids.insert(job_id.to_owned())
                {
                    None
                } else {
                    let (completion_sender, completion_receiver) = oneshot::channel();
                    pending
                        .completion_senders
                        .insert(job_id.to_owned(), completion_sender);
                    Some(completion_receiver)
                }
            };
            if let Err(error) = signal_automatic_fill_missing_queue(&automatic_wakeup) {
                let _ = take_fill_missing_completion(&pending_jobs, job_id);
                return Err(error);
            }
            drop(state);
            return Ok(completion_receiver);
        }

        let mut shutdown_watch = self.shutdown_watch.subscribe();
        let permit = reserve_fill_missing_queue_capacity(&sender, &mut shutdown_watch).await?;
        let state = self.state.lock().await;
        if state.shutting_down
            || !state
                .by_library
                .get(library_id)
                .is_some_and(|dispatcher| dispatcher.sender.same_channel(&sender))
        {
            return Err(MetadataDispatchError::ShuttingDown);
        }
        let mut pending = pending_jobs
            .lock()
            .map_err(|_| MetadataDispatchError::StateUnavailable)?;
        if !pending.job_ids.insert(job_id.to_owned()) {
            return Ok(None);
        }
        let (completion_sender, completion_receiver) = oneshot::channel();
        pending
            .completion_senders
            .insert(job_id.to_owned(), completion_sender);
        permit.send(job_id.to_owned());
        drop(pending);
        drop(state);
        Ok(Some(completion_receiver))
    }

    async fn is_shutting_down(&self) -> Result<bool, MetadataDispatchError> {
        Ok(self.state.lock().await.shutting_down)
    }

    async fn shutdown(&self) -> Option<Vec<JoinHandle<()>>> {
        let dispatchers = {
            let mut state = self.state.lock().await;
            if state.shutting_down {
                return None;
            }
            state.shutting_down = true;
            self.shutdown_watch.send_replace(true);
            std::mem::take(&mut state.by_library)
        };
        let mut workers = Vec::with_capacity(dispatchers.len());
        for (_, dispatcher) in dispatchers {
            drop(dispatcher.sender);
            workers.push(dispatcher.worker);
        }
        Some(workers)
    }
}

#[derive(Clone, Default)]
struct MetadataProgressEventGate {
    last_published: Arc<Mutex<HashMap<String, Instant>>>,
}

impl MetadataProgressEventGate {
    fn should_publish(&self, job_id: &str) -> bool {
        let now = Instant::now();
        let Ok(mut last_published) = self.last_published.lock() else {
            return true;
        };
        if last_published
            .get(job_id)
            .is_some_and(|last| now.duration_since(*last) < METADATA_PROGRESS_EVENT_INTERVAL)
        {
            return false;
        }
        last_published.insert(job_id.to_owned(), now);
        true
    }

    fn clear(&self, job_id: &str) {
        if let Ok(mut last_published) = self.last_published.lock() {
            last_published.remove(job_id);
        }
    }
}

#[derive(Clone, Default)]
struct MetadataJobOwners {
    active: Arc<Mutex<HashMap<String, Arc<MetadataJobCancellation>>>>,
}

#[derive(Default)]
struct MetadataJobCancellation {
    cancelled: AtomicBool,
    notify: Notify,
}

impl MetadataJobCancellation {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancelled.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

impl MetadataJobOwners {
    fn claim(&self, job_id: &str) -> Option<MetadataJobOwnerGuard> {
        let Ok(mut active) = self.active.lock() else {
            return None;
        };
        if active.contains_key(job_id) {
            return None;
        }
        let cancellation = Arc::new(MetadataJobCancellation::default());
        active.insert(job_id.to_owned(), Arc::clone(&cancellation));
        Some(MetadataJobOwnerGuard {
            job_id: job_id.to_owned(),
            active: Arc::clone(&self.active),
            cancellation,
        })
    }

    fn notify_cancel_requested(&self, job_id: &str) {
        if let Ok(active) = self.active.lock()
            && let Some(cancellation) = active.get(job_id)
        {
            cancellation.cancel();
        }
    }
}

struct MetadataJobOwnerGuard {
    job_id: String,
    active: Arc<Mutex<HashMap<String, Arc<MetadataJobCancellation>>>>,
    cancellation: Arc<MetadataJobCancellation>,
}

impl MetadataJobOwnerGuard {
    fn cancellation(&self) -> &MetadataJobCancellation {
        &self.cancellation
    }
}

enum RefreshItemOutcome {
    Confirmed(i64),
    NeedsReview(i64),
    SkippedInactive(i64),
}

struct RefreshItemOptions<'a> {
    scraper_id: Option<String>,
    supplemental: bool,
    preserve_identity: bool,
    request_plan: Option<MetadataRequestPlan>,
    image_policy: Option<ImageSelectionPolicy>,
    /// The item snapshot to reuse for the selection step, when the caller can prove nothing
    /// rewrote the row since it was read (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M8).
    current: Option<&'a crate::storage::StoredMediaMetadata>,
}

impl Drop for MetadataJobOwnerGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.job_id);
        }
    }
}

impl MetadataReidentifyService {
    pub async fn shutdown(&self) {
        if let Some(dispatchers) = self.fill_missing_dispatchers.as_ref() {
            if let Some(workers) = dispatchers.shutdown().await {
                let actor_enrichment = self.actor_enrichment.clone();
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
                });
            }
        } else {
            self.actor_enrichment.shutdown().await;
        }
    }

    async fn fail_panicked_dispatch_job(&self, job_id: &str) {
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

    fn without_fill_missing_dispatchers(&self) -> Self {
        let mut service = self.clone();
        service.fill_missing_dispatchers = None;
        service
    }

    pub fn new<T>(database: Database, scraper: T) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self {
            candidates: MetadataCandidateService::new(database.clone()),
            selection: None,
            database,
            scraper: scraper.into(),
            resolver: None,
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

    pub fn with_resolver<T>(database: Database, scraper: T, resolver: ScraperResolver) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self::with_resolver_and_selection(database, scraper, resolver, None)
    }

    pub fn with_selection<T>(
        database: Database,
        scraper: T,
        selection: Option<MetadataSelectionService>,
    ) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self {
            candidates: MetadataCandidateService::new(database.clone()),
            selection,
            database,
            scraper: scraper.into(),
            resolver: None,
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

    pub fn with_resolver_and_selection<T>(
        database: Database,
        scraper: T,
        resolver: ScraperResolver,
        selection: Option<MetadataSelectionService>,
    ) -> Self
    where
        T: Into<ScraperProvider>,
    {
        Self {
            candidates: MetadataCandidateService::new(database.clone()),
            selection,
            database,
            scraper: scraper.into(),
            resolver: Some(resolver),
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

    fn worker_concurrency_limit(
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

    async fn enqueue_fill_missing_job_verified(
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
    async fn fail_undispatched_job(&self, job_id: &str) {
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

    async fn enqueue_fill_missing_job_inner(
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
    async fn search_item_candidates_with_scrapers(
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

    async fn search_item_candidates_with_scrapers_and_provider_ids(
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
    async fn scraper_resolution_failure(&self, error: &ScraperError) -> MetadataCandidateError {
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
    async fn scraper_label(&self, scraper: &ResolvedScraper) -> Option<String> {
        if let Some(label) = self.scraper_label_for_id(&scraper.scraper_id).await {
            return Some(label);
        }
        let provider_key = scraper.provider.provider_key().trim();
        (!provider_key.is_empty()).then(|| provider_key.to_owned())
    }

    async fn scraper_label_for_id(&self, scraper_id: &str) -> Option<String> {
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
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataReidentifyError::Selection(
                MetadataSelectionError::CandidateNotFound,
            ))?;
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

    async fn create_job_with_mode(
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

    async fn create_library_job_with_mode(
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
                // Two batch reads for the whole claim instead of two reads per item
                // (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4). The reads happen right
                // after the claim and before any worker for this batch starts, so each item's
                // snapshot still reflects everything earlier batches wrote to it.
                let prefetch = self.prefetch_claimed_items(&item_ids, mode).await;
                for (item_id, worker_permit) in item_ids.into_iter().zip(worker_permits) {
                    let service = self.clone();
                    let job_id = job_id.to_owned();
                    let job_library_name = job_library_name.clone();
                    let item_prefetch = prefetch.for_item(&item_id);
                    workers.spawn(async move {
                        let _worker_permit = worker_permit;
                        service
                            .process_item(&job_id, &item_id, mode, job_library_name, &item_prefetch)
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
        if status == "FAILED" {
            let library_name = if self.webhooks.is_some() {
                self.notification_library_name_for_id(job.library_id.as_deref())
                    .await
            } else {
                None
            };
            self.publish_webhook(
                WebhookEventType::JobFailed,
                &format!("job-failed:{job_id}"),
                json!({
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
                }),
            )
            .await;
        }
        self.publish_job_finished(job_id);
    }

    async fn metadata_reidentify_job_has_item_issues(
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

    async fn process_item(
        &self,
        job_id: &str,
        item_id: &str,
        mode: MetadataRefreshMode,
        job_library_name: Option<Option<String>>,
        prefetch: &ItemPrefetch,
    ) {
        let item_started = Instant::now();
        let mut item_title = None;
        let result = match self
            .database
            .find_media_item_metadata_with_active_state(item_id)
            .await
        {
            Ok(Some((item, false))) => {
                item_title = Some(bounded_display_text(&item.title));
                Ok(RefreshItemOutcome::SkippedInactive(0))
            }
            Ok(Some((item, true))) => {
                item_title = Some(bounded_display_text(&item.title));
                if !matches!(
                    item.item_type.as_str(),
                    "MOVIE" | "SERIES" | "SEASON" | "EPISODE"
                ) {
                    Ok(RefreshItemOutcome::Confirmed(0))
                } else if item.title.trim().is_empty() {
                    Err(MetadataReidentifyError::InvalidSearch)
                } else {
                    let request_plan = if matches!(mode, MetadataRefreshMode::FillMissing) {
                        if let Some(selection) = self.selection.as_ref() {
                            selection
                                .fill_missing_request_plan_for_current(
                                    item_id,
                                    &item,
                                    prefetch.metadata_attempts.as_ref(),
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
                    match request_plan {
                        Ok(Some(plan))
                            if matches!(mode, MetadataRefreshMode::FillMissing)
                                && metadata_request_plan_is_complete(plan.requestable) =>
                        {
                            Ok(RefreshItemOutcome::Confirmed(0))
                        }
                        Ok(request_plan) => {
                            match self
                                .providers_for_item(
                                    item_id,
                                    !matches!(mode, MetadataRefreshMode::Reidentify),
                                    prefetch.scraper_configuration.as_ref(),
                                )
                                .await
                            {
                                Ok(Some(providers)) => {
                                    if matches!(mode, MetadataRefreshMode::FillMissing)
                                        && let Some(plan) = request_plan
                                    {
                                        self.schedule_thumbnail_scraper_retry_if_needed(
                                            item_id, plan,
                                        )
                                        .await;
                                    }
                                    self.refresh_with_scraper_roles(
                                        job_id,
                                        item_id,
                                        &item,
                                        mode,
                                        &providers,
                                        request_plan.map(|plan| plan.requestable),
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
                    RefreshItemOutcome::Confirmed(candidate_count) => (candidate_count, None, true),
                    RefreshItemOutcome::NeedsReview(candidate_count) => (
                        candidate_count,
                        Some(MetadataReidentifyError::LowConfidence),
                        true,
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
                if emit_webhook && !matches!(mode, MetadataRefreshMode::Reidentify) {
                    let (item_title, library_name) = if self.webhooks.is_some() {
                        let library_name = match job_library_name {
                            Some(library_name) => library_name,
                            None => self.notification_library_name_for_item(item_id).await,
                        };
                        (item_title, library_name)
                    } else {
                        (None, None)
                    };
                    self.publish_webhook(
                        WebhookEventType::MetadataUpdated,
                        &format!("metadata-updated:{job_id}:{item_id}"),
                        json!({
                            "jobId": job_id,
                            "itemId": item_id,
                            "itemTitle": item_title,
                            "libraryName": library_name,
                            "mode": mode.as_str(),
                            "status": "COMPLETED",
                            "candidateCount": candidate_count,
                        }),
                    )
                    .await;
                }
            }
            Err(
                error @ (MetadataReidentifyError::LowConfidence
                | MetadataReidentifyError::NoCandidate),
            ) => {
                let code = error.code();
                let recorded = self
                    .database
                    .finish_metadata_reidentify_item(job_id, item_id, "COMPLETED", 0, Some(code))
                    .await;
                self.log_metadata_reidentify_item_issue(
                    job_id,
                    item_id,
                    mode,
                    "COMPLETED",
                    &error,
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
            Err(error) => {
                let code = error.code();
                let recorded = self
                    .database
                    .finish_metadata_reidentify_item(job_id, item_id, "FAILED", 0, Some(code))
                    .await;
                self.log_metadata_reidentify_item_issue(
                    job_id,
                    item_id,
                    mode,
                    "FAILED",
                    &error,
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
        }
    }

    fn log_metadata_reidentify_item_issue(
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

    async fn schedule_thumbnail_scraper_retry_if_needed(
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

    async fn notification_library_name_for_item(&self, item_id: &str) -> Option<String> {
        let library_id = self
            .database
            .find_item_library_id(item_id)
            .await
            .ok()
            .flatten();
        self.notification_library_name_for_id(library_id.as_deref())
            .await
    }

    async fn notification_library_name_for_enabled_id(&self, library_id: &str) -> Option<String> {
        self.database
            .find_library(library_id)
            .await
            .ok()
            .flatten()
            .filter(|library| library.is_enabled)
            .map(|library| bounded_display_text(&library.name))
    }

    async fn notification_library_name_for_id(&self, library_id: Option<&str>) -> Option<String> {
        let library_id = library_id?;
        self.database
            .find_library(library_id)
            .await
            .ok()
            .flatten()
            .map(|library| bounded_display_text(&library.name))
    }

    async fn publish_webhook(&self, event_type: WebhookEventType, dedupe_key: &str, data: Value) {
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

    fn publish_job_progress(&self, job_id: &str) {
        if self.progress_events.should_publish(job_id) {
            self.admin_events.publish_jobs_progress();
        }
    }

    fn publish_job_finished(&self, job_id: &str) {
        self.progress_events.clear(job_id);
        self.admin_events.publish(AdminEventScope::Jobs);
    }

    /// Reads the claimed batch's scraper configurations and retry history once per batch.
    ///
    /// Every read is best effort: a failed batch read leaves that snapshot empty, so the affected
    /// workers keep the per-item read (and its per-item error handling) they had before
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4.
    async fn prefetch_claimed_items(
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

    async fn providers_for_item(
        &self,
        item_id: &str,
        require_selected_scraper: bool,
        prefetched_configuration: Option<&StoredItemScraperConfiguration>,
    ) -> Result<Option<Vec<ResolvedScraper>>, ScraperError> {
        let Some(resolver) = &self.resolver else {
            return Ok(Some(vec![ResolvedScraper {
                scraper_id: self
                    .scraper
                    .plugin_id()
                    .unwrap_or(self.scraper.provider_key())
                    .to_owned(),
                role: crate::library::LibraryScraperRole::Primary,
                provider: self.scraper.clone(),
            }]));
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
            return Ok(Some(vec![ResolvedScraper {
                scraper_id: self
                    .scraper
                    .plugin_id()
                    .unwrap_or(self.scraper.provider_key())
                    .to_owned(),
                role: crate::library::LibraryScraperRole::Primary,
                provider: self.scraper.clone(),
            }]));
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

    async fn refresh_with_scraper_roles(
        &self,
        job_id: &str,
        item_id: &str,
        item: &crate::storage::StoredMediaMetadata,
        mode: MetadataRefreshMode,
        scrapers: &[ResolvedScraper],
        request_plan: Option<MetadataRequestPlan>,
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
        let should_refresh_primary = !already_confirmed
            || request_plan.is_none_or(|plan| !metadata_request_plan_is_complete(plan));
        if should_refresh_primary {
            for scraper in scrapers.iter().filter(|scraper| {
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
                match self
                    .refresh_item(
                        item_id,
                        item,
                        mode,
                        &scraper.provider,
                        RefreshItemOptions {
                            scraper_id: Some(scraper.scraper_id.clone()),
                            supplemental: false,
                            preserve_identity: false,
                            request_plan,
                            image_policy: request_plan.and_then(|plan| plan.image_policy),
                            current: current_snapshot.take(),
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
                    matches!(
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
                        .fallback_request_plan_for_current(item_id, &current)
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
                            RefreshItemOptions {
                                scraper_id: Some(scraper.scraper_id.clone()),
                                supplemental: false,
                                preserve_identity: true,
                                request_plan: Some(fallback_plan),
                                image_policy: fallback_plan.image_policy,
                                current: Some(&current),
                            },
                        )
                        .await;
                    let row_untouched = matches!(
                        outcome,
                        Err(MetadataReidentifyError::NoCandidate)
                            | Err(MetadataReidentifyError::LowConfidence)
                    );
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
                matches!(
                    scraper.role,
                    crate::library::LibraryScraperRole::Supplement
                        | crate::library::LibraryScraperRole::Both
                )
            }) {
                let supplemental_plan = if let Some(selection) = self.selection.as_ref() {
                    Some(
                        selection
                            .supplemental_request_plan(item_id)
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
                        RefreshItemOptions {
                            scraper_id: Some(scraper.scraper_id.clone()),
                            supplemental: true,
                            preserve_identity: false,
                            request_plan: supplemental_plan,
                            image_policy: supplemental_plan.and_then(|plan| plan.image_policy),
                            // Supplemental attempts run after earlier writers, so `item` is stale
                            // here; the selection must re-read the row.
                            current: None,
                        },
                    )
                    .await
                {
                    Ok(
                        RefreshItemOutcome::Confirmed(count)
                        | RefreshItemOutcome::NeedsReview(count),
                    ) => candidate_count = candidate_count.saturating_add(count),
                    Ok(RefreshItemOutcome::SkippedInactive(_)) => {}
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
        options: RefreshItemOptions<'_>,
    ) -> Result<RefreshItemOutcome, MetadataReidentifyError> {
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
        if options.preserve_identity {
            selection
                .select_fallback_with_scraper_and_policy(
                    item_id,
                    &candidate.id,
                    options.scraper_id.as_deref().unwrap_or_default(),
                    inputs,
                )
                .await
        } else if needs_review {
            selection
                .select_for_review_with_scraper_and_policy(
                    item_id,
                    &candidate.id,
                    selection_mode,
                    options.scraper_id.as_deref(),
                    options.supplemental,
                    inputs,
                )
                .await
        } else {
            selection
                .select_with_scraper_and_policy(
                    item_id,
                    &candidate.id,
                    selection_mode,
                    options.scraper_id.as_deref(),
                    options.supplemental,
                    inputs,
                )
                .await
        }
        .map_err(MetadataReidentifyError::Selection)?;
        if !self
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
                let has_scraper =
                    self.database
                        .find_library(library_id)
                        .await?
                        .is_some_and(|library| {
                            library.is_enabled
                                && library
                                    .scraper_id
                                    .as_deref()
                                    .is_some_and(|scraper_id| !scraper_id.trim().is_empty())
                        });
                if !has_scraper {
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

    async fn has_selected_scraper_for_shutdown_recovery(
        &self,
        job: &StoredMetadataReidentifyJob,
    ) -> Result<bool, MetadataReidentifyError> {
        if !matches!(job.mode.as_str(), "FILL_MISSING" | "FULL_REFRESH") {
            return Ok(true);
        }
        if let Some(library_id) = job.library_id.as_deref() {
            return Ok(self
                .database
                .find_library(library_id)
                .await?
                .is_some_and(|library| {
                    library.is_enabled
                        && library
                            .scraper_id
                            .as_deref()
                            .is_some_and(|scraper_id| !scraper_id.trim().is_empty())
                }));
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataReidentifyJob {
    pub id: String,
    pub status: String,
    pub processed_count: i64,
    pub total_count: i64,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub mode: String,
    pub items: Vec<MetadataReidentifyItem>,
    pub cancel_requested: bool,
    pub library_id: Option<String>,
    pub job_scope: String,
    /// `None` when the list was requested without pending counts; job details always fill it.
    pub pending_count: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataReidentifyItem {
    pub job_id: String,
    pub item_id: String,
    pub status: String,
    pub candidate_count: i64,
    pub error: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug)]
pub enum MetadataReidentifyError {
    InvalidItemCount,
    InvalidRefreshMode,
    InvalidSearch,
    ItemNotFound(String),
    JobNotFound,
    JobNotRetryable,
    JobNotCancelable,
    LibraryJobAlreadyActive(String),
    Candidate(MetadataCandidateError),
    Scraper(ScraperError),
    Selection(MetadataSelectionError),
    SelectionUnavailable,
    NoCandidate,
    LowConfidence,
    Storage(StorageError),
}

impl MetadataReidentifyError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidItemCount => "INVALID_ITEM_COUNT",
            Self::InvalidRefreshMode => "INVALID_REFRESH_MODE",
            Self::InvalidSearch => "INVALID_SEARCH",
            Self::ItemNotFound(_) => "ITEM_NOT_FOUND",
            Self::JobNotFound => "JOB_NOT_FOUND",
            Self::JobNotRetryable => "JOB_NOT_RETRYABLE",
            Self::JobNotCancelable => "JOB_NOT_CANCELABLE",
            Self::LibraryJobAlreadyActive(_) => "LIBRARY_JOB_ALREADY_ACTIVE",
            Self::Candidate(MetadataCandidateError::InvalidSearch) => "INVALID_SEARCH",
            Self::Candidate(MetadataCandidateError::ItemNotFound) => "ITEM_NOT_FOUND",
            Self::Candidate(MetadataCandidateError::InvalidCandidateJson(_)) => "CANDIDATE_ERROR",
            Self::Candidate(MetadataCandidateError::Scraper(_))
            | Self::Candidate(MetadataCandidateError::ScraperFailed(_))
            | Self::Candidate(MetadataCandidateError::ScraperNotConfigured)
            | Self::Candidate(MetadataCandidateError::VideoItemUnsupported) => {
                "SCRAPER_UNAVAILABLE"
            }
            Self::Candidate(MetadataCandidateError::Storage(_)) => "STORAGE_ERROR",
            Self::Scraper(_) => "SCRAPER_UNAVAILABLE",
            Self::Selection(MetadataSelectionError::Nfo(_)) => "METADATA_NFO_WRITE_FAILED",
            Self::Selection(MetadataSelectionError::Image(_)) => "METADATA_IMAGE_WRITE_FAILED",
            Self::Selection(MetadataSelectionError::People(_)) => "METADATA_PEOPLE_WRITE_FAILED",
            Self::Selection(MetadataSelectionError::Storage(_)) => "METADATA_STORAGE_FAILED",
            Self::Selection(_) => "METADATA_WRITE_FAILED",
            Self::SelectionUnavailable => "METADATA_WRITE_UNAVAILABLE",
            Self::NoCandidate => "NO_CANDIDATE",
            Self::LowConfidence => "LOW_CONFIDENCE",
            Self::Storage(_) => "STORAGE_ERROR",
        }
    }
}

impl fmt::Display for MetadataReidentifyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidItemCount => {
                formatter.write_str("metadata reidentify item count is invalid")
            }
            Self::InvalidRefreshMode => formatter.write_str("metadata refresh mode is invalid"),
            Self::InvalidSearch => formatter.write_str("metadata reidentify search is invalid"),
            Self::ItemNotFound(id) => write!(formatter, "media item not found: {id}"),
            Self::JobNotFound => formatter.write_str("metadata reidentify job not found"),
            Self::JobNotRetryable => {
                formatter.write_str("metadata reidentify job is not retryable")
            }
            Self::JobNotCancelable => {
                formatter.write_str("metadata reidentify job is not cancelable")
            }
            Self::LibraryJobAlreadyActive(job_id) => {
                write!(
                    formatter,
                    "a full-library metadata job is already active: {job_id}"
                )
            }
            Self::Candidate(error) => error.fmt(formatter),
            Self::Scraper(error) => error.fmt(formatter),
            Self::Selection(error) => error.fmt(formatter),
            Self::SelectionUnavailable => {
                formatter.write_str("metadata selection service is unavailable")
            }
            Self::NoCandidate => formatter.write_str("metadata search returned no candidates"),
            Self::LowConfidence => formatter.write_str("metadata candidate confidence is too low"),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MetadataReidentifyError {}

fn log_metadata_scraper_attempt_issue(
    job_id: &str,
    item_id: &str,
    mode: MetadataRefreshMode,
    scraper: &ResolvedScraper,
    error: &MetadataReidentifyError,
    attempt_outcome: &str,
) {
    let diagnostic = metadata_reidentify_issue_diagnostic(error);
    tracing::warn!(
        event = "metadata_reidentify_scraper_attempt_issue",
        job_id,
        item_id,
        mode = mode.as_str(),
        scraper_id = %scraper.scraper_id,
        scraper_role = scraper.role.as_str(),
        attempt_outcome,
        error_code = error.code(),
        failure_stage = diagnostic.stage,
        failure_reason = diagnostic.reason_code,
        upstream_status_known = diagnostic.upstream_status.is_some(),
        upstream_status = diagnostic.upstream_status,
        "configured scraper attempt did not complete"
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MetadataReidentifyIssueDiagnostic {
    stage: &'static str,
    reason_code: &'static str,
    upstream_status: Option<u16>,
}

fn metadata_reidentify_issue_diagnostic(
    error: &MetadataReidentifyError,
) -> MetadataReidentifyIssueDiagnostic {
    let diagnostic = match error {
        MetadataReidentifyError::LowConfidence => ("MATCH", "NO_CONFIRMED_CANDIDATE", None),
        MetadataReidentifyError::NoCandidate => ("MATCH", "NO_CANDIDATE", None),
        MetadataReidentifyError::Scraper(error)
        | MetadataReidentifyError::Candidate(MetadataCandidateError::Scraper(error)) => (
            "SCRAPER",
            ScraperFailureCause::from_error(error).as_str(),
            None,
        ),
        MetadataReidentifyError::Candidate(MetadataCandidateError::ScraperFailed(failures)) => (
            "SCRAPER",
            failures
                .first()
                .map_or("SCRAPER_UNAVAILABLE", |failure| failure.cause.as_str()),
            None,
        ),
        MetadataReidentifyError::Candidate(MetadataCandidateError::ScraperNotConfigured) => {
            ("SCRAPER", "NO_SCRAPER_CONFIGURED", None)
        }
        MetadataReidentifyError::Candidate(MetadataCandidateError::VideoItemUnsupported) => {
            ("SCRAPER", "VIDEO_ITEM_UNSUPPORTED", None)
        }
        MetadataReidentifyError::Candidate(MetadataCandidateError::InvalidCandidateJson(_)) => {
            ("SCRAPER_RESPONSE", "INVALID_CANDIDATE_RESPONSE", None)
        }
        MetadataReidentifyError::Candidate(MetadataCandidateError::Storage(_))
        | MetadataReidentifyError::Storage(_) => ("STORAGE", "STORAGE_ERROR", None),
        MetadataReidentifyError::Selection(MetadataSelectionError::Image(error)) => {
            let (reason_code, upstream_status) = image_write_failure_reason(error);
            ("IMAGE_WRITE", reason_code, upstream_status)
        }
        MetadataReidentifyError::Selection(MetadataSelectionError::Nfo(_)) => {
            ("NFO_WRITE", "NFO_WRITE_FAILED", None)
        }
        MetadataReidentifyError::Selection(MetadataSelectionError::People(_)) => {
            ("PEOPLE_WRITE", "PEOPLE_WRITE_FAILED", None)
        }
        MetadataReidentifyError::Selection(MetadataSelectionError::Storage(_)) => {
            ("STORAGE", "STORAGE_ERROR", None)
        }
        MetadataReidentifyError::Selection(_) => ("METADATA_WRITE", "METADATA_WRITE_FAILED", None),
        MetadataReidentifyError::SelectionUnavailable => {
            ("METADATA_WRITE", "METADATA_SELECTION_UNAVAILABLE", None)
        }
        MetadataReidentifyError::ItemNotFound(_)
        | MetadataReidentifyError::Candidate(MetadataCandidateError::ItemNotFound) => {
            ("ITEM_LOOKUP", "ITEM_NOT_FOUND", None)
        }
        MetadataReidentifyError::InvalidSearch
        | MetadataReidentifyError::Candidate(MetadataCandidateError::InvalidSearch) => {
            ("MATCH", "INVALID_SEARCH_INPUT", None)
        }
        MetadataReidentifyError::InvalidItemCount
        | MetadataReidentifyError::InvalidRefreshMode
        | MetadataReidentifyError::JobNotFound
        | MetadataReidentifyError::JobNotRetryable
        | MetadataReidentifyError::JobNotCancelable
        | MetadataReidentifyError::LibraryJobAlreadyActive(_) => {
            ("JOB", "INVALID_METADATA_JOB", None)
        }
    };
    MetadataReidentifyIssueDiagnostic {
        stage: diagnostic.0,
        reason_code: diagnostic.1,
        upstream_status: diagnostic.2,
    }
}

fn image_write_failure_reason(
    error: &crate::application::images::ImageWriteError,
) -> (&'static str, Option<u16>) {
    use crate::application::images::ImageWriteError;

    match error {
        ImageWriteError::InvalidConfiguration(_) => ("IMAGE_CONFIG_INVALID", None),
        ImageWriteError::InvalidImageType(_) => ("IMAGE_TYPE_INVALID", None),
        ImageWriteError::InvalidUrl(_) => ("IMAGE_URL_INVALID", None),
        ImageWriteError::ClientBuild(_) => ("IMAGE_CLIENT_INIT_FAILED", None),
        ImageWriteError::Download(_) => ("IMAGE_DOWNLOAD_FAILED", None),
        ImageWriteError::UpstreamStatus { status } => ("IMAGE_UPSTREAM_STATUS", Some(*status)),
        ImageWriteError::UnsupportedContentType { .. } => ("IMAGE_CONTENT_TYPE_UNSUPPORTED", None),
        ImageWriteError::InvalidContent { .. } => ("IMAGE_CONTENT_INVALID", None),
        ImageWriteError::TooLarge { .. } => ("IMAGE_TOO_LARGE", None),
        ImageWriteError::ItemNotFound => ("IMAGE_ITEM_NOT_FOUND", None),
        ImageWriteError::PathOutsideRoot(_) => ("IMAGE_PATH_OUTSIDE_ROOT", None),
        ImageWriteError::SymlinkTarget(_) => ("IMAGE_SYMLINK_REJECTED", None),
        ImageWriteError::ConcurrentModification(_) => ("IMAGE_CONCURRENT_MODIFICATION", None),
        ImageWriteError::AttemptInProgress => ("IMAGE_ATTEMPT_IN_PROGRESS", None),
        ImageWriteError::Io { .. } => ("IMAGE_IO_FAILED", None),
        ImageWriteError::Storage(_) => ("STORAGE_ERROR", None),
    }
}

impl From<MetadataSelectionError> for MetadataReidentifyError {
    fn from(error: MetadataSelectionError) -> Self {
        Self::Selection(error)
    }
}

impl From<StorageError> for MetadataReidentifyError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

fn best_automatic_candidate(page: &MetadataCandidatePage) -> Option<&MetadataCandidateView> {
    let candidate = best_pending_candidate(page)?;
    (candidate.score >= AUTO_MATCH_MIN_SCORE).then_some(candidate)
}

fn candidate_count_for_page(page: &MetadataCandidatePage) -> i64 {
    page.total.max(0).min(page.limit.max(0))
}

fn best_pending_candidate(page: &MetadataCandidatePage) -> Option<&MetadataCandidateView> {
    let mut best = None;
    for candidate in page
        .items
        .iter()
        .filter(|candidate| candidate.status == "PENDING")
    {
        if best.is_none_or(|current: &MetadataCandidateView| {
            candidate.score.total_cmp(&current.score).is_gt()
        }) {
            best = Some(candidate);
        }
    }
    best
}

fn recoverable_scraper_attempt(error: &MetadataReidentifyError) -> bool {
    matches!(
        error,
        MetadataReidentifyError::LowConfidence
            | MetadataReidentifyError::NoCandidate
            | MetadataReidentifyError::Scraper(_)
            | MetadataReidentifyError::Candidate(MetadataCandidateError::Scraper(_))
    )
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0)
}

fn metadata_reidentify_item(item: StoredMetadataReidentifyItem) -> MetadataReidentifyItem {
    MetadataReidentifyItem {
        job_id: item.job_id,
        item_id: item.item_id,
        status: item.status,
        candidate_count: item.candidate_count,
        error: item.error,
        updated_at: item.updated_at,
    }
}

struct MetadataJobOutcomeInput {
    cancel_requested: bool,
    reconciliation_failed: bool,
    /// Items were left unprocessed (claim failure or leftover PENDING rows).
    queue_incomplete: bool,
    /// `None` when the lookup itself failed.
    has_scraper_unavailable: Option<bool>,
    has_item_issues: Option<bool>,
    /// Whether at least one item finished successfully. A partial provider
    /// failure should not hide completed work behind a whole-job DEFERRED.
    has_completed_items: Option<bool>,
}

/// Decides the final job status and error code. A job is never reported as
/// finished while items remain unprocessed; it fails so the operator can retry.
fn metadata_job_outcome(input: MetadataJobOutcomeInput) -> (&'static str, Option<&'static str>) {
    if input.cancel_requested {
        return ("CANCELLED", None);
    }
    if input.queue_incomplete {
        return ("FAILED", Some("QUEUE_INCOMPLETE"));
    }
    if input.reconciliation_failed {
        return ("FAILED", Some("ITEM_FAILED"));
    }
    match (
        input.has_scraper_unavailable,
        input.has_item_issues,
        input.has_completed_items,
    ) {
        (Some(true), _, Some(true)) => (
            "COMPLETED_WITH_ISSUES",
            Some("PARTIAL_PROVIDER_UNAVAILABLE"),
        ),
        (Some(true), _, _) => ("DEFERRED", Some("DEFERRED_PROVIDER_UNAVAILABLE")),
        (Some(false), Some(true), _) => ("COMPLETED_WITH_ISSUES", Some("ITEM_ISSUES")),
        (Some(false), Some(false), _) => ("COMPLETED", None),
        _ => ("FAILED", Some("ITEM_FAILED")),
    }
}

fn metadata_worker_concurrency(recommended: usize) -> usize {
    recommended.clamp(1, METADATA_GLOBAL_WORKER_LIMIT)
}

async fn acquire_metadata_worker_permit(
    global_permits: &Arc<Semaphore>,
    fill_missing_permits: &Arc<Semaphore>,
    mode: MetadataRefreshMode,
) -> Option<MetadataWorkerPermit> {
    let fill_missing = if matches!(mode, MetadataRefreshMode::FillMissing) {
        Some(
            Arc::clone(fill_missing_permits)
                .acquire_owned()
                .await
                .ok()?,
        )
    } else {
        None
    };
    let global = Arc::clone(global_permits).acquire_owned().await.ok()?;
    Some(MetadataWorkerPermit {
        _global: global,
        _fill_missing: fill_missing,
    })
}

async fn acquire_metadata_worker_permit_or_cancel(
    cancellation: &MetadataJobCancellation,
    global_permits: &Arc<Semaphore>,
    fill_missing_permits: &Arc<Semaphore>,
    mode: MetadataRefreshMode,
) -> Option<MetadataWorkerPermit> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        permit = acquire_metadata_worker_permit(global_permits, fill_missing_permits, mode) => permit,
    }
}

fn try_acquire_metadata_worker_permit(
    global_permits: &Arc<Semaphore>,
    fill_missing_permits: &Arc<Semaphore>,
    mode: MetadataRefreshMode,
) -> Option<MetadataWorkerPermit> {
    let fill_missing = if matches!(mode, MetadataRefreshMode::FillMissing) {
        Some(Arc::clone(fill_missing_permits).try_acquire_owned().ok()?)
    } else {
        None
    };
    let global = Arc::clone(global_permits).try_acquire_owned().ok()?;
    Some(MetadataWorkerPermit {
        _global: global,
        _fill_missing: fill_missing,
    })
}

fn metadata_worker_default_concurrency(supports_concurrent_writers: bool) -> usize {
    if supports_concurrent_writers {
        POSTGRES_METADATA_DEFAULT_CONCURRENCY
    } else {
        SQLITE_METADATA_DEFAULT_CONCURRENCY
    }
}

fn metadata_worker_configured_concurrency(
    supports_concurrent_writers: bool,
    mode: MetadataRefreshMode,
    fill_missing_limit: usize,
) -> usize {
    if matches!(mode, MetadataRefreshMode::FillMissing) {
        fill_missing_limit
    } else {
        metadata_worker_default_concurrency(supports_concurrent_writers)
    }
}

fn metadata_request_plan_is_complete(plan: MetadataRequestPlan) -> bool {
    !plan.needs_metadata
        && !plan.needs_images
        && !plan.needs_credits
        && !plan.needs_actor_profiles
        && !plan.needs_external_ids
        && !plan.needs_trailers
}

fn item_identity_is_confirmed(
    item: &crate::storage::StoredMediaMetadata,
    mode: MetadataRefreshMode,
) -> bool {
    if matches!(mode, MetadataRefreshMode::Reidentify) {
        return false;
    }
    let selected_scraper = item
        .metadata_scraper_id
        .as_deref()
        .or(item.scraper_id.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if selected_scraper.is_some() {
        return has_selected_provider_id(item);
    }
    item.identification_status == "ONLINE_CONFIRMED" && has_any_provider_id(item)
}

fn has_any_provider_id(item: &crate::storage::StoredMediaMetadata) -> bool {
    let Some(raw) = item.provider_ids_json.as_deref() else {
        return false;
    };
    let Ok(Value::Object(provider_ids)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    provider_ids
        .values()
        .any(|value| value.as_str().is_some_and(|id| !id.trim().is_empty()))
}

fn deduplicate_item_ids_preserving_first_occurrence(item_ids: Vec<String>) -> Vec<String> {
    let mut unique_ids = Vec::with_capacity(item_ids.len());
    let mut seen_ids = HashSet::with_capacity(item_ids.len());
    for item_id in item_ids {
        if seen_ids.insert(item_id.clone()) {
            unique_ids.push(item_id);
        }
    }
    unique_ids
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        error::Error,
        io::{self, Write},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::{Semaphore, mpsc, oneshot, watch};

    use super::{
        AUTO_MATCH_MIN_SCORE, METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE,
        METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT, METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY,
        METADATA_FILL_MISSING_MAX_WORKER_LIMIT, METADATA_GLOBAL_WORKER_LIMIT,
        MetadataCandidatePage, MetadataCandidateView, MetadataConcurrencySettingSource,
        MetadataFillMissingDispatcher, MetadataFillMissingDispatchers,
        MetadataFillMissingPendingJobs, MetadataJobOwners, MetadataRefreshMode,
        MetadataRequestPlan, acquire_metadata_worker_permit_or_cancel, best_automatic_candidate,
        candidate_count_for_page, deduplicate_item_ids_preserving_first_occurrence,
        dispatch_panic_outcome, metadata_fill_missing_configured_worker_limit,
        metadata_fill_missing_global_permits, metadata_fill_missing_worker_limit_from_setting,
        metadata_global_permits, metadata_reidentify_issue_diagnostic,
        metadata_request_plan_is_complete, metadata_worker_concurrency,
        metadata_worker_configured_concurrency, metadata_worker_default_concurrency,
        parse_metadata_fill_missing_concurrency, reserve_fill_missing_queue_capacity,
        run_fill_missing_dispatcher_loop, signal_automatic_fill_missing_queue,
    };
    use crate::{
        application::{
            candidates::MetadataSelectionService,
            images::ImageWriteService,
            libraries::LibraryService,
            scanner::LibraryScanner,
            scraper::{
                ScraperAdapter, ScraperCreditsResponse, ScraperError, ScraperExternalIdsResponse,
                ScraperFuture, ScraperGetRequest, ScraperImageRequest, ScraperImagesResponse,
                ScraperMetadata, ScraperMetadataBundle, ScraperSearchRequest,
                ScraperSearchResponse, ScraperSearchResult, ScraperTrailer,
                ScraperTrailersResponse,
            },
        },
        config::Config,
        library::{LibraryKind, LibraryScraperRole},
        storage::Database,
    };

    #[derive(Clone)]
    struct CapturedTraceWriterFactory(Arc<Mutex<Vec<u8>>>);

    struct CapturedTraceWriter(Arc<Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedTraceWriterFactory {
        type Writer = CapturedTraceWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CapturedTraceWriter(Arc::clone(&self.0))
        }
    }

    impl Write for CapturedTraceWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut output = self
                .0
                .lock()
                .map_err(|_| io::Error::other("captured trace buffer is unavailable"))?;
            output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct RoleRecordingAdapter {
        provider_key: String,
        match_found: bool,
        fail_search: bool,
        fail_get: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl RoleRecordingAdapter {
        fn new(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self::with_match(provider_key, calls, true)
        }

        fn with_match(
            provider_key: &str,
            calls: Arc<Mutex<Vec<String>>>,
            match_found: bool,
        ) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found,
                fail_search: false,
                fail_get: false,
                calls,
            }
        }

        fn with_search_failure(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found: true,
                fail_search: true,
                fail_get: false,
                calls,
            }
        }

        fn with_get_failure(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found: true,
                fail_search: false,
                fail_get: true,
                calls,
            }
        }

        fn record(&self, method: &str) {
            self.calls
                .lock()
                .expect("role scraper call list should not be poisoned")
                .push(format!("{}:{method}", self.provider_key));
        }

        fn search_response(&self) -> ScraperSearchResponse {
            ScraperSearchResponse {
                items: vec![ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie".to_owned()),
                    overview: Some("A complete scraper result.".to_owned()),
                    production_year: Some(2020),
                    provider_ids: BTreeMap::from([(
                        self.provider_key.clone(),
                        format!("{}-1", self.provider_key),
                    )]),
                    ..ScraperSearchResult::default()
                }],
            }
        }

        fn bundle_response(&self) -> ScraperMetadataBundle {
            let provider_id = format!("{}-1", self.provider_key);
            ScraperMetadataBundle {
                metadata: ScraperMetadata {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie Original".to_owned()),
                    overview: Some("A complete scraper result.".to_owned()),
                    production_year: Some(2020),
                    premiere_date: Some("2020-01-01".to_owned()),
                    original_language: Some("en".to_owned()),
                    status: Some("Released".to_owned()),
                    rating: Some(8.0),
                    provider_ids: BTreeMap::from([
                        (self.provider_key.clone(), provider_id.clone()),
                        ("imdb".to_owned(), "tt-example".to_owned()),
                    ]),
                    ..ScraperMetadata::default()
                },
                credits: ScraperCreditsResponse {
                    cast: vec![crate::application::scraper::ScraperActorCredit {
                        provider_id: "actor-1".to_owned(),
                        name: Some("演员甲".to_owned()),
                        character: Some("角色甲".to_owned()),
                        order: Some(0),
                        ..Default::default()
                    }],
                    crew: vec![
                        crate::application::scraper::ScraperCrewCredit {
                            provider_id: "director-1".to_owned(),
                            name: Some("导演甲".to_owned()),
                            job: Some("Director".to_owned()),
                            department: Some("Directing".to_owned()),
                        },
                        crate::application::scraper::ScraperCrewCredit {
                            provider_id: "writer-1".to_owned(),
                            name: Some("编剧甲".to_owned()),
                            job: Some("Writer".to_owned()),
                            department: Some("Writing".to_owned()),
                        },
                    ],
                },
                external_ids: ScraperExternalIdsResponse {
                    provider_ids: BTreeMap::from([
                        (self.provider_key.clone(), provider_id),
                        ("imdb".to_owned(), "tt-example".to_owned()),
                    ]),
                },
                trailers: ScraperTrailersResponse {
                    trailers: vec![ScraperTrailer {
                        url: Some("https://video.example/trailer".to_owned()),
                        ..Default::default()
                    }],
                },
                ..Default::default()
            }
        }
    }

    impl ScraperAdapter for RoleRecordingAdapter {
        fn provider_key(&self) -> &str {
            &self.provider_key
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            self.record("search");
            if self.fail_search {
                return Box::pin(std::future::ready(Err(ScraperError::Provider(
                    "test scraper search failed".to_owned(),
                ))));
            }
            let response = if self.match_found {
                self.search_response()
            } else {
                ScraperSearchResponse::default()
            };
            Box::pin(std::future::ready(Ok(response)))
        }

        fn get(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            self.record("get");
            if self.fail_get {
                return Box::pin(std::future::ready(Err(ScraperError::Provider(
                    "test metadata request failed".to_owned(),
                ))));
            }
            let mut metadata = self.bundle_response().metadata;
            metadata.genres = vec![format!("{} supplemental genre", self.provider_key)];
            Box::pin(std::future::ready(Ok(metadata)))
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            self.record("bundle");
            Box::pin(std::future::ready(Ok(self.bundle_response())))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            self.record("images");
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            self.record("credits");
            Box::pin(std::future::ready(Ok(self.bundle_response().credits)))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            self.record("externalIds");
            Box::pin(std::future::ready(Ok(self.bundle_response().external_ids)))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            self.record("trailers");
            Box::pin(std::future::ready(Ok(self.bundle_response().trailers)))
        }
    }

    async fn role_test_fixture() -> Result<(TempDir, Config, Database, String), Box<dyn Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let root = temp_dir.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"fixture").await?;
        tokio::fs::write(movie_dir.join("backdrop.jpg"), b"local backdrop").await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(
                serde_json::json!({
                    "images": {
                        "poster": false,
                        "artwork": false,
                        "banner": false,
                        "logo": false,
                        "thumbnail": false,
                        "disc": false,
                        "wallpaper": false
                    }
                })
                .to_string(),
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let item_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        Ok((temp_dir, config, database, item_id))
    }

    /// Two scanned movies in one library, so a test can process one item with prefetched rows and
    /// the other with the per-item reads it replaced, then compare the two results.
    async fn two_movie_fixture() -> Result<(TempDir, Config, Database, Vec<String>), Box<dyn Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let root = temp_dir.path().join("Movies");
        for (directory, file_name) in [
            ("Example Movie (2020)", "Example.Movie.2020.mkv"),
            ("Second Movie (2021)", "Second.Movie.2021.mkv"),
        ] {
            let movie_dir = root.join(directory);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(file_name), b"fixture").await?;
            tokio::fs::write(movie_dir.join("backdrop.jpg"), b"local backdrop").await?;
        }

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(
                serde_json::json!({
                    "images": {
                        "poster": false,
                        "artwork": false,
                        "banner": false,
                        "logo": false,
                        "thumbnail": false,
                        "disc": false,
                        "wallpaper": false
                    }
                })
                .to_string(),
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let item_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        if item_ids.len() != 2 {
            return Err("two-movie fixture did not scan two movies".into());
        }
        Ok((temp_dir, config, database, item_ids))
    }

    #[tokio::test]
    async fn metadata_job_creation_validates_items_with_one_batch_read()
    -> Result<(), Box<dyn Error>> {
        const ITEM_COUNT: usize = 100;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Metadata jobs", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let item_ids = (0..ITEM_COUNT)
            .map(|index| format!("metadata-job-item-{index:03}"))
            .collect::<Vec<_>>();
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        let service = super::MetadataReidentifyService::new(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
        );
        database.reset_query_count();
        let job = service.create_job(item_ids).await?;

        assert_eq!(job.total_count, ITEM_COUNT as i64);
        assert_eq!(database.query_count(), 6);
        Ok(())
    }

    /// The real assembly passes `ScraperProvider::unconfigured()` and scrapes through the resolver,
    /// so `FULL_REFRESH` must clear the cache owned by the resolver's `PluginService`. Clearing the
    /// placeholder adapter alone left every cached response in place and reproduced the field
    /// report: a full refresh kept writing the pre-config-change plugin output for up to 24 hours.
    #[tokio::test]
    async fn full_refresh_clears_the_resolver_provider_response_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::provider_cache::{CacheLookup, cache_key};

        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let library_id = fixture_library_id(&database, &item_id).await?;
        let plugins = crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config.config_dir.clone(),
        );
        let cache = plugins.provider_cache();
        let key = cache_key(
            "org.lux.tmdb",
            "metadata.images",
            &serde_json::json!({"providerId": "603", "language": "zh-CN"}),
        )
        .ok_or("cache key should serialize")?;
        let CacheLookup::Owner(owner) = cache.begin(&key).await else {
            return Err("cache key should start empty".into());
        };
        cache
            .store_shared(&key, Arc::new(serde_json::json!({"images": []})), 60)
            .await;
        owner.finish();
        assert!(
            matches!(cache.begin(&key).await, CacheLookup::Hit(_)),
            "the fixture should start with a warm response cache"
        );

        let resolver = crate::application::scraper::ScraperResolver::new(database.clone(), plugins);
        let service = super::MetadataReidentifyService::with_resolver(
            database,
            super::ScraperProvider::unconfigured(),
            resolver,
        );
        let job = service
            .create_library_refresh_job(&library_id, super::MetadataRefreshMode::FullRefresh)
            .await?;
        tokio::time::timeout(Duration::from_secs(30), service.run(&job.id))
            .await
            .expect("full refresh should finish");

        assert!(
            matches!(cache.begin(&key).await, CacheLookup::Owner(_)),
            "FULL_REFRESH must drop the responses the resolver clients cached"
        );
        Ok(())
    }

    /// Inserts `count` identical movies next to the fixture's scanned movie.
    ///
    /// The rows are byte-for-byte identical apart from their ids, so processing one of them costs
    /// the same statements as processing any other.
    async fn insert_identical_movies(
        database: &Database,
        library_id: &str,
        count: usize,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let mut item_ids = Vec::with_capacity(count);
        for index in 0..count {
            let item_id = format!("identical-fixture-movie-{index:03}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', 'Example Movie', 'Example Movie', 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(library_id)
            .execute(database.pool())
            .await?;
            item_ids.push(item_id);
        }
        Ok(item_ids)
    }

    async fn fixture_library_id(
        database: &Database,
        item_id: &str,
    ) -> Result<String, Box<dyn Error>> {
        sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
            .bind(item_id)
            .fetch_one(database.pool())
            .await
            .map_err(Into::into)
    }

    /// S4: one batch read per claim replaces two keyed reads per claimed item.
    #[tokio::test]
    async fn claim_batch_prefetch_reads_configuration_and_attempt_history_once_per_batch()
    -> Result<(), Box<dyn Error>> {
        const ITEM_COUNT: usize = 6;

        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let library_id = fixture_library_id(&database, &item_id).await?;
        let item_ids = insert_identical_movies(&database, &library_id, ITEM_COUNT).await?;
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO metadata_capability_attempts
                     (item_id, provider, provider_id, capability, status)
                 VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
            Some(selection),
        );

        // Warm the pooled connection so the counters below measure only this test's statements.
        database.list_metadata_attempts(&item_ids[0]).await?;

        // The pre-S4 shape: one configuration read and one attempt-history read per item.
        let mut per_item_configurations = HashMap::new();
        let mut per_item_attempts = HashMap::new();
        database.reset_query_count();
        for item_id in &item_ids {
            let mut configurations = database
                .list_item_scraper_configurations_by_ids(std::slice::from_ref(item_id))
                .await?;
            per_item_configurations.insert(
                item_id.clone(),
                configurations.remove(item_id).unwrap_or_default(),
            );
            per_item_attempts.insert(
                item_id.clone(),
                database.list_metadata_attempts(item_id).await?,
            );
        }
        assert_eq!(
            database.query_count(),
            ITEM_COUNT * 2,
            "the per-item path costs two keyed reads per claimed item"
        );

        database.reset_query_count();
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;
        assert_eq!(
            database.query_count(),
            2,
            "a claim batch reads configuration and attempt history once"
        );
        assert_eq!(
            prefetch.scraper_configurations.as_ref(),
            Some(&per_item_configurations),
            "the batch read returns the same configuration rows as the per-item reads"
        );
        assert_eq!(
            prefetch.metadata_attempts.as_ref(),
            Some(&per_item_attempts),
            "the batch read returns the same attempt rows as the per-item reads"
        );

        database.reset_query_count();
        for item_id in &item_ids {
            let item_prefetch = prefetch.for_item(item_id);
            assert_eq!(
                item_prefetch.scraper_configuration.as_ref(),
                per_item_configurations.get(item_id)
            );
            assert_eq!(
                item_prefetch.metadata_attempts.as_ref(),
                per_item_attempts.get(item_id)
            );
        }
        assert_eq!(
            database.query_count(),
            0,
            "handing an item its slice of the batch costs no statements"
        );
        Ok(())
    }

    /// S4: the attempt-history snapshot replaces the per-item read of the request plan and is
    /// authoritative while the plan is computed, but never after the item's own writes.
    #[tokio::test]
    async fn fill_missing_plan_uses_the_prefetched_attempt_history_without_reading_it()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en',
                provider_ids_json = ?, metadata_scraper_id = 'tmdb',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "tmdb": "603" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO metadata_capability_attempts
                 (item_id, provider, provider_id, capability, status)
             VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let live_plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;
        let per_item_statements = database.query_count();
        assert!(
            !live_plan.requestable.needs_credits,
            "an unavailable credits attempt suppresses the credits request: {live_plan:?}"
        );

        let history = database.list_metadata_attempts(&item_id).await?;
        database.reset_query_count();
        let prefetched_plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, Some(&history))
            .await?;
        assert_eq!(
            prefetched_plan, live_plan,
            "the prefetched plan must match the plan built from the per-item read"
        );
        assert_eq!(
            database.query_count(),
            per_item_statements - 1,
            "the prefetched history removes the attempt-history statement"
        );

        // The snapshot is authoritative, not a hint: the empty history a claim batch saw before
        // this item's first search still requests the credits the live row suppresses.
        database.reset_query_count();
        let before_first_search = selection
            .fill_missing_request_plan_for_current(
                &item_id,
                &current,
                Some(&(Vec::new(), Vec::new())),
            )
            .await?;
        assert!(before_first_search.requestable.needs_credits);
        assert_eq!(
            database.query_count(),
            per_item_statements - 1,
            "an empty snapshot still skips the attempt-history statement"
        );
        Ok(())
    }

    /// S4: the job worker resolves the claimed batch's configuration instead of re-reading the
    /// library scrapers for every item.
    #[tokio::test]
    async fn process_item_uses_the_claim_batch_scraper_configuration_without_a_per_item_read()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let service = super::MetadataReidentifyService::with_resolver(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;
        assert_eq!(
            database
                .claim_next_metadata_reidentify_items(&job.id, item_ids.len())
                .await?
                .len(),
            item_ids.len()
        );
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[0],
                super::MetadataRefreshMode::FillMissing,
                None,
                &prefetch.for_item(&item_ids[0]),
            )
            .await;
        let prefetched_statements = database.query_count();

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[1],
                super::MetadataRefreshMode::FillMissing,
                None,
                &super::ItemPrefetch::default(),
            )
            .await;
        let per_item_statements = database.query_count();

        assert_eq!(
            per_item_statements,
            prefetched_statements + 1,
            "only the per-item configuration read disappeared"
        );
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None)
            ],
            "both items finish the same way without a configured scraper"
        );
        assert_eq!(
            media_item_identity_rows(&database, &item_ids).await?,
            vec![
                (None, None, "LOCAL_CONFIRMED".to_owned()),
                (None, None, "LOCAL_CONFIRMED".to_owned())
            ]
        );
        Ok(())
    }

    /// S4: the same call site uses the batch attempt history for the pre-attempt request plan.
    #[tokio::test]
    async fn process_item_uses_the_claim_batch_attempt_history_without_a_per_item_read()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        for item_id in &item_ids {
            sqlx::query(
                "UPDATE media_items SET
                    provider_ids_json = ?, metadata_scraper_id = 'tmdb',
                    identification_status = 'ONLINE_CONFIRMED'
                 WHERE id = ?",
            )
            .bind(serde_json::json!({ "tmdb": "603" }).to_string())
            .bind(item_id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO metadata_capability_attempts
                     (item_id, provider, provider_id, capability, status)
                 VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
            Some(selection),
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;
        assert_eq!(
            database
                .claim_next_metadata_reidentify_items(&job.id, item_ids.len())
                .await?
                .len(),
            item_ids.len()
        );
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;
        let prefetched_item = prefetch.for_item(&item_ids[0]);
        assert!(
            prefetched_item.metadata_attempts.is_some(),
            "a fill-missing batch prefetches attempt history"
        );

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[0],
                super::MetadataRefreshMode::FillMissing,
                None,
                &prefetched_item,
            )
            .await;
        let prefetched_statements = database.query_count();

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[1],
                super::MetadataRefreshMode::FillMissing,
                None,
                &super::ItemPrefetch {
                    scraper_configuration: prefetch.for_item(&item_ids[1]).scraper_configuration,
                    metadata_attempts: None,
                },
            )
            .await;
        let per_item_statements = database.query_count();

        assert_eq!(
            per_item_statements,
            prefetched_statements + 1,
            "only the per-item attempt-history read disappeared"
        );
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None)
            ],
            "both items finish the same way"
        );
        assert_eq!(
            media_item_identity_rows(&database, &item_ids).await?,
            vec![
                (
                    Some(serde_json::json!({ "tmdb": "603" }).to_string()),
                    Some("tmdb".to_owned()),
                    "ONLINE_CONFIRMED".to_owned()
                ),
                (
                    Some(serde_json::json!({ "tmdb": "603" }).to_string()),
                    Some("tmdb".to_owned()),
                    "ONLINE_CONFIRMED".to_owned()
                )
            ]
        );
        Ok(())
    }

    async fn metadata_job_item_rows(
        database: &Database,
        job_id: &str,
    ) -> Result<Vec<(String, i64, Option<String>)>, Box<dyn Error>> {
        sqlx::query_as(
            "SELECT status, candidate_count, error
             FROM metadata_reidentify_job_items
             WHERE job_id = ?
             ORDER BY item_id",
        )
        .bind(job_id)
        .fetch_all(database.pool())
        .await
        .map_err(Into::into)
    }

    async fn media_item_identity_rows(
        database: &Database,
        item_ids: &[String],
    ) -> Result<Vec<(Option<String>, Option<String>, String)>, Box<dyn Error>> {
        let placeholders = std::iter::repeat_n("?", item_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = sqlx::query_as::<_, (Option<String>, Option<String>, String)>(
            sqlx::AssertSqlSafe(format!(
                "SELECT provider_ids_json, metadata_scraper_id, identification_status
                 FROM media_items
                 WHERE id IN ({placeholders})
                 ORDER BY id"
            )),
        );
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(database.pool())
            .await
            .map_err(Into::into)
    }

    #[tokio::test]
    async fn fill_missing_plan_skips_attempt_history_reads_without_provider_identity()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        assert!(current.provider_ids_json.is_none());
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;

        assert!(plan.requestable.needs_metadata);
        assert_eq!(
            database.query_count(),
            6,
            "media strategy, local image inventory and writeback-path reads remain, but attempt history is skipped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn backup_fill_missing_plan_skips_capability_attempt_history()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                provider_ids_json = '{\"tmdb\":\"603\"}',
                metadata_scraper_id = 'tmdb',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let plan = selection
            .fallback_request_plan_for_current(&item_id, &current)
            .await?;

        assert!(plan.needs_metadata);
        assert_eq!(
            database.query_count(),
            6,
            "fallbacks need current completeness but not primary-provider retry history"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_skips_complete_local_items_before_resolving_scrapers()
    -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                item_type = 'EPISODE', overview = 'Existing overview',
                premiere_date = '2020-01-01',
                provider_ids_json = ?, identification_status = 'ONLINE_CONFIRMED',
                metadata_scraper_id = 'tmdb', metadata_provenance_json = ?
             WHERE id = ?",
        )
        .bind(serde_json::json!({"tmdb": "603", "imdb": "tt0133093"}).to_string())
        .bind(serde_json::json!({"title": "LOCAL_NFO", "overview": "LOCAL_NFO"}).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path, source)
             VALUES ('fill-missing-local-fanart', ?, 'FANART', 0, ?, 'LOCAL')",
        )
        .bind(&item_id)
        .bind(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/backdrop.jpg")
                .to_string_lossy()
                .as_ref(),
        )
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::with_search_failure("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture episode is missing")?;
        database.reset_query_count();
        let plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;
        assert!(
            super::metadata_request_plan_is_complete(plan.requestable),
            "unexpected fill-missing plan: {plan:?}"
        );
        assert_eq!(
            database.query_count(),
            6,
            "a complete item skips capability and image attempt-history reads"
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper),
            Some(selection),
        );

        let job = service
            .create_item_refresh_job(&item_id, super::MetadataRefreshMode::FillMissing)
            .await?;
        service.run(&job.id).await;

        let completed = service.get_job(&job.id).await?;
        assert_eq!(completed.status, "COMPLETED");
        assert!(
            calls
                .lock()
                .expect("scraper call list should not be poisoned")
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_uses_existing_provider_id_without_title_search()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                provider_ids_json = ?, metadata_scraper_id = NULL,
                identification_status = 'LOCAL_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({"tmdb": "603"}).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::new("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![super::ResolvedScraper {
            scraper_id: "tmdb".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(scraper),
        }];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FillMissing,
                &scrapers,
                Some(MetadataRequestPlan {
                    needs_images: true,
                    ..MetadataRequestPlan::default()
                }),
            )
            .await?;

        let calls = calls
            .lock()
            .expect("scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "tmdb:images"));
        assert!(calls.iter().all(|call| call != "tmdb:search"));
        Ok(())
    }

    #[tokio::test]
    async fn scraper_roles_recompute_missing_capabilities_after_primary_selection()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "primary:bundle"));
        assert!(calls.iter().all(|call| !call.starts_with("backup:")));
        Ok(())
    }

    #[tokio::test]
    async fn backup_takes_over_in_order_when_primary_cannot_identify() -> Result<(), Box<dyn Error>>
    {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_match("primary", Arc::clone(&calls), false);
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let candidate_count = service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::Reidentify,
                &scrapers,
                None,
            )
            .await?;

        assert!(matches!(
            candidate_count,
            super::RefreshItemOutcome::Confirmed(count) if count > 0
        ));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let first_backup_call = calls
            .iter()
            .position(|call| call.starts_with("backup:"))
            .ok_or("backup scraper was not called")?;
        assert!(
            calls[..first_backup_call]
                .iter()
                .all(|call| call.starts_with("primary:"))
        );
        assert!(
            calls[first_backup_call..]
                .iter()
                .all(|call| call.starts_with("backup:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_tries_backup_after_primary_scraper_error()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_search_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("item metadata missing")?;
        let page = service
            .search_item_candidates_with_scrapers(
                &item_id,
                "Example Movie",
                Some(2020),
                &scrapers,
                &current,
            )
            .await?;

        assert!(page.items.iter().any(|item| item.provider == "backup"));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let first_backup_call = calls
            .iter()
            .position(|call| call.starts_with("backup:"))
            .ok_or("backup scraper was not called")?;
        assert!(
            calls[..first_backup_call]
                .iter()
                .all(|call| call.starts_with("primary:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_reports_missing_scraper_configuration()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );

        let error = service
            .search_item_candidates(&item_id, "Example Movie", Some(2020))
            .await
            .expect_err("a library without an online scraper cannot search candidates");

        assert!(
            matches!(error, super::MetadataCandidateError::ScraperNotConfigured),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_with_provider_ids_skips_text_search()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(primary),
        }];
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let provider_ids =
            std::collections::BTreeMap::from([("Primary".to_owned(), "direct-603".to_owned())]);

        let page = service
            .search_item_candidates_with_scrapers_and_provider_ids(
                &item_id,
                None,
                None,
                Some(&provider_ids),
                &scrapers,
                &current,
            )
            .await?;

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].provider_id, "primary-1");
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(
            calls.iter().any(|call| call == "primary:get"),
            "expected direct get call, got {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call == "primary:search"),
            "text search must not run when providerIds matches scraper: {calls:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_reports_each_failed_scraper() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_search_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::with_search_failure("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("item metadata missing")?;
        let error = service
            .search_item_candidates_with_scrapers(
                &item_id,
                "Example Movie",
                Some(2020),
                &scrapers,
                &current,
            )
            .await
            .expect_err("every configured scraper failed, so the search cannot succeed");

        let super::MetadataCandidateError::ScraperFailed(failures) = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].scraper_id, "primary");
        assert_eq!(
            failures[0].cause,
            super::ScraperFailureCause::ProviderFailed
        );
        assert_eq!(failures[1].scraper_id, "backup");
        assert_eq!(
            failures[1].cause,
            super::ScraperFailureCause::ProviderFailed
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_rejects_home_video_items() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        sqlx::query("UPDATE media_items SET item_type = 'VIDEO' WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );

        let error = service
            .search_item_candidates(&item_id, "Example Movie", None)
            .await
            .expect_err("home video items have no online metadata source");

        assert!(
            matches!(error, super::MetadataCandidateError::VideoItemUnsupported),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn backup_requests_only_missing_image_capability() -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir.clone(),
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let primary_only = vec![super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(primary.clone()),
        }];
        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &primary_only,
                None,
            )
            .await?;
        calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clear();
        tokio::fs::remove_file(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/backdrop.jpg"),
        )
        .await?;

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("refreshed fixture movie is missing")?;
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];
        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &current,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let backup_calls = calls
            .into_iter()
            .filter(|call| call.starts_with("backup:"))
            .collect::<Vec<_>>();
        assert_eq!(backup_calls, ["backup:search", "backup:images"]);
        Ok(())
    }

    /// S2: a backup attempt that misses before selection writes nothing, so the next backup reuses
    /// the snapshot instead of re-reading the same item row.
    #[tokio::test]
    async fn backup_attempts_reuse_the_item_snapshot_until_an_attempt_can_write()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en', rating = 8.0,
                provider_ids_json = ?, metadata_scraper_id = 'primary',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "primary": "primary-1", "imdb": "tt-example" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_get_failure("primary", Arc::clone(&calls));
        let first_backup =
            RoleRecordingAdapter::with_match("backup-one", Arc::clone(&calls), false);
        let second_backup =
            RoleRecordingAdapter::with_match("backup-two", Arc::clone(&calls), false);
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir,
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup-one".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(first_backup),
            },
            super::ResolvedScraper {
                scraper_id: "backup-two".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(second_backup),
            },
        ];
        let before = media_item_identity_rows(&database, std::slice::from_ref(&item_id)).await?;

        database.reset_query_count();
        let outcome = service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;
        let statements = database.query_count();

        assert!(
            matches!(outcome, super::RefreshItemOutcome::Confirmed(0)),
            "outcome: {}",
            match outcome {
                super::RefreshItemOutcome::Confirmed(count) => format!("confirmed {count}"),
                super::RefreshItemOutcome::NeedsReview(count) => format!("review {count}"),
                super::RefreshItemOutcome::SkippedInactive(count) => {
                    format!("skipped inactive {count}")
                }
            }
        );
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let providers = calls
            .iter()
            .map(|call| call.split(':').next().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            providers,
            [
                "primary",
                "backup-one",
                "backup-one",
                "backup-two",
                "backup-two"
            ],
            "the fallback loop tries each backup once, in order"
        );
        assert_eq!(
            media_item_identity_rows(&database, std::slice::from_ref(&item_id)).await?,
            before,
            "a pre-selection miss must not rewrite the item row"
        );
        // Before the snapshot was reused the same loop cost 17 statements: the second backup
        // re-read the item row it was about to plan against (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`
        // S2). One item read remains for the first backup, which runs after the primary attempts.
        assert_eq!(
            statements, 16,
            "one fallback-loop statement is the item read; the second backup reuses it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_identity_is_preserved_when_primary_fails_before_backup_fill()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en', rating = 8.0,
                provider_ids_json = ?, metadata_scraper_id = 'primary'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "primary": "primary-1", "imdb": "tt-example" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE libraries SET scraper_id = 'primary'
             WHERE id = (SELECT library_id FROM media_items WHERE id = ?)",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_get_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let selected_scraper: Option<String> =
            sqlx::query_scalar("SELECT metadata_scraper_id FROM media_items WHERE id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(selected_scraper.as_deref(), Some("primary"));
        Ok(())
    }

    #[tokio::test]
    async fn supplemental_scraper_attempt_failures_are_logged_after_primary_success()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let supplement =
            RoleRecordingAdapter::with_search_failure("supplement", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "supplement".to_owned(),
                role: LibraryScraperRole::Supplement,
                provider: super::ScraperProvider::from_adapter(supplement),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-supplement-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "primary:search"));
        assert!(calls.iter().any(|call| call == "supplement:search"));
        let logs = String::from_utf8(
            captured_logs
                .lock()
                .map_err(|_| "trace buffer poisoned")?
                .clone(),
        )?;
        assert!(logs.contains("metadata_reidentify_scraper_attempt_issue"));
        assert!(logs.contains("metadata-supplement-job"));
        assert!(logs.contains(&item_id));
        assert!(logs.contains("supplement"));
        assert!(logs.contains("SUPPLEMENT"));
        assert!(logs.contains("PROVIDER_ERROR"));
        assert!(logs.contains("RECOVERABLE"));
        assert!(!logs.contains("test scraper search failed"));
        Ok(())
    }

    #[tokio::test]
    async fn both_scraper_supplements_after_using_backup_role() -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_match("primary", Arc::clone(&calls), false);
        let both = RoleRecordingAdapter::new("both", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir.clone(),
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "both".to_owned(),
                role: LibraryScraperRole::Both,
                provider: super::ScraperProvider::from_adapter(both),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let nfo = tokio::fs::read_to_string(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/movie.nfo"),
        )
        .await?;
        assert!(nfo.contains("<genre>both supplemental genre</genre>"));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "both:bundle"));
        assert!(calls.iter().any(|call| call == "both:get"));
        Ok(())
    }

    fn candidate(id: &str, score: f64) -> MetadataCandidateView {
        MetadataCandidateView {
            id: id.to_owned(),
            item_id: "item".to_owned(),
            item_title: "title".to_owned(),
            provider: "tmdb".to_owned(),
            provider_id: id.to_owned(),
            candidate: Value::Null,
            score,
            status: "PENDING".to_owned(),
            expires_at: None,
            field_diffs: Vec::new(),
        }
    }

    #[test]
    fn automatic_matching_chooses_the_highest_qualifying_score() {
        let page = MetadataCandidatePage {
            items: vec![
                candidate("lower", AUTO_MATCH_MIN_SCORE),
                candidate("higher", 90.0),
            ],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("higher")
        );
    }

    #[test]
    fn automatic_matching_accepts_equal_high_confidence_candidates_in_search_order() {
        let page = MetadataCandidatePage {
            items: vec![candidate("first", 90.0), candidate("second", 90.0)],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("first")
        );
    }

    #[test]
    fn automatic_matching_accepts_duplicate_provider_candidates() {
        let mut duplicate = candidate("duplicate-1", 95.0);
        duplicate.provider_id = "same-provider-id".to_owned();
        let mut repeated = candidate("duplicate-2", 95.0);
        repeated.provider_id = "same-provider-id".to_owned();
        let page = MetadataCandidatePage {
            items: vec![duplicate, repeated],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert!(best_automatic_candidate(&page).is_some());
    }

    #[test]
    fn automatic_matching_accepts_qualifying_candidates_with_a_small_margin() {
        let page = MetadataCandidatePage {
            items: vec![candidate("first", 90.0), candidate("second", 85.1)],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("first")
        );
    }

    #[test]
    fn automatic_matching_rejects_scores_below_threshold() {
        let page = MetadataCandidatePage {
            items: vec![candidate("low", AUTO_MATCH_MIN_SCORE - 0.1)],
            total: 1,
            offset: 0,
            limit: 50,
        };

        assert!(best_automatic_candidate(&page).is_none());
    }

    #[test]
    fn automatic_candidate_summary_preserves_page_bounded_candidate_counts() {
        let page = MetadataCandidatePage {
            items: vec![candidate("best", 95.0), candidate("second", 90.0)],
            total: 60,
            offset: 0,
            limit: 50,
        };

        assert_eq!(candidate_count_for_page(&page), 50);
        assert_eq!(
            candidate_count_for_page(&MetadataCandidatePage { total: 1, ..page }),
            1
        );
    }

    #[test]
    fn metadata_worker_concurrency_is_bounded_without_overthrottling() {
        assert_eq!(metadata_worker_concurrency(16), 16);
        assert_eq!(metadata_worker_concurrency(2), 2);
        assert_eq!(metadata_worker_concurrency(0), 1);
    }

    #[test]
    fn fill_missing_concurrency_defaults_and_accepts_supported_boundaries() {
        assert_eq!(
            parse_metadata_fill_missing_concurrency(None),
            (4, MetadataConcurrencySettingSource::Unset)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some(" 1 ")),
            (1, MetadataConcurrencySettingSource::Explicit)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some("12")),
            (12, MetadataConcurrencySettingSource::Explicit)
        );
    }

    #[test]
    fn fill_missing_concurrency_clamps_invalid_and_out_of_range_values() {
        for value in [Some("0"), Some("-2")] {
            assert_eq!(
                parse_metadata_fill_missing_concurrency(value),
                (1, MetadataConcurrencySettingSource::Clamped)
            );
        }
        for value in [
            Some("13"),
            Some("18446744073709551615"),
            Some("999999999999999999999999999999999999999999999999999"),
        ] {
            assert_eq!(
                parse_metadata_fill_missing_concurrency(value),
                (12, MetadataConcurrencySettingSource::Clamped)
            );
        }
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some(
                "-999999999999999999999999999999999999999999999999999"
            )),
            (1, MetadataConcurrencySettingSource::Clamped)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some("not-a-number")),
            (4, MetadataConcurrencySettingSource::Invalid)
        );
    }

    #[test]
    fn fill_missing_concurrency_warnings_do_not_log_raw_values() {
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);

        assert_eq!(
            metadata_fill_missing_worker_limit_from_setting(Some("NOT_A_SECRET_SENTINEL")),
            4
        );
        assert_eq!(
            metadata_fill_missing_worker_limit_from_setting(Some("13")),
            12
        );

        let logs = String::from_utf8_lossy(
            &captured_logs
                .lock()
                .expect("captured log lock should be available"),
        )
        .to_string();
        assert!(logs.contains("LUX_METADATA_CONCURRENCY was invalid"));
        assert!(logs.contains("was outside the supported range and has been clamped"));
        assert!(!logs.contains("NOT_A_SECRET_SENTINEL"));
    }

    #[test]
    fn metadata_worker_defaults_are_four_for_both_backends() {
        assert_eq!(metadata_worker_default_concurrency(false), 4);
        assert_eq!(metadata_worker_default_concurrency(true), 4);
    }

    #[test]
    fn metadata_worker_mode_limits_preserve_other_backend_defaults() {
        let fill_missing_limit = metadata_fill_missing_configured_worker_limit();
        for supports_concurrent_writers in [false, true] {
            for mode in [
                MetadataRefreshMode::Reidentify,
                MetadataRefreshMode::FillMissing,
                MetadataRefreshMode::FullRefresh,
            ] {
                let expected = if matches!(mode, MetadataRefreshMode::FillMissing) {
                    fill_missing_limit
                } else {
                    metadata_worker_default_concurrency(supports_concurrent_writers)
                };
                assert_eq!(
                    metadata_worker_configured_concurrency(
                        supports_concurrent_writers,
                        mode,
                        fill_missing_limit
                    ),
                    expected,
                    "unexpected default for concurrent_writers={supports_concurrent_writers} in {mode:?} mode"
                );
            }
        }
        assert_eq!(METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT, 4);
        assert_eq!(METADATA_FILL_MISSING_MAX_WORKER_LIMIT, 12);
    }

    #[test]
    fn metadata_worker_permits_are_process_global_and_hard_capped() {
        let first = metadata_global_permits();
        let second = metadata_global_permits();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.available_permits() <= METADATA_GLOBAL_WORKER_LIMIT);
    }

    #[test]
    fn fill_missing_worker_permits_are_process_global_and_hard_capped() {
        let first = metadata_fill_missing_global_permits();
        let second = metadata_fill_missing_global_permits();
        let configured_limit = metadata_fill_missing_configured_worker_limit();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.available_permits() <= configured_limit);
        assert!(first.available_permits() <= METADATA_FILL_MISSING_MAX_WORKER_LIMIT);
    }

    #[tokio::test]
    async fn fill_missing_cancellation_remains_latched_after_notification_is_consumed() {
        let owners = MetadataJobOwners::default();
        let owner = owners
            .claim("cancelled-metadata-job")
            .expect("job owner should be available");
        let global_permits = Arc::new(Semaphore::new(METADATA_GLOBAL_WORKER_LIMIT));
        let fill_missing_permits = Arc::new(Semaphore::new(0));
        owners.notify_cancel_requested("cancelled-metadata-job");

        let first_wait = acquire_metadata_worker_permit_or_cancel(
            owner.cancellation(),
            &global_permits,
            &fill_missing_permits,
            MetadataRefreshMode::FillMissing,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), first_wait)
                .await
                .expect("first wait should observe the cancellation notification")
                .is_none()
        );

        let second_wait = acquire_metadata_worker_permit_or_cancel(
            owner.cancellation(),
            &global_permits,
            &fill_missing_permits,
            MetadataRefreshMode::FillMissing,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second_wait)
                .await
                .expect("subsequent waits must still observe the cancellation")
                .is_none()
        );
    }

    #[test]
    fn complete_metadata_request_plans_stop_supplemental_work() {
        assert!(metadata_request_plan_is_complete(
            MetadataRequestPlan::default()
        ));
        assert!(!metadata_request_plan_is_complete(MetadataRequestPlan {
            needs_images: true,
            ..MetadataRequestPlan::default()
        }));
    }

    #[tokio::test]
    async fn fill_missing_dispatcher_recovers_panics_and_coalesces_only_when_idle() {
        let (sender, receiver) = mpsc::channel(3);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let mut completion_receivers = Vec::new();
        {
            let mut pending = pending_jobs.lock().expect("pending jobs lock");
            for job_id in ["panics", "continues"] {
                let (completion_sender, completion_receiver) = oneshot::channel();
                pending.job_ids.insert(job_id.to_owned());
                pending
                    .completion_senders
                    .insert(job_id.to_owned(), completion_sender);
                completion_receivers.push(completion_receiver);
            }
            let (completion_sender, completion_receiver) = oneshot::channel();
            pending.job_ids.insert("fresh".to_owned());
            pending
                .completion_senders
                .insert("fresh".to_owned(), completion_sender);
            completion_receivers.push(completion_receiver);
        }
        sender.send("panics".to_owned()).await.expect("queue open");
        sender
            .send("continues".to_owned())
            .await
            .expect("queue open");

        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        let run_completed = completed_tx.clone();
        let recovered = completed_tx;
        let job_starts = Arc::new(Mutex::new(Vec::new()));
        let run_job_starts = Arc::clone(&job_starts);
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender,
            move |job_id| {
                let completed = run_completed.clone();
                let job_starts = Arc::clone(&run_job_starts);
                async move {
                    job_starts
                        .lock()
                        .expect("job start timestamps lock")
                        .push((job_id.clone(), tokio::time::Instant::now()));
                    if job_id == "panics" {
                        panic!("injected dispatcher job panic");
                    }
                    let _ = completed.send(format!("ran:{job_id}"));
                    true
                }
            },
            move |job_id| {
                let recovered = recovered.clone();
                async move {
                    let _ = recovered.send(format!("recovered:{job_id}"));
                }
            },
            || async { Ok(Vec::new()) },
        ));

        let observed = [
            completed_rx.recv().await.expect("panic recovery recorded"),
            completed_rx.recv().await.expect("next job still ran"),
        ];
        assert!(observed.contains(&"recovered:panics".to_owned()));
        assert!(observed.contains(&"ran:continues".to_owned()));
        {
            let job_starts = job_starts.lock().expect("job start timestamps lock");
            assert_eq!(job_starts[0].0, "panics");
            assert_eq!(job_starts[1].0, "continues");
            assert!(
                job_starts[1].1.duration_since(job_starts[0].1) < Duration::from_millis(900),
                "a queued job should not incur another coalescing delay"
            );
        }
        let first_completions = completion_receivers.drain(..2);
        for completion in first_completions {
            completion.await.expect("dispatch completion signaled");
        }
        let fresh_enqueued_at = tokio::time::Instant::now();
        sender.send("fresh".to_owned()).await.expect("queue open");
        completion_receivers
            .pop()
            .expect("fresh completion receiver")
            .await
            .expect("fresh job completion signaled");
        assert_eq!(
            completed_rx.recv().await.as_deref(),
            Some("ran:fresh"),
            "a new job after the queue became idle should run"
        );
        {
            let job_starts = job_starts.lock().expect("job start timestamps lock");
            assert_eq!(job_starts[2].0, "fresh");
            assert!(
                job_starts[2].1.duration_since(fresh_enqueued_at) >= Duration::from_millis(900),
                "the first job after an idle period should receive a coalescing window"
            );
        }
        drop(sender);
        worker
            .await
            .expect("dispatcher exits after the queue closes");
        assert!(
            pending_jobs
                .lock()
                .expect("pending jobs lock")
                .job_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn automatic_fill_missing_enqueue_bypasses_a_full_explicit_channel()
    -> Result<(), Box<dyn Error>> {
        const AUTOMATIC_JOB_COUNT: usize = METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY + 8;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Automatic dispatch wake", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        for index in 0..AUTOMATIC_JOB_COUNT {
            sqlx::query(
                "INSERT INTO metadata_reidentify_jobs (
                     id, status, total_count, mode, library_id, job_scope, dispatch_source
                 ) VALUES (?, 'QUEUED', 1, 'FILL_MISSING', ?, 'LIBRARY', 'AUTOMATIC')",
            )
            .bind(format!("automatic-job-{index:03}"))
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        }
        let mut service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let dispatchers = MetadataFillMissingDispatchers::default();
        service.fill_missing_dispatchers = Some(dispatchers.clone());
        let (sender, receiver) = mpsc::channel(METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY);
        for index in 0..METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY {
            sender
                .send(format!("explicit-already-queued-{index}"))
                .await
                .expect("explicit queue should be open");
        }
        let (automatic_wakeup, mut automatic_wakeup_receiver) = mpsc::channel(1);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let worker = tokio::spawn(async move {
            let _receiver = receiver;
            std::future::pending::<()>().await;
        });
        dispatchers.state.lock().await.by_library.insert(
            library_id,
            MetadataFillMissingDispatcher {
                sender: sender.clone(),
                pending_jobs: Arc::clone(&pending_jobs),
                automatic_wakeup: automatic_wakeup.clone(),
                worker,
            },
        );

        let completion_receiver_count = tokio::time::timeout(Duration::from_secs(5), async {
            let mut completion_receiver_count = 0;
            for index in 0..AUTOMATIC_JOB_COUNT {
                if service
                    .enqueue_fill_missing_job_id(&format!("automatic-job-{index:03}"))
                    .await?
                    .is_some()
                {
                    completion_receiver_count += 1;
                }
            }
            Ok::<_, super::MetadataDispatchError>(completion_receiver_count)
        })
        .await??;
        assert_eq!(
            completion_receiver_count,
            super::METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT
        );
        assert_eq!(
            pending_jobs
                .lock()
                .expect("pending jobs lock")
                .job_ids
                .len(),
            super::METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT,
            "automatic completion state stays bounded per library"
        );
        assert!(automatic_wakeup_receiver.try_recv().is_ok());
        assert!(automatic_wakeup_receiver.try_recv().is_err());
        assert!(sender.try_send("explicit-backpressure".to_owned()).is_err());

        let workers = dispatchers.shutdown().await.expect("first shutdown");
        for worker in workers {
            worker.abort();
            let _ = worker.await;
        }
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn startup_resume_wakes_persisted_automatic_queued_jobs() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let library_id: String =
            sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let job = service
            .create_library_refresh_job(&library_id, super::MetadataRefreshMode::FillMissing)
            .await?;
        sqlx::query(
            "UPDATE metadata_reidentify_jobs SET dispatch_source = 'AUTOMATIC' WHERE id = ?",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;

        assert_eq!(service.resume_interrupted_metadata_jobs().await?, 0);
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let job = database
                    .find_metadata_reidentify_job(&job.id)
                    .await
                    .expect("metadata job should remain readable")
                    .expect("queued metadata job should remain persisted");
                if job.status != "QUEUED" {
                    break job.status;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("startup recovery should drain the persisted automatic job");
        assert_ne!(status, "QUEUED");
        drop(service);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn automatic_fill_missing_persistent_queue_drains_in_order_past_channel_capacity() {
        const AUTOMATIC_JOB_COUNT: usize =
            METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize + 8;

        let persistent_queue = Arc::new(Mutex::new(
            (0..AUTOMATIC_JOB_COUNT)
                .map(|index| format!("automatic-{index:03}"))
                .collect::<VecDeque<_>>(),
        ));
        let (sender, receiver) = mpsc::channel(1);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let (started_sender, mut started_receiver) = mpsc::unbounded_channel();
        let (completed_sender, mut completed_receiver) = mpsc::unbounded_channel();
        let provider_gate = Arc::new(Semaphore::new(0));
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let list_queue = Arc::clone(&persistent_queue);
        let run_queue = Arc::clone(&persistent_queue);
        let run_gate = Arc::clone(&provider_gate);
        let run_started = started_sender.clone();
        let run_completed = completed_sender.clone();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let queue = Arc::clone(&run_queue);
                let gate = Arc::clone(&run_gate);
                let started = run_started.clone();
                let completed = run_completed.clone();
                async move {
                    if job_id == "automatic-000" {
                        let _ = started.send(job_id.clone());
                        if let Ok(permit) = gate.acquire().await {
                            permit.forget();
                        }
                    }
                    if job_id.starts_with("automatic-") {
                        queue
                            .lock()
                            .expect("persistent queue lock")
                            .retain(|queued| queued != &job_id);
                    }
                    let _ = completed.send(job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    let page = queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .take(METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize)
                        .cloned()
                        .collect();
                    Ok(page)
                }
            },
        ));
        automatic_wakeup_sender
            .try_send(())
            .expect("automatic wake channel should be empty");
        let started_job = tokio::time::timeout(Duration::from_secs(3), started_receiver.recv())
            .await
            .expect("first automatic job should reach the gated provider")
            .expect("automatic job start should be recorded");
        assert_eq!(started_job, "automatic-000");
        assert_eq!(
            persistent_queue
                .lock()
                .expect("persistent queue lock")
                .len(),
            AUTOMATIC_JOB_COUNT,
            "the blocked first job remains persisted while the rest wait"
        );
        persistent_queue
            .lock()
            .expect("persistent queue lock")
            .push_back("automatic-late".to_owned());
        for _ in 0..10 {
            let _ = automatic_wakeup_sender.try_send(());
        }

        provider_gate.add_permits(1);
        let mut completed_automatic = Vec::with_capacity(AUTOMATIC_JOB_COUNT + 1);
        for _ in 0..=AUTOMATIC_JOB_COUNT {
            completed_automatic.push(
                tokio::time::timeout(Duration::from_secs(3), completed_receiver.recv())
                    .await
                    .expect("dispatcher should keep draining the durable queue")
                    .expect("automatic job completion should be recorded"),
            );
        }
        let mut expected_automatic = (0..AUTOMATIC_JOB_COUNT)
            .map(|index| format!("automatic-{index:03}"))
            .collect::<Vec<_>>();
        expected_automatic.push("automatic-late".to_owned());
        assert_eq!(completed_automatic, expected_automatic);
        assert!(
            persistent_queue
                .lock()
                .expect("persistent queue lock")
                .is_empty()
        );

        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .job_ids
            .insert("explicit-job".to_owned());
        let (completion_sender, completion_receiver) = oneshot::channel();
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .completion_senders
            .insert("explicit-job".to_owned(), completion_sender);
        sender
            .try_send("explicit-job".to_owned())
            .expect("one explicit job fits while the provider is unblocked");
        assert!(sender.try_send("second-explicit-job".to_owned()).is_err());
        completion_receiver
            .await
            .expect("explicit completion is signaled after its run");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), completed_receiver.recv())
                .await
                .expect("explicit job should run")
                .expect("explicit completion should be recorded"),
            "explicit-job"
        );
        drop(sender);
        worker
            .await
            .expect("dispatcher exits after explicit channel closes");
    }

    #[tokio::test]
    async fn automatic_completion_waiter_is_retained_until_job_settles() {
        let queue = Arc::new(Mutex::new(VecDeque::from(["automatic-retry".to_owned()])));
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .job_ids
            .insert("automatic-retry".to_owned());
        let (completion_sender, mut completion_receiver) = oneshot::channel();
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .completion_senders
            .insert("automatic-retry".to_owned(), completion_sender);

        let (sender, receiver) = mpsc::channel(1);
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let attempt_count = Arc::new(Mutex::new(0_usize));
        let run_attempt_count = Arc::clone(&attempt_count);
        let run_queue = Arc::clone(&queue);
        let list_queue = Arc::clone(&queue);
        let (attempt_sender, mut attempt_receiver) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let attempt_count = Arc::clone(&run_attempt_count);
                let queue = Arc::clone(&run_queue);
                let attempt_sender = attempt_sender.clone();
                async move {
                    let attempt = {
                        let mut count = attempt_count.lock().expect("attempt count lock");
                        *count += 1;
                        *count
                    };
                    let _ = attempt_sender.send(attempt);
                    if attempt == 1 {
                        return false;
                    }
                    queue
                        .lock()
                        .expect("persistent queue lock")
                        .retain(|queued| queued != &job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    Ok(queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .cloned()
                        .collect())
                }
            },
        ));

        automatic_wakeup_sender
            .try_send(())
            .expect("automatic wake channel should be empty");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), attempt_receiver.recv())
                .await
                .expect("first provider attempt should run")
                .expect("first provider attempt should be observed"),
            1
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut completion_receiver)
                .await
                .is_err(),
            "a still-queued job must not publish completion"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), attempt_receiver.recv())
                .await
                .expect("queued provider attempt should be retried")
                .expect("retry attempt should be observed"),
            2
        );
        tokio::time::timeout(Duration::from_secs(1), &mut completion_receiver)
            .await
            .expect("completion should follow the settled retry")
            .expect("completion sender should remain available");
        assert!(queue.lock().expect("persistent queue lock").is_empty());

        drop(sender);
        worker.await.expect("dispatcher exits after channel closes");
    }

    #[tokio::test]
    async fn automatic_signal_survives_when_explicit_queue_is_ready() {
        let queue = Arc::new(Mutex::new(VecDeque::from(["automatic".to_owned()])));
        let (sender, receiver) = mpsc::channel(1);
        sender
            .try_send("explicit".to_owned())
            .expect("explicit queue should accept one job");
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        automatic_wakeup_sender
            .try_send(())
            .expect("automatic signal channel should accept one wake");
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let run_queue = Arc::clone(&queue);
        let list_queue = Arc::clone(&queue);
        let (completed_sender, mut completed_receiver) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            pending_jobs,
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let queue = Arc::clone(&run_queue);
                let completed = completed_sender.clone();
                async move {
                    if job_id == "automatic" {
                        queue
                            .lock()
                            .expect("persistent queue lock")
                            .retain(|queued| queued != &job_id);
                    }
                    let _ = completed.send(job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    Ok(queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .cloned()
                        .collect())
                }
            },
        ));

        let mut completed = Vec::with_capacity(2);
        for _ in 0..2 {
            completed.push(
                tokio::time::timeout(Duration::from_secs(4), completed_receiver.recv())
                    .await
                    .expect("both ready queues should drain")
                    .expect("job completion should be recorded"),
            );
        }
        completed.sort();
        assert_eq!(completed, vec!["automatic", "explicit"]);
        assert!(queue.lock().expect("persistent queue lock").is_empty());

        drop(sender);
        worker
            .await
            .expect("dispatcher exits after explicit channel closes");
    }

    #[tokio::test]
    async fn fill_missing_dispatcher_shutdown_wakes_a_submission_waiting_for_capacity() {
        let (sender, _receiver) = mpsc::channel(1);
        sender
            .send("already-queued".to_owned())
            .await
            .expect("queue open");
        let (shutdown_sender, _) = watch::channel(false);
        let mut shutdown_watch = shutdown_sender.subscribe();
        let mut waiting = Box::pin(reserve_fill_missing_queue_capacity(
            &sender,
            &mut shutdown_watch,
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "a full dispatcher must apply backpressure before shutdown"
        );
        shutdown_sender.send_replace(true);
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(100), waiting)
                .await
                .expect("shutdown should wake the waiting submission"),
            Err(super::MetadataDispatchError::ShuttingDown)
        ));
    }

    #[test]
    fn metadata_job_is_never_completed_while_items_remain_unprocessed() {
        let input = |queue_incomplete, cancel_requested| super::MetadataJobOutcomeInput {
            cancel_requested,
            reconciliation_failed: false,
            queue_incomplete,
            has_scraper_unavailable: Some(false),
            has_item_issues: Some(false),
            has_completed_items: Some(false),
        };
        assert_eq!(
            super::metadata_job_outcome(input(true, false)),
            ("FAILED", Some("QUEUE_INCOMPLETE"))
        );
        assert_eq!(
            super::metadata_job_outcome(input(true, true)),
            ("CANCELLED", None)
        );
        assert_eq!(
            super::metadata_job_outcome(input(false, false)),
            ("COMPLETED", None)
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(false),
                has_item_issues: Some(true),
                has_completed_items: Some(true),
            }),
            ("COMPLETED_WITH_ISSUES", Some("ITEM_ISSUES"))
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(true),
                has_item_issues: Some(true),
                has_completed_items: Some(true),
            }),
            (
                "COMPLETED_WITH_ISSUES",
                Some("PARTIAL_PROVIDER_UNAVAILABLE")
            )
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(true),
                has_item_issues: Some(true),
                has_completed_items: Some(false),
            }),
            ("DEFERRED", Some("DEFERRED_PROVIDER_UNAVAILABLE"))
        );
    }

    #[test]
    fn dispatch_failures_fail_queued_jobs_except_during_shutdown() {
        use super::MetadataDispatchError as Error;
        assert!(super::dispatch_error_strands_queued_job(
            &Error::QueueClosed
        ));
        assert!(super::dispatch_error_strands_queued_job(
            &Error::StateUnavailable
        ));
        assert!(super::dispatch_error_strands_queued_job(&Error::Storage(
            "busy".to_owned()
        )));
        assert!(!super::dispatch_error_strands_queued_job(
            &Error::ShuttingDown
        ));
        assert!(!super::dispatch_error_strands_queued_job(
            &Error::InvalidJob
        ));
    }

    #[test]
    fn automatic_wakeup_reports_a_closed_dispatcher_queue() {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        assert!(matches!(
            signal_automatic_fill_missing_queue(&sender),
            Err(super::MetadataDispatchError::QueueClosed)
        ));
    }

    #[test]
    fn panicked_fill_missing_job_preserves_a_requested_cancellation() {
        assert_eq!(dispatch_panic_outcome(true), ("CANCELLED", None));
        assert_eq!(
            dispatch_panic_outcome(false),
            ("FAILED", Some("WORKER_PANICKED"))
        );
    }

    #[test]
    fn metadata_reidentify_deduplication_keeps_first_occurrence_order() {
        let unique_ids = deduplicate_item_ids_preserving_first_occurrence(
            ["b", "a", "b", "c", "a"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        );

        assert_eq!(unique_ids, ["b", "a", "c"]);
    }

    #[test]
    fn metadata_reidentify_issue_diagnostic_classifies_failures_without_raw_provider_text() {
        let low_confidence = super::MetadataReidentifyError::LowConfidence;
        let diagnostic = metadata_reidentify_issue_diagnostic(&low_confidence);
        assert_eq!(diagnostic.stage, "MATCH");
        assert_eq!(diagnostic.reason_code, "NO_CONFIRMED_CANDIDATE");

        let image_upstream = super::MetadataReidentifyError::Selection(
            crate::application::candidates::MetadataSelectionError::Image(
                crate::application::images::ImageWriteError::UpstreamStatus { status: 502 },
            ),
        );
        let diagnostic = metadata_reidentify_issue_diagnostic(&image_upstream);
        assert_eq!(diagnostic.stage, "IMAGE_WRITE");
        assert_eq!(diagnostic.reason_code, "IMAGE_UPSTREAM_STATUS");
        assert_eq!(diagnostic.upstream_status, Some(502));

        let provider_error = super::MetadataReidentifyError::Scraper(ScraperError::Provider(
            "provider response contains private diagnostic marker".to_owned(),
        ));
        let diagnostic = metadata_reidentify_issue_diagnostic(&provider_error);
        assert_eq!(diagnostic.reason_code, "PROVIDER_ERROR");
        assert!(!format!("{diagnostic:?}").contains("private diagnostic marker"));

        let plugin_timeout = super::MetadataReidentifyError::Scraper(ScraperError::Plugin(
            crate::application::plugins::PluginServiceError::Runtime(
                crate::application::plugin_runtime::PluginRuntimeError::Timeout,
            ),
        ));
        let diagnostic = metadata_reidentify_issue_diagnostic(&plugin_timeout);
        assert_eq!(diagnostic.stage, "SCRAPER");
        assert_eq!(diagnostic.reason_code, "PLUGIN_TIMEOUT");
    }

    #[test]
    fn metadata_scraper_attempt_log_records_manual_review_without_item_content() {
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);
        let scraper = super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(RoleRecordingAdapter::new(
                "primary",
                Arc::new(Mutex::new(Vec::new())),
            )),
        };

        super::log_metadata_scraper_attempt_issue(
            "metadata-job",
            "media-item",
            super::MetadataRefreshMode::FullRefresh,
            &scraper,
            &super::MetadataReidentifyError::LowConfidence,
            "NEEDS_REVIEW",
        );
        let upstream_error = super::MetadataReidentifyError::Selection(
            crate::application::candidates::MetadataSelectionError::Image(
                crate::application::images::ImageWriteError::UpstreamStatus { status: 502 },
            ),
        );
        super::log_metadata_scraper_attempt_issue(
            "metadata-job",
            "media-item",
            super::MetadataRefreshMode::FullRefresh,
            &scraper,
            &upstream_error,
            "FAILED",
        );

        let logs = String::from_utf8(
            captured_logs
                .lock()
                .expect("trace buffer should not be poisoned")
                .clone(),
        )
        .expect("trace output should be valid UTF-8");
        assert!(logs.contains("metadata_reidentify_scraper_attempt_issue"));
        assert!(logs.contains("metadata-job"));
        assert!(logs.contains("media-item"));
        assert!(logs.contains("primary"));
        assert!(logs.contains("NEEDS_REVIEW"));
        assert!(logs.contains("LOW_CONFIDENCE"));
        assert!(logs.contains("NO_CONFIRMED_CANDIDATE"));
        assert!(!logs.contains("Example Movie"));
        let log_events = logs
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("captured logs should be valid JSON lines");
        assert_eq!(log_events.len(), 2);
        assert!(log_events[0]["fields"].get("upstream_status").is_none());
        assert_eq!(log_events[1]["fields"]["upstream_status"], 502);
    }

    #[tokio::test]
    async fn library_refresh_job_and_active_metadata_query_exclude_merged_items()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_ids) = two_movie_fixture().await?;
        let library_id = fixture_library_id(&database, &item_ids[0]).await?;
        sqlx::query("UPDATE media_items SET merged_into_item_id = ? WHERE id = ?")
            .bind(&item_ids[0])
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;

        let active = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        assert_eq!(active.len(), 1);
        assert!(active.contains_key(&item_ids[0]));
        assert!(!active.contains_key(&item_ids[1]));

        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let job = service
            .create_library_refresh_job(&library_id, MetadataRefreshMode::FillMissing)
            .await?;
        assert_eq!(job.total_count, 1);
        assert_eq!(job.items.len(), 1);
        assert_eq!(job.items[0].item_id, item_ids[0]);
        assert!(
            database
                .list_metadata_refresh_item_ids(&item_ids[1])
                .await?
                .is_empty()
        );
        assert!(matches!(
            service
                .create_fill_missing_job(vec![item_ids[1].clone()])
                .await,
            Err(super::MetadataReidentifyError::ItemNotFound(id)) if id == item_ids[1]
        ));
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_skips_items_merged_or_removed_while_queued() -> Result<(), Box<dyn Error>>
    {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::new("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper.clone()),
            Some(selection.clone()),
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;

        // Simulate one item being merged away (sources moved) and one being soft-deleted while
        // the job sits in the queue.
        sqlx::query("DELETE FROM media_sources WHERE item_id IN (?, ?)")
            .bind(&item_ids[0])
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE media_items SET merged_into_item_id = ? WHERE id = ?")
            .bind(&item_ids[1])
            .bind(&item_ids[0])
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE media_items SET removed_at = 1 WHERE id = ?")
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;

        service.run(&job.id).await;

        let finished = service.get_job(&job.id).await?;
        assert_eq!(finished.status, "COMPLETED");
        assert_eq!(finished.total_count, 2);
        assert_eq!(finished.processed_count, 2);
        assert!(finished.error.is_none());
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None),
            ]
        );
        for inactive_id in [&item_ids[0], &item_ids[1]] {
            assert!(matches!(
                service
                    .create_fill_missing_job(vec![inactive_id.clone()])
                    .await,
                Err(super::MetadataReidentifyError::ItemNotFound(id)) if &id == inactive_id
            ));
        }
        assert!(
            calls
                .lock()
                .expect("scraper call list should not be poisoned")
                .is_empty()
        );

        // Truly missing rows still report ItemNotFound rather than being silently skipped.
        assert!(
            database
                .find_media_item_metadata_with_active_state("truly-missing-item")
                .await?
                .is_none()
        );
        assert!(matches!(
            service
                .create_fill_missing_job(vec!["truly-missing-item".to_owned()])
                .await,
            Err(super::MetadataReidentifyError::ItemNotFound(id)) if id == "truly-missing-item"
        ));

        // A root-level series still completes FILL_MISSING without IMAGE_ITEM_NOT_FOUND or
        // NFO_WRITE_FAILED even though it has no dedicated per-series folder.
        let shows_root = _temp_dir.path().join("Shows");
        tokio::fs::create_dir_all(&shows_root).await?;
        tokio::fs::write(
            shows_root.join("Example.Movie.S01E01.strm"),
            b"http://example.invalid/stray\n",
        )
        .await?;
        let shows_lib = LibraryService::new(database.clone())
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(shows_lib.id, shows_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(shows_lib.id)
            .await?;
        let series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'SERIES' LIMIT 1",
        )
        .bind(shows_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE media_items SET title = 'Example Movie', production_year = 2020 WHERE id = ?",
        )
        .bind(&series_id)
        .execute(database.pool())
        .await?;
        let series_job = service
            .create_fill_missing_job(vec![series_id.clone()])
            .await?;
        service.run(&series_job.id).await;
        let series_finished = service.get_job(&series_job.id).await?;
        assert_eq!(series_finished.status, "COMPLETED");
        assert!(series_finished.error.is_none());
        assert_eq!(
            metadata_job_item_rows(&database, &series_job.id).await?,
            vec![("COMPLETED".to_owned(), 1_i64, None)]
        );
        let series_updated = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("root series should remain readable")?;
        assert_eq!(series_updated.identification_status, "ONLINE_CONFIRMED");
        database.close().await;
        Ok(())
    }
}
