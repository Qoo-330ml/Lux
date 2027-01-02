use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use hexgate_core::{
    HexError, Result, StorageDriver, UploadTaskConfig, normalize_dir_rule_list, normalize_ext_list,
};
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::manifest::is_manifest_file;
use crate::queue::{UploadFilterRules, UploadQueue, UploadRunOptions};

/// Default quiet debounce period before triggering watched uploads (aligned with Go 10s coalesce).
pub const DEFAULT_WATCH_DEBOUNCE: Duration = Duration::from_secs(10);
/// Default secondary size/mtime verification interval after debounce settles.
pub const DEFAULT_STABILITY_PROBE: Duration = Duration::from_millis(500);
const DEFAULT_POLL_TICK: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
struct PendingFileState {
    last_event_at: Instant,
    checking: bool,
    dirty_during_check: bool,
    zero_size_stable_probes: u8,
}

async fn collect_regular_files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&cur).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() && !is_manifest_file(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn enqueue_pending_file(
    pending: &Arc<Mutex<HashMap<PathBuf, PendingFileState>>>,
    path: PathBuf,
    now: Instant,
) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    match guard.get_mut(&path) {
        Some(st) => {
            st.last_event_at = now;
            st.zero_size_stable_probes = 0;
            if st.checking {
                st.dirty_during_check = true;
            }
        }
        None => {
            guard.insert(
                path,
                PendingFileState {
                    last_event_at: now,
                    checking: false,
                    dirty_during_check: false,
                    zero_size_stable_probes: 0,
                },
            );
        }
    }
}

fn is_path_matching_any_root(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.iter().any(|r| r == path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        return roots
            .iter()
            .any(|r| r == &canon || std::fs::canonicalize(r).is_ok_and(|cr| cr == canon));
    }
    false
}

fn is_dir_expansion_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

fn merge_deferred_batch(
    deferred: &mut BTreeMap<usize, WatchTriggerBatch>,
    mut batch: WatchTriggerBatch,
) {
    if let Some(existing) = deferred.get_mut(&batch.task_index) {
        let mut merged: BTreeSet<PathBuf> = existing.paths.iter().cloned().collect();
        merged.extend(batch.paths.drain(..));
        existing.paths = merged.into_iter().collect();
        existing.task_name = batch.task_name;
        existing.generate_strm = batch.generate_strm;
        existing.strm_task_index = batch.strm_task_index;
    } else {
        deferred.insert(batch.task_index, batch);
    }
}

/// Filesystem watcher with race-free, non-blocking per-path debounce and `(size, mtime)` stability
/// verification. If a file continues receiving writes while stability is checked, it is re-armed
/// instead of being dropped.
pub struct DirectoryWatcher {
    _watcher: RecommendedWatcher,
    stop_tx: watch::Sender<bool>,
}

impl DirectoryWatcher {
    pub fn watch(
        dir: impl AsRef<Path>,
        stability_delay: Duration,
    ) -> Result<(Self, mpsc::Receiver<PathBuf>)> {
        let (raw_tx, mut raw_rx) = mpsc::channel::<(PathBuf, bool)>(1024);
        let (ready_tx, ready_rx) = mpsc::channel::<PathBuf>(1024);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let overflow_dirty = Arc::new(AtomicBool::new(false));
        let overflow_dirty_cb = overflow_dirty.clone();

        let watch_root = dir.as_ref().to_path_buf();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res
                && matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
            {
                let expand_dirs = is_dir_expansion_event(&event.kind);
                for p in event.paths {
                    if !is_manifest_file(&p)
                        && let Err(mpsc::error::TrySendError::Full(_)) =
                            raw_tx.try_send((p, expand_dirs))
                    {
                        overflow_dirty_cb.store(true, Ordering::Release);
                    }
                }
            }
        })
        .map_err(|e| HexError::Other(format!("create fs watcher failed: {e}")))?;

        watcher
            .watch(&watch_root, RecursiveMode::Recursive)
            .map_err(|e| HexError::Other(format!("watch dir failed: {e}")))?;

        let pending: Arc<Mutex<HashMap<PathBuf, PendingFileState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let poll_interval =
            (stability_delay / 4).clamp(Duration::from_millis(25), DEFAULT_POLL_TICK);
        let probe_delay =
            (stability_delay / 2).clamp(Duration::from_millis(20), DEFAULT_STABILITY_PROBE);

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(poll_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    maybe_item = raw_rx.recv() => {
                        let Some((path, expand_dirs)) = maybe_item else {
                            break;
                        };
                        if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
                            && meta.is_dir()
                        {
                            if expand_dirs
                                && !is_path_matching_any_root(&path, std::slice::from_ref(&watch_root))
                            {
                                let pending_ref = pending.clone();
                                tokio::spawn(async move {
                                    let files = collect_regular_files_in_dir(&path).await;
                                    let now = Instant::now();
                                    for f in files {
                                        enqueue_pending_file(&pending_ref, f, now);
                                    }
                                });
                            }
                            continue;
                        }
                        enqueue_pending_file(&pending, path, Instant::now());
                    }
                    _ = ticker.tick() => {
                        if overflow_dirty.swap(false, Ordering::AcqRel) {
                            warn!(
                                root = %watch_root.display(),
                                "directory watcher raw event channel overflowed; scheduling full rescan"
                            );
                            let root_clone = watch_root.clone();
                            let pending_ref = pending.clone();
                            tokio::spawn(async move {
                                let files = collect_regular_files_in_dir(&root_clone).await;
                                let now = Instant::now();
                                for f in files {
                                    enqueue_pending_file(&pending_ref, f, now);
                                }
                            });
                        }
                        let now = Instant::now();
                        let ready_to_probe: Vec<PathBuf> = {
                            let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                            let mut list = Vec::new();
                            for (p, st) in guard.iter_mut() {
                                if !st.checking && now.saturating_duration_since(st.last_event_at) >= stability_delay {
                                    st.checking = true;
                                    st.dirty_during_check = false;
                                    list.push(p.clone());
                                }
                            }
                            list
                        };

                        for path in ready_to_probe {
                            let pending_ref = pending.clone();
                            let ready_tx_ref = ready_tx.clone();
                            tokio::spawn(async move {
                                let outcome = verify_file_stable(&path, probe_delay).await;
                                let should_emit = {
                                    let mut guard = pending_ref.lock().unwrap_or_else(|e| e.into_inner());
                                    match outcome {
                                        StabilityOutcome::Stable => {
                                            if let Some(st) = guard.get_mut(&path) {
                                                if st.dirty_during_check {
                                                    // A new write arrived during the probe: re-arm instead of emitting stale state.
                                                    st.checking = false;
                                                    st.dirty_during_check = false;
                                                    st.last_event_at = Instant::now();
                                                    false
                                                } else {
                                                    guard.remove(&path);
                                                    true
                                                }
                                            } else {
                                                false
                                            }
                                        }
                                        StabilityOutcome::StableZeroByte => {
                                            if let Some(st) = guard.get_mut(&path) {
                                                if st.dirty_during_check {
                                                    st.checking = false;
                                                    st.dirty_during_check = false;
                                                    st.zero_size_stable_probes = 0;
                                                    st.last_event_at = Instant::now();
                                                    false
                                                } else {
                                                    st.zero_size_stable_probes =
                                                        st.zero_size_stable_probes.saturating_add(1);
                                                    if st.zero_size_stable_probes >= 2 {
                                                        guard.remove(&path);
                                                        true
                                                    } else {
                                                        st.checking = false;
                                                        st.last_event_at = Instant::now();
                                                        false
                                                    }
                                                }
                                            } else {
                                                false
                                            }
                                        }
                                        StabilityOutcome::StillChanging => {
                                            // Re-arm rather than dropping the file!
                                            if let Some(st) = guard.get_mut(&path) {
                                                st.checking = false;
                                                st.dirty_during_check = false;
                                                st.zero_size_stable_probes = 0;
                                                st.last_event_at = Instant::now();
                                            }
                                            false
                                        }
                                        StabilityOutcome::GoneOrNotFile => {
                                            guard.remove(&path);
                                            false
                                        }
                                    }
                                };
                                if should_emit {
                                    let _ = ready_tx_ref.send(path).await;
                                }
                            });
                        }
                    }
                }
            }
        });

        Ok((
            Self {
                _watcher: watcher,
                stop_tx,
            },
            ready_rx,
        ))
    }

    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StabilityOutcome {
    Stable,
    StableZeroByte,
    StillChanging,
    GoneOrNotFile,
}

async fn verify_file_stable(path: &Path, probe_delay: Duration) -> StabilityOutcome {
    let meta1 = match tokio::fs::symlink_metadata(path).await {
        Ok(m) if m.file_type().is_file() => m,
        _ => return StabilityOutcome::GoneOrNotFile,
    };
    let size1 = meta1.len();
    let mtime1: Option<SystemTime> = meta1.modified().ok();
    if !probe_delay.is_zero() {
        tokio::time::sleep(probe_delay).await;
    }
    let meta2 = match tokio::fs::symlink_metadata(path).await {
        Ok(m) if m.file_type().is_file() => m,
        _ => return StabilityOutcome::GoneOrNotFile,
    };
    let size2 = meta2.len();
    let mtime2: Option<SystemTime> = meta2.modified().ok();
    if size1 == size2 && mtime1 == mtime2 {
        if size2 > 0 {
            debug!(path = %path.display(), size = size2, "watched file stabilized (size & mtime matched)");
            StabilityOutcome::Stable
        } else {
            debug!(path = %path.display(), "watched zero-byte file unchanged across probe");
            StabilityOutcome::StableZeroByte
        }
    } else {
        debug!(
            path = %path.display(),
            size1,
            size2,
            "watched file still changing (size/mtime changed), re-arming"
        );
        StabilityOutcome::StillChanging
    }
}

/// Configuration for [`UploadWatcherController`].
#[derive(Debug, Clone)]
pub struct UploadWatcherConfig {
    /// Quiet debounce window before checking file stability and emitting a batch (default: 10s).
    pub debounce: Duration,
    /// Secondary `(size, mtime)` verification window (default: 500ms).
    pub stability_probe: Duration,
    /// Global upload ignore filter rules.
    pub filters: UploadFilterRules,
}

impl Default for UploadWatcherConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_WATCH_DEBOUNCE,
            stability_probe: DEFAULT_STABILITY_PROBE,
            filters: UploadFilterRules::default(),
        }
    }
}

/// Stabilized, debounced upload batch emitted by [`UploadWatcherController`] for a specific task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTriggerBatch {
    pub task_index: usize,
    pub task_name: String,
    pub generate_strm: bool,
    /// Target STRM task index (`>= 0` explicit task, `-1` auto-match by remote path).
    pub strm_task_index: i64,
    pub paths: Vec<PathBuf>,
}

impl WatchTriggerBatch {
    /// Return explicit STRM task index if `strm_task_index >= 0`, or `None` for `-1` (auto-match).
    pub fn explicit_strm_task_index(&self) -> Option<usize> {
        usize::try_from(self.strm_task_index).ok()
    }
}

#[derive(Debug, Clone)]
struct WatchedTaskSpec {
    index: usize,
    name: String,
    generate_strm: bool,
    strm_task_index: i64,
    config: UploadTaskConfig,
    root_dir: PathBuf,
    canon_root: PathBuf,
    include_exts: HashSet<String>,
    exclude_exts: HashSet<String>,
    exclude_dir_names: HashSet<String>,
    exclude_dir_prefixes: Vec<String>,
}

impl WatchedTaskSpec {
    fn from_config(index: usize, task: &UploadTaskConfig) -> Option<Self> {
        if !task.enabled || !task.watch || task.local_dir.trim().is_empty() {
            return None;
        }
        let root_dir = PathBuf::from(task.local_dir.trim());
        if !root_dir.is_dir() {
            return None;
        }
        let canon_root = std::fs::canonicalize(&root_dir).unwrap_or_else(|_| root_dir.clone());
        let include_exts: HashSet<String> =
            normalize_ext_list(&task.include_exts).into_iter().collect();
        let exclude_exts: HashSet<String> =
            normalize_ext_list(&task.exclude_exts).into_iter().collect();
        let mut exclude_dir_names = HashSet::new();
        let mut exclude_dir_prefixes = Vec::new();
        for rule in normalize_dir_rule_list(&task.exclude_dirs) {
            let lower = rule.to_ascii_lowercase();
            if lower.contains('/') {
                exclude_dir_prefixes.push(lower);
            } else {
                exclude_dir_names.insert(lower);
            }
        }
        Some(Self {
            index,
            name: task.name.clone(),
            generate_strm: task.generate_strm,
            strm_task_index: task.strm_task_index,
            config: task.clone(),
            root_dir,
            canon_root,
            include_exts,
            exclude_exts,
            exclude_dir_names,
            exclude_dir_prefixes,
        })
    }

    fn matches_path(&self, path: &Path, global_filters: &UploadFilterRules) -> bool {
        if is_manifest_file(path) || global_filters.should_ignore_file(path) {
            return false;
        }
        let canon_or_raw = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let rel = match canon_or_raw
            .strip_prefix(&self.canon_root)
            .or_else(|_| path.strip_prefix(&self.root_dir))
        {
            Ok(r) => r,
            Err(_) => return false,
        };
        if let Some(parent) = rel.parent() {
            let parent_slash = parent.to_string_lossy().replace('\\', "/");
            let trimmed = parent_slash.trim_matches('/').to_ascii_lowercase();
            if !trimmed.is_empty() {
                for seg in trimmed.split('/') {
                    if self.exclude_dir_names.contains(seg) {
                        return false;
                    }
                }
                for prefix in &self.exclude_dir_prefixes {
                    if trimmed == *prefix || trimmed.starts_with(&format!("{prefix}/")) {
                        return false;
                    }
                }
            }
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if self.exclude_exts.contains(&ext) {
            return false;
        }
        if !self.include_exts.is_empty() && !self.include_exts.contains(&ext) {
            return false;
        }
        true
    }
}

/// Multi-task upload directory watcher controller supporting:
/// - 10s quiet debounce (configurable)
/// - Race-free `(size, mtime)` stability verification (re-arms instead of dropping active writes)
/// - Runtime hot-reload of task lists (`reload_tasks`) without recreating the controller
/// - Graceful cooperative shutdown (`stop().await`)
pub struct UploadWatcherController {
    watcher: Arc<Mutex<RecommendedWatcher>>,
    watched_dirs: Arc<Mutex<BTreeSet<PathBuf>>>,
    tasks: Arc<Mutex<Vec<WatchedTaskSpec>>>,
    stop_tx: watch::Sender<bool>,
    running: Arc<Mutex<bool>>,
    bg_task: Mutex<Option<JoinHandle<()>>>,
}

impl UploadWatcherController {
    /// Start watching all enabled tasks with `watch == true`, emitting stabilized batches on `rx`.
    pub fn start(
        tasks: Vec<UploadTaskConfig>,
        config: UploadWatcherConfig,
    ) -> Result<(Self, mpsc::Receiver<WatchTriggerBatch>)> {
        let (raw_tx, mut raw_rx) = mpsc::channel::<(PathBuf, bool)>(2048);
        let (batch_tx, batch_rx) = mpsc::channel::<WatchTriggerBatch>(256);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let overflow_dirty = Arc::new(AtomicBool::new(false));
        let overflow_dirty_cb = overflow_dirty.clone();

        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res
                && matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
            {
                let expand_dirs = is_dir_expansion_event(&event.kind);
                for p in event.paths {
                    if !is_manifest_file(&p)
                        && let Err(mpsc::error::TrySendError::Full(_)) =
                            raw_tx.try_send((p, expand_dirs))
                    {
                        overflow_dirty_cb.store(true, Ordering::Release);
                    }
                }
            }
        })
        .map_err(|e| HexError::Other(format!("create upload watcher failed: {e}")))?;

        let watcher = Arc::new(Mutex::new(watcher));
        let watched_dirs = Arc::new(Mutex::new(BTreeSet::new()));
        let task_specs = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(Mutex::new(true));

        let controller = Self {
            watcher: watcher.clone(),
            watched_dirs: watched_dirs.clone(),
            tasks: task_specs.clone(),
            stop_tx,
            running: running.clone(),
            bg_task: Mutex::new(None),
        };
        controller.reload_tasks(tasks)?;

        let debounce = config.debounce;
        let probe_delay = config.stability_probe;
        let filters = Arc::new(config.filters);
        let poll_interval = (debounce / 4).clamp(Duration::from_millis(25), DEFAULT_POLL_TICK);

        let pending: Arc<Mutex<HashMap<PathBuf, PendingFileState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (stable_tx, mut stable_rx) = mpsc::channel::<PathBuf>(2048);

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(poll_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    maybe_item = raw_rx.recv() => {
                        let Some((path, expand_dirs)) = maybe_item else {
                            break;
                        };
                        if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
                            && meta.is_dir()
                        {
                            if expand_dirs {
                                let roots: Vec<PathBuf> = watched_dirs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .iter()
                                    .cloned()
                                    .collect();
                                if !is_path_matching_any_root(&path, &roots) {
                                    let pending_ref = pending.clone();
                                    tokio::spawn(async move {
                                        let files = collect_regular_files_in_dir(&path).await;
                                        let now = Instant::now();
                                        for f in files {
                                            enqueue_pending_file(&pending_ref, f, now);
                                        }
                                    });
                                }
                            }
                            continue;
                        }
                        enqueue_pending_file(&pending, path, Instant::now());
                    }
                    Some(first_stable) = stable_rx.recv() => {
                        let mut stabilized = vec![first_stable];
                        while let Ok(more) = stable_rx.try_recv() {
                            stabilized.push(more);
                        }
                        let specs = task_specs.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        let mut grouped: BTreeMap<usize, (String, bool, i64, BTreeSet<PathBuf>)> =
                            BTreeMap::new();
                        for p in stabilized {
                            for spec in &specs {
                                if spec.matches_path(&p, &filters) {
                                    grouped
                                        .entry(spec.index)
                                        .or_insert_with(|| {
                                            (
                                                spec.name.clone(),
                                                spec.generate_strm,
                                                spec.strm_task_index,
                                                BTreeSet::new(),
                                            )
                                        })
                                        .3
                                        .insert(p.clone());
                                }
                            }
                        }
                        for (task_index, (task_name, generate_strm, strm_task_index, set)) in
                            grouped
                        {
                            let paths: Vec<PathBuf> = set.into_iter().collect();
                            if !paths.is_empty() {
                                let _ = batch_tx
                                    .send(WatchTriggerBatch {
                                        task_index,
                                        task_name,
                                        generate_strm,
                                        strm_task_index,
                                        paths,
                                    })
                                    .await;
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        if overflow_dirty.swap(false, Ordering::AcqRel) {
                            let roots: Vec<PathBuf> = watched_dirs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .iter()
                                .cloned()
                                .collect();
                            if !roots.is_empty() {
                                warn!(
                                    roots = roots.len(),
                                    "upload watcher raw event channel overflowed; scheduling full rescan of watched directories"
                                );
                                let pending_ref = pending.clone();
                                tokio::spawn(async move {
                                    for root in roots {
                                        let files = collect_regular_files_in_dir(&root).await;
                                        let now = Instant::now();
                                        for f in files {
                                            enqueue_pending_file(&pending_ref, f, now);
                                        }
                                    }
                                });
                            }
                        }
                        let now = Instant::now();
                        let ready_to_probe: Vec<PathBuf> = {
                            let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                            let mut list = Vec::new();
                            for (p, st) in guard.iter_mut() {
                                if !st.checking && now.saturating_duration_since(st.last_event_at) >= debounce {
                                    st.checking = true;
                                    st.dirty_during_check = false;
                                    list.push(p.clone());
                                }
                            }
                            list
                        };

                        for path in ready_to_probe {
                            let pending_ref = pending.clone();
                            let stable_tx_ref = stable_tx.clone();
                            tokio::spawn(async move {
                                let outcome = verify_file_stable(&path, probe_delay).await;
                                let should_emit = {
                                    let mut guard = pending_ref.lock().unwrap_or_else(|e| e.into_inner());
                                    match outcome {
                                        StabilityOutcome::Stable => {
                                            if let Some(st) = guard.get_mut(&path) {
                                                if st.dirty_during_check {
                                                    st.checking = false;
                                                    st.dirty_during_check = false;
                                                    st.last_event_at = Instant::now();
                                                    false
                                                } else {
                                                    guard.remove(&path);
                                                    true
                                                }
                                            } else {
                                                false
                                            }
                                        }
                                        StabilityOutcome::StableZeroByte => {
                                            if let Some(st) = guard.get_mut(&path) {
                                                if st.dirty_during_check {
                                                    st.checking = false;
                                                    st.dirty_during_check = false;
                                                    st.zero_size_stable_probes = 0;
                                                    st.last_event_at = Instant::now();
                                                    false
                                                } else {
                                                    st.zero_size_stable_probes =
                                                        st.zero_size_stable_probes.saturating_add(1);
                                                    if st.zero_size_stable_probes >= 2 {
                                                        guard.remove(&path);
                                                        true
                                                    } else {
                                                        st.checking = false;
                                                        st.last_event_at = Instant::now();
                                                        false
                                                    }
                                                }
                                            } else {
                                                false
                                            }
                                        }
                                        StabilityOutcome::StillChanging => {
                                            if let Some(st) = guard.get_mut(&path) {
                                                st.checking = false;
                                                st.dirty_during_check = false;
                                                st.zero_size_stable_probes = 0;
                                                st.last_event_at = Instant::now();
                                            }
                                            false
                                        }
                                        StabilityOutcome::GoneOrNotFile => {
                                            guard.remove(&path);
                                            false
                                        }
                                    }
                                };
                                if should_emit {
                                    let _ = stable_tx_ref.send(path).await;
                                }
                            });
                        }
                    }
                }
            }

            *running.lock().unwrap_or_else(|e| e.into_inner()) = false;
            debug!("UploadWatcherController event loop stopped cleanly");
        });

        *controller.bg_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok((controller, batch_rx))
    }

    /// Convenience helper that starts [`UploadWatcherController`] and dispatches every stabilized
    /// batch to an async handler closure until [`Self::stop`] is called.
    pub fn start_with_handler<F, Fut>(
        tasks: Vec<UploadTaskConfig>,
        config: UploadWatcherConfig,
        handler: F,
    ) -> Result<Self>
    where
        F: Fn(WatchTriggerBatch) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (controller, mut rx) = Self::start(tasks, config)?;
        let handler = Arc::new(handler);
        let mut stop_rx = controller.stop_tx.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    maybe_batch = rx.recv() => {
                        let Some(batch) = maybe_batch else {
                            break;
                        };
                        (handler)(batch).await;
                    }
                }
            }
        });
        Ok(controller)
    }

    /// Start watching `tasks` and automatically enqueue stabilized file batches into `queue` with
    /// each task's real `task_index` and `strm_task_index: i64` (supporting `-1` auto-match),
    /// ensuring `RapidUploadProber`, per-task progress tracking, and `PostUploadHook`s all fire.
    pub fn start_with_queue<R>(
        tasks: Vec<UploadTaskConfig>,
        config: UploadWatcherConfig,
        queue: UploadQueue,
        resolve_driver: R,
    ) -> Result<Self>
    where
        R: Fn(&UploadTaskConfig) -> Option<Arc<dyn StorageDriver>> + Send + Sync + 'static,
    {
        let (controller, mut rx) = Self::start(tasks, config)?;
        let specs_ref = controller.tasks.clone();
        let resolve_driver = Arc::new(resolve_driver);
        let mut stop_rx = controller.stop_tx.subscribe();
        tokio::spawn(async move {
            let mut deferred: BTreeMap<usize, WatchTriggerBatch> = BTreeMap::new();
            let mut in_flight: HashSet<usize> = HashSet::new();
            let (done_tx, mut done_rx) = mpsc::unbounded_channel::<usize>();
            let (requeue_tx, mut requeue_rx) = mpsc::unbounded_channel::<WatchTriggerBatch>();
            let mut retry_tick = tokio::time::interval(Duration::from_millis(150));
            retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let dispatch_batch = |batch: WatchTriggerBatch,
                                  deferred: &mut BTreeMap<usize, WatchTriggerBatch>,
                                  in_flight: &mut HashSet<usize>| {
                if in_flight.contains(&batch.task_index) || queue.is_task_running(batch.task_index)
                {
                    info!(
                        task_index = batch.task_index,
                        task = %batch.task_name,
                        paths = batch.paths.len(),
                        "upload task is busy; requeuing watched batch until running task completes"
                    );
                    merge_deferred_batch(deferred, batch);
                    return;
                }
                let task_opt = {
                    let specs = specs_ref.lock().unwrap_or_else(|e| e.into_inner());
                    specs
                        .iter()
                        .find(|s| s.index == batch.task_index)
                        .or_else(|| specs.iter().find(|s| s.name == batch.task_name))
                        .map(|s| s.config.clone())
                };
                let Some(task) = task_opt else {
                    return;
                };
                let Some(driver) = (resolve_driver)(&task) else {
                    warn!(
                        task_index = batch.task_index,
                        task = %task.name,
                        "upload watcher triggered but driver resolver returned None"
                    );
                    return;
                };
                let task_index = batch.task_index;
                in_flight.insert(task_index);
                let queue_c = queue.clone();
                let done_tx_c = done_tx.clone();
                let requeue_tx_c = requeue_tx.clone();
                tokio::spawn(async move {
                    let opts = UploadRunOptions::default().with_task_index(task_index);
                    match queue_c
                        .run_task_for_paths_with_options(driver, &task, &batch.paths, 0, opts)
                        .await
                    {
                        Ok(_) => {
                            let _ = done_tx_c.send(task_index);
                        }
                        Err(e) if crate::queue::is_task_busy_error(&e) => {
                            info!(
                                task_index,
                                task = %task.name,
                                paths = batch.paths.len(),
                                "upload task became busy concurrently; requeuing watched batch"
                            );
                            let _ = requeue_tx_c.send(batch);
                        }
                        Err(e) => {
                            warn!(
                                task_index,
                                task = %task.name,
                                error = %e,
                                "watched upload batch execution failed"
                            );
                            let _ = done_tx_c.send(task_index);
                        }
                    }
                });
            };

            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    Some(requeued) = requeue_rx.recv() => {
                        in_flight.remove(&requeued.task_index);
                        merge_deferred_batch(&mut deferred, requeued);
                    }
                    Some(finished_idx) = done_rx.recv() => {
                        in_flight.remove(&finished_idx);
                        if let Some(next_batch) = deferred.remove(&finished_idx) {
                            dispatch_batch(next_batch, &mut deferred, &mut in_flight);
                        }
                    }
                    maybe_batch = rx.recv() => {
                        let Some(batch) = maybe_batch else {
                            break;
                        };
                        if deferred.contains_key(&batch.task_index) {
                            let idx = batch.task_index;
                            merge_deferred_batch(&mut deferred, batch);
                            if !in_flight.contains(&idx)
                                && !queue.is_task_running(idx)
                                && let Some(ready) = deferred.remove(&idx)
                            {
                                dispatch_batch(ready, &mut deferred, &mut in_flight);
                            }
                        } else {
                            dispatch_batch(batch, &mut deferred, &mut in_flight);
                        }
                    }
                    _ = retry_tick.tick() => {
                        let ready_indices: Vec<usize> = deferred
                            .keys()
                            .copied()
                            .filter(|&idx| !in_flight.contains(&idx) && !queue.is_task_running(idx))
                            .collect();
                        for idx in ready_indices {
                            if let Some(ready) = deferred.remove(&idx) {
                                dispatch_batch(ready, &mut deferred, &mut in_flight);
                            }
                        }
                    }
                }
            }
        });
        Ok(controller)
    }

    /// Hot-reload the active upload task list at runtime, registering newly added directories and
    /// unwatching removed or disabled task directories without restarting the event loop.
    pub fn reload_tasks(&self, tasks: Vec<UploadTaskConfig>) -> Result<()> {
        let mut specs = Vec::new();
        let mut desired_dirs = BTreeSet::new();
        for (idx, task) in tasks.iter().enumerate() {
            if let Some(spec) = WatchedTaskSpec::from_config(idx, task) {
                desired_dirs.insert(spec.root_dir.clone());
                specs.push(spec);
            } else if task.enabled && task.watch && !task.local_dir.trim().is_empty() {
                warn!(
                    task = %task.name,
                    dir = %task.local_dir,
                    "skipping upload watcher reload for non-existent directory"
                );
            }
        }

        {
            let mut w = self.watcher.lock().unwrap_or_else(|e| e.into_inner());
            let mut cur = self.watched_dirs.lock().unwrap_or_else(|e| e.into_inner());

            let to_remove: Vec<PathBuf> = cur.difference(&desired_dirs).cloned().collect();
            for old in to_remove {
                if let Err(e) = w.unwatch(&old) {
                    warn!(dir = %old.display(), error = %e, "failed to unwatch removed upload dir");
                }
                cur.remove(&old);
            }

            let to_add: Vec<PathBuf> = desired_dirs.difference(&cur).cloned().collect();
            for new_dir in to_add {
                match w.watch(&new_dir, RecursiveMode::Recursive) {
                    Ok(()) => {
                        info!(dir = %new_dir.display(), "registered upload watch directory");
                        cur.insert(new_dir);
                    }
                    Err(e) => {
                        warn!(
                            dir = %new_dir.display(),
                            error = %e,
                            "failed to watch upload directory; skipping this directory and continuing"
                        );
                    }
                }
            }
            specs.retain(|spec| cur.contains(&spec.root_dir));
        }

        *self.tasks.lock().unwrap_or_else(|e| e.into_inner()) = specs;
        Ok(())
    }

    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        self.watched_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn is_running(&self) -> bool {
        *self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Gracefully stop the watcher loop and await clean shutdown.
    pub async fn stop(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self
            .bg_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.await;
        }
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

impl Drop for UploadWatcherController {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn watcher_stabilizes_multiple_files_concurrently_without_serial_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let (watcher, mut rx) =
            DirectoryWatcher::watch(dir.path(), Duration::from_millis(200)).unwrap();

        let start = Instant::now();
        tokio::fs::write(dir.path().join("a.mkv"), b"video-a")
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("b.mkv"), b"video-b")
            .await
            .unwrap();

        let mut seen = HashSet::new();
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        while seen.len() < 2 {
            tokio::select! {
                Some(p) = rx.recv() => {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        seen.insert(name.to_owned());
                    }
                }
                _ = &mut deadline => break,
            }
        }
        assert!(seen.contains("a.mkv"));
        assert!(seen.contains("b.mkv"));
        assert!(start.elapsed() < Duration::from_secs(2));
        watcher.stop();
    }

    #[tokio::test]
    async fn watcher_rearms_active_writes_without_dropping_file() {
        let dir = tempfile::tempdir().unwrap();
        let (watcher, mut rx) =
            DirectoryWatcher::watch(dir.path(), Duration::from_millis(120)).unwrap();

        let target = dir.path().join("growing.mkv");
        tokio::fs::write(&target, b"chunk1").await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        tokio::fs::write(&target, b"chunk1-chunk2").await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        tokio::fs::write(&target, b"chunk1-chunk2-final")
            .await
            .unwrap();

        let got = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("must not drop file that changed during debounce")
            .expect("channel should remain open");
        assert!(got.ends_with("growing.mkv"));
        assert_eq!(
            tokio::fs::read(&target).await.unwrap(),
            b"chunk1-chunk2-final"
        );
        watcher.stop();
    }

    #[tokio::test]
    async fn controller_supports_hot_reload_filters_and_graceful_stop() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let cfg = UploadWatcherConfig {
            debounce: Duration::from_millis(120),
            stability_probe: Duration::from_millis(50),
            filters: UploadFilterRules::default(),
        };

        let task_a = UploadTaskConfig {
            name: "task-a".into(),
            local_dir: dir_a.path().to_string_lossy().into_owned(),
            remote_dir: "/A".into(),
            enabled: true,
            watch: true,
            include_exts: vec![".mkv".into()],
            exclude_dirs: vec!["ignored_sub".into()],
            ..Default::default()
        };
        let (controller, mut rx) = UploadWatcherController::start(vec![task_a], cfg).unwrap();
        assert!(controller.is_running());
        assert_eq!(controller.watched_dirs().len(), 1);

        // Excluded dir and excluded extension must NOT trigger
        tokio::fs::create_dir_all(dir_a.path().join("ignored_sub"))
            .await
            .unwrap();
        tokio::fs::write(dir_a.path().join("ignored_sub/skip.mkv"), b"no")
            .await
            .unwrap();
        tokio::fs::write(dir_a.path().join("readme.txt"), b"no")
            .await
            .unwrap();

        // Hot-reload to watch dir_b instead of dir_a!
        let task_b = UploadTaskConfig {
            name: "task-b".into(),
            local_dir: dir_b.path().to_string_lossy().into_owned(),
            remote_dir: "/B".into(),
            enabled: true,
            watch: true,
            ..Default::default()
        };
        controller.reload_tasks(vec![task_b]).unwrap();
        let dirs = controller.watched_dirs();
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0], dir_b.path());

        tokio::fs::write(dir_b.path().join("fresh.mkv"), b"video-data")
            .await
            .unwrap();

        let batch = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("expected hot-reloaded watch trigger")
            .expect("channel open");
        assert_eq!(batch.task_name, "task-b");
        assert_eq!(batch.task_index, 0);
        assert_eq!(batch.strm_task_index, -1);
        assert_eq!(batch.explicit_strm_task_index(), None);
        assert!(batch.paths.iter().any(|p| p.ends_with("fresh.mkv")));

        controller.stop().await;
        assert!(!controller.is_running());
    }

    #[tokio::test]
    async fn watcher_start_with_queue_preserves_real_task_index_auto_strm_and_fires_post_hook() {
        use async_trait::async_trait;
        use hexgate_core::{
            BehaviorEvent, DownloadInfo, EventBus, SpaceInfo, UploadOutcome, VfsFile, VfsKind,
        };
        use hexgate_db::Database;

        use crate::queue::{PostUploadEvent, PostUploadHook};

        struct HookSink(Arc<Mutex<Vec<PostUploadEvent>>>);
        #[async_trait]
        impl PostUploadHook for HookSink {
            async fn on_upload_completed(&self, event: PostUploadEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        struct SimpleDriver;
        #[async_trait]
        impl StorageDriver for SimpleDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "watch-drv"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("cid:{path}"),
                    name: "dir".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("cid:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                let len = tokio::fs::metadata(local_path).await?.len() as i64;
                Ok(UploadOutcome {
                    rapid: false,
                    file_name: remote_name.to_owned(),
                    file_size: len,
                    sha1: String::new(),
                    remote_dir_id: remote_dir_id.to_owned(),
                    pick_code: Some("pc_w".into()),
                })
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_post_upload_hook(Arc::new(HookSink(sink.clone())));

        let dir_inactive = tempfile::tempdir().unwrap();
        let dir_active = tempfile::tempdir().unwrap();

        let tasks = vec![
            UploadTaskConfig {
                name: "disabled-task-0".into(),
                local_dir: dir_inactive.path().to_string_lossy().into_owned(),
                remote_dir: "/Disabled".into(),
                enabled: false,
                watch: false,
                ..Default::default()
            },
            UploadTaskConfig {
                name: "watched-task-1".into(),
                local_dir: dir_active.path().to_string_lossy().into_owned(),
                remote_dir: "/Watched".into(),
                enabled: true,
                watch: true,
                generate_strm: true,
                strm_task_index: -1,
                ..Default::default()
            },
        ];

        let cfg = UploadWatcherConfig {
            debounce: Duration::from_millis(120),
            stability_probe: Duration::from_millis(50),
            filters: UploadFilterRules::default(),
        };
        let drv: Arc<dyn StorageDriver> = Arc::new(SimpleDriver);
        let controller =
            UploadWatcherController::start_with_queue(tasks, cfg, queue.clone(), move |_| {
                Some(drv.clone())
            })
            .unwrap();

        tokio::fs::write(dir_active.path().join("dropped.mkv"), b"watched-video")
            .await
            .unwrap();

        let mut received = None;
        for _ in 0..40 {
            if let Some(ev) = sink.lock().unwrap().first().cloned() {
                received = Some(ev);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let ev = received.expect("watcher should trigger upload and PostUploadHook");
        assert_eq!(
            ev.task_index, 1,
            "must pass real upload task index (1), not 0"
        );
        assert_eq!(ev.task_name, "watched-task-1");
        assert!(ev.generate_strm);
        assert_eq!(ev.strm_task_index, -1);
        assert_eq!(ev.explicit_strm_task_index(), None);
        assert_eq!(ev.uploaded_files.len(), 1);

        let prog = queue
            .task_progress(1)
            .expect("progress must be keyed by real task_index=1");
        assert_eq!(prog.task_index, 1);
        assert_eq!(prog.uploaded_files, 1);
        assert!(!prog.running);

        controller.stop().await;
    }

    #[tokio::test]
    async fn controller_expands_atomically_moved_directory_into_file_batch() {
        let staging = tempfile::tempdir().unwrap();
        let watch_dir = tempfile::tempdir().unwrap();

        let src_album = staging.path().join("AtomicAlbum");
        tokio::fs::create_dir_all(src_album.join("Season01"))
            .await
            .unwrap();
        tokio::fs::write(src_album.join("Season01/E01.mkv"), b"episode-one")
            .await
            .unwrap();
        tokio::fs::write(src_album.join("Season01/E02.mkv"), b"episode-two")
            .await
            .unwrap();

        let cfg = UploadWatcherConfig {
            debounce: Duration::from_millis(120),
            stability_probe: Duration::from_millis(40),
            filters: UploadFilterRules::default(),
        };
        let task = UploadTaskConfig {
            name: "atomic-dir-task".into(),
            local_dir: watch_dir.path().to_string_lossy().into_owned(),
            remote_dir: "/Atomic".into(),
            enabled: true,
            watch: true,
            ..Default::default()
        };
        let (controller, mut rx) = UploadWatcherController::start(vec![task], cfg).unwrap();

        // Atomically move an already-populated folder into the watched root
        tokio::fs::rename(&src_album, watch_dir.path().join("AtomicAlbum"))
            .await
            .unwrap();

        let mut seen = HashSet::new();
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        while seen.len() < 2 {
            tokio::select! {
                Some(batch) = rx.recv() => {
                    for p in batch.paths {
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            seen.insert(name.to_owned());
                        }
                    }
                }
                _ = &mut deadline => break,
            }
        }
        assert!(
            seen.contains("E01.mkv") && seen.contains("E02.mkv"),
            "atomic folder move must expand contained files into pending queue, got: {seen:?}"
        );
        controller.stop().await;
    }

    #[tokio::test]
    async fn start_with_queue_requeues_batch_when_task_is_busy_instead_of_dropping() {
        use async_trait::async_trait;
        use hexgate_core::{
            BehaviorEvent, DownloadInfo, EventBus, SpaceInfo, UploadOutcome, VfsFile, VfsKind,
        };
        use hexgate_db::Database;

        struct DelayedDriver {
            uploaded: Arc<Mutex<Vec<String>>>,
            first_delay: Duration,
        }
        #[async_trait]
        impl StorageDriver for DelayedDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "busy-drv"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("cid:{path}"),
                    name: "dir".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                Ok(format!("cid:{n}"))
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                if remote_name == "initial.mkv" {
                    tokio::time::sleep(self.first_delay).await;
                }
                let len = tokio::fs::metadata(local_path).await?.len() as i64;
                self.uploaded.lock().unwrap().push(remote_name.to_owned());
                Ok(UploadOutcome {
                    rapid: false,
                    file_name: remote_name.to_owned(),
                    file_size: len,
                    sha1: String::new(),
                    remote_dir_id: remote_dir_id.to_owned(),
                    pick_code: Some(format!("pc:{remote_name}")),
                })
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2);
        let watch_dir = tempfile::tempdir().unwrap();
        let initial_file = watch_dir.path().join("initial.mkv");
        tokio::fs::write(&initial_file, b"initial-video")
            .await
            .unwrap();

        let uploaded = Arc::new(Mutex::new(Vec::new()));
        let drv: Arc<dyn StorageDriver> = Arc::new(DelayedDriver {
            uploaded: uploaded.clone(),
            first_delay: Duration::from_millis(500),
        });

        let task = UploadTaskConfig {
            name: "busy-watched-task".into(),
            local_dir: watch_dir.path().to_string_lossy().into_owned(),
            remote_dir: "/BusyWatched".into(),
            enabled: true,
            watch: true,
            ..Default::default()
        };

        let cfg = UploadWatcherConfig {
            debounce: Duration::from_millis(80),
            stability_probe: Duration::from_millis(30),
            filters: UploadFilterRules::default(),
        };
        let drv_c = drv.clone();
        let controller = UploadWatcherController::start_with_queue(
            vec![task.clone()],
            cfg,
            queue.clone(),
            move |_| Some(drv_c.clone()),
        )
        .unwrap();

        // Start an overlapping run on task_index = 0 so the task is actively busy
        let q_c = queue.clone();
        let t_c = task.clone();
        let d_c = drv.clone();
        let busy_run = tokio::spawn(async move {
            q_c.run_task_for_paths_with_options(
                d_c,
                &t_c,
                &[initial_file],
                1,
                UploadRunOptions::default().with_task_index(0),
            )
            .await
        });

        for _ in 0..40 {
            if queue.is_task_running(0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(queue.is_task_running(0), "initial run must be busy");

        // Drop a new file WHILE task 0 is busy; its stabilized batch must be requeued, not dropped!
        tokio::fs::write(
            watch_dir.path().join("arrived_while_busy.mkv"),
            b"requeued-video",
        )
        .await
        .unwrap();

        busy_run.await.unwrap().unwrap();

        let mut got_requeued = false;
        for _ in 0..50 {
            if uploaded
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == "arrived_while_busy.mkv")
            {
                got_requeued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            got_requeued,
            "stabilized batch arriving during busy task must be requeued and uploaded, got: {:?}",
            uploaded.lock().unwrap()
        );
        controller.stop().await;
    }
}
