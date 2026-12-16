use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use tokio::sync::{mpsc, oneshot};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    task::{AbortHandle, JoinSet},
    time::interval,
};

use crate::{
    application::{
        libraries::LibraryChangeNotifier,
        probe::MediaProbeService,
        reidentify::MetadataReidentifyService,
        scanner::{IncrementalScanChange, ScanJobError, ScanJobService},
    },
    domain::ids::LibraryId,
    storage::{Database, StoredLibraryRoot},
};

const EVENT_CHANNEL_CAPACITY: usize = 256;
const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
const DEFAULT_MAX_BATCH_WAIT: Duration = Duration::from_secs(2);
const REALTIME_WATCH_IDLE_DEBOUNCE: Duration = Duration::from_secs(1);
const REALTIME_WATCH_IDLE_MAX_WAIT: Duration = Duration::from_secs(5);
const REALTIME_WATCH_BURST_DEBOUNCE: Duration = Duration::from_secs(5);
const REALTIME_WATCH_BURST_MAX_WAIT: Duration = Duration::from_secs(15);
const REALTIME_WATCH_BURST_COOLDOWN: Duration = Duration::from_secs(15);
const MAX_WATCH_BATCH_PATHS: usize = 256;
const WATCHER_INIT_CONCURRENCY: usize = 2;
/// Fallback re-read of the enabled library roots.
///
/// Root changes arrive through [`LibraryChangeNotifier`] (library create/update/delete and root
/// edits), so this only catches a missing notification; it is no longer a 30 s refresh of the
/// root list.
const LIBRARY_ROOT_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

async fn initialize_watcher_on_dedicated_thread(
    root: PathBuf,
    permits: Arc<Semaphore>,
) -> Result<(LibraryWatcher, std::thread::ThreadId), WatchError> {
    let _permit = permits
        .acquire_owned()
        .await
        .map_err(|_| WatchError::Notify("watcher initialization permits are closed".to_owned()))?;
    let (sender, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("lux-watcher-init".to_owned())
        .spawn(move || {
            let thread_id = std::thread::current().id();
            let result = LibraryWatcher::new(root).map(|watcher| (watcher, thread_id));
            let _ = sender.send(result);
        })
        .map_err(|error| WatchError::Notify(format!("could not start watcher thread: {error}")))?;
    receiver.await.map_err(|_| {
        WatchError::Notify("watcher initialization thread stopped unexpectedly".to_owned())
    })?
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ChangeKind {
    Create,
    Modify,
    Rename,
    Remove,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WatchStats {
    pub dropped_events: u64,
}

pub struct LibraryWatcher {
    root: PathBuf,
    watcher: RecommendedWatcher,
    receiver: mpsc::Receiver<FileChange>,
    dropped_events: Arc<AtomicU64>,
}

impl LibraryWatcher {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, WatchError> {
        let root = normalize_root(root.as_ref())?;
        let (sender, receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let dropped_events = Arc::new(AtomicU64::new(0));
        let dropped_for_callback = Arc::clone(&dropped_events);
        let root_for_callback = root.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            for change in classify_event(&root_for_callback, event) {
                if sender.try_send(change).is_err() {
                    let dropped = dropped_for_callback.fetch_add(1, Ordering::Relaxed) + 1;
                    // A full queue means the scanner is behind: report periodically instead of
                    // silently dropping filesystem changes.
                    if dropped == 1 || dropped % 500 == 0 {
                        tracing::warn!(
                            dropped,
                            "filesystem watch queue is full; change events are being dropped"
                        );
                    }
                }
            }
        })
        .map_err(|error| WatchError::Notify(error.to_string()))?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|error| WatchError::Notify(error.to_string()))?;
        Ok(Self {
            root,
            watcher,
            receiver,
            dropped_events,
        })
    }

    pub async fn next_batch(&mut self) -> Option<Vec<FileChange>> {
        self.next_batch_with_window(
            DEFAULT_DEBOUNCE,
            DEFAULT_MAX_BATCH_WAIT,
            MAX_WATCH_BATCH_PATHS,
        )
        .await
        .map(|(changes, _hit_cap)| changes)
    }

    async fn next_batch_with_window(
        &mut self,
        debounce: Duration,
        max_wait: Duration,
        max_paths: usize,
    ) -> Option<(Vec<FileChange>, bool)> {
        collect_batch_from_receiver(&mut self.receiver, debounce, max_wait, max_paths).await
    }

    pub fn stats(&self) -> WatchStats {
        WatchStats {
            dropped_events: self.dropped_events.load(Ordering::Relaxed),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn channel_capacity() -> usize {
        EVENT_CHANNEL_CAPACITY
    }

    /// The notifier has no liveness API, so this only reports that the handle is still owned.
    /// `dropped_events` is the signal that actually reflects a struggling watcher.
    pub fn watcher_alive(&self) -> bool {
        let _ = &self.watcher;
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WatcherToken(u64);

#[derive(Debug)]
struct ActiveWatcher {
    token: WatcherToken,
    abort_handle: AbortHandle,
}

#[derive(Debug)]
struct WatcherTaskResult {
    root_id: String,
    token: WatcherToken,
}

#[derive(Clone)]
pub struct LibraryWatchService {
    database: Database,
    scan_jobs: ScanJobService,
    metadata: Option<MetadataReidentifyService>,
    probe: Option<MediaProbeService>,
    watcher_init_permits: Arc<Semaphore>,
    library_change_notifier: LibraryChangeNotifier,
    library_change_receiver: watch::Receiver<u64>,
    /// Stop handle of the loop started by [`LibraryWatchService::spawn_managed`].
    worker: Arc<std::sync::Mutex<Option<crate::application::background_loop::BackgroundLoop>>>,
}

impl LibraryWatchService {
    pub fn new(database: Database) -> Self {
        let scan_jobs = ScanJobService::new(database.clone());
        Self::with_scan_jobs(database, scan_jobs)
    }

    pub fn with_scan_jobs(database: Database, scan_jobs: ScanJobService) -> Self {
        Self::with_scan_jobs_and_metadata(database, scan_jobs, None)
    }

    pub fn with_scan_jobs_and_metadata(
        database: Database,
        scan_jobs: ScanJobService,
        metadata: Option<MetadataReidentifyService>,
    ) -> Self {
        let library_change_notifier = LibraryChangeNotifier::new();
        let library_change_receiver = library_change_notifier.subscribe();
        Self {
            scan_jobs,
            database,
            metadata,
            probe: None,
            watcher_init_permits: Arc::new(Semaphore::new(WATCHER_INIT_CONCURRENCY)),
            library_change_notifier,
            library_change_receiver,
            worker: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Attaches the `ffprobe` service used by realtime incremental scans.
    ///
    /// The watcher runs the same postprocessing stages as the administrator scan paths, so
    /// without this service every source that a realtime scan newly indexes stays `PENDING` and
    /// its probe target is silently skipped.
    pub fn with_probe(mut self, probe: Option<MediaProbeService>) -> Self {
        self.probe = probe;
        self
    }

    pub fn with_library_change_notifications(mut self, notifier: LibraryChangeNotifier) -> Self {
        self.library_change_receiver = notifier.subscribe();
        self.library_change_notifier = notifier;
        self
    }

    /// Starts the loop and hands back its task handle.
    ///
    /// The loop returns only when the watcher channel closes, so a caller that keeps the handle can
    /// abort it. Application shutdown uses [`Self::spawn_managed`], which keeps a stop handle
    /// instead.
    pub fn spawn(&self) -> tokio::task::JoinHandle<()> {
        let service = self.clone();
        tokio::spawn(async move {
            // The sender stays in the future, so the loop never sees a closed channel and only the
            // task handle can end it.
            let (_shutdown_sender, shutdown_receiver) = watch::channel(false);
            service.run(shutdown_receiver).await;
        })
    }

    /// Starts the loop once under a supervised stop handle.
    pub fn spawn_managed(&self) {
        if self
            .worker
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false)
        {
            return;
        }
        let service = self.clone();
        let worker = crate::application::background_loop::BackgroundLoop::spawn(
            "library_watch",
            move |shutdown| {
                let service = service.clone();
                async move { service.run(shutdown).await }
            },
        );
        if let Ok(mut slot) = self.worker.lock() {
            *slot = Some(worker);
        }
    }

    /// Stops the loop and waits for it to drop its root watchers.
    pub(crate) async fn shutdown(&self) {
        let worker = self.worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(worker) = worker {
            worker.shutdown().await;
        }
    }

    async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut active_roots = HashMap::<String, ActiveWatcher>::new();
        let mut watcher_tasks = JoinSet::new();
        let running_jobs = Arc::new(Mutex::new(HashSet::<String>::new()));
        let mut next_token = 0;
        self.refresh_roots(
            &mut active_roots,
            &mut watcher_tasks,
            &running_jobs,
            &mut next_token,
        )
        .await;
        let mut refresh_interval = interval(LIBRARY_ROOT_REFRESH_INTERVAL);
        refresh_interval.tick().await;
        let mut library_change_receiver = self.library_change_receiver.clone();
        loop {
            tokio::select! {
                _ = refresh_interval.tick() => {
                    self.refresh_roots(
                        &mut active_roots,
                        &mut watcher_tasks,
                        &running_jobs,
                        &mut next_token,
                    ).await;
                }
                changed = library_change_receiver.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.refresh_roots(
                        &mut active_roots,
                        &mut watcher_tasks,
                        &running_jobs,
                        &mut next_token,
                    ).await;
                }
                Some(result) = watcher_tasks.join_next() => {
                    if let Ok(result) = result {
                        remove_completed_watcher(&mut active_roots, result);
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }

    async fn refresh_roots(
        &self,
        active_roots: &mut HashMap<String, ActiveWatcher>,
        watcher_tasks: &mut JoinSet<WatcherTaskResult>,
        running_jobs: &Arc<Mutex<HashSet<String>>>,
        next_token: &mut u64,
    ) {
        match self.database.list_enabled_library_roots().await {
            Ok(roots) => {
                let enabled_root_ids = roots
                    .iter()
                    .map(|root| root.id.clone())
                    .collect::<HashSet<_>>();
                reconcile_active_roots(active_roots, &enabled_root_ids);
                for root in roots {
                    if active_roots.contains_key(&root.id) {
                        continue;
                    }
                    let service = self.clone();
                    let running_jobs = Arc::clone(running_jobs);
                    let root_id = root.id.clone();
                    let token = next_watcher_token(next_token);
                    let watcher_handle = watcher_tasks.spawn(async move {
                        let root_id = root.id.clone();
                        service.watch_root(root, running_jobs).await;
                        WatcherTaskResult { root_id, token }
                    });
                    active_roots.insert(
                        root_id,
                        ActiveWatcher {
                            token,
                            abort_handle: watcher_handle,
                        },
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "failed to refresh library watch roots");
            }
        }
    }

    async fn watch_root(&self, root: StoredLibraryRoot, running_jobs: Arc<Mutex<HashSet<String>>>) {
        let root_path = root.canonical_path.clone();
        let mut watcher = match initialize_watcher_on_dedicated_thread(
            root_path.into(),
            Arc::clone(&self.watcher_init_permits),
        )
        .await
        {
            Ok((watcher, _initialization_thread)) => watcher,
            Err(error) => {
                tracing::warn!(root_id = %root.id, %error, "library root realtime watch unavailable");
                return;
            }
        };
        let mut window = AdaptiveWatchWindow::default();
        loop {
            let (debounce, max_wait) = window.next_window(tokio::time::Instant::now());
            let Some((batch, hit_cap)) = watcher
                .next_batch_with_window(debounce, max_wait, MAX_WATCH_BATCH_PATHS)
                .await
            else {
                break;
            };
            window.record_batch(tokio::time::Instant::now(), batch.len(), hit_cap);
            let changes = filter_internal_metadata_changes(batch)
                .await
                .into_iter()
                .filter_map(|change| {
                    let relative_path = change
                        .path
                        .strip_prefix(&root.canonical_path)
                        .ok()?
                        .to_str()?
                        .to_owned();
                    (!relative_path.is_empty()).then_some(IncrementalScanChange {
                        root_id: root.id.clone(),
                        relative_path,
                        kind: change.kind,
                    })
                })
                .collect::<Vec<_>>();
            if changes.is_empty() {
                continue;
            }
            let Ok(library_id) = root.library_id.parse::<LibraryId>() else {
                tracing::warn!(root_id = %root.id, "realtime watch skipped invalid library ID");
                continue;
            };
            match self
                .scan_jobs
                .enqueue_incremental_changes(library_id, changes)
                .await
            {
                Ok(job) => {
                    let mut running = running_jobs.lock().await;
                    if !running.insert(job.id.clone()) {
                        continue;
                    }
                    drop(running);
                    let service = self.clone();
                    let running_jobs = Arc::clone(&running_jobs);
                    let job_id = job.id.clone();
                    tokio::spawn(async move {
                        if let Err(error) = service.run_incremental_scan(&job_id).await {
                            tracing::error!(job_id = %job_id, %error, "realtime incremental scan stopped");
                        }
                        running_jobs.lock().await.remove(&job_id);
                    });
                }
                Err(error) => {
                    if should_log_realtime_enqueue_error(&error) {
                        tracing::warn!(library_id = %library_id, %error, "realtime incremental scan was not queued");
                    }
                }
            }
        }
    }

    /// Runs one realtime incremental scan job with the same worker services the administrator
    /// scan paths pass to [`ScanJobService::run_to_completion_with_metadata_and_thumbnails`].
    ///
    /// Passing `None` for the probe service would make the incremental postprocessing stage mark
    /// every newly indexed source's probe target as skipped while leaving
    /// `media_sources.probe_status = 'PENDING'`; a later full scan classifies those files as
    /// unchanged and never probes them again.
    async fn run_incremental_scan(&self, job_id: &str) -> Result<(), ScanJobError> {
        self.scan_jobs
            .run_to_completion_with_metadata_and_thumbnails(
                job_id,
                100,
                self.probe.clone(),
                self.metadata.clone(),
                None,
            )
            .await
    }
}

async fn filter_internal_metadata_changes(changes: Vec<FileChange>) -> Vec<FileChange> {
    let mut filtered = Vec::with_capacity(changes.len());
    for change in changes {
        if crate::application::images::should_suppress_internal_image_write(&change.path).await {
            continue;
        }
        filtered.push(change);
    }
    filtered
}

fn should_log_realtime_enqueue_error(error: &ScanJobError) -> bool {
    !matches!(error, ScanJobError::AlreadyActive(_))
}

fn reconcile_active_roots(
    active_roots: &mut HashMap<String, ActiveWatcher>,
    enabled_root_ids: &HashSet<String>,
) {
    let stale_root_ids = active_roots
        .keys()
        .filter(|root_id| !enabled_root_ids.contains(*root_id))
        .cloned()
        .collect::<Vec<_>>();
    for root_id in stale_root_ids {
        if let Some(active_watcher) = active_roots.remove(&root_id) {
            active_watcher.abort_handle.abort();
        }
    }
}

fn next_watcher_token(next_token: &mut u64) -> WatcherToken {
    let token = WatcherToken(*next_token);
    *next_token = next_token.wrapping_add(1);
    token
}

fn remove_completed_watcher(
    active_roots: &mut HashMap<String, ActiveWatcher>,
    completed: WatcherTaskResult,
) {
    if active_roots
        .get(&completed.root_id)
        .is_some_and(|active| active.token == completed.token)
    {
        active_roots.remove(&completed.root_id);
    }
}

pub struct EventCoalescer {
    debounce: Duration,
    changes: BTreeMap<PathBuf, ChangeKind>,
}

impl EventCoalescer {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            changes: BTreeMap::new(),
        }
    }

    pub fn push(&mut self, change: FileChange) {
        self.changes
            .entry(change.path)
            .and_modify(|kind| *kind = merge_kind(*kind, change.kind))
            .or_insert(change.kind);
    }

    pub fn finish(self) -> Vec<FileChange> {
        self.changes
            .into_iter()
            .map(|(path, kind)| FileChange { path, kind })
            .collect()
    }

    fn len(&self) -> usize {
        self.changes.len()
    }

    fn debounce(&self) -> Duration {
        self.debounce
    }
}

#[derive(Default)]
struct AdaptiveWatchWindow {
    last_batch_at: Option<tokio::time::Instant>,
    burst_active: bool,
}

impl AdaptiveWatchWindow {
    fn next_window(&self, now: tokio::time::Instant) -> (Duration, Duration) {
        let recent_batch = self.last_batch_at.is_some_and(|previous| {
            now.saturating_duration_since(previous) < REALTIME_WATCH_BURST_COOLDOWN
        });
        if recent_batch || self.burst_active {
            (REALTIME_WATCH_BURST_DEBOUNCE, REALTIME_WATCH_BURST_MAX_WAIT)
        } else {
            (REALTIME_WATCH_IDLE_DEBOUNCE, REALTIME_WATCH_IDLE_MAX_WAIT)
        }
    }

    fn record_batch(&mut self, finished_at: tokio::time::Instant, batch_len: usize, hit_cap: bool) {
        let back_to_back = self.last_batch_at.is_some_and(|previous| {
            finished_at.saturating_duration_since(previous) < REALTIME_WATCH_BURST_COOLDOWN
        });
        self.burst_active = hit_cap || back_to_back || batch_len >= 16;
        self.last_batch_at = Some(finished_at);
    }
}

async fn collect_batch_from_receiver(
    receiver: &mut mpsc::Receiver<FileChange>,
    debounce: Duration,
    max_wait: Duration,
    max_paths: usize,
) -> Option<(Vec<FileChange>, bool)> {
    let first = receiver.recv().await?;
    let mut coalescer = EventCoalescer::new(debounce);
    coalescer.push(first);
    let max_paths = max_paths.max(1);
    if coalescer.len() >= max_paths {
        return Some((coalescer.finish(), true));
    }
    let started_at = tokio::time::Instant::now();
    let max_deadline = started_at + max_wait.max(debounce);
    let quiet_deadline =
        tokio::time::sleep_until((started_at + coalescer.debounce()).min(max_deadline));
    tokio::pin!(quiet_deadline);
    let mut hit_cap = false;
    loop {
        tokio::select! {
            event = receiver.recv() => match event {
                Some(event) => {
                    coalescer.push(event);
                    if coalescer.len() >= max_paths {
                        hit_cap = true;
                        break;
                    }
                    let now = tokio::time::Instant::now();
                    if now >= max_deadline {
                        hit_cap = true;
                        break;
                    }
                    quiet_deadline
                        .as_mut()
                        .reset((now + coalescer.debounce()).min(max_deadline));
                }
                None => break,
            },
            _ = &mut quiet_deadline => {
                hit_cap = tokio::time::Instant::now() >= max_deadline;
                break;
            }
        }
    }
    Some((coalescer.finish(), hit_cap))
}

fn merge_kind(previous: ChangeKind, next: ChangeKind) -> ChangeKind {
    match (previous, next) {
        (ChangeKind::Remove, ChangeKind::Create) => ChangeKind::Modify,
        (ChangeKind::Create, ChangeKind::Modify) => ChangeKind::Create,
        (_, ChangeKind::Remove) => ChangeKind::Remove,
        (_, ChangeKind::Rename) => ChangeKind::Rename,
        (ChangeKind::Rename, _) => ChangeKind::Rename,
        (ChangeKind::Create, _) => ChangeKind::Create,
        _ => ChangeKind::Modify,
    }
}

fn classify_event(root: &Path, event: Event) -> Vec<FileChange> {
    if let EventKind::Modify(ModifyKind::Name(RenameMode::Both)) = event.kind {
        // A paired rename carries `[from, to]`. Reporting both as renames made the scanner rescan
        // the vanished source and the new target of a single move; the move is one removal plus
        // one creation instead.
        let mut paths = event
            .paths
            .into_iter()
            .filter_map(|path| normalize_event_path(root, path));
        let Some(from) = paths.next() else {
            return Vec::new();
        };
        let mut changes = vec![FileChange {
            path: from,
            kind: ChangeKind::Remove,
        }];
        if let Some(to) = paths.next() {
            changes.push(FileChange {
                path: to,
                kind: ChangeKind::Create,
            });
        }
        return changes;
    }
    let kind = match event.kind {
        EventKind::Create(_) => ChangeKind::Create,
        EventKind::Remove(_) => ChangeKind::Remove,
        EventKind::Modify(ModifyKind::Name(_)) => ChangeKind::Rename,
        EventKind::Modify(_) => ChangeKind::Modify,
        _ => return Vec::new(),
    };
    event
        .paths
        .into_iter()
        .filter_map(|path| normalize_event_path(root, path).map(|path| FileChange { path, kind }))
        .collect()
}

fn normalize_root(root: &Path) -> Result<PathBuf, WatchError> {
    std::fs::canonicalize(root).map_err(|source| WatchError::Io {
        path: root.to_owned(),
        source,
    })
}

fn normalize_event_path(root: &Path, path: PathBuf) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    if path.starts_with(root) {
        Some(path)
    } else {
        None
    }
}

#[derive(Debug)]
pub enum WatchError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Notify(String),
}

impl fmt::Display for WatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "watch root '{}': {source}", path.display())
            }
            Self::Notify(error) => write!(formatter, "file watcher failed: {error}"),
        }
    }
}

impl std::error::Error for WatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Notify(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        future::pending,
    };

    use super::*;
    use tokio::sync::oneshot;

    /// The root list is refreshed by library-change events, so the periodic fallback must be slow.
    #[test]
    fn the_root_refresh_fallback_stays_at_least_five_minutes() {
        assert!(
            LIBRARY_ROOT_REFRESH_INTERVAL >= Duration::from_secs(300),
            "the root list fallback must be at least five minutes"
        );
    }

    /// An idle service must not re-read the root list on a short tick.
    #[tokio::test]
    async fn an_idle_watch_service_does_not_refresh_roots() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryWatchService::new(database.clone());
        service.spawn_managed();
        // Let the first pass read the (empty) root list.
        tokio::time::sleep(Duration::from_millis(200)).await;
        database.reset_query_count();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            database.query_count(),
            0,
            "an idle watcher must not poll the library roots"
        );
        tokio::time::timeout(Duration::from_secs(2), service.shutdown())
            .await
            .expect("shutdown must stop the watch loop");
        Ok(())
    }

    /// Shutdown must stop the loop without waiting for the refresh fallback.
    #[tokio::test]
    async fn shutdown_stops_the_watch_loop() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryWatchService::new(database);
        service.spawn_managed();
        tokio::time::timeout(Duration::from_secs(2), service.shutdown())
            .await
            .expect("shutdown must stop the watch loop");
        Ok(())
    }

    #[tokio::test]
    async fn watcher_initialization_runs_on_a_dedicated_thread() {
        let root = tempfile::tempdir().expect("temporary root");
        let current_thread = std::thread::current().id();
        let permits = Arc::new(Semaphore::new(1));

        let (watcher, initialization_thread) =
            initialize_watcher_on_dedicated_thread(root.path().to_owned(), permits)
                .await
                .expect("watcher should initialize");

        assert_ne!(initialization_thread, current_thread);
        assert!(watcher.watcher_alive());
    }

    #[tokio::test]
    async fn disabled_root_aborts_its_watch_task() {
        let mut watcher_tasks = JoinSet::new();
        let watcher_handle = watcher_tasks.spawn(async { pending::<WatcherTaskResult>().await });
        let mut active_roots = HashMap::from([(
            String::from("root-1"),
            ActiveWatcher {
                token: WatcherToken(1),
                abort_handle: watcher_handle,
            },
        )]);

        reconcile_active_roots(&mut active_roots, &HashSet::from([String::from("root-2")]));

        assert!(active_roots.is_empty());
        let result = watcher_tasks
            .join_next()
            .await
            .expect("aborted watcher should be joinable")
            .expect_err("aborted watcher must not return normally");
        assert!(result.is_cancelled());
    }

    #[tokio::test]
    async fn old_watcher_result_does_not_remove_replacement() {
        let mut watcher_tasks = JoinSet::new();
        let (complete_old_tx, complete_old_rx) = oneshot::channel();
        let old_result = WatcherTaskResult {
            root_id: String::from("root-1"),
            token: WatcherToken(1),
        };
        let old_handle = watcher_tasks.spawn(async move {
            let _ = complete_old_rx.await;
            old_result
        });
        let mut active_roots = HashMap::from([(
            String::from("root-1"),
            ActiveWatcher {
                token: WatcherToken(1),
                abort_handle: old_handle.clone(),
            },
        )]);
        complete_old_tx
            .send(())
            .expect("old watcher should still be waiting");
        while !old_handle.is_finished() {
            tokio::task::yield_now().await;
        }

        reconcile_active_roots(&mut active_roots, &HashSet::new());

        let replacement_handle =
            watcher_tasks.spawn(async { pending::<WatcherTaskResult>().await });
        active_roots.insert(
            String::from("root-1"),
            ActiveWatcher {
                token: WatcherToken(2),
                abort_handle: replacement_handle,
            },
        );

        let completed = watcher_tasks
            .join_next()
            .await
            .expect("old watcher result should be available")
            .expect("old watcher should finish normally");
        remove_completed_watcher(&mut active_roots, completed);

        assert_eq!(
            active_roots.get("root-1").map(|active| active.token),
            Some(WatcherToken(2))
        );
        watcher_tasks.abort_all();
    }

    #[test]
    fn paired_rename_events_become_a_removal_and_a_creation() {
        let root = tempfile::tempdir().expect("temporary root");
        let from = root.path().join("Movie (2024)/Movie.mkv");
        let to = root.path().join("Movie (2025)/Movie.mkv");
        let changes = super::classify_event(
            root.path(),
            super::Event::new(super::EventKind::Modify(super::ModifyKind::Name(
                super::RenameMode::Both,
            )))
            .add_path(from.clone())
            .add_path(to.clone()),
        );

        assert_eq!(
            changes,
            vec![
                FileChange {
                    path: from,
                    kind: ChangeKind::Remove,
                },
                FileChange {
                    path: to,
                    kind: ChangeKind::Create,
                },
            ],
            "one move must not queue two rescans of the same file"
        );
    }

    #[test]
    fn single_sided_rename_events_remain_renames() {
        let root = tempfile::tempdir().expect("temporary root");
        let path = root.path().join("Movie/Movie.mkv");
        let changes = super::classify_event(
            root.path(),
            super::Event::new(super::EventKind::Modify(super::ModifyKind::Name(
                super::RenameMode::To,
            )))
            .add_path(path.clone()),
        );

        assert_eq!(
            changes,
            vec![FileChange {
                path,
                kind: ChangeKind::Rename,
            }]
        );
    }

    #[test]
    fn events_outside_the_watched_root_are_ignored() {
        let root = tempfile::tempdir().expect("temporary root");
        let changes = super::classify_event(
            root.path(),
            super::Event::new(super::EventKind::Create(notify::event::CreateKind::File))
                .add_path(std::path::PathBuf::from("/elsewhere/Movie.mkv")),
        );

        assert!(changes.is_empty());
    }

    #[test]
    fn active_scan_conflict_is_not_a_realtime_watch_error() {
        assert!(!should_log_realtime_enqueue_error(
            &crate::application::scanner::ScanJobError::AlreadyActive("job-1".to_owned())
        ));
    }

    #[tokio::test]
    async fn internal_metadata_write_events_are_filtered_but_external_changes_remain() {
        let root = tempfile::tempdir().expect("temporary root");
        let internal = root.path().join("poster.jpg");
        let internal_nfo = root.path().join("movie.nfo");
        let external = root.path().join("fanart.jpg");
        crate::application::images::register_internal_image_write(&internal);
        crate::application::images::register_internal_image_write(&internal_nfo);

        let filtered = filter_internal_metadata_changes(vec![
            FileChange {
                path: internal,
                kind: ChangeKind::Modify,
            },
            FileChange {
                path: internal_nfo,
                kind: ChangeKind::Rename,
            },
            FileChange {
                path: external.clone(),
                kind: ChangeKind::Create,
            },
        ])
        .await;

        assert_eq!(
            filtered,
            vec![FileChange {
                path: external,
                kind: ChangeKind::Create,
            }]
        );
    }

    /// A realtime incremental scan must probe the local source it just indexed.
    ///
    /// Without the probe service the incremental postprocessing stage skips the source's probe
    /// target and leaves `probe_status = 'PENDING'`; a later full scan sees the unchanged file and
    /// materializes no probe target, so the source stays `PENDING` forever.
    #[cfg(unix)]
    #[tokio::test]
    async fn realtime_incremental_scan_probes_the_source_it_indexes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};

        use crate::{
            application::{
                libraries::LibraryService,
                probe::{FfprobeRunner, MediaProbeService},
                scanner::IncrementalScanChange,
            },
            config::Config,
            library::LibraryKind,
        };

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, true)
            .await?;
        let root = temp_dir.path().join("Movies");
        tokio::fs::create_dir_all(root.join("Existing Movie (2023)")).await?;
        tokio::fs::write(
            root.join("Existing Movie (2023)/Existing.Movie.2023.mkv"),
            b"fixture",
        )
        .await?;
        let root_record = libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?
            .root;

        let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
        fs::write(
            &fake_ffprobe,
            r#"#!/bin/sh
printf '%s' '{"format":{"format_name":"matroska","duration":"30","bit_rate":"128000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264"}]}'
"#,
        )?;
        let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_ffprobe, permissions)?;
        let probe = MediaProbeService::new(
            database.clone(),
            FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
        );

        let scan_jobs = ScanJobService::new(database.clone());
        let initial_scan = scan_jobs.create_movie_scan_job(library.id).await?;
        scan_jobs
            .run_to_completion(&initial_scan.id, 100, Some(probe.clone()))
            .await?;

        let watch = LibraryWatchService::with_scan_jobs_and_metadata(
            database.clone(),
            scan_jobs.clone(),
            None,
        )
        .with_probe(Some(probe));

        let added_path = "Added Movie (2024)/Added.Movie.2024.mkv";
        tokio::fs::create_dir_all(root.join("Added Movie (2024)")).await?;
        tokio::fs::write(root.join(added_path), b"fixture").await?;
        let job = scan_jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: added_path.to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        watch.run_incremental_scan(&job.id).await?;

        let status: String = sqlx::query_scalar(
            "SELECT ms.probe_status
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.relative_path = ?",
        )
        .bind(added_path)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(status, "READY");
        Ok(())
    }

    #[test]
    fn adaptive_watch_window_escalates_on_burst_and_recovers_after_cooldown() {
        let start = tokio::time::Instant::now();
        let mut window = AdaptiveWatchWindow::default();
        assert_eq!(
            window.next_window(start),
            (REALTIME_WATCH_IDLE_DEBOUNCE, REALTIME_WATCH_IDLE_MAX_WAIT)
        );

        window.record_batch(start + Duration::from_secs(1), 2, false);
        assert_eq!(
            window.next_window(start + Duration::from_secs(3)),
            (REALTIME_WATCH_BURST_DEBOUNCE, REALTIME_WATCH_BURST_MAX_WAIT),
            "back-to-back writes within cooldown must coalesce into larger burst windows"
        );

        let after_cooldown = start + Duration::from_secs(1) + REALTIME_WATCH_BURST_COOLDOWN;
        assert_eq!(
            window.next_window(after_cooldown),
            (REALTIME_WATCH_IDLE_DEBOUNCE, REALTIME_WATCH_IDLE_MAX_WAIT),
            "idle libraries must recover the responsive 1s debounce after the cooldown expires"
        );
    }

    #[tokio::test]
    async fn collect_batch_flushes_when_max_wait_or_max_paths_is_reached() {
        let (sender, mut receiver) = mpsc::channel(32);
        let producer = tokio::spawn(async move {
            for index in 0..8 {
                let _ = sender
                    .send(FileChange {
                        path: PathBuf::from(format!("/media/show/ep-{index}.jpg")),
                        kind: ChangeKind::Create,
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let (batch, hit_cap) = collect_batch_from_receiver(
            &mut receiver,
            Duration::from_millis(60),
            Duration::from_millis(90),
            3,
        )
        .await
        .expect("batch");
        assert_eq!(batch.len(), 3);
        assert!(hit_cap, "hitting max_paths must flush immediately");

        let (timed_batch, timed_cap) = collect_batch_from_receiver(
            &mut receiver,
            Duration::from_millis(60),
            Duration::from_millis(75),
            32,
        )
        .await
        .expect("second batch");
        assert!(!timed_batch.is_empty());
        assert!(timed_cap || timed_batch.len() <= 5);
        let _ = producer.await;
    }
}
