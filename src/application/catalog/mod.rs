use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    ops::Deref,
    path::Path,
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{Mutex, Notify, mpsc};

use crate::{
    application::access::{AccessError, AccessPrincipal, MediaAccessService},
    application::catalog_read_model::{catalog_items_consumer, user_series_next_consumer},
    application::recommendations::{
        RECOMMENDATION_CANDIDATE_POOL, RECOMMENDATION_CANDIDATE_POOL_PER_TYPE,
        RECOMMENDATION_COOLDOWN_BATCHES, RECOMMENDATION_FEATURED_LIMIT,
        RECOMMENDATION_RECENT_ARRIVAL_POOL, RECOMMENDATION_RECENT_ARRIVAL_WINDOW_SECONDS,
        RecommendationCandidate, current_recommendation_batch_key,
        daily_recommendation_items_with_cooldown, recommendation_library_scope_key,
    },
    storage::{
        CatalogExtraFilter, CatalogFilterQuery, CatalogSearchQuery,
        CatalogSort as StorageCatalogSort, Database, GLOBAL_COLLECTION_LIBRARY_ID, MediaFacetKind,
        RecentByLibraryReadModelQuery, RecentReadModelQuery, ResumeItemsQuery, ResumePointerQuery,
        ResumeThresholds, StorageError, StoredCatalogDetail, StoredCatalogRow,
        StoredMediaCertification, StoredMediaChapter, StoredMediaFacet, UserContentRestrictions,
        WatchHistoryQuery,
    },
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CatalogFilter {
    pub item_types: Vec<String>,
    pub excluded_item_types: Vec<String>,
    pub item_ids: Option<Vec<String>>,
    pub person_id: Option<String>,
    pub media_source_ids: Option<Vec<String>>,
    pub provider_id_equals: Option<Vec<(String, String)>>,
    pub years: Vec<i64>,
    /// Lower-cased genre keys (any-of), matched against `media_item_facets`.
    pub genre_keys: Vec<String>,
    pub studio_keys: Vec<String>,
    /// Lower-cased tag keys (any-of), matched against `media_item_facets` (`kind = 'TAG'`).
    pub tag_keys: Vec<String>,
    /// Upper-cased normalized certification codes (any-of), matched against
    /// `media_content_restriction_index.certification_code`.
    pub official_ratings: Vec<String>,
    /// Emby `PersonIds` (any-of), resolved across compact and legacy person credit tables.
    pub person_ids: Vec<String>,
    /// Lower-cased Emby `Person` names (any-of).
    pub person_names: Vec<String>,
    /// Emby `NameStartsWith` prefix (`#` matches non-ASCII A–Z initials).
    pub name_starts_with: Option<String>,
    /// Emby `NameStartsWithOrGreater` inclusive lower bound on normalized sort title.
    pub name_starts_with_or_greater: Option<String>,
    /// Emby `NameLessThan` exclusive upper bound on normalized sort title.
    pub name_less_than: Option<String>,
    pub is_played: Option<bool>,
    pub is_favorite: Option<bool>,
    /// Emby `Filters=IsResumable`: keep what the continue-watching list would offer the user.
    pub is_resumable: bool,
    pub min_date_last_saved: Option<i64>,
    pub metadata_pending: bool,
    pub sort_by: CatalogSort,
    pub descending: bool,
    pub include_total: bool,
}

impl Default for CatalogFilter {
    fn default() -> Self {
        Self {
            item_types: Vec::new(),
            excluded_item_types: Vec::new(),
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: Vec::new(),
            genre_keys: Vec::new(),
            studio_keys: Vec::new(),
            tag_keys: Vec::new(),
            official_ratings: Vec::new(),
            person_ids: Vec::new(),
            person_names: Vec::new(),
            name_starts_with: None,
            name_starts_with_or_greater: None,
            name_less_than: None,
            is_played: None,
            is_favorite: None,
            is_resumable: false,
            min_date_last_saved: None,
            metadata_pending: false,
            sort_by: CatalogSort::default(),
            descending: false,
            include_total: true,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CatalogParentScope {
    Root,
    Item(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum CatalogSort {
    #[default]
    Name,
    SortName,
    DateCreated,
    PremiereDate,
    ProductionYear,
    Rating,
}

#[derive(Clone)]
pub struct CatalogService {
    database: Database,
    access: MediaAccessService,
    library_page_cache: Arc<LibraryPageCache>,
    search_flights: Arc<SearchFlightRegistry>,
    recommendation_compute_lock: Arc<Mutex<()>>,
    read_model_mode: ReadModelMode,
    /// Set once the full rebuild watermark exists: the `on` paths must never read a half-built
    /// derived table (the incremental consumer has the same gate).
    read_model_ready: Arc<AtomicBool>,
}

/// Read-model rollout switch.
///
/// `on` is the default: the derived tables are maintained incrementally (`catalog_items_incremental@1`)
/// so scans, metadata updates, deletions and merges reach the read paths within about a second.
/// `off` keeps the authoritative queries, `shadow` serves the authoritative page while comparing the
/// derived page and logging the difference (`LUX_READ_MODEL_MODE=off|shadow|on`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadModelMode {
    Off,
    Shadow,
    On,
}

impl ReadModelMode {
    pub fn parse(configured: Option<&str>) -> Self {
        match configured
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" => Self::Off,
            "shadow" => Self::Shadow,
            _ => Self::On,
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("LUX_READ_MODEL_MODE").ok().as_deref())
    }

    /// Compact form for the shared atomic the library page cache keeps next to its owner.
    fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Shadow => 1,
            Self::On => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            2 => Self::On,
            1 => Self::Shadow,
            _ => Self::Off,
        }
    }
}

const LIBRARY_PAGE_CACHE_TTL: Duration = Duration::from_secs(15);
const LIBRARY_PAGE_REFRESH_DEBOUNCE: Duration = Duration::from_secs(5);
const LIBRARY_PAGE_ACTIVE_WARM_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_LIBRARY_PAGE_CACHE_ENTRIES: usize = 256;
/// Upper bound on estimated heap bytes held across cached library pages. Emby pages can carry up
/// to 1,000 full items with per-stream `details_json`, so an entry count cap alone is not enough.
const MAX_LIBRARY_PAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
// Cold pages are refreshed on demand; the background worker keeps only hot pages warm.
const MAX_LIBRARY_PAGE_REFRESH_ENTRIES: usize = 16;
const MAX_SEARCH_FLIGHTS: usize = 256;
const DEFAULT_SEARCH_ITEM_TYPES: [&str; 2] = ["MOVIE", "SERIES"];
/// Item kinds that can carry playback progress, so the watch history only lists playable leaves.
const WATCH_HISTORY_ITEM_TYPES: [&str; 3] = ["MOVIE", "EPISODE", "VIDEO"];

/// Server-side upper bound for one tag page.
///
/// The Lux tags endpoint uses this cap directly (`GET /api/v1/tags` accepts `pageSize` in
/// `1..=TAGS_MAX_PAGE_LIMIT`), so 1000 is the effective page size of that route. The clamp below
/// only protects a caller that skips its own validation and keeps the service entry point
/// bounded.
pub(crate) const TAGS_MAX_PAGE_LIMIT: i64 = 1_000;

/// Keeps a tag page request inside `0..=TAGS_MAX_PAGE_LIMIT`.
///
/// Clamped instead of asserted: an out-of-range value from a caller that skipped its own
/// validation costs a bounded query and a short page, never a panic in a request path.
pub(crate) fn clamped_tags_page_limit(limit: i64) -> i64 {
    limit.clamp(0, TAGS_MAX_PAGE_LIMIT)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SearchFlightKey {
    /// Only populated when user-specific content restrictions apply; unrestricted searches with the
    /// same effective library set coalesce across users.
    scoped_user_id: Option<String>,
    library_ids: Option<Vec<String>>,
    parent_item_id: Option<String>,
    query: String,
    like_query: String,
    item_types: Vec<String>,
    content_restriction_version: Option<i64>,
    offset: i64,
    limit: i64,
    include_total: bool,
}

/// Optional scope narrowing a catalog search to a single library or a parent container subtree.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum CatalogSearchScope {
    #[default]
    AllAccessible,
    Library(String),
    ParentItem(String),
}

struct SearchFlight {
    result: Mutex<Option<Arc<CatalogPage>>>,
    completed: AtomicBool,
    notify: Notify,
}

struct SearchFlightRegistry {
    flights: StdMutex<HashMap<SearchFlightKey, Arc<SearchFlight>>>,
}

struct SearchFlightLeaderGuard {
    registry: Weak<SearchFlightRegistry>,
    key: SearchFlightKey,
    flight: Arc<SearchFlight>,
}

impl Drop for SearchFlightLeaderGuard {
    fn drop(&mut self) {
        if !self.flight.completed.swap(true, Ordering::AcqRel) {
            if let Some(registry) = self.registry.upgrade() {
                let mut flights = registry
                    .flights
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if flights
                    .get(&self.key)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
                {
                    flights.remove(&self.key);
                }
            }
            self.flight.notify.notify_waiters();
        }
    }
}

#[derive(Clone)]
struct SearchFlightLeader {
    guard: Arc<SearchFlightLeaderGuard>,
}

impl Deref for SearchFlightLeader {
    type Target = Arc<SearchFlight>;

    fn deref(&self) -> &Self::Target {
        &self.guard.flight
    }
}

enum SearchFlightHandle {
    Leader(SearchFlightLeader),
    Waiter(Arc<SearchFlight>),
    Bypass,
}

impl SearchFlightRegistry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            flights: StdMutex::new(HashMap::new()),
        })
    }

    async fn begin(
        self: &Arc<Self>,
        key: SearchFlightKey,
    ) -> (SearchFlightKey, SearchFlightHandle) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flight) = flights.get(&key) {
            return (key, SearchFlightHandle::Waiter(flight.clone()));
        }
        if flights.len() >= MAX_SEARCH_FLIGHTS {
            return (key, SearchFlightHandle::Bypass);
        }
        let flight = Arc::new(SearchFlight {
            result: Mutex::new(None),
            completed: AtomicBool::new(false),
            notify: Notify::new(),
        });
        flights.insert(key.clone(), flight.clone());
        let leader = SearchFlightLeader {
            guard: Arc::new(SearchFlightLeaderGuard {
                registry: Arc::downgrade(self),
                key: key.clone(),
                flight,
            }),
        };
        (key, SearchFlightHandle::Leader(leader))
    }

    async fn finish(
        &self,
        key: &SearchFlightKey,
        flight: &Arc<SearchFlight>,
        page: Option<Arc<CatalogPage>>,
    ) {
        *flight.result.lock().await = page;
        flight.completed.store(true, Ordering::Release);
        {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flights
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, flight))
            {
                flights.remove(key);
            }
        }
        flight.notify.notify_waiters();
    }
}

impl SearchFlight {
    async fn wait(&self) -> Option<Arc<CatalogPage>> {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.completed.load(Ordering::Acquire) {
            return self.result.lock().await.clone();
        }
        notified.await;
        self.result.lock().await.clone()
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct LibraryPageCacheKey {
    /// Only populated when the page depends on user state (`is_played`, `is_favorite`,
    /// `is_resumable`) or per-user content restrictions. Unrestricted pages are already gated by
    /// `can_view_library` before cache lookup, so authorized users share one cached `Arc<CatalogPage>`.
    scoped_user_id: Option<String>,
    library_id: String,
    filter: CatalogFilter,
    parent_scope: Option<CatalogParentScope>,
    offset: i64,
    limit: i64,
    content_restriction_version: Option<i64>,
    /// Cached pages differ by DTO projection: a card page is cached without stream rows, so it
    /// must never be served to a full-projection request.
    projection: CatalogItemProjection,
}

impl LibraryPageCacheKey {
    fn from_request(request: &LibraryPageRequest) -> Self {
        let is_user_scoped = request.filter.is_played.is_some()
            || request.filter.is_favorite.is_some()
            || request.filter.is_resumable
            || request.content_restrictions.is_some();
        Self {
            scoped_user_id: is_user_scoped.then(|| request.principal.user_id_string()),
            library_id: request.library_id.clone(),
            filter: request.filter.clone(),
            parent_scope: request.parent_scope.clone(),
            offset: request.offset,
            limit: request.limit,
            content_restriction_version: request
                .content_restrictions
                .as_ref()
                .map(|restrictions| restrictions.version),
            projection: request.projection,
        }
    }
}

#[derive(Clone)]
struct LibraryPageRequest {
    principal: AccessPrincipal,
    library_id: String,
    filter: CatalogFilter,
    parent_scope: Option<CatalogParentScope>,
    offset: i64,
    limit: i64,
    content_restrictions: Option<UserContentRestrictions>,
    projection: CatalogItemProjection,
}

struct CachedLibraryPage {
    generation: u64,
    refreshed_at: Instant,
    page: Arc<CatalogPage>,
}

struct LibraryPageCacheEntry {
    request: LibraryPageRequest,
    value: Mutex<Option<CachedLibraryPage>>,
    compute_lock: Mutex<()>,
    /// Monotonic nanoseconds elapsed since `LibraryPageCache::created_at` at last access.
    last_accessed_ns: AtomicU64,
    estimated_bytes: AtomicUsize,
}

impl LibraryPageCacheEntry {
    fn touch(&self, now_ns: u64) {
        self.last_accessed_ns.store(now_ns, Ordering::Relaxed);
    }

    fn last_accessed_ns(&self) -> u64 {
        self.last_accessed_ns.load(Ordering::Relaxed)
    }
}

struct LibraryPageCache {
    created_at: Instant,
    generation: AtomicU64,
    entries: Mutex<HashMap<LibraryPageCacheKey, Arc<LibraryPageCacheEntry>>>,
    total_bytes: AtomicUsize,
    max_bytes: AtomicUsize,
    refresh_tx: mpsc::Sender<()>,
    refresh_pending: AtomicBool,
    /// The warm-up runs on its own [`CatalogService`], so the cache keeps the pieces it needs to
    /// build that service with the owner's current configuration.
    database: Database,
    access: MediaAccessService,
    search_flights: Arc<SearchFlightRegistry>,
    read_model_ready: Arc<AtomicBool>,
    /// The owner's read-model switch, as registered by [`CatalogService::with_read_model_mode`].
    ///
    /// The cache is shared through an `Arc`, so the last call wins for every handle of the same
    /// service tree — which is what the app wiring does once at startup.
    read_model_mode: AtomicU8,
}

impl LibraryPageCache {
    fn new(
        database: Database,
        access: MediaAccessService,
        search_flights: Arc<SearchFlightRegistry>,
        read_model_ready: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let cache = Arc::new(Self {
            created_at: Instant::now(),
            generation: AtomicU64::new(0),
            entries: Mutex::new(HashMap::new()),
            total_bytes: AtomicUsize::new(0),
            max_bytes: AtomicUsize::new(MAX_LIBRARY_PAGE_CACHE_BYTES),
            refresh_tx,
            refresh_pending: AtomicBool::new(false),
            database,
            access,
            search_flights,
            read_model_ready,
            read_model_mode: AtomicU8::new(ReadModelMode::Off.as_u8()),
        });
        let worker_cache = Arc::downgrade(&cache);
        tokio::spawn(async move {
            while refresh_rx.recv().await.is_some() {
                while let Ok(Some(())) =
                    tokio::time::timeout(LIBRARY_PAGE_REFRESH_DEBOUNCE, refresh_rx.recv()).await
                {
                }
                let Some(cache) = worker_cache.upgrade() else {
                    break;
                };
                cache.refresh_pending.store(false, Ordering::Release);
                cache.refresh_all().await;
            }
        });
        cache
    }

    #[cfg(test)]
    fn set_max_bytes_for_tests(&self, max_bytes: usize) {
        self.max_bytes.store(max_bytes, Ordering::Release);
    }

    #[cfg(test)]
    async fn cached_entry_count(&self) -> usize {
        self.entries.lock().await.len()
    }

    #[cfg(test)]
    fn cached_total_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Acquire)
    }

    /// Recompute the hot entries with a service built from the cache's own configuration.
    ///
    /// The worker used to build that service inline, which is how its read-model mode drifted
    /// away from the owning service's (see `refresh_read_model_mode`).
    async fn refresh_all(self: &Arc<Self>) {
        let service = CatalogService {
            database: self.database.clone(),
            access: self.access.clone(),
            library_page_cache: self.clone(),
            search_flights: self.search_flights.clone(),
            recommendation_compute_lock: Arc::new(Mutex::new(())),
            read_model_mode: self.refresh_read_model_mode(),
            read_model_ready: self.read_model_ready.clone(),
        };
        self.refresh_entries(&service).await;
    }

    fn set_read_model_mode(&self, mode: ReadModelMode) {
        self.read_model_mode.store(mode.as_u8(), Ordering::Release);
    }

    /// The read-model mode the warm-up runs with.
    ///
    /// `on` and `off` are taken as-is so a warm page has the same source as the request path that
    /// will read it. `shadow` is deliberately downgraded to `off`: shadow serves exactly the
    /// authoritative page `off` serves, and only adds the comparison query plus the mismatch log.
    /// A warm-up result is never compared by anyone, so running shadow here would pay a second
    /// page query per warmed entry for a log line about a page that is then thrown away.
    fn refresh_read_model_mode(&self) -> ReadModelMode {
        match ReadModelMode::from_u8(self.read_model_mode.load(Ordering::Acquire)) {
            ReadModelMode::Shadow => ReadModelMode::Off,
            mode => mode,
        }
    }

    fn now_offset_ns(&self) -> u64 {
        u64::try_from(self.created_at.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn evict_one_lru(
        &self,
        entries: &mut HashMap<LibraryPageCacheKey, Arc<LibraryPageCacheEntry>>,
        protect: Option<&LibraryPageCacheKey>,
    ) -> bool {
        let victim = entries
            .iter()
            .filter(|(candidate_key, _)| {
                protect.is_none_or(|protected| *candidate_key != protected)
            })
            .min_by_key(|(_, candidate)| candidate.last_accessed_ns())
            .map(|(candidate_key, _)| candidate_key.clone());
        let Some(victim_key) = victim else {
            return false;
        };
        if let Some(removed) = entries.remove(&victim_key) {
            let released = removed.estimated_bytes.swap(0, Ordering::AcqRel);
            self.total_bytes.fetch_sub(released, Ordering::AcqRel);
            return true;
        }
        false
    }

    async fn record_entry_bytes(
        &self,
        key: &LibraryPageCacheKey,
        entry: &Arc<LibraryPageCacheEntry>,
        new_bytes: usize,
    ) {
        let mut entries = self.entries.lock().await;
        let is_current = entries
            .get(key)
            .is_some_and(|stored| Arc::ptr_eq(stored, entry));
        if !is_current {
            return;
        }
        let previous = entry.estimated_bytes.swap(new_bytes, Ordering::AcqRel);
        if new_bytes >= previous {
            self.total_bytes
                .fetch_add(new_bytes - previous, Ordering::AcqRel);
        } else {
            self.total_bytes
                .fetch_sub(previous - new_bytes, Ordering::AcqRel);
        }
        let max_bytes = self.max_bytes.load(Ordering::Acquire);
        while (entries.len() > MAX_LIBRARY_PAGE_CACHE_ENTRIES
            || self.total_bytes.load(Ordering::Acquire) > max_bytes)
            && entries.len() > 1
            && self.evict_one_lru(&mut entries, Some(key))
        {}
    }

    async fn entry(
        &self,
        key: LibraryPageCacheKey,
        request: LibraryPageRequest,
    ) -> Arc<LibraryPageCacheEntry> {
        let mut entries = self.entries.lock().await;
        if !entries.contains_key(&key) {
            while entries.len() >= MAX_LIBRARY_PAGE_CACHE_ENTRIES
                && self.evict_one_lru(&mut entries, None)
            {}
        }
        let now_ns = self.now_offset_ns();
        entries
            .entry(key)
            .or_insert_with(|| {
                Arc::new(LibraryPageCacheEntry {
                    request,
                    value: Mutex::new(None),
                    compute_lock: Mutex::new(()),
                    last_accessed_ns: AtomicU64::new(now_ns),
                    estimated_bytes: AtomicUsize::new(0),
                })
            })
            .clone()
    }

    fn schedule_refresh(&self) {
        if self.refresh_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.refresh_tx.try_send(()).is_err() {
            self.refresh_pending.store(false, Ordering::Release);
        }
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.schedule_refresh();
    }

    async fn get_or_load(
        &self,
        service: &CatalogService,
        request: LibraryPageRequest,
    ) -> Result<Arc<CatalogPage>, CatalogError> {
        let key = LibraryPageCacheKey::from_request(&request);
        let entry = self.entry(key.clone(), request).await;
        entry.touch(self.now_offset_ns());
        let generation = self.generation.load(Ordering::Acquire);
        {
            let cached = entry.value.lock().await;
            if let Some(cached) = cached.as_ref() {
                if cached.generation != generation
                    || cached.refreshed_at.elapsed() >= LIBRARY_PAGE_CACHE_TTL
                {
                    self.schedule_refresh();
                }
                return Ok(Arc::clone(&cached.page));
            }
        }

        let _compute_guard = entry.compute_lock.lock().await;
        let generation = self.generation.load(Ordering::Acquire);
        {
            let cached = entry.value.lock().await;
            if let Some(cached) = cached.as_ref() {
                if cached.generation != generation
                    || cached.refreshed_at.elapsed() >= LIBRARY_PAGE_CACHE_TTL
                {
                    self.schedule_refresh();
                }
                return Ok(Arc::clone(&cached.page));
            }
        }

        let page = Arc::new(service.load_library_page(&entry.request).await?);
        let estimated_bytes = estimate_catalog_page_bytes(&page);
        *entry.value.lock().await = Some(CachedLibraryPage {
            generation,
            refreshed_at: Instant::now(),
            page: Arc::clone(&page),
        });
        self.record_entry_bytes(&key, &entry, estimated_bytes).await;
        Ok(page)
    }

    async fn refresh_entries(&self, service: &CatalogService) {
        self.refresh_entries_with_window(service, LIBRARY_PAGE_ACTIVE_WARM_WINDOW)
            .await;
    }

    async fn refresh_entries_with_window(
        &self,
        service: &CatalogService,
        active_warm_window: Duration,
    ) {
        let entries = self
            .entries
            .lock()
            .await
            .iter()
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect::<Vec<_>>();
        let generation = self.generation.load(Ordering::Acquire);
        let now_ns = self.now_offset_ns();
        let active_window_ns = u64::try_from(active_warm_window.as_nanos()).unwrap_or(u64::MAX);
        let mut recently_accessed = Vec::new();
        for (key, entry) in entries {
            let accessed_ns = entry.last_accessed_ns();
            if now_ns.saturating_sub(accessed_ns) <= active_window_ns {
                recently_accessed.push((accessed_ns, (key, entry)));
            } else if let Ok(_compute_guard) = entry.compute_lock.try_lock() {
                let mut cached = entry.value.lock().await;
                if cached.as_ref().is_some_and(|snapshot| {
                    snapshot.generation != generation
                        || snapshot.refreshed_at.elapsed() >= LIBRARY_PAGE_CACHE_TTL
                }) {
                    *cached = None;
                    let released = entry.estimated_bytes.swap(0, Ordering::AcqRel);
                    self.total_bytes.fetch_sub(released, Ordering::AcqRel);
                }
            }
        }
        let entries = take_recent_entries(recently_accessed, MAX_LIBRARY_PAGE_REFRESH_ENTRIES);
        for (key, entry) in entries {
            let Ok(_compute_guard) = entry.compute_lock.try_lock() else {
                continue;
            };
            let generation = self.generation.load(Ordering::Acquire);
            let cached = entry.value.lock().await;
            if cached.as_ref().is_some_and(|cached| {
                cached.generation == generation
                    && cached.refreshed_at.elapsed() < LIBRARY_PAGE_CACHE_TTL
            }) {
                continue;
            }
            drop(cached);
            match service.load_library_page(&entry.request).await {
                Ok(page) if self.generation.load(Ordering::Acquire) == generation => {
                    let page = Arc::new(page);
                    let estimated_bytes = estimate_catalog_page_bytes(&page);
                    *entry.value.lock().await = Some(CachedLibraryPage {
                        generation,
                        refreshed_at: Instant::now(),
                        page,
                    });
                    self.record_entry_bytes(&key, &entry, estimated_bytes).await;
                }
                Ok(_) => self.schedule_refresh(),
                Err(error) => tracing::debug!(%error, "library page cache refresh failed"),
            }
        }
    }
}

fn estimate_option_str_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

fn estimate_json_value_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            std::mem::size_of::<serde_json::Value>()
        }
        serde_json::Value::String(text) => {
            std::mem::size_of::<serde_json::Value>().saturating_add(text.len())
        }
        serde_json::Value::Array(items) => items
            .iter()
            .fold(std::mem::size_of::<serde_json::Value>(), |total, item| {
                total.saturating_add(estimate_json_value_bytes(item))
            }),
        serde_json::Value::Object(map) => map.iter().fold(
            std::mem::size_of::<serde_json::Value>(),
            |total, (key, item)| {
                total
                    .saturating_add(key.len())
                    .saturating_add(estimate_json_value_bytes(item))
            },
        ),
    }
}

fn estimate_catalog_page_bytes(page: &CatalogPage) -> usize {
    let mut bytes = std::mem::size_of::<CatalogPage>();
    for item in &page.items {
        bytes = bytes
            .saturating_add(std::mem::size_of::<CatalogItem>())
            .saturating_add(item.id.len())
            .saturating_add(item.library_id.len())
            .saturating_add(item.item_type.len())
            .saturating_add(estimate_option_str_bytes(&item.parent_id))
            .saturating_add(estimate_option_str_bytes(&item.series_id))
            .saturating_add(estimate_option_str_bytes(&item.series_name))
            .saturating_add(item.title.len())
            .saturating_add(item.sort_title.len())
            .saturating_add(estimate_option_str_bytes(&item.original_title))
            .saturating_add(estimate_option_str_bytes(&item.overview))
            .saturating_add(estimate_option_str_bytes(&item.premiere_date))
            .saturating_add(estimate_option_str_bytes(&item.last_air_date))
            .saturating_add(estimate_option_str_bytes(&item.status))
            .saturating_add(estimate_option_str_bytes(&item.original_language))
            .saturating_add(estimate_option_str_bytes(&item.rating_source))
            .saturating_add(estimate_option_str_bytes(&item.poster_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.series_primary_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.series_logo_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.series_thumb_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.fanart_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.thumb_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.logo_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.banner_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.disc_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.art_image_tag))
            .saturating_add(estimate_option_str_bytes(&item.wallpaper_image_tag));
        for (provider, id) in &item.provider_ids {
            bytes = bytes
                .saturating_add(provider.len())
                .saturating_add(id.len())
                .saturating_add(48);
        }
        for tag in item
            .series_fanart_image_tags
            .iter()
            .chain(item.fanart_image_tags.iter())
        {
            bytes = bytes
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(tag.len());
        }
        for source in &item.media_sources {
            bytes = bytes
                .saturating_add(std::mem::size_of::<CatalogSource>())
                .saturating_add(source.id.len())
                .saturating_add(source.source_kind.len())
                .saturating_add(estimate_option_str_bytes(&source.file_name))
                .saturating_add(estimate_option_str_bytes(&source.container))
                .saturating_add(estimate_option_str_bytes(&source.external_url))
                .saturating_add(estimate_option_str_bytes(&source.edition_name))
                .saturating_add(estimate_option_str_bytes(&source.quality_label))
                .saturating_add(source.probe_status.len());
            for stream in &source.streams {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<CatalogStream>())
                    .saturating_add(stream.stream_type.len())
                    .saturating_add(estimate_option_str_bytes(&stream.codec))
                    .saturating_add(estimate_option_str_bytes(&stream.language))
                    .saturating_add(estimate_option_str_bytes(&stream.title));
                for (key, value) in &stream.details {
                    bytes = bytes
                        .saturating_add(key.len())
                        .saturating_add(estimate_json_value_bytes(value))
                        .saturating_add(48);
                }
            }
            for chapter in &source.chapters {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<CatalogChapter>())
                    .saturating_add(estimate_option_str_bytes(&chapter.name))
                    .saturating_add(chapter.marker_type.len());
            }
        }
    }
    bytes
}

fn take_recent_entries<K: Ord, T>(mut entries: Vec<(K, T)>, limit: usize) -> Vec<T> {
    entries.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
    entries
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CatalogItemCounts {
    pub movie_count: i64,
    pub series_count: i64,
    pub video_count: i64,
    pub episode_count: i64,
    pub box_set_count: i64,
    pub item_count: i64,
}

pub fn normalize_search_query(value: &str) -> Option<String> {
    let tokens = value
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        return None;
    }
    // A multi-word search should narrow results to items containing every
    // token. The LIKE fallback already treats the full input as a phrase;
    // keeping FTS on the same AND semantics prevents broad matches such as
    // "Reference Movie 40" from returning every title containing "Movie".
    Some(tokens.join(" AND "))
}

pub fn normalize_search_like_query(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    // The SQL side declares `ESCAPE '!'`, which is portable across SQLite and PostgreSQL
    // (a backslash is a plain character in SQLite LIKE).
    let escaped = value
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_");
    Some(format!("%{escaped}%"))
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
    pub has_next: bool,
    pub total_included: bool,
}

impl CatalogPage {
    pub fn new(items: Vec<CatalogItem>, total: i64, offset: i64, limit: i64) -> Self {
        let has_next = offset.saturating_add(items.len() as i64) < total;
        Self {
            items,
            total,
            offset,
            limit,
            has_next,
            total_included: true,
        }
    }

    pub fn without_total(items: Vec<CatalogItem>, offset: i64, limit: i64, has_next: bool) -> Self {
        Self {
            items,
            total: 0,
            offset,
            limit,
            has_next,
            total_included: false,
        }
    }
}

/// Which catalogue item DTO a list response needs.
///
/// `Card` is the grid projection: it renders the item columns, the image tags and the preferred
/// source duration, and omits `mediaSources`, `overview`, `providerIds` and the other detail
/// fields. The storage layer uses the same distinction to pick the row projection, so a card page
/// never pays for per-source media streams.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum CatalogItemProjection {
    #[default]
    Full,
    Card,
}

impl CatalogItemProjection {
    /// Row projection the list queries need for this DTO.
    fn row_projection(self) -> crate::storage::CatalogRowProjection {
        match self {
            // The full DTO carries `mediaSources[].streams`, so the rows must hydrate them.
            Self::Full => crate::storage::CatalogRowProjection::Full,
            Self::Card => crate::storage::CatalogRowProjection::Summary,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionCard {
    pub item: CatalogItem,
    pub member_count: i64,
    pub poster_item_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionPage {
    pub cards: Vec<GlobalCollectionCard>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionMember {
    pub item: CatalogItem,
    pub sources: Vec<GlobalCollectionSourceCopy>,
    pub preferred_source_item_id: Option<String>,
    pub preferred_media_source_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionMembersPage {
    pub members: Vec<GlobalCollectionMember>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionPlaybackSources {
    pub copies: Vec<CatalogItem>,
    pub preferred_source_item_id: Option<String>,
    pub preferred_media_source_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionSourceCopy {
    pub item_id: String,
    pub library_id: String,
    pub library_name: String,
    pub title: String,
    pub poster_image_tag: Option<String>,
    pub versions: Vec<GlobalCollectionSourceVersion>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlobalCollectionSourceVersion {
    pub id: String,
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub container: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct GlobalCollectionWorkSources {
    work_item_id: String,
    copies: Vec<GlobalCollectionSourceCopy>,
    preferred_source_item_id: Option<String>,
    preferred_media_source_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogItem {
    pub id: String,
    pub library_id: String,
    pub item_type: String,
    pub parent_id: Option<String>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub title: String,
    pub sort_title: String,
    pub original_title: Option<String>,
    pub overview: Option<String>,
    pub premiere_date: Option<String>,
    pub last_air_date: Option<String>,
    pub status: Option<String>,
    pub original_language: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
    pub season_count: Option<i64>,
    pub episode_count: Option<i64>,
    pub production_year: Option<i64>,
    pub rating: Option<f64>,
    pub rating_source: Option<String>,
    pub runtime_ticks: Option<i64>,
    pub added_at: i64,
    pub updated_at: i64,
    pub poster_image_tag: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub series_fanart_image_tags: Vec<String>,
    pub series_logo_image_tag: Option<String>,
    pub series_thumb_image_tag: Option<String>,
    pub fanart_image_tag: Option<String>,
    pub fanart_image_tags: Vec<String>,
    pub thumb_image_tag: Option<String>,
    pub logo_image_tag: Option<String>,
    pub banner_image_tag: Option<String>,
    pub disc_image_tag: Option<String>,
    pub art_image_tag: Option<String>,
    pub wallpaper_image_tag: Option<String>,
    pub media_sources: Vec<CatalogSource>,
    pub(crate) has_recent_playback: bool,
    pub(crate) recent_arrival_rank: Option<usize>,
}

impl RecommendationCandidate for CatalogItem {
    fn candidate_key(&self) -> &str {
        &self.id
    }

    fn candidate_kind(&self) -> &str {
        &self.item_type
    }

    fn has_recent_playback(&self) -> bool {
        self.has_recent_playback
    }

    fn recent_arrival_rank(&self) -> Option<usize> {
        self.recent_arrival_rank
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSource {
    pub id: String,
    pub source_kind: String,
    pub file_name: Option<String>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub external_url: Option<String>,
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub bitrate: Option<i64>,
    pub duration_ticks: Option<i64>,
    pub is_default: bool,
    pub probe_status: String,
    pub streams: Vec<CatalogStream>,
    pub chapters: Vec<CatalogChapter>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogChapter {
    pub start_position_ticks: i64,
    pub name: Option<String>,
    pub marker_type: String,
    pub chapter_index: i64,
}

impl From<&StoredMediaChapter> for CatalogChapter {
    fn from(chapter: &StoredMediaChapter) -> Self {
        Self {
            start_position_ticks: chapter.start_position_ticks,
            name: chapter.name.clone(),
            marker_type: chapter.marker_type.clone(),
            chapter_index: chapter.chapter_index,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogStream {
    pub index: i64,
    pub stream_type: String,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_external: bool,
    pub is_default: bool,
    pub is_forced: bool,
    pub details: std::collections::BTreeMap<String, serde_json::Value>,
}

impl CatalogSource {
    /// Version label without the part marker; parts of one file set share it.
    pub fn version_key(&self) -> String {
        self.split_part().0
    }

    /// Part number (`cd1` -> 1) when this source is one part of a multi-part version.
    pub fn part_index(&self) -> Option<u32> {
        self.multi_part().map(|(_, part)| part)
    }

    fn split_part(&self) -> (String, Option<u32>) {
        use crate::application::media_matching::split_part_marker;
        let (label, part) = split_part_marker(self.edition_name.as_deref().unwrap_or_default());
        let quality = self
            .quality_label
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        let label = label.to_lowercase();
        if part.is_some() {
            return (format!("{label}|{quality}"), part);
        }
        // Plain `Movie.1080p.cd1.mkv` files carry the marker only in the file name. The rest
        // of the file name tells their versions apart (`Movie.4K.cd1.mkv` is another one).
        let stem = self
            .file_name
            .as_deref()
            .map(|name| name.rsplit_once('.').map_or(name, |(stem, _)| stem))
            .unwrap_or_default();
        match split_part_marker(stem) {
            (stem_key, Some(part)) => (
                format!("{label}|{quality}|{}", stem_key.to_lowercase()),
                Some(part),
            ),
            (_, None) => (format!("{label}|{quality}"), None),
        }
    }

    fn multi_part(&self) -> Option<(String, u32)> {
        use crate::application::media_matching::split_part_marker;
        let (label, part) = match self.edition_name.as_deref() {
            Some(edition) if !edition.is_empty() => split_part_marker(edition),
            _ => (String::new(), None),
        };
        if let Some(part) = part {
            let quality = self
                .quality_label
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            return Some((format!("{}|{quality}", label.to_lowercase()), part));
        }
        let stem = self
            .file_name
            .as_deref()
            .map(|name| name.rsplit_once('.').map_or(name, |(stem, _)| stem))
            .unwrap_or_default();
        if stem.is_empty() {
            return None;
        }
        let (stem_key, part) = split_part_marker(stem);
        let part = part?;
        let quality = self
            .quality_label
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        Some((
            format!(
                "{}|{quality}|{}",
                label.to_lowercase(),
                stem_key.to_lowercase()
            ),
            part,
        ))
    }
}

/// Number of parts that make up the version `source` belongs to (1 for a single file).
pub fn catalog_source_part_count(sources: &[CatalogSource], source: &CatalogSource) -> usize {
    let Some((key, _)) = source.multi_part() else {
        return 1;
    };
    sources
        .iter()
        .filter(|candidate| {
            candidate
                .multi_part()
                .is_some_and(|(candidate_key, _)| candidate_key == key)
        })
        .count()
        .max(1)
}

/// Whether `source` belongs to the version of the default source: the default itself or,
/// for a multi-part default, one of its other parts.
pub fn belongs_to_default_version(sources: &[CatalogSource], source: &CatalogSource) -> bool {
    if source.is_default {
        return true;
    }
    let Some(default) = sources.iter().find(|candidate| candidate.is_default) else {
        return false;
    };
    let Some((default_key, _)) = default.multi_part() else {
        return false;
    };
    source
        .multi_part()
        .is_some_and(|(source_key, _)| source_key == default_key)
}

/// Keeps the parts of one version together, in part order, and makes sure only the
/// first part of a version can be the default source.
fn arrange_source_parts(sources: &mut Vec<CatalogSource>) {
    if sources.len() < 2 {
        return;
    }
    let parts: Vec<Option<(String, u32)>> = sources.iter().map(CatalogSource::multi_part).collect();
    if parts.iter().all(Option::is_none) {
        let default_index = sources
            .iter()
            .position(|source| source.is_default)
            .unwrap_or(0);
        for (index, source) in sources.iter_mut().enumerate() {
            source.is_default = index == default_index;
        }
        return;
    }
    type SourcePartGroup = (Option<String>, Vec<(u32, CatalogSource)>);
    let mut groups: Vec<SourcePartGroup> = Vec::with_capacity(sources.len());
    for (source, part) in sources.drain(..).zip(parts) {
        if let Some((key, part_index)) = part {
            match groups
                .iter_mut()
                .find(|(group_key, _)| group_key.as_deref() == Some(key.as_str()))
            {
                Some((_, members)) => members.push((part_index, source)),
                None => groups.push((Some(key), vec![(part_index, source)])),
            }
        } else {
            groups.push((None, vec![(0, source)]));
        }
    }
    for (_, members) in &mut groups {
        if members.len() > 1 {
            members.sort_by_key(|(part_index, _)| *part_index);
        }
    }
    let default_group = groups
        .iter()
        .position(|(_, members)| members.iter().any(|(_, member)| member.is_default))
        .unwrap_or(0);
    for (_, members) in &mut groups {
        for (_, member) in members.iter_mut() {
            member.is_default = false;
        }
    }
    if let Some((_, first)) = groups
        .get_mut(default_group)
        .and_then(|(_, members)| members.first_mut())
    {
        first.is_default = true;
    }
    sources.extend(
        groups
            .into_iter()
            .flat_map(|(_, members)| members.into_iter().map(|(_, source)| source)),
    );
}

fn assemble_items(rows: Vec<StoredCatalogRow>) -> Vec<CatalogItem> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut items: Vec<CatalogItem> = Vec::new();
    let mut item_index_by_id: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let item_index = if items.last().is_some_and(|item| item.id == row.item_id) {
            items.len() - 1
        } else if let Some(&index) = item_index_by_id.get(row.item_id.as_str()) {
            index
        } else {
            let item_index = items.len();
            if item_index == 1 {
                if let Some(first) = items.first() {
                    item_index_by_id.insert(first.id.clone(), 0);
                }
                item_index_by_id.insert(row.item_id.clone(), 1);
            } else if item_index > 1 {
                item_index_by_id.insert(row.item_id.clone(), item_index);
            }
            let fanart_image_tags = row.fanart_image_tag.clone().into_iter().collect();
            items.push(CatalogItem {
                id: row.item_id,
                library_id: row.library_id,
                item_type: row.item_type,
                parent_id: row.parent_id,
                series_id: row.series_id,
                series_name: row.series_name,
                season_number: row.season_number,
                episode_number: row.episode_number,
                title: row.title,
                sort_title: row.sort_title,
                original_title: row.original_title,
                overview: row.overview,
                premiere_date: None,
                last_air_date: None,
                status: None,
                original_language: None,
                provider_ids: BTreeMap::new(),
                season_count: None,
                episode_count: None,
                production_year: row.production_year,
                rating: row.rating,
                rating_source: row.rating_source,
                runtime_ticks: row.runtime_ticks,
                added_at: row.added_at,
                updated_at: row.updated_at,
                poster_image_tag: row.poster_image_tag,
                series_primary_image_tag: None,
                series_fanart_image_tags: Vec::new(),
                series_logo_image_tag: None,
                series_thumb_image_tag: None,
                fanart_image_tag: row.fanart_image_tag,
                fanart_image_tags,
                thumb_image_tag: row.thumb_image_tag,
                logo_image_tag: row.logo_image_tag,
                banner_image_tag: None,
                disc_image_tag: None,
                art_image_tag: None,
                wallpaper_image_tag: None,
                media_sources: Vec::new(),
                has_recent_playback: row.has_recent_playback,
                recent_arrival_rank: row
                    .recent_arrival_rank
                    .and_then(|rank| usize::try_from(rank).ok()),
            });
            item_index
        };
        let Some(source_id) = row.source_id else {
            continue;
        };
        let item = &mut items[item_index];
        let source_index = if item
            .media_sources
            .last()
            .is_some_and(|source| source.id == source_id)
        {
            item.media_sources.len() - 1
        } else if let Some(index) = item.media_sources[..item.media_sources.len().saturating_sub(1)]
            .iter()
            .position(|source| source.id == source_id)
        {
            index
        } else {
            item.media_sources.push(CatalogSource {
                id: source_id,
                source_kind: row.source_kind.unwrap_or_else(|| "LOCAL_FILE".to_owned()),
                file_name: catalog_source_file_name(row.source_relative_path.as_deref()),
                container: row.container,
                size: row.size,
                external_url: row.external_url,
                edition_name: row.edition_name,
                quality_label: row.quality_label,
                bitrate: row.bitrate,
                duration_ticks: row.duration_ticks,
                is_default: row.is_default.unwrap_or(false),
                probe_status: row.probe_status.unwrap_or_else(|| "PENDING".to_owned()),
                streams: Vec::new(),
                chapters: Vec::new(),
            });
            item.media_sources.len() - 1
        };
        if row.stream_id.is_none() {
            continue;
        }
        let source = &mut item.media_sources[source_index];
        let candidate_stream_index = row.stream_index.unwrap_or(-1);
        if source
            .streams
            .iter()
            .any(|stream| stream.index == candidate_stream_index)
        {
            continue;
        }
        source.streams.push(CatalogStream {
            index: row.stream_index.unwrap_or(source.streams.len() as i64),
            stream_type: row.stream_type.unwrap_or_else(|| "UNKNOWN".to_owned()),
            codec: row.codec,
            language: row.language,
            title: row.stream_title,
            is_external: row.stream_is_external.unwrap_or(false),
            is_default: row.stream_is_default.unwrap_or(false),
            is_forced: row.stream_is_forced.unwrap_or(false),
            details: row
                .stream_details_json
                .as_deref()
                .and_then(|value| serde_json::from_str(value).ok())
                .unwrap_or_default(),
        });
    }
    for item in &mut items {
        arrange_source_parts(&mut item.media_sources);
    }
    items
}

fn catalog_source_file_name(relative_path: Option<&str>) -> Option<String> {
    Path::new(relative_path?)
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

fn reorder_catalog_items(items: Vec<CatalogItem>, item_ids: &[String]) -> Vec<CatalogItem> {
    let mut items_by_id = items
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<HashMap<_, _>>();
    item_ids
        .iter()
        .filter_map(|item_id| items_by_id.remove(item_id))
        .collect()
}

fn apply_catalog_details(
    items: &mut [CatalogItem],
    details: &HashMap<String, StoredCatalogDetail>,
) {
    for item in items {
        if let Some(detail) = details.get(&item.id) {
            apply_catalog_detail(item, detail);
        }
    }
}

fn apply_catalog_detail(item: &mut CatalogItem, detail: &StoredCatalogDetail) {
    item.series_name = detail.series_name.clone();
    item.premiere_date = detail.premiere_date.clone();
    item.last_air_date = detail.last_air_date.clone();
    item.status = detail.status.clone();
    item.original_language = detail.original_language.clone();
    item.provider_ids = provider_ids_from_json(detail.provider_ids_json.as_deref());
    if item.item_type == "SERIES" || item.item_type == "SEASON" {
        item.season_count = Some(detail.season_count);
        item.episode_count = Some(detail.episode_count);
    }
}

fn provider_ids_from_json(raw: Option<&str>) -> BTreeMap<String, String> {
    let parsed = raw
        .and_then(|value| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(value).ok()
        })
        .map(|object| {
            object
                .into_iter()
                .filter_map(|(name, value)| {
                    let id = value
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| value.as_i64().map(|value| value.to_string()))?;
                    (!name.trim().is_empty() && !id.trim().is_empty()).then_some((name, id))
                })
                .collect::<BTreeMap<String, String>>()
        })
        .unwrap_or_default();
    crate::application::metadata::normalize_provider_ids(&parsed)
}

#[derive(Debug)]
pub enum CatalogError {
    LibraryNotFound,
    AccessDenied,
    Storage(StorageError),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryNotFound => formatter.write_str("library not found"),
            Self::AccessDenied => formatter.write_str("library access denied"),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LibraryNotFound | Self::AccessDenied => None,
            Self::Storage(error) => Some(error),
        }
    }
}

impl From<StorageError> for CatalogError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<AccessError> for CatalogError {
    fn from(error: AccessError) -> Self {
        match error {
            AccessError::Storage(error) => Self::Storage(error),
        }
    }
}

/// Joins an indexed library root and a relative entry path into an absolute UTF-8 path.
///
/// Returns `None` unless the root is absolute, the relative path is a non-empty chain of normal
/// components, and the result stays under the root.
fn joined_local_path(root_path: &str, relative_path: &str) -> Option<String> {
    let root = std::path::Path::new(root_path);
    let relative = std::path::Path::new(relative_path);
    if !root.is_absolute()
        || relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    let full_path = root.join(relative);
    if !full_path.starts_with(root) {
        return None;
    }
    full_path.to_str().map(str::to_owned)
}

/// Derives the root-relative directory of a `SERIES` or `SEASON` container from a representative
/// episode `relative_path`, mirroring `episode_hierarchy` while never escaping or naming the
/// library root itself.
fn episode_container_relative_directory(item_type: &str, relative_path: &str) -> Option<String> {
    let relative = Path::new(relative_path);
    if relative.as_os_str().is_empty() {
        return None;
    }
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(value) => components.push(value.to_str()?),
            _ => return None,
        }
    }
    let (_, directories) = components.split_last()?;
    if directories.is_empty() {
        return None;
    }
    let season_index = directories.iter().rposition(|component| {
        crate::application::scanner::parse_season_directory(component).is_some()
    });
    let target_components = match item_type {
        "SERIES" => season_index
            .map(|index| &directories[..index])
            .unwrap_or(directories),
        "SEASON" => season_index
            .map(|index| &directories[..=index])
            .unwrap_or(directories),
        _ => return None,
    };
    if target_components.is_empty() {
        return None;
    }
    Some(target_components.join("/"))
}

/// Resolves the absolute directory path of a `SERIES` or `SEASON` container from one of its
/// indexed `STRM_URL` episode locations.
fn strm_container_filesystem_path(
    item_type: &str,
    root_path: &str,
    relative_path: &str,
) -> Option<String> {
    let relative_dir = episode_container_relative_directory(item_type, relative_path)?;
    joined_local_path(root_path, &relative_dir)
}

#[cfg(test)]
mod catalog_tests;
mod collections_and_home;
mod listing;

impl CatalogService {
    pub(crate) async fn load_user_item_projection_state(
        &self,
        user_id: &str,
        item_ids: &[String],
    ) -> Result<
        (
            HashMap<String, crate::storage::StoredUserItemState>,
            HashSet<String>,
            HashSet<String>,
        ),
        StorageError,
    > {
        tokio::try_join!(
            self.database.list_user_item_states(user_id, item_ids),
            self.database.list_pending_metadata_item_ids(item_ids),
            self.database.list_pending_local_metadata_item_ids(item_ids),
        )
    }

    pub(crate) async fn load_single_item_projection_state(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<(bool, bool, Option<crate::storage::StoredUserItemState>), StorageError> {
        let ids = [item_id.to_owned()];
        let (pending, local_pending, user_state) = tokio::try_join!(
            self.database.list_pending_metadata_item_ids(&ids),
            self.database.list_pending_local_metadata_item_ids(&ids),
            self.database.find_user_item_state(user_id, item_id),
        )?;
        Ok((
            pending.contains(item_id),
            local_pending.contains(item_id),
            user_state,
        ))
    }

    pub(crate) async fn find_user_item_state(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<crate::storage::StoredUserItemState>, StorageError> {
        self.database.find_user_item_state(user_id, item_id).await
    }

    pub(crate) async fn set_user_item_played_and_sync(
        &self,
        user_id: &str,
        item_id: &str,
        played: bool,
    ) -> Result<(), StorageError> {
        self.database
            .set_user_item_played(user_id, item_id, played)
            .await?;
        self.database
            .sync_played_container_states(user_id, item_id)
            .await?;
        Ok(())
    }

    pub(crate) async fn set_user_item_favorite(
        &self,
        user_id: &str,
        item_id: &str,
        favorite: bool,
    ) -> Result<(), StorageError> {
        self.database
            .set_user_item_favorite(user_id, item_id, favorite)
            .await?;
        Ok(())
    }

    pub(crate) async fn update_user_item_data(
        &self,
        user_id: &str,
        item_id: &str,
        patch: crate::storage::UserItemDataPatch,
    ) -> Result<(), StorageError> {
        let sync_played = patch.is_played.is_some();
        self.database
            .update_user_item_data(user_id, item_id, patch)
            .await?;
        if sync_played {
            self.database
                .sync_played_container_states(user_id, item_id)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn find_media_item_metadata(
        &self,
        item_id: &str,
    ) -> Result<Option<crate::storage::StoredMediaMetadata>, StorageError> {
        self.database.find_media_item_metadata(item_id).await
    }

    pub(crate) async fn read_media_strategy_settings(
        &self,
    ) -> Result<crate::application::settings::MediaStrategySettings, ()> {
        crate::application::settings::read_media_strategy_settings(&self.database).await
    }

    pub(crate) async fn find_external_subtitle(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        stream_index: i64,
    ) -> Result<Option<crate::storage::StoredExternalSubtitle>, StorageError> {
        self.database
            .find_external_subtitle(item_id, media_source_id, stream_index)
            .await
    }

    pub(crate) async fn find_subtitle_stream_by_index(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        stream_index: i64,
    ) -> Result<Option<crate::storage::StoredSubtitleStream>, StorageError> {
        self.database
            .find_subtitle_stream_by_index(item_id, media_source_id, stream_index)
            .await
    }

    pub(crate) async fn update_external_subtitle(
        &self,
        update: crate::storage::ExternalSubtitleUpdate<'_>,
    ) -> Result<bool, StorageError> {
        self.database.update_external_subtitle(update).await
    }

    pub(crate) async fn find_library(
        &self,
        library_id: &str,
    ) -> Result<Option<crate::storage::StoredLibrary>, StorageError> {
        self.database.find_library(library_id).await
    }

    pub(crate) async fn find_primary_image_dimensions(
        &self,
        item_id: &str,
    ) -> Result<Option<(i32, i32)>, StorageError> {
        self.database.find_primary_image_dimensions(item_id).await
    }

    pub(crate) async fn set_item_image_dimensions(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        width: i32,
        height: i32,
    ) -> Result<(), StorageError> {
        self.database
            .set_item_image_dimensions(item_id, image_type, image_index, width, height)
            .await
    }

    pub(crate) async fn list_admin_item_images(
        &self,
        image_writes: Option<&crate::application::images::ImageWriteService>,
        item_id: &str,
    ) -> Result<
        Vec<crate::storage::StoredItemImage>,
        crate::application::admin_media_mutations::AdminItemImageListError,
    > {
        crate::application::admin_media_mutations::list_admin_item_images(
            Some(&self.database),
            image_writes,
            item_id,
        )
        .await
    }

    /// Lists indexed images and cached dimensions for one item visible to `principal`.
    /// Returns `Ok(None)` when the item does not exist or is outside the caller's library scope.
    pub(crate) async fn list_item_images_with_metadata(
        &self,
        principal: AccessPrincipal,
        item_id: &str,
    ) -> Result<
        Option<Vec<(crate::storage::StoredItemImage, Option<i32>, Option<i32>)>>,
        CatalogError,
    > {
        if self.find_item(principal, item_id).await?.is_none() {
            return Ok(None);
        }
        let mut by_item = self
            .database
            .list_item_images_with_metadata_by_ids(&[item_id.to_owned()])
            .await?;
        let images = by_item
            .remove(item_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(image, width, height, _, _)| (image, width, height))
            .collect();
        Ok(Some(images))
    }
}

#[cfg(test)]
mod assemble_items_tests {
    use super::*;

    fn catalog_row(
        item_id: &str,
        source_id: Option<&str>,
        stream_index: Option<i64>,
    ) -> StoredCatalogRow {
        StoredCatalogRow {
            item_id: item_id.to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            title: format!("Title {item_id}"),
            sort_title: format!("title {item_id}"),
            original_title: Some(format!("Original {item_id}")),
            overview: Some(format!("Overview {item_id}")),
            production_year: Some(2024),
            rating: Some(8.5),
            rating_source: Some("tmdb".to_owned()),
            runtime_ticks: Some(72_000_000_000),
            added_at: 1_700_000_000,
            updated_at: 1_700_000_100,
            poster_image_tag: Some(format!("poster-{item_id}")),
            fanart_image_tag: Some(format!("fanart-{item_id}")),
            thumb_image_tag: Some(format!("thumb-{item_id}")),
            logo_image_tag: Some(format!("logo-{item_id}")),
            source_id: source_id.map(str::to_owned),
            source_relative_path: source_id.map(|id| format!("Movies/{id}.mkv")),
            source_kind: source_id.map(|_| "LOCAL_FILE".to_owned()),
            container: source_id.map(|_| "mkv".to_owned()),
            size: source_id.map(|_| 4_096),
            external_url: None,
            edition_name: None,
            quality_label: source_id.map(|_| "1080p".to_owned()),
            bitrate: source_id.map(|_| 8_000_000),
            duration_ticks: source_id.map(|_| 72_000_000_000),
            is_default: source_id.map(|_| false),
            probe_status: source_id.map(|_| "READY".to_owned()),
            stream_id: stream_index.map(|idx| format!("{item_id}-stream-{idx}")),
            stream_index,
            stream_type: stream_index.map(|idx| {
                if idx == 0 {
                    "VIDEO".to_owned()
                } else {
                    "AUDIO".to_owned()
                }
            }),
            codec: stream_index.map(|idx| {
                if idx == 0 {
                    "hevc".to_owned()
                } else {
                    "aac".to_owned()
                }
            }),
            language: stream_index.map(|_| "eng".to_owned()),
            stream_title: stream_index.map(|idx| format!("Track {idx}")),
            stream_details_json: stream_index.map(|idx| format!(r#"{{"track":{idx}}}"#)),
            stream_is_external: stream_index.map(|_| false),
            stream_is_default: stream_index.map(|idx| idx == 0),
            stream_is_forced: stream_index.map(|_| false),
            has_recent_playback: true,
            recent_arrival_rank: Some(2),
        }
    }

    #[test]
    fn assemble_items_handles_empty_and_single_item_fast_path() {
        assert!(assemble_items(Vec::new()).is_empty());

        let single_rows = vec![
            catalog_row("item-only", Some("src-1"), Some(0)),
            catalog_row("item-only", Some("src-1"), Some(1)),
            catalog_row("item-only", Some("src-1"), Some(1)),
        ];
        let items = assemble_items(single_rows);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "item-only");
        assert_eq!(
            items[0].fanart_image_tag.as_deref(),
            Some("fanart-item-only")
        );
        assert_eq!(items[0].fanart_image_tags, vec!["fanart-item-only"]);
        assert_eq!(items[0].recent_arrival_rank, Some(2));
        assert_eq!(items[0].media_sources.len(), 1);
        assert_eq!(items[0].media_sources[0].id, "src-1");
        assert_eq!(items[0].media_sources[0].streams.len(), 2);
        assert_eq!(items[0].media_sources[0].streams[0].index, 0);
        assert_eq!(items[0].media_sources[0].streams[1].index, 1);
    }

    #[test]
    fn assemble_items_matches_for_contiguous_and_interleaved_rows() {
        let mut a_s1_st0 = catalog_row("item-a", Some("src-a1"), Some(0));
        a_s1_st0.is_default = Some(true);
        let a_s1_st1 = catalog_row("item-a", Some("src-a1"), Some(1));
        let a_s1_st1_dup = catalog_row("item-a", Some("src-a1"), Some(1));
        let mut a_s2_st0 = catalog_row("item-a", Some("src-a2"), Some(0));
        a_s2_st0.quality_label = Some("4K".to_owned());

        let mut b_container = catalog_row("item-b", None, None);
        b_container.item_type = "SERIES".to_owned();
        b_container.fanart_image_tag = None;

        let mut c_s1_st0 = catalog_row("item-c", Some("src-c1"), Some(0));
        c_s1_st0.is_default = Some(true);
        let c_s1_st1 = catalog_row("item-c", Some("src-c1"), Some(1));
        let c_s1_st2 = catalog_row("item-c", Some("src-c1"), Some(2));

        let contiguous = assemble_items(vec![
            a_s1_st0.clone(),
            a_s1_st1.clone(),
            a_s1_st1_dup.clone(),
            a_s2_st0.clone(),
            b_container.clone(),
            c_s1_st0.clone(),
            c_s1_st1.clone(),
            c_s1_st2.clone(),
        ]);
        let interleaved = assemble_items(vec![
            a_s1_st0,
            b_container,
            c_s1_st0,
            a_s2_st0,
            c_s1_st1,
            a_s1_st1,
            a_s1_st1_dup,
            c_s1_st2,
        ]);

        assert_eq!(contiguous, interleaved);
        assert_eq!(
            contiguous
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["item-a", "item-b", "item-c"]
        );
        assert_eq!(contiguous[0].media_sources.len(), 2);
        assert_eq!(contiguous[0].media_sources[0].id, "src-a1");
        assert!(contiguous[0].media_sources[0].is_default);
        assert_eq!(contiguous[0].media_sources[0].streams.len(), 2);
        assert_eq!(contiguous[0].media_sources[1].id, "src-a2");
        assert!(!contiguous[0].media_sources[1].is_default);
        assert_eq!(contiguous[0].media_sources[1].streams.len(), 1);
        assert!(contiguous[1].media_sources.is_empty());
        assert!(contiguous[1].fanart_image_tags.is_empty());
        assert_eq!(contiguous[2].media_sources.len(), 1);
        assert_eq!(contiguous[2].media_sources[0].streams.len(), 3);
        assert_eq!(
            contiguous[2].media_sources[0].streams[2]
                .details
                .get("track"),
            Some(&serde_json::json!(2))
        );
    }

    #[test]
    fn assemble_items_arranges_multi_part_versions_without_merging_non_part_sources() {
        let mut single_cut = catalog_row("item-parts", Some("cut-single"), None);
        single_cut.edition_name = Some("Director's Cut".to_owned());
        single_cut.quality_label = None;
        single_cut.source_relative_path = Some("Movies/Movie.mkv".to_owned());

        let mut cut_cd2 = catalog_row("item-parts", Some("cut-cd2"), None);
        cut_cd2.edition_name = Some("Director's Cut cd2".to_owned());
        cut_cd2.quality_label = None;
        cut_cd2.source_relative_path = Some("Movies/Movie.cd2.mkv".to_owned());

        let mut hd_cd2 = catalog_row("item-parts", Some("hd-cd2"), None);
        hd_cd2.edition_name = None;
        hd_cd2.quality_label = Some("1080p".to_owned());
        hd_cd2.source_relative_path = Some("Movies/Movie.1080p.cd2.mkv".to_owned());
        hd_cd2.is_default = Some(true);

        let mut cut_cd1 = catalog_row("item-parts", Some("cut-cd1"), None);
        cut_cd1.edition_name = Some("Director's Cut cd1".to_owned());
        cut_cd1.quality_label = None;
        cut_cd1.source_relative_path = Some("Movies/Movie.cd1.mkv".to_owned());

        let mut hd_cd1 = catalog_row("item-parts", Some("hd-cd1"), None);
        hd_cd1.edition_name = None;
        hd_cd1.quality_label = Some("1080p".to_owned());
        hd_cd1.source_relative_path = Some("Movies/Movie.1080p.cd1.mkv".to_owned());

        let items = assemble_items(vec![single_cut, cut_cd2, hd_cd2, cut_cd1, hd_cd1]);
        assert_eq!(items.len(), 1);
        let sources = &items[0].media_sources;
        assert_eq!(
            sources
                .iter()
                .map(|source| source.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cut-single", "cut-cd1", "cut-cd2", "hd-cd1", "hd-cd2"]
        );
        assert_eq!(
            sources
                .iter()
                .filter(|source| source.is_default)
                .map(|source| source.id.as_str())
                .collect::<Vec<_>>(),
            vec!["hd-cd1"]
        );
        assert_eq!(catalog_source_part_count(sources, &sources[0]), 1);
        assert_eq!(catalog_source_part_count(sources, &sources[1]), 2);
        assert_eq!(catalog_source_part_count(sources, &sources[3]), 2);
        assert!(!belongs_to_default_version(sources, &sources[0]));
        assert!(belongs_to_default_version(sources, &sources[4]));
    }
}

#[cfg(test)]
mod search_flight_tests {
    use super::*;

    fn sample_search_key() -> SearchFlightKey {
        SearchFlightKey {
            scoped_user_id: None,
            library_ids: Some(vec!["lib-1".to_owned()]),
            parent_item_id: None,
            query: "dune".to_owned(),
            like_query: "%dune%".to_owned(),
            item_types: vec!["MOVIE".to_owned()],
            content_restriction_version: None,
            offset: 0,
            limit: 50,
            include_total: true,
        }
    }

    #[tokio::test]
    async fn search_flight_wait_does_not_lose_wakeup_when_finished_after_registration() {
        let registry = SearchFlightRegistry::new();
        let key = sample_search_key();
        let (key, leader_handle) = registry.begin(key.clone()).await;
        let SearchFlightHandle::Leader(leader) = leader_handle else {
            panic!("first caller must become search flight leader");
        };
        let (_, waiter_handle) = registry.begin(key.clone()).await;
        let SearchFlightHandle::Waiter(waiter) = waiter_handle else {
            panic!("second caller must join as waiter");
        };

        let waiter_task = tokio::spawn(async move { waiter.wait().await });
        tokio::task::yield_now().await;

        let expected = Arc::new(CatalogPage::new(Vec::new(), 7, 0, 50));
        registry.finish(&key, &leader, Some(expected)).await;

        let page = tokio::time::timeout(Duration::from_secs(2), waiter_task)
            .await
            .expect("waiter must not deadlock")
            .expect("waiter task must join")
            .expect("waiter must receive finished page");
        assert_eq!(page.total, 7);
    }

    #[tokio::test]
    async fn dropping_search_flight_leader_wakes_waiter_and_cleans_registry() {
        let registry = SearchFlightRegistry::new();
        let key = sample_search_key();
        let (key, leader_handle) = registry.begin(key.clone()).await;
        let SearchFlightHandle::Leader(leader) = leader_handle else {
            panic!("first caller must become search flight leader");
        };
        let (_, waiter_handle) = registry.begin(key.clone()).await;
        let SearchFlightHandle::Waiter(waiter) = waiter_handle else {
            panic!("second caller must join as waiter");
        };

        let waiter_task = tokio::spawn(async move { waiter.wait().await });
        tokio::task::yield_now().await;

        // Dropping the leader without calling `finish()` must wake waiters and evict the key.
        drop(leader);

        let result = tokio::time::timeout(Duration::from_secs(2), waiter_task)
            .await
            .expect("waiter must wake when leader is dropped")
            .expect("waiter task must join");
        assert!(result.is_none());

        // Subsequent callers must be able to become a fresh leader for the same key.
        let (_, next_handle) = registry.begin(key).await;
        assert!(matches!(next_handle, SearchFlightHandle::Leader(_)));
    }
}
