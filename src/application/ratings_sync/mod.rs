//! Scheduled rating sync for the `org.lux.trakt-ratings` plugin.
//!
//! A run walks one library, asks the plugin for the provider rating of every item that already has
//! a sidecar NFO, and rewrites only the rating fields of those NFOs through
//! [`NfoWriteService::write_item_ratings`]. Because the write marks the file as Lux-owned, the
//! file watcher deliberately does not rescan it, so the run finishes by refreshing the directories
//! it changed.
//!
//! The run is a plain in-process background task: there is no job row, no progress endpoint and no
//! restart recovery yet (see `docs/decisions/053-scheduled-ratings-sync.md`). The only durable
//! effect is the sidecar content, and a rerun recomputes it from scratch.
//!
//! Design rules that the code below keeps:
//!
//! - nothing is requested for an item without a writable NFO, and an item is never looked up by
//!   title alone;
//! - the plugin response is untrusted and validated field by field before any write;
//! - a batch that cannot be delivered retries twice and then stops the run, while per-item errors
//!   only affect that item, except for credential errors which stop the run;
//! - everything that reaches the logs is a count, a library id, a plugin id or an item id.

mod output;
mod query;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};
use uuid::Uuid;

use self::{
    output::{
        ItemFailure, MatchOutcome, classify_match, index_by_input, is_trusted_match,
        parse_batch_response, trakt_id_of,
    },
    query::{
        RatingsQuery, SeriesLookup, episode_query, movie_query, parse_provider_ids, show_query,
    },
};
use crate::{
    application::{
        nfo::{NfoWriteService, RatingsNfoPatch, RatingsWriteOutcome},
        plugin_runtime::PluginRuntimeError,
        plugins::{PluginService, PluginServiceError},
        scanner::{ScanJobError, ScanJobService},
    },
    domain::ids::LibraryId,
    storage::{Database, StorageError, StoredLibraryRoot, StoredRatingsSyncItem},
};

/// Plugin method that resolves provider ratings for a batch of lookups.
pub const RATINGS_BATCH_METHOD: &str = "ratings.batch";

/// Lookups per plugin call. The plugin allows 200, but it answers them serially with a fixed
/// provider delay, so a smaller batch keeps one timeout from covering several minutes of work.
const BATCH_SIZE: usize = 50;
/// Items read from storage per page.
const ITEM_PAGE_SIZE: i64 = 500;
/// Directories per `start_local_metadata_refresh` call (the scanner's own limit).
const MAX_REFRESH_DIRECTORIES: usize = 2_000;
/// Flush the pending refresh work once this many changed directories accumulated.
const REFRESH_FLUSH_THRESHOLD: usize = 500;
/// How long shutdown waits for a run to notice the stop signal.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);
/// Default freshness window for automatic sync runs: items whose sidecar and query have not
/// changed since a recent successful sync are skipped without hitting the upstream plugin.
const DEFAULT_FRESHNESS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Upper bound on entries retained in the in-memory freshness cache.
const MAX_FRESHNESS_CACHE_ENTRIES: usize = 50_000;
/// Upper bound on unique queries cached in one run's cross-chunk deduplication map.
const MAX_RUN_QUERY_CACHE_ENTRIES: usize = 100_000;
/// Upper bounds matching [`query::episode_query`] so episodes with unusable numbers never trigger
/// lazy parent-series lookups.
const MAX_EPISODE_SEASON_NUMBER: i64 = 1_000;
const MAX_EPISODE_NUMBER: i64 = 10_000;

/// Deadlines and backoff for a run.
///
/// A production run uses the defaults; tests shorten them so the retry and rate-limit paths do not
/// spend real minutes waiting.
#[derive(Clone, Debug)]
pub struct RatingsSyncTiming {
    /// Deadline for one `ratings.batch` call.
    pub batch_timeout: Duration,
    /// Delays before the first and second retry of a failed batch call.
    pub batch_backoff: [Duration; 2],
    /// Wait after a batch before retrying its rate-limited or transient items.
    pub rate_limit_delay: Duration,
}

impl Default for RatingsSyncTiming {
    fn default() -> Self {
        Self {
            batch_timeout: Duration::from_secs(120),
            batch_backoff: [Duration::from_secs(5), Duration::from_secs(30)],
            rate_limit_delay: Duration::from_secs(60),
        }
    }
}

/// The handle a caller gets right after a run was accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RatingsSyncRun {
    pub id: String,
    pub library_id: String,
    pub plugin_id: String,
}

/// Why a rating sync could not be started.
#[derive(Debug)]
pub enum RatingsSyncError {
    InvalidLibraryId,
    LibraryNotFound,
    LibraryDisabled,
    /// The plugin is missing, disabled or unknown.
    PluginUnavailable,
    /// The plugin is installed but its configuration cannot drive a sync (`clientId` missing).
    PluginNotConfigured,
    /// A sync for this library is already running in this process.
    AlreadyActive,
    /// The provider rejected the credentials, so every further request would fail too.
    Unauthorized,
    /// A batch call failed even after both retries.
    BatchFailed,
    /// The plugin answered with a payload that does not match the protocol.
    InvalidResponse,
    Cancelled,
    Storage(StorageError),
}

impl_display_error! {
    RatingsSyncError {
        Self::InvalidLibraryId => "ratings sync library id is invalid";
        Self::LibraryNotFound => "ratings sync library does not exist";
        Self::LibraryDisabled => "ratings sync library is disabled";
        Self::PluginUnavailable => "ratings plugin is not available";
        Self::PluginNotConfigured => "ratings plugin configuration is incomplete";
        Self::AlreadyActive => "a ratings sync is already running";
        Self::Unauthorized => "ratings provider rejected the credentials";
        Self::BatchFailed => "ratings provider batch request failed";
        Self::InvalidResponse => "ratings provider response is invalid";
        Self::Cancelled => "ratings sync was cancelled";
        Self::Storage(error) => delegate(error);
    }
    from {
        StorageError => Storage,
    }
}

/// Runs one library at a time and keeps at most one run per library.
#[derive(Clone)]
pub struct RatingsSyncService {
    database: Database,
    plugins: PluginService,
    nfo: NfoWriteService,
    scan_jobs: ScanJobService,
    /// Libraries with a run in flight. A `std` mutex is enough: the set is only touched for the
    /// length of an insert or remove, and the drop guard cannot await.
    active: Arc<StdMutex<HashSet<String>>>,
    /// In-memory freshness cache shared across cloned handles so repeated automatic runs skip
    /// recently synced unchanged items without requiring a schema migration.
    freshness: Arc<StdMutex<FreshnessCache>>,
    freshness_ttl: Duration,
    shutdown: watch::Sender<bool>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    timing: RatingsSyncTiming,
}

#[derive(Clone, Debug)]
struct FreshItemEntry {
    synced_at: Instant,
    query: RatingsQuery,
    target_path: PathBuf,
    file_stamp: (u64, u128),
}

#[derive(Clone, Debug)]
struct FreshSeriesTraktId {
    synced_at: Instant,
    show_query: RatingsQuery,
    trakt_id: String,
}

#[derive(Default)]
struct FreshnessCache {
    items: HashMap<(String, String), FreshItemEntry>,
    series_trakt_ids: HashMap<(String, String), FreshSeriesTraktId>,
}

fn lock_freshness(cache: &StdMutex<FreshnessCache>) -> std::sync::MutexGuard<'_, FreshnessCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes the in-flight marker even when the run returns early, panics or is dropped.
struct ActiveRun {
    active: Arc<StdMutex<HashSet<String>>>,
    library_id: String,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        let mut active = lock_active(&self.active);
        active.remove(&self.library_id);
    }
}

fn lock_active(active: &StdMutex<HashSet<String>>) -> std::sync::MutexGuard<'_, HashSet<String>> {
    // A panic while holding the set cannot leave it inconsistent (one insert or remove), so the
    // poisoned value is still usable and no production path panics here on purpose.
    active
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl RatingsSyncService {
    pub fn new(
        database: Database,
        plugins: PluginService,
        nfo: NfoWriteService,
        scan_jobs: ScanJobService,
    ) -> Self {
        let (shutdown, _receiver) = watch::channel(false);
        Self {
            database,
            plugins,
            nfo,
            scan_jobs,
            active: Arc::new(StdMutex::new(HashSet::new())),
            freshness: Arc::new(StdMutex::new(FreshnessCache::default())),
            freshness_ttl: DEFAULT_FRESHNESS_TTL,
            shutdown,
            tasks: Arc::new(Mutex::new(Vec::new())),
            timing: RatingsSyncTiming::default(),
        }
    }

    /// Overrides the deadlines and backoff (tests only).
    #[doc(hidden)]
    pub fn with_timing(mut self, timing: RatingsSyncTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Overrides the automatic-run freshness TTL (`Duration::ZERO` disables freshness skips).
    #[doc(hidden)]
    pub fn with_freshness_ttl(mut self, freshness_ttl: Duration) -> Self {
        self.freshness_ttl = freshness_ttl;
        self
    }

    /// Validates the preconditions and spawns the run, returning its id immediately.
    pub async fn start(
        &self,
        library_id: &str,
        plugin_id: &str,
    ) -> Result<RatingsSyncRun, RatingsSyncError> {
        self.start_with_force(library_id, plugin_id, false).await
    }

    /// Validates the preconditions and spawns a forced run that ignores the in-memory freshness
    /// TTL (for manual/forced syncs).
    pub async fn start_forced(
        &self,
        library_id: &str,
        plugin_id: &str,
    ) -> Result<RatingsSyncRun, RatingsSyncError> {
        self.start_with_force(library_id, plugin_id, true).await
    }

    async fn start_with_force(
        &self,
        library_id: &str,
        plugin_id: &str,
        force: bool,
    ) -> Result<RatingsSyncRun, RatingsSyncError> {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return Err(RatingsSyncError::PluginUnavailable);
        }
        let library_id = library_id
            .trim()
            .parse::<LibraryId>()
            .map_err(|_| RatingsSyncError::InvalidLibraryId)?
            .to_string();
        let library = self
            .database
            .find_library(&library_id)
            .await?
            .ok_or(RatingsSyncError::LibraryNotFound)?;
        if !library.is_enabled {
            return Err(RatingsSyncError::LibraryDisabled);
        }
        if !self
            .plugins
            .plugin_installed_and_enabled(plugin_id)
            .await
            .map_err(|_| RatingsSyncError::PluginUnavailable)?
        {
            return Err(RatingsSyncError::PluginUnavailable);
        }
        let values = self
            .plugins
            .plugin_config_values(plugin_id)
            .await
            .map_err(|_| RatingsSyncError::PluginNotConfigured)?;
        let client_id_configured = values
            .get("clientId")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if !client_id_configured {
            return Err(RatingsSyncError::PluginNotConfigured);
        }
        let roots = self.database.list_library_roots(&library_id).await?;
        if roots.is_empty() {
            return Err(RatingsSyncError::LibraryNotFound);
        }
        {
            let mut active = lock_active(&self.active);
            if !active.insert(library_id.clone()) {
                return Err(RatingsSyncError::AlreadyActive);
            }
        }
        let run_id = Uuid::now_v7().to_string();
        let guard = ActiveRun {
            active: Arc::clone(&self.active),
            library_id: library_id.clone(),
        };
        let service = self.clone();
        let task_run_id = run_id.clone();
        let task_library_id = library_id.clone();
        let task_plugin_id = plugin_id.to_owned();
        let mut shutdown = self.shutdown.subscribe();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            service
                .run(
                    task_run_id,
                    task_library_id,
                    task_plugin_id,
                    roots,
                    force,
                    &mut shutdown,
                )
                .await;
        });
        let mut tasks = self.tasks.lock().await;
        tasks.retain(|handle| !handle.is_finished());
        tasks.push(handle);
        Ok(RatingsSyncRun {
            id: run_id,
            library_id,
            plugin_id: plugin_id.to_owned(),
        })
    }

    /// Waits until no run is in flight (tests use this instead of sleeping).
    #[doc(hidden)]
    pub async fn wait_for_idle(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            if lock_active(&self.active).is_empty() {
                return true;
            }
            if started.elapsed() > timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Signals every run to stop and waits a bounded time for them.
    pub async fn shutdown(&self) {
        self.shutdown.send_replace(true);
        let tasks = {
            let mut tasks = self.tasks.lock().await;
            std::mem::take(&mut *tasks)
        };
        // One deadline for every run: a run blocked in a 120 s plugin call must not stretch the
        // shutdown by that much per library.
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        for task in tasks {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!("ratings sync task did not stop before shutdown");
                continue;
            }
            match tokio::time::timeout(remaining, task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "ratings sync task stopped unexpectedly");
                }
                Err(_) => {
                    tracing::warn!("ratings sync task did not stop before shutdown");
                }
            }
        }
    }

    async fn run(
        &self,
        run_id: String,
        library_id: String,
        plugin_id: String,
        roots: Vec<StoredLibraryRoot>,
        force: bool,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        let started = Instant::now();
        let mut state = SyncState::new(roots).await;
        let outcome = self
            .sync_library(&library_id, &plugin_id, force, &mut state, shutdown)
            .await;
        // NFOs written before a stop must still be picked up: the internal-write marker suppresses
        // the watcher, so without this refresh the catalog keeps the old rating.
        self.flush_refresh(&library_id, &mut state).await;
        let elapsed = started.elapsed();
        let counters = &state.counters;
        match outcome {
            Ok(()) => tracing::info!(
                run_id = %run_id,
                library_id = %library_id,
                plugin_id = %plugin_id,
                elapsed_ms = elapsed.as_millis(),
                scanned = counters.scanned,
                queried = counters.queried,
                written = counters.written,
                unchanged = counters.unchanged,
                skipped_fresh = counters.skipped_fresh,
                skipped_no_nfo = counters.skipped_no_nfo,
                skipped_no_id = counters.skipped_no_id,
                skipped_not_found = counters.skipped_not_found,
                skipped_not_confident = counters.skipped_not_confident,
                skipped_ambiguous = counters.skipped_ambiguous,
                skipped_invalid = counters.skipped_invalid,
                failed = counters.failed,
                refreshed_directories = counters.refreshed_directories,
                not_refreshable = counters.not_refreshable,
                "ratings sync finished"
            ),
            Err(RatingsSyncError::Cancelled) => tracing::info!(
                run_id = %run_id,
                library_id = %library_id,
                plugin_id = %plugin_id,
                elapsed_ms = elapsed.as_millis(),
                scanned = counters.scanned,
                queried = counters.queried,
                written = counters.written,
                unchanged = counters.unchanged,
                skipped_fresh = counters.skipped_fresh,
                skipped_no_nfo = counters.skipped_no_nfo,
                skipped_no_id = counters.skipped_no_id,
                skipped_not_found = counters.skipped_not_found,
                skipped_not_confident = counters.skipped_not_confident,
                skipped_ambiguous = counters.skipped_ambiguous,
                skipped_invalid = counters.skipped_invalid,
                failed = counters.failed,
                refreshed_directories = counters.refreshed_directories,
                not_refreshable = counters.not_refreshable,
                "ratings sync stopped before shutdown"
            ),
            Err(error) => tracing::error!(
                run_id = %run_id,
                library_id = %library_id,
                plugin_id = %plugin_id,
                elapsed_ms = elapsed.as_millis(),
                scanned = counters.scanned,
                queried = counters.queried,
                written = counters.written,
                unchanged = counters.unchanged,
                skipped_fresh = counters.skipped_fresh,
                skipped_no_nfo = counters.skipped_no_nfo,
                skipped_no_id = counters.skipped_no_id,
                skipped_not_found = counters.skipped_not_found,
                skipped_not_confident = counters.skipped_not_confident,
                skipped_ambiguous = counters.skipped_ambiguous,
                skipped_invalid = counters.skipped_invalid,
                failed = counters.failed,
                refreshed_directories = counters.refreshed_directories,
                not_refreshable = counters.not_refreshable,
                %error,
                "ratings sync failed"
            ),
        }
    }

    async fn sync_library(
        &self,
        library_id: &str,
        plugin_id: &str,
        force: bool,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), RatingsSyncError> {
        // Series go first: their episodes need the Trakt id their own lookup returned.
        for pass in [SyncPass::Series, SyncPass::Movie, SyncPass::Episode] {
            self.sync_pass(pass, library_id, plugin_id, force, state, shutdown)
                .await?;
        }
        Ok(())
    }

    async fn sync_pass(
        &self,
        pass: SyncPass,
        library_id: &str,
        plugin_id: &str,
        force: bool,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), RatingsSyncError> {
        let mut after_id: Option<String> = None;
        let mut retry = VecDeque::new();
        loop {
            if *shutdown.borrow() {
                return Err(RatingsSyncError::Cancelled);
            }
            if !self.library_is_enabled(library_id).await? {
                return Err(RatingsSyncError::LibraryNotFound);
            }
            let page = self
                .database
                .list_ratings_sync_items(
                    library_id,
                    pass.item_type(),
                    after_id.as_deref(),
                    ITEM_PAGE_SIZE,
                )
                .await?;
            if page.is_empty() {
                break;
            }
            after_id = page.last().map(|item| item.id.clone());
            let pending = self
                .prepare_page(pass, plugin_id, force, &page, state, shutdown)
                .await?;
            self.send_batches(plugin_id, pending, state, shutdown, &mut retry, true)
                .await?;
            self.flush_if_due(library_id, state).await;
        }
        if !retry.is_empty() {
            if sleep_or_shutdown(shutdown, self.timing.rate_limit_delay).await {
                return Err(RatingsSyncError::Cancelled);
            }
            let mut ignored = VecDeque::new();
            self.send_batches(plugin_id, retry, state, shutdown, &mut ignored, false)
                .await?;
        }
        Ok(())
    }

    async fn library_is_enabled(&self, library_id: &str) -> Result<bool, RatingsSyncError> {
        Ok(self
            .database
            .find_library(library_id)
            .await?
            .is_some_and(|library| library.is_enabled))
    }

    /// Turns one page into lookups using batched writeback-context loading and cached canonical
    /// roots, skipping everything the run must not ask about and lazily resolving parent series
    /// Trakt ids when an episode needs one.
    async fn prepare_page(
        &self,
        pass: SyncPass,
        plugin_id: &str,
        force: bool,
        page: &[StoredRatingsSyncItem],
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<VecDeque<PendingItem>, RatingsSyncError> {
        let item_ids: Vec<String> = page.iter().map(|item| item.id.clone()).collect();
        let writeback_contexts = self
            .database
            .list_media_item_writeback_contexts_by_ids(&item_ids)
            .await?;
        let write_targets = if self.nfo.has_metadata_dir() {
            crate::application::metadata_writeback::list_item_metadata_write_targets(
                &self.database,
                &item_ids,
            )
            .await?
        } else {
            HashMap::new()
        };
        let mut pending = VecDeque::with_capacity(page.len());
        let mut deferred_episodes: Vec<DeferredEpisode> = Vec::new();
        let mut series_to_resolve: Vec<(String, RatingsQuery)> = Vec::new();
        let mut seen_lazy_series = HashSet::<String>::new();

        for item in page {
            state.counters.scanned += 1;
            let ids = parse_provider_ids(item.provider_ids_json.as_deref());
            if pass == SyncPass::Series {
                // Remember the identity and show lookup even when the series itself has no
                // `tvshow.nfo` or is skipped as fresh: its episodes may still need its Trakt id.
                let show_lookup_query = show_query(&item.title, &ids, item.production_year);
                let mut lookup = SeriesLookup::from_provider_ids(&ids);
                if !force
                    && lookup.imdb.is_none()
                    && let Some(ref query) = show_lookup_query
                    && let Some(trakt_id) = self.cached_series_trakt_id(plugin_id, &item.id, query)
                {
                    lookup.trakt_id = Some(trakt_id);
                }
                state.series.insert(
                    item.id.clone(),
                    TrackedSeries {
                        lookup,
                        show_query: show_lookup_query,
                        resolution_attempted: false,
                    },
                );
            }
            let Some(context) = writeback_contexts.get(&item.id) else {
                state.counters.skipped_no_nfo += 1;
                continue;
            };
            let write_target = write_targets.get(&item.id).copied().unwrap_or_default();
            let (target_path, size, modified_at) = match self
                .nfo
                .resolve_existing_ratings_nfo_target_with_policy(
                    &item.id,
                    write_target,
                    context,
                    &state.root_paths,
                )
                .await
            {
                Ok(Some(resolved)) => resolved,
                Ok(None) => {
                    state.counters.skipped_no_nfo += 1;
                    continue;
                }
                Err(error) => {
                    state.counters.failed += 1;
                    tracing::warn!(item_id = %item.id, %error, "ratings sync could not inspect an item");
                    continue;
                }
            };
            let refresh_path = context.source.as_ref().map(|source| {
                state
                    .root_paths
                    .get(&source.root_path)
                    .map(|root| root.join(&source.relative_path))
                    .unwrap_or_else(|| Path::new(&source.root_path).join(&source.relative_path))
            });
            let target = ResolvedNfoTarget {
                item_id: item.id.clone(),
                item_type: pass.item_type(),
                target_path,
                refresh_path,
                write_target,
                episode_numbers: (pass == SyncPass::Episode)
                    .then_some((item.season_number, item.episode_number)),
                file_stamp: (size, modified_at),
            };
            match pass {
                SyncPass::Movie => {
                    let Some(query) = movie_query(&item.title, &ids, item.production_year) else {
                        state.counters.skipped_no_id += 1;
                        continue;
                    };
                    if !force
                        && self.is_item_fresh(
                            plugin_id,
                            &target.item_id,
                            &query,
                            &target.target_path,
                            target.file_stamp,
                        )
                    {
                        state.counters.skipped_fresh += 1;
                        continue;
                    }
                    pending.push_back(PendingItem { target, query });
                }
                SyncPass::Series => {
                    let Some(query) = state
                        .series
                        .get(&item.id)
                        .and_then(|series| series.show_query.clone())
                    else {
                        state.counters.skipped_no_id += 1;
                        continue;
                    };
                    if !force
                        && self.is_item_fresh(
                            plugin_id,
                            &target.item_id,
                            &query,
                            &target.target_path,
                            target.file_stamp,
                        )
                    {
                        state.counters.skipped_fresh += 1;
                        continue;
                    }
                    state.mark_series_resolution_attempted(&item.id);
                    pending.push_back(PendingItem { target, query });
                }
                SyncPass::Episode => {
                    if !is_valid_episode_numbers(item.season_number, item.episode_number) {
                        state.counters.skipped_no_id += 1;
                        continue;
                    }
                    let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
                    else {
                        state.counters.skipped_no_id += 1;
                        continue;
                    };
                    let Some(series) = state.series.get(series_id) else {
                        state.counters.skipped_no_id += 1;
                        continue;
                    };
                    if let Some(query) =
                        episode_query(&series.lookup, item.season_number, item.episode_number)
                    {
                        if !force
                            && self.is_item_fresh(
                                plugin_id,
                                &target.item_id,
                                &query,
                                &target.target_path,
                                target.file_stamp,
                            )
                        {
                            state.counters.skipped_fresh += 1;
                            continue;
                        }
                        pending.push_back(PendingItem { target, query });
                    } else if !series.resolution_attempted
                        && let Some(show_lookup_query) = series.show_query.clone()
                    {
                        if seen_lazy_series.insert(series_id.to_owned()) {
                            series_to_resolve.push((series_id.to_owned(), show_lookup_query));
                        }
                        deferred_episodes.push(DeferredEpisode {
                            series_id: series_id.to_owned(),
                            target,
                            season_number: item.season_number,
                            episode_number: item.episode_number,
                        });
                    } else {
                        state.counters.skipped_no_id += 1;
                    }
                }
            }
        }

        if !series_to_resolve.is_empty() {
            self.resolve_series_trakt_ids(plugin_id, series_to_resolve, state, shutdown)
                .await?;
            for deferred in deferred_episodes {
                let query = state.series.get(&deferred.series_id).and_then(|series| {
                    episode_query(
                        &series.lookup,
                        deferred.season_number,
                        deferred.episode_number,
                    )
                });
                match query {
                    Some(query) => {
                        if !force
                            && self.is_item_fresh(
                                plugin_id,
                                &deferred.target.item_id,
                                &query,
                                &deferred.target.target_path,
                                deferred.target.file_stamp,
                            )
                        {
                            state.counters.skipped_fresh += 1;
                        } else {
                            pending.push_back(PendingItem {
                                target: deferred.target,
                                query,
                            });
                        }
                    }
                    None => state.counters.skipped_no_id += 1,
                }
            }
        }

        Ok(pending)
    }

    /// Lazily resolves parent series Trakt ids for episodes whose series was skipped in Pass 1 (for
    /// example because it had no `tvshow.nfo`), caching outcomes in the run-scoped query map so
    /// each parent series is looked up at most once.
    async fn resolve_series_trakt_ids(
        &self,
        plugin_id: &str,
        series_requests: Vec<(String, RatingsQuery)>,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), RatingsSyncError> {
        let mut queue = VecDeque::new();
        for (series_id, query) in series_requests {
            state.mark_series_resolution_attempted(&series_id);
            if let Some(cached) = state.query_cache.get(&query).cloned() {
                if let CachedQueryResult::Matched {
                    trakt_id: Some(ref trakt_id),
                    ..
                } = cached
                {
                    self.remember_series_trakt_id(plugin_id, &series_id, &query, trakt_id, state);
                }
                continue;
            }
            queue.push_back((series_id, query));
        }
        let mut retry = VecDeque::new();
        self.send_series_resolution_batches(plugin_id, queue, state, shutdown, &mut retry, true)
            .await?;
        if !retry.is_empty() {
            if sleep_or_shutdown(shutdown, self.timing.rate_limit_delay).await {
                return Err(RatingsSyncError::Cancelled);
            }
            let mut ignored = VecDeque::new();
            self.send_series_resolution_batches(
                plugin_id,
                retry,
                state,
                shutdown,
                &mut ignored,
                false,
            )
            .await?;
        }
        Ok(())
    }

    async fn send_series_resolution_batches(
        &self,
        plugin_id: &str,
        mut queue: VecDeque<(String, RatingsQuery)>,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
        retry: &mut VecDeque<(String, RatingsQuery)>,
        allow_retry: bool,
    ) -> Result<(), RatingsSyncError> {
        while !queue.is_empty() {
            if *shutdown.borrow() {
                return Err(RatingsSyncError::Cancelled);
            }
            let mut entries: Vec<(RatingsQuery, Vec<String>)> = Vec::new();
            let mut positions = HashMap::<RatingsQuery, usize>::new();
            while entries.len() < BATCH_SIZE {
                let Some((series_id, query)) = queue.pop_front() else {
                    break;
                };
                if let Some(cached) = state.query_cache.get(&query).cloned() {
                    if let CachedQueryResult::Matched {
                        trakt_id: Some(ref trakt_id),
                        ..
                    } = cached
                    {
                        self.remember_series_trakt_id(
                            plugin_id, &series_id, &query, trakt_id, state,
                        );
                    }
                    continue;
                }
                if let Some(&position) = positions.get(&query) {
                    entries[position].1.push(series_id);
                    continue;
                }
                positions.insert(query.clone(), entries.len());
                entries.push((query, vec![series_id]));
            }
            if entries.is_empty() {
                break;
            }
            let items = entries
                .iter()
                .map(|(query, _)| query.to_json())
                .collect::<Vec<_>>();
            let keys = items.iter().map(output::canonical_json).collect::<Vec<_>>();
            state.counters.queried += entries.len() as u64;
            let params = json!({ "items": items });
            let response = self.call_batch(plugin_id, params, shutdown).await?;
            let Some(results) = parse_batch_response(&response, entries.len()) else {
                return Err(RatingsSyncError::InvalidResponse);
            };
            let indexed = index_by_input(&keys);
            let mut handled = vec![false; entries.len()];
            let mut saw_rate_limit = false;
            for result in results {
                let key = output::canonical_json(&result.input);
                let Some(position) = indexed
                    .get(key.as_str())
                    .and_then(|positions| positions.first())
                    .copied()
                else {
                    continue;
                };
                if handled[position] {
                    continue;
                }
                handled[position] = true;
                let (query, series_ids) = &entries[position];
                match result.outcome {
                    Ok(value) => {
                        let outcome = classify_match(&value);
                        let trakt_id = is_trusted_match(&value)
                            .then(|| trakt_id_of(&value).cloned())
                            .flatten();
                        state.cache_query_result(
                            query.clone(),
                            CachedQueryResult::Matched {
                                outcome,
                                trakt_id: trakt_id.clone(),
                            },
                        );
                        if let Some(ref trakt_id) = trakt_id {
                            for series_id in series_ids {
                                self.remember_series_trakt_id(
                                    plugin_id, series_id, query, trakt_id, state,
                                );
                            }
                        }
                    }
                    Err(ItemFailure::Fatal) => return Err(RatingsSyncError::Unauthorized),
                    Err(ItemFailure::NotFound) => {
                        state.cache_query_result(query.clone(), CachedQueryResult::NotFound);
                    }
                    Err(failure @ (ItemFailure::RateLimited | ItemFailure::Upstream))
                        if allow_retry =>
                    {
                        if failure == ItemFailure::RateLimited {
                            saw_rate_limit = true;
                        }
                        for series_id in series_ids {
                            retry.push_back((series_id.clone(), query.clone()));
                        }
                    }
                    Err(ItemFailure::RateLimited) => {
                        saw_rate_limit = true;
                    }
                    Err(ItemFailure::Upstream | ItemFailure::Invalid | ItemFailure::Unknown) => {}
                }
            }
            if saw_rate_limit
                && allow_retry
                && !queue.is_empty()
                && sleep_or_shutdown(shutdown, self.timing.rate_limit_delay).await
            {
                return Err(RatingsSyncError::Cancelled);
            }
        }
        Ok(())
    }

    async fn send_batches(
        &self,
        plugin_id: &str,
        mut queue: VecDeque<PendingItem>,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
        retry: &mut VecDeque<PendingItem>,
        allow_retry: bool,
    ) -> Result<(), RatingsSyncError> {
        while !queue.is_empty() {
            if *shutdown.borrow() {
                return Err(RatingsSyncError::Cancelled);
            }
            let mut entries: Vec<BatchEntry> = Vec::new();
            let mut positions = HashMap::<RatingsQuery, usize>::new();
            while entries.len() < BATCH_SIZE {
                let Some(pending) = queue.pop_front() else {
                    break;
                };
                if let Some(cached) = state.query_cache.get(&pending.query).cloned() {
                    self.apply_cached_result(
                        plugin_id,
                        &pending.target,
                        &pending.query,
                        &cached,
                        state,
                    )
                    .await;
                    continue;
                }
                if let Some(&position) = positions.get(&pending.query) {
                    entries[position].targets.push(pending.target);
                    continue;
                }
                positions.insert(pending.query.clone(), entries.len());
                entries.push(BatchEntry {
                    store_series_id: matches!(
                        pending.query,
                        RatingsQuery::ShowById { .. } | RatingsQuery::ShowByTitle { .. }
                    ),
                    query: pending.query,
                    targets: vec![pending.target],
                });
            }
            if entries.is_empty() {
                break;
            }
            let saw_rate_limit = self
                .send_batch(plugin_id, entries, state, shutdown, retry, allow_retry)
                .await?;
            if saw_rate_limit
                && allow_retry
                && !queue.is_empty()
                && sleep_or_shutdown(shutdown, self.timing.rate_limit_delay).await
            {
                return Err(RatingsSyncError::Cancelled);
            }
        }
        Ok(())
    }

    /// Sends one batch, caches its outcomes for cross-chunk deduplication, writes what it returned
    /// and records what has to be tried again.
    ///
    /// Returns `true` when the batch observed upstream rate limiting.
    async fn send_batch(
        &self,
        plugin_id: &str,
        entries: Vec<BatchEntry>,
        state: &mut SyncState,
        shutdown: &mut watch::Receiver<bool>,
        retry: &mut VecDeque<PendingItem>,
        allow_retry: bool,
    ) -> Result<bool, RatingsSyncError> {
        let items = entries
            .iter()
            .map(|entry| entry.query.to_json())
            .collect::<Vec<_>>();
        let keys = items.iter().map(output::canonical_json).collect::<Vec<_>>();
        state.counters.queried += entries.len() as u64;
        let params = json!({ "items": items });
        let response = self.call_batch(plugin_id, params, shutdown).await?;
        let Some(results) = parse_batch_response(&response, entries.len()) else {
            return Err(RatingsSyncError::InvalidResponse);
        };
        let positions = index_by_input(&keys);
        let mut handled = vec![false; entries.len()];
        let mut saw_rate_limit = false;
        for result in results {
            let key = output::canonical_json(&result.input);
            let Some(position) = positions
                .get(key.as_str())
                .and_then(|positions| positions.first())
                .copied()
            else {
                continue;
            };
            if handled[position] {
                continue;
            }
            handled[position] = true;
            let entry = &entries[position];
            match result.outcome {
                Ok(value) => {
                    let outcome = classify_match(&value);
                    let trakt_id = is_trusted_match(&value)
                        .then(|| trakt_id_of(&value).cloned())
                        .flatten();
                    state.cache_query_result(
                        entry.query.clone(),
                        CachedQueryResult::Matched {
                            outcome: outcome.clone(),
                            trakt_id: trakt_id.clone(),
                        },
                    );
                    if entry.store_series_id
                        && let Some(ref trakt_id) = trakt_id
                    {
                        for target in &entry.targets {
                            self.remember_series_trakt_id(
                                plugin_id,
                                &target.item_id,
                                &entry.query,
                                trakt_id,
                                state,
                            );
                        }
                    }
                    self.apply_match_outcome(
                        plugin_id,
                        &entry.targets,
                        &entry.query,
                        &outcome,
                        state,
                    )
                    .await;
                }
                Err(failure) => {
                    let count = entry.targets.len() as u64;
                    match failure {
                        ItemFailure::NotFound => {
                            state.cache_query_result(
                                entry.query.clone(),
                                CachedQueryResult::NotFound,
                            );
                            state.counters.skipped_not_found += count;
                        }
                        ItemFailure::RateLimited | ItemFailure::Upstream if allow_retry => {
                            if failure == ItemFailure::RateLimited {
                                saw_rate_limit = true;
                            }
                            for target in &entry.targets {
                                retry.push_back(PendingItem {
                                    target: target.clone(),
                                    query: entry.query.clone(),
                                });
                            }
                        }
                        ItemFailure::RateLimited | ItemFailure::Upstream => {
                            if failure == ItemFailure::RateLimited {
                                saw_rate_limit = true;
                            }
                            state.counters.failed += count;
                        }
                        ItemFailure::Fatal => return Err(RatingsSyncError::Unauthorized),
                        ItemFailure::Invalid | ItemFailure::Unknown => {
                            state.counters.failed += count
                        }
                    }
                }
            }
        }
        for (position, entry) in entries.iter().enumerate() {
            if handled[position] {
                continue;
            }
            state.counters.failed += entry.targets.len() as u64;
            tracing::warn!(
                item_id = %entry
                    .targets
                    .first()
                    .map(|target| target.item_id.as_str())
                    .unwrap_or_default(),
                "ratings sync got no result for an item"
            );
        }
        Ok(saw_rate_limit)
    }

    async fn apply_cached_result(
        &self,
        plugin_id: &str,
        target: &ResolvedNfoTarget,
        query: &RatingsQuery,
        cached: &CachedQueryResult,
        state: &mut SyncState,
    ) {
        match cached {
            CachedQueryResult::Matched { outcome, trakt_id } => {
                if matches!(
                    query,
                    RatingsQuery::ShowById { .. } | RatingsQuery::ShowByTitle { .. }
                ) && let Some(trakt_id) = trakt_id
                {
                    self.remember_series_trakt_id(
                        plugin_id,
                        &target.item_id,
                        query,
                        trakt_id,
                        state,
                    );
                }
                self.apply_match_outcome(
                    plugin_id,
                    std::slice::from_ref(target),
                    query,
                    outcome,
                    state,
                )
                .await;
            }
            CachedQueryResult::NotFound => state.counters.skipped_not_found += 1,
        }
    }

    async fn apply_match_outcome(
        &self,
        plugin_id: &str,
        targets: &[ResolvedNfoTarget],
        query: &RatingsQuery,
        outcome: &MatchOutcome,
        state: &mut SyncState,
    ) {
        match outcome {
            MatchOutcome::Patch(patch) => {
                for target in targets {
                    self.apply_patch(plugin_id, target, query, patch, state)
                        .await;
                }
            }
            MatchOutcome::NotConfident => {
                state.counters.skipped_not_confident += targets.len() as u64;
            }
            MatchOutcome::Invalid => {
                state.counters.skipped_invalid += targets.len() as u64;
            }
        }
    }

    fn remember_series_trakt_id(
        &self,
        plugin_id: &str,
        series_id: &str,
        show_query: &RatingsQuery,
        trakt_id: &Value,
        state: &mut SyncState,
    ) {
        if let Some(stored) = state.remember_series_trakt_id(series_id, trakt_id) {
            self.record_series_trakt_id(plugin_id, series_id, show_query, &stored);
        }
    }

    fn is_item_fresh(
        &self,
        plugin_id: &str,
        item_id: &str,
        query: &RatingsQuery,
        target_path: &Path,
        file_stamp: (u64, u128),
    ) -> bool {
        if self.freshness_ttl.is_zero() {
            return false;
        }
        let cache = lock_freshness(&self.freshness);
        cache
            .items
            .get(&(plugin_id.to_owned(), item_id.to_owned()))
            .is_some_and(|entry| {
                entry.synced_at.elapsed() < self.freshness_ttl
                    && &entry.query == query
                    && entry.target_path == target_path
                    && entry.file_stamp == file_stamp
            })
    }

    fn record_item_synced(
        &self,
        plugin_id: &str,
        item_id: &str,
        query: &RatingsQuery,
        target_path: &Path,
        file_stamp: (u64, u128),
    ) {
        if self.freshness_ttl.is_zero() {
            return;
        }
        let mut cache = lock_freshness(&self.freshness);
        if cache.items.len() >= MAX_FRESHNESS_CACHE_ENTRIES {
            let ttl = self.freshness_ttl;
            cache
                .items
                .retain(|_, entry| entry.synced_at.elapsed() < ttl);
            if cache.items.len() >= MAX_FRESHNESS_CACHE_ENTRIES {
                return;
            }
        }
        cache.items.insert(
            (plugin_id.to_owned(), item_id.to_owned()),
            FreshItemEntry {
                synced_at: Instant::now(),
                query: query.clone(),
                target_path: target_path.to_path_buf(),
                file_stamp,
            },
        );
    }

    fn cached_series_trakt_id(
        &self,
        plugin_id: &str,
        series_id: &str,
        show_query: &RatingsQuery,
    ) -> Option<String> {
        if self.freshness_ttl.is_zero() {
            return None;
        }
        let cache = lock_freshness(&self.freshness);
        cache
            .series_trakt_ids
            .get(&(plugin_id.to_owned(), series_id.to_owned()))
            .filter(|entry| {
                entry.synced_at.elapsed() < self.freshness_ttl && &entry.show_query == show_query
            })
            .map(|entry| entry.trakt_id.clone())
    }

    fn record_series_trakt_id(
        &self,
        plugin_id: &str,
        series_id: &str,
        show_query: &RatingsQuery,
        trakt_id: &str,
    ) {
        if self.freshness_ttl.is_zero() {
            return;
        }
        let mut cache = lock_freshness(&self.freshness);
        if cache.series_trakt_ids.len() >= MAX_FRESHNESS_CACHE_ENTRIES {
            let ttl = self.freshness_ttl;
            cache
                .series_trakt_ids
                .retain(|_, entry| entry.synced_at.elapsed() < ttl);
            if cache.series_trakt_ids.len() >= MAX_FRESHNESS_CACHE_ENTRIES {
                return;
            }
        }
        cache.series_trakt_ids.insert(
            (plugin_id.to_owned(), series_id.to_owned()),
            FreshSeriesTraktId {
                synced_at: Instant::now(),
                show_query: show_query.clone(),
                trakt_id: trakt_id.to_owned(),
            },
        );
    }
}

fn is_valid_episode_numbers(season_number: Option<i64>, episode_number: Option<i64>) -> bool {
    season_number.is_some_and(|season| (0..=MAX_EPISODE_SEASON_NUMBER).contains(&season))
        && episode_number.is_some_and(|episode| (1..=MAX_EPISODE_NUMBER).contains(&episode))
}

async fn nfo_file_stamp(path: &Path) -> Option<(u64, u128)> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    let modified_at = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    Some((metadata.len(), modified_at))
}

impl RatingsSyncService {
    async fn call_batch(
        &self,
        plugin_id: &str,
        params: Value,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Value, RatingsSyncError> {
        let mut attempt = 0;
        loop {
            match self
                .plugins
                .call_with_timeout(
                    plugin_id,
                    RATINGS_BATCH_METHOD,
                    params.clone(),
                    self.timing.batch_timeout,
                )
                .await
            {
                Ok(value) => return Ok(value),
                Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                    ref code, ..
                })) if code.eq_ignore_ascii_case("TRAKT_NOT_CONFIGURED") => {
                    return Err(RatingsSyncError::PluginNotConfigured);
                }
                Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                    ref code, ..
                })) if code.eq_ignore_ascii_case("TRAKT_UNAUTHORIZED") => {
                    return Err(RatingsSyncError::Unauthorized);
                }
                Err(_) => {
                    if attempt >= self.timing.batch_backoff.len() {
                        return Err(RatingsSyncError::BatchFailed);
                    }
                    let delay = self.timing.batch_backoff[attempt];
                    attempt += 1;
                    tracing::warn!(
                        plugin_id,
                        attempt,
                        "ratings batch request failed; retrying after the backoff"
                    );
                    if sleep_or_shutdown(shutdown, delay).await {
                        return Err(RatingsSyncError::Cancelled);
                    }
                }
            }
        }
    }

    async fn apply_patch(
        &self,
        plugin_id: &str,
        target: &ResolvedNfoTarget,
        query: &RatingsQuery,
        patch: &RatingsNfoPatch,
        state: &mut SyncState,
    ) {
        match self
            .nfo
            .write_item_ratings_at_target_with_policy(
                &target.item_id,
                target.item_type,
                target.target_path.clone(),
                target.episode_numbers,
                patch,
                target.write_target,
            )
            .await
        {
            Ok(RatingsWriteOutcome::Written { path }) => {
                state.counters.written += 1;
                if target.write_target.is_metadata_only() {
                    state.record_written(target.refresh_path.as_deref().unwrap_or(&path));
                } else {
                    state.record_written(&path);
                }
                let stamp = nfo_file_stamp(&path).await.unwrap_or(target.file_stamp);
                self.record_item_synced(plugin_id, &target.item_id, query, &path, stamp);
            }
            Ok(RatingsWriteOutcome::Unchanged) => {
                state.counters.unchanged += 1;
                self.record_item_synced(
                    plugin_id,
                    &target.item_id,
                    query,
                    &target.target_path,
                    target.file_stamp,
                );
            }
            Ok(RatingsWriteOutcome::SkippedNoNfo) => state.counters.skipped_no_nfo += 1,
            Ok(RatingsWriteOutcome::SkippedAmbiguous) => state.counters.skipped_ambiguous += 1,
            Err(error) => {
                // One sidecar that cannot be written (concurrent edit, symlink, permissions) is a
                // failed item, not a reason to abandon the rest of the library.
                state.counters.failed += 1;
                tracing::warn!(item_id = %target.item_id, %error, "ratings sync could not write a sidecar");
            }
        }
    }

    async fn flush_if_due(&self, library_id: &str, state: &mut SyncState) {
        if state.pending_directories() >= REFRESH_FLUSH_THRESHOLD {
            self.flush_refresh(library_id, state).await;
        }
    }

    /// Refreshes every directory whose sidecar changed, grouped by library root.
    async fn flush_refresh(&self, library_id: &str, state: &mut SyncState) {
        let pending = std::mem::take(&mut state.changed_directories);
        if pending.is_empty() {
            return;
        }
        let Ok(library_id) = library_id.parse::<LibraryId>() else {
            tracing::warn!("ratings sync could not refresh a library with an invalid id");
            return;
        };
        for (root_id, directories) in pending {
            let directories = directories.into_iter().collect::<Vec<_>>();
            for chunk in directories.chunks(MAX_REFRESH_DIRECTORIES) {
                match self
                    .scan_jobs
                    .start_local_metadata_refresh(library_id, Some(&root_id), chunk)
                    .await
                {
                    Ok(accepted) => {
                        state.counters.refreshed_directories += accepted.directories as u64;
                    }
                    // An empty selection means the directories hold no indexed media file, which
                    // is the normal outcome when only sidecars changed.
                    Err(ScanJobError::NoChanges) => {}
                    Err(error) => {
                        tracing::warn!(
                            library_id = %library_id,
                            root_id = %root_id,
                            %error,
                            "ratings sync could not refresh written sidecars"
                        );
                    }
                }
            }
        }
    }
}

/// Pre-resolved sidecar NFO target carried from `prepare_page` to `apply_patch`.
#[derive(Clone, Debug)]
struct ResolvedNfoTarget {
    item_id: String,
    item_type: &'static str,
    target_path: PathBuf,
    refresh_path: Option<PathBuf>,
    write_target: crate::application::metadata_writeback::MetadataWriteTarget,
    episode_numbers: Option<(Option<i64>, Option<i64>)>,
    file_stamp: (u64, u128),
}

struct DeferredEpisode {
    series_id: String,
    target: ResolvedNfoTarget,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

/// One item waiting for a lookup.
#[derive(Clone, Debug)]
struct PendingItem {
    target: ResolvedNfoTarget,
    query: RatingsQuery,
}

/// One unique lookup inside a batch, together with every item that shares it.
#[derive(Clone, Debug)]
struct BatchEntry {
    query: RatingsQuery,
    targets: Vec<ResolvedNfoTarget>,
    store_series_id: bool,
}

#[derive(Clone, Debug)]
struct TrackedSeries {
    lookup: SeriesLookup,
    show_query: Option<RatingsQuery>,
    resolution_attempted: bool,
}

#[derive(Clone, Debug)]
enum CachedQueryResult {
    Matched {
        outcome: MatchOutcome,
        trakt_id: Option<Value>,
    },
    NotFound,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SyncPass {
    Series,
    Movie,
    Episode,
}

impl SyncPass {
    const fn item_type(self) -> &'static str {
        match self {
            Self::Series => "SERIES",
            Self::Movie => "MOVIE",
            Self::Episode => "EPISODE",
        }
    }
}

#[derive(Debug, Default)]
struct RatingsSyncCounters {
    scanned: u64,
    queried: u64,
    written: u64,
    unchanged: u64,
    skipped_fresh: u64,
    skipped_no_nfo: u64,
    skipped_no_id: u64,
    skipped_not_found: u64,
    skipped_not_confident: u64,
    skipped_ambiguous: u64,
    skipped_invalid: u64,
    failed: u64,
    refreshed_directories: u64,
    not_refreshable: u64,
}

struct SyncState {
    /// Library roots as `(id, canonical path)`.
    roots: Vec<(String, PathBuf)>,
    /// Canonicalized library root paths keyed by raw `library_roots.canonical_path`.
    root_paths: HashMap<String, PathBuf>,
    /// Series lookups keyed by the series item id, filled during the series pass.
    series: HashMap<String, TrackedSeries>,
    /// Run-scoped query result cache for cross-chunk deduplication.
    query_cache: HashMap<RatingsQuery, CachedQueryResult>,
    /// Changed NFO directories keyed by the library root they belong to.
    changed_directories: BTreeMap<String, BTreeSet<String>>,
    counters: RatingsSyncCounters,
}

impl SyncState {
    async fn new(roots: Vec<StoredLibraryRoot>) -> Self {
        let mut resolved = Vec::with_capacity(roots.len());
        let mut root_paths = HashMap::with_capacity(roots.len());
        for root in roots {
            let path = match tokio::fs::canonicalize(&root.canonical_path).await {
                Ok(path) => {
                    root_paths.insert(root.canonical_path, path.clone());
                    path
                }
                Err(_) => PathBuf::from(root.canonical_path),
            };
            resolved.push((root.id, path));
        }
        Self {
            roots: resolved,
            root_paths,
            series: HashMap::new(),
            query_cache: HashMap::new(),
            changed_directories: BTreeMap::new(),
            counters: RatingsSyncCounters::default(),
        }
    }

    fn pending_directories(&self) -> usize {
        self.changed_directories
            .values()
            .map(BTreeSet::len)
            .sum::<usize>()
    }

    fn mark_series_resolution_attempted(&mut self, series_id: &str) {
        if let Some(series) = self.series.get_mut(series_id) {
            series.resolution_attempted = true;
        }
    }

    /// Keeps the numeric Trakt id a trustworthy series lookup returned for later episode lookups.
    fn remember_series_trakt_id(&mut self, series_id: &str, trakt_id: &Value) -> Option<String> {
        let series = self.series.get_mut(series_id)?;
        series.lookup.remember_trakt_id(trakt_id);
        series.lookup.trakt_id.clone()
    }

    fn cache_query_result(&mut self, query: RatingsQuery, result: CachedQueryResult) {
        if self.query_cache.len() < MAX_RUN_QUERY_CACHE_ENTRIES {
            self.query_cache.insert(query, result);
        }
    }

    /// Records the directory of a written sidecar under the library root that contains it.
    fn record_written(&mut self, nfo_path: &Path) {
        let mut best: Option<(&str, &Path)> = None;
        for (root_id, root) in &self.roots {
            if !nfo_path.starts_with(root) {
                continue;
            }
            if best.is_none_or(|(_, best_root)| {
                root.components().count() > best_root.components().count()
            }) {
                best = Some((root_id.as_str(), root.as_path()));
            }
        }
        let Some((root_id, root)) = best else {
            self.counters.not_refreshable += 1;
            return;
        };
        match relative_directory(root, nfo_path) {
            Some(directory) => {
                self.changed_directories
                    .entry(root_id.to_owned())
                    .or_default()
                    .insert(directory);
            }
            // A sidecar directly in the library root has no relative directory to pass, and the
            // scanner rejects an empty path, so it cannot be refreshed this way.
            None => self.counters.not_refreshable += 1,
        }
    }
}

/// The directory of `nfo_path` relative to `root`, with `/` separators.
///
/// `None` means the sidecar sits directly in the root (the local-metadata refresh has no way to
/// name the root itself).
fn relative_directory(root: &Path, nfo_path: &Path) -> Option<String> {
    let parent = nfo_path.parent()?;
    let relative = parent.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

async fn sleep_or_shutdown(shutdown: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        () = tokio::time::sleep(duration) => *shutdown.borrow(),
        result = shutdown.changed() => result.is_err() || *shutdown.borrow(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn relative_directory_stays_inside_the_library_root() {
        let root = Path::new("/media/movies");
        assert_eq!(
            relative_directory(root, Path::new("/media/movies/Dune (2021)/movie.nfo")),
            Some("Dune (2021)".to_owned())
        );
        assert_eq!(
            relative_directory(
                root,
                Path::new("/media/movies/tv/Show/Season 01/episode.nfo")
            ),
            Some("tv/Show/Season 01".to_owned())
        );
        assert_eq!(
            relative_directory(root, Path::new("/media/movies/movie.nfo")),
            None,
            "the root itself has no relative path the scanner accepts"
        );
        assert_eq!(
            relative_directory(root, Path::new("/media/other/movie.nfo")),
            None
        );
    }

    #[test]
    fn written_directories_are_grouped_per_root_and_deduplicated() {
        let mut state = SyncState {
            roots: vec![
                ("root-a".to_owned(), PathBuf::from("/media/a")),
                ("root-b".to_owned(), PathBuf::from("/media/a/nested")),
            ],
            root_paths: HashMap::new(),
            series: HashMap::new(),
            query_cache: HashMap::new(),
            changed_directories: BTreeMap::new(),
            counters: RatingsSyncCounters::default(),
        };

        state.record_written(Path::new("/media/a/nested/Show/tvshow.nfo"));
        state.record_written(Path::new("/media/a/nested/Show/tvshow.nfo"));
        state.record_written(Path::new("/media/a/Movie/movie.nfo"));
        state.record_written(Path::new("/media/a/movie.nfo"));
        state.record_written(Path::new("/elsewhere/movie.nfo"));

        let root_b = state
            .changed_directories
            .get("root-b")
            .expect("the deepest root wins");
        assert_eq!(
            root_b.iter().cloned().collect::<Vec<_>>(),
            vec!["Show".to_owned()]
        );
        let root_a = state.changed_directories.get("root-a").expect("root a");
        assert_eq!(
            root_a.iter().cloned().collect::<Vec<_>>(),
            vec!["Movie".to_owned()]
        );
        assert_eq!(state.counters.not_refreshable, 2);
    }

    #[test]
    fn error_messages_never_carry_configuration_values() {
        for error in [
            RatingsSyncError::InvalidLibraryId,
            RatingsSyncError::LibraryNotFound,
            RatingsSyncError::LibraryDisabled,
            RatingsSyncError::PluginUnavailable,
            RatingsSyncError::PluginNotConfigured,
            RatingsSyncError::AlreadyActive,
            RatingsSyncError::Unauthorized,
            RatingsSyncError::BatchFailed,
            RatingsSyncError::InvalidResponse,
            RatingsSyncError::Cancelled,
        ] {
            let message = error.to_string();
            assert!(!message.contains("http"), "{message}");
            assert!(!message.is_empty());
        }
    }

    #[tokio::test]
    async fn prepare_page_batches_writeback_contexts_and_attaches_targets()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let dir = tempfile::tempdir()?;
        let config_dir = dir.path().join("config");
        let root = dir.path().join("Movies");
        for index in 0..4 {
            let folder = root.join(format!("Film {index} (2020)"));
            tokio::fs::create_dir_all(&folder).await?;
            tokio::fs::write(folder.join(format!("Film.{index}.2020.mkv")), b"video").await?;
            tokio::fs::write(
                folder.join(format!("Film.{index}.2020.nfo")),
                format!("<movie><title>Film {index}</title><rating>1.0</rating></movie>\n"),
            )
            .await?;
        }
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let items = database
            .list_ratings_sync_items(&library.id.to_string(), "MOVIE", None, 10)
            .await?;
        assert_eq!(items.len(), 4);
        for (index, item) in items.iter().enumerate() {
            sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
                .bind(json!({ "imdb": format!("tt100000{index}") }).to_string())
                .bind(&item.id)
                .execute(database.pool())
                .await?;
        }
        let page = database
            .list_ratings_sync_items(&library.id.to_string(), "MOVIE", None, 10)
            .await?;
        let roots = database.list_library_roots(&library.id.to_string()).await?;
        let mut state = SyncState::new(roots).await;
        let service = RatingsSyncService::new(
            database.clone(),
            PluginService::new_without_login_background_worker_for_test(
                database.clone(),
                config_dir,
            ),
            NfoWriteService::new(database.clone()),
            ScanJobService::new(database.clone()),
        );
        let (_tx, mut shutdown) = watch::channel(false);

        database.reset_query_count();
        let pending = service
            .prepare_page(
                SyncPass::Movie,
                "org.lux.trakt-ratings",
                false,
                &page,
                &mut state,
                &mut shutdown,
            )
            .await?;
        assert_eq!(pending.len(), 4);
        assert_eq!(
            database.query_count(),
            1,
            "prepare_page must load writeback contexts for the whole page in one batch query"
        );
        for item in &pending {
            assert!(item.target.target_path.is_file());
            assert_eq!(item.target.item_type, "MOVIE");
            assert_eq!(item.target.episode_numbers, None);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cross_chunk_dedup_lazy_series_trakt_id_and_freshness_ttl_work_end_to_end()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        use crate::{
            application::{
                libraries::LibraryService, scanner::LibraryScanner,
                schedule::DEFAULT_RATINGS_SYNC_SCHEDULE,
            },
            config::Config,
            library::LibraryKind,
        };

        const PLUGIN_ID: &str = "org.lux.trakt-ratings";
        const STUB: &str = r#"#!/bin/sh
log="$0.requests"
rating_entry() {
  printf '{"ok":true,"input":%s,"result":{"traktId":%s,"matchedBy":"%s","lowConfidence":false,"writeback":{"confident":true,"source":"trakt","rating":%s,"votes":100,"criticRating":7.5,"nfo":{"ratings":[{"name":"trakt","value":%s,"votes":100,"max":10,"default":true}],"xml":"","rating":%s,"votes":100,"criticRating":7.5}}}}' \
    "$1" "$2" "$3" "$4" "$4" "$4"
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"ratings.batch"'*)
      items=$(printf '%s' "$line" | sed -n 's/.*"items":\[\(.*\)\]}.*/\1/p')
      printf '%s\n' "$items" >> "$log"
      list=$(printf '%s' "$items" | sed 's/},{/}\
{/g')
      results=""
      while IFS= read -r item; do
        [ -n "$item" ] || continue
        case "$item" in
          *'"tmdb":"1396"'*) entry=$(rating_entry "$item" 42 tmdb 9.4) ;;
          *'"kind":"episode"'*) entry=$(rating_entry "$item" 43 episode 9.1) ;;
          *) entry=$(rating_entry "$item" 9 imdb 8.7) ;;
        esac
        if [ -z "$results" ]; then results="$entry"; else results="$results,$entry"; fi
      done <<EOF
$list
EOF
      printf '{"id":"%s","result":{"count":1,"ok":1,"failed":0,"results":[%s]}}\n' "$id" "$results"
      ;;
    *)
      printf '{"id":"%s","error":{"code":"PLUGIN_UNSUPPORTED_METHOD","message":"unsupported"}}\n' "$id"
      ;;
  esac
done
"#;

        let dir = tempfile::tempdir()?;
        let config_dir = dir.path().join("config");
        let shows_root = dir.path().join("Shows");
        let season_dir = shows_root.join("No Tvshow Nfo (2008)").join("Season 01");
        tokio::fs::create_dir_all(&season_dir).await?;
        for ep in 1..=2 {
            tokio::fs::write(season_dir.join(format!("Show.S01E0{ep}.mkv")), b"video").await?;
            tokio::fs::write(
                season_dir.join(format!("Show.S01E0{ep}.nfo")),
                format!(
                    "<episodedetails>\n  <title>Ep {ep}</title>\n  <season>1</season>\n  <episode>{ep}</episode>\n  <rating>1.0</rating>\n</episodedetails>\n"
                ),
            )
            .await?;
        }
        // Deliberately NO `tvshow.nfo` under `No Tvshow Nfo (2008)`!

        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(library.id, shows_root.to_str().ok_or("utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;
        sqlx::query(
            "UPDATE media_items SET provider_ids_json = ?, production_year = 2008
             WHERE library_id = ? AND item_type = 'SERIES'",
        )
        .bind(json!({ "tmdb": "1396" }).to_string())
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Trakt ratings",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "MEDIA",
                "capabilities": [],
                "configFields": [
                    {"key": "clientId", "label": "Client id", "type": "text", "required": true},
                    {"key": "libraryIds", "label": "Libraries", "type": "select", "multiple": true, "optionsSource": "media-libraries", "defaultValue": []},
                    {"key": "schedule", "label": "Schedule", "type": "text", "required": true, "defaultValue": DEFAULT_RATINGS_SYNC_SCHEDULE}
                ],
                "scheduledTasks": [{
                    "taskType": "RATINGS_SYNC",
                    "ownerType": "LIBRARY",
                    "name": "Ratings sync",
                    "description": "Write Trakt ratings to existing NFO sidecars.",
                    "ownerConfigKey": "libraryIds",
                    "scheduleConfigKey": "schedule",
                    "defaultSchedule": DEFAULT_RATINGS_SYNC_SCHEDULE,
                    "requiredConfigKeys": ["clientId", "libraryIds"],
                    "resourceLimit": {}
                }],
                "permissions": {"network": ["trakt.tv"], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;
        let entrypoint = plugin_dir.join("binaries/plugin");
        tokio::fs::write(&entrypoint, STUB).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::create_dir_all(config_dir.join("plugin-config")).await?;
        tokio::fs::write(
            config_dir.join(format!("plugin-config/{PLUGIN_ID}.json")),
            serde_json::to_vec(&json!({
                "clientId": "test-client",
                "libraryIds": [library.id.to_string()],
                "schedule": DEFAULT_RATINGS_SYNC_SCHEDULE
            }))?,
        )
        .await?;
        let plugins = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        plugins.install(PLUGIN_ID).await?;

        let service = RatingsSyncService::new(
            database.clone(),
            plugins,
            NfoWriteService::new(database.clone()),
            ScanJobService::new(database.clone()),
        )
        .with_timing(RatingsSyncTiming {
            batch_timeout: Duration::from_secs(20),
            batch_backoff: [Duration::from_millis(10), Duration::from_millis(10)],
            rate_limit_delay: Duration::from_millis(10),
        })
        .with_freshness_ttl(Duration::from_secs(3600));

        // 1. Lazy series `trakt_id` resolution: Pass 1 skips series (no `tvshow.nfo`), Pass 3
        //    lazily resolves `traktId = 42` once and writes both episode NFOs.
        service.start(&library.id.to_string(), PLUGIN_ID).await?;
        assert!(service.wait_for_idle(Duration::from_secs(20)).await);
        for ep in 1..=2 {
            let content =
                tokio::fs::read_to_string(season_dir.join(format!("Show.S01E0{ep}.nfo"))).await?;
            assert!(
                content.contains("<rating>9.1</rating>"),
                "episode {ep} must receive rating via lazily resolved series traktId: {content}"
            );
        }
        assert!(
            !shows_root.join("No Tvshow Nfo (2008)/tvshow.nfo").exists(),
            "lazy series lookup must never create tvshow.nfo"
        );
        let requests_log = plugin_dir.join("binaries/plugin.requests");
        let after_first = tokio::fs::read_to_string(&requests_log).await?;
        assert_eq!(
            after_first.matches(r#""tmdb":"1396""#).count(),
            1,
            "parent series must be lazily queried exactly once: {after_first}"
        );
        assert!(after_first.contains(r#""show":"42""#));

        // 2. Repeated automatic run within freshness TTL skips unchanged episodes (0 new plugin
        //    requests).
        service.start(&library.id.to_string(), PLUGIN_ID).await?;
        assert!(service.wait_for_idle(Duration::from_secs(20)).await);
        let after_second = tokio::fs::read_to_string(&requests_log).await?;
        assert_eq!(
            after_second, after_first,
            "fresh automatic rerun must skip unchanged items without hitting the plugin"
        );

        // 3. Manual / forced run bypasses freshness TTL and queries immediately.
        service
            .start_forced(&library.id.to_string(), PLUGIN_ID)
            .await?;
        assert!(service.wait_for_idle(Duration::from_secs(20)).await);
        let after_forced = tokio::fs::read_to_string(&requests_log).await?;
        assert!(
            after_forced.len() > after_second.len(),
            "forced run must bypass the freshness TTL"
        );

        // 4. Cross-chunk deduplication reuses run-scoped `query_cache` across separate batches.
        let roots = database.list_library_roots(&library.id.to_string()).await?;
        let mut state = SyncState::new(roots).await;
        let ep1_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items
             WHERE library_id = ? AND item_type = 'EPISODE' AND episode_number = 1",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        let ep1_path = season_dir.join("Show.S01E01.nfo");
        let ep1_stamp = nfo_file_stamp(&ep1_path).await.unwrap_or((0, 0));
        let query = RatingsQuery::MovieById {
            imdb: "tt9999001".to_owned(),
        };
        let make_pending = || PendingItem {
            target: ResolvedNfoTarget {
                item_id: ep1_id.clone(),
                item_type: "EPISODE",
                target_path: ep1_path.clone(),
                refresh_path: Some(ep1_path.clone()),
                write_target: crate::application::metadata_writeback::MetadataWriteTarget::MediaDir,
                episode_numbers: Some((Some(1), Some(1))),
                file_stamp: ep1_stamp,
            },
            query: query.clone(),
        };
        let (_tx, mut shutdown) = watch::channel(false);
        let mut retry = VecDeque::new();
        let mut chunk_one = VecDeque::new();
        chunk_one.push_back(make_pending());
        service
            .send_batches(
                PLUGIN_ID,
                chunk_one,
                &mut state,
                &mut shutdown,
                &mut retry,
                true,
            )
            .await?;
        assert_eq!(state.counters.queried, 1);
        assert_eq!(state.counters.written, 1);

        let mut chunk_two = VecDeque::new();
        chunk_two.push_back(make_pending());
        service
            .send_batches(
                PLUGIN_ID,
                chunk_two,
                &mut state,
                &mut shutdown,
                &mut retry,
                true,
            )
            .await?;
        assert_eq!(
            state.counters.queried, 1,
            "second chunk with duplicate RatingsQuery must hit run-scoped query_cache"
        );
        assert_eq!(state.counters.unchanged, 1);
        Ok(())
    }
}
