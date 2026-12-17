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

/// True when a backup/supplemental scraper reported a normal "not found" miss (for example
/// `PLUGIN_PROVIDER_NOT_FOUND` or `NoCandidate`) rather than an outage or protocol error.
fn is_provider_not_found_attempt(error: &MetadataReidentifyError) -> bool {
    match error {
        MetadataReidentifyError::NoCandidate => true,
        MetadataReidentifyError::Scraper(error)
        | MetadataReidentifyError::Candidate(MetadataCandidateError::Scraper(error)) => {
            ScraperFailureCause::from_error(error) == ScraperFailureCause::UpstreamNotFound
        }
        MetadataReidentifyError::Candidate(MetadataCandidateError::ScraperFailed(failures)) => {
            !failures.is_empty()
                && failures
                    .iter()
                    .all(|failure| failure.cause == ScraperFailureCause::UpstreamNotFound)
        }
        _ => false,
    }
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

mod service;
#[allow(unused_imports)]
use service::*;
#[cfg(test)]
mod reidentify_tests;
