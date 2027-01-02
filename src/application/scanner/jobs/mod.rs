use super::*;

mod incremental;
mod lifecycle;
pub(in crate::application::scanner) mod local_metadata;
mod manifest_discovery;
mod manifest_index;
mod postprocessing;
mod reconciliation;

type SymlinkOriginMap = HashMap<String, HashMap<(i64, i64), (String, String)>>;
type VisitedDirectoryMap = HashMap<String, HashSet<(i64, i64)>>;

#[derive(Clone)]
pub struct ScanJobService {
    pub(super) scanner: LibraryScanner,
    pub(super) database: Database,
    pub(super) admin_events: AdminEventHub,
    pub(super) user_events: UserEventHub,
    /// Serializes scan work across libraries on purpose.
    ///
    /// One permit is deliberate rather than an oversight: SQLite has a single writer, the scan
    /// pipeline already saturates the bounded background budget, and the full-vs-incremental
    /// coordination assumes a single active scan. Per-library concurrency is a policy change
    /// (CPU/IO budget and database contention), not a mechanical lock split.
    pub(super) scan_lock: Arc<Semaphore>,
    pub(super) full_scan_queue: Arc<Semaphore>,
    pub(super) library_covers: Option<LibraryCoverService>,
    pub(super) strm_probe: Option<StrmProbeService>,
    pub(super) people: Option<PeopleService>,
    pub(super) local_nfo: Option<LocalNfoMetadataStore>,
    pub(super) metadata_dir: Option<PathBuf>,
    pub(super) metadata_selection: Option<MetadataSelectionService>,
    pub(super) metadata_reidentify: Option<MetadataReidentifyService>,
    pub(super) home: Option<HomeService>,
    pub(super) webhooks: Option<WebhookService>,
    pub(super) log_store: LogStore,
    pub(super) resources: ResourceMetrics,
    pub(super) default_scan_concurrency: usize,
    pub(super) scan_concurrency_override: Option<usize>,
    pub(super) cancellation_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    /// Link provenance observed during discovery, keyed by job then `(device, inode)`.
    ///
    /// Lite discovery settles filesystem rows without writing manifest
    /// observations, so the resolved target is remembered here and applied to
    /// `filesystem_entries` once the job reaches the indexed state.
    pub(super) symlink_origins: Arc<Mutex<SymlinkOriginMap>>,
    /// Directory identities already queued for this job.
    ///
    /// Following a directory link can reach a subtree that a real path already
    /// covers, and a link that points at one of its own ancestors would loop
    /// forever. Both are the same check: `(device, inode)` is only walked once.
    pub(super) visited_directories: Arc<Mutex<VisitedDirectoryMap>>,
    pub(super) scan_run_registry: Arc<Mutex<ScanRunRegistry>>,
    pub(super) metadata_notifications: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    pub(super) local_metadata_image_notifications: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    pub(super) local_metadata_outbox_worker_started: Arc<AtomicBool>,
    /// Set once by the shutdown drain and never cleared.
    ///
    /// Clearing only [`Self::local_metadata_outbox_worker_started`] would let a scan that is still
    /// finishing its postprocessing start a new worker after the drain, and that worker would keep
    /// claiming batches while the database closes.
    pub(super) local_metadata_outbox_worker_shutting_down: Arc<AtomicBool>,
    /// Stop handle of the outbox worker loop, so a shutdown can drain it instead of abandoning it.
    pub(super) local_metadata_outbox_worker:
        crate::application::background_loop::BackgroundLoopHandle,
    pub(super) local_metadata_outbox_notify: Arc<Notify>,
    pub(super) lite_manifest_discovery: Arc<Mutex<HashMap<String, LiteManifestDiscoverySession>>>,
    /// Wake-up handle for the automatic media identity merge worker (LUX-841).
    pub(super) identity_merge_notify: Option<Arc<tokio::sync::Notify>>,
    /// Bounded TTL cache of structured STRM ingest hints pushed by embedded Hexgate right before
    /// incremental scan dispatch (ADR-056 Phase 2).
    pub(super) strm_ingest_hints: crate::application::hexgate_bridges::StrmIngestHintCache,
    /// Optional embedded Hexgate handle for persistent `hex.db` STRM hint fallback when the
    /// in-memory hint cache misses (e.g. after restarts or during full library scans).
    pub(super) hexgate:
        Arc<std::sync::RwLock<Option<crate::application::hexgate::EmbeddedHexgateHandle>>>,
}

#[derive(Default)]
pub(super) struct ActiveScanJobRun {
    pub(super) library_id: String,
    pub(super) run_count: usize,
}

#[derive(Default)]
pub(super) struct ScanRunRegistry {
    pub(super) active_runs: HashMap<String, ActiveScanJobRun>,
    pub(super) deleting_libraries: HashMap<String, usize>,
    pub(super) run_finished: Arc<Notify>,
}

pub(super) struct ScanJobRunGuard {
    pub(super) registry: Arc<Mutex<ScanRunRegistry>>,
    pub(super) job_id: String,
}

impl Drop for ScanJobRunGuard {
    fn drop(&mut self) {
        let (remove_job, run_finished) = {
            let mut registry = match self.registry.lock() {
                Ok(registry) => registry,
                Err(poisoned) => poisoned.into_inner(),
            };
            let remove_job = if let Some(active_run) = registry.active_runs.get_mut(&self.job_id) {
                if active_run.run_count > 1 {
                    active_run.run_count -= 1;
                    false
                } else {
                    true
                }
            } else {
                false
            };
            if remove_job {
                registry.active_runs.remove(&self.job_id);
            }
            (remove_job, Arc::clone(&registry.run_finished))
        };
        if remove_job {
            run_finished.notify_waiters();
        }
    }
}

#[must_use = "keep this guard alive until the library has been deleted"]
pub struct LibraryDeletionGuard {
    pub(super) registry: Arc<Mutex<ScanRunRegistry>>,
    pub(super) library_id: String,
}

impl Drop for LibraryDeletionGuard {
    fn drop(&mut self) {
        let mut registry = match self.registry.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        let remove_library =
            if let Some(deletion_count) = registry.deleting_libraries.get_mut(&self.library_id) {
                if *deletion_count > 1 {
                    *deletion_count -= 1;
                    false
                } else {
                    true
                }
            } else {
                false
            };
        if remove_library {
            registry.deleting_libraries.remove(&self.library_id);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncrementalScanChange {
    pub root_id: String,
    pub relative_path: String,
    pub kind: ChangeKind,
}

/// What a local metadata refresh request queued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalMetadataRefreshAccepted {
    pub directories: usize,
    pub entries: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanJob {
    pub id: String,
    pub library_id: String,
    pub job_type: String,
    pub status: String,
    pub generation: String,
    pub cursor: Option<String>,
    pub processed_count: i64,
    pub total_count: i64,
    pub discovery_completed: bool,
    pub cancel_requested: bool,
    pub error: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub current_item: Option<String>,
    pub scan_phase: String,
}

impl ScanJobService {
    pub(crate) async fn list_enabled_library_ids(&self) -> Result<Vec<String>, StorageError> {
        self.database.list_enabled_library_ids().await
    }

    pub(crate) async fn find_scan_job(
        &self,
        job_id: &str,
    ) -> Result<Option<crate::storage::StoredScanJob>, StorageError> {
        self.database.find_scan_job(job_id).await
    }

    pub(crate) async fn find_admin_scan_job(
        &self,
        job_id: &str,
    ) -> Result<Option<crate::application::admin_scan_jobs::AdminScanJob>, StorageError> {
        crate::application::admin_scan_jobs::find_admin_scan_job(&self.database, job_id).await
    }

    pub(crate) async fn list_admin_scan_jobs(
        &self,
        status: Option<&str>,
        has_postprocessing_issues: Option<bool>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<crate::application::admin_scan_jobs::AdminScanJob>, StorageError> {
        crate::application::admin_scan_jobs::list_admin_scan_jobs(
            &self.database,
            status,
            has_postprocessing_issues,
            offset,
            limit,
        )
        .await
    }

    pub(crate) async fn list_admin_scan_job_events(
        &self,
        config_dir: Option<&std::path::Path>,
        job_id: &str,
        level: Option<&str>,
        event_code: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<
        (i64, Vec<crate::observability::logs::ScanJobLogEvent>),
        crate::application::admin_scan_jobs::AdminScanJobEventsError,
    > {
        crate::application::admin_scan_jobs::list_admin_scan_job_events(
            Some(&self.database),
            config_dir,
            job_id,
            level,
            event_code,
            offset,
            limit,
        )
        .await
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanBatchReport {
    pub status: String,
    pub processed: usize,
    pub created_items: usize,
    pub completed: bool,
}

#[derive(Debug)]
pub enum ScanJobError {
    LibraryNotFound,
    ItemNotFound,
    JobNotFound,
    NoChanges,
    AlreadyActive(String),
    InvalidBatchSize,
    ScanLockClosed,
    LibraryDeletionScanTimeout,
    Scanner(ScannerError),
    Storage(StorageError),
}
