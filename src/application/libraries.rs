use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
    sync::{
        Arc, LazyLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::watch;

use crate::{
    application::{
        probe::MAX_EFFECTIVE_PROBE_CONCURRENCY,
        schedule::{DEFAULT_METADATA_SCHEDULE, DEFAULT_RECONCILIATION_SCHEDULE, validate_cron},
    },
    config::{DEFAULT_SCAN_CONCURRENCY, MAX_SCAN_CONCURRENCY, scan_concurrency_from_env},
    domain::ids::{LibraryId, LibraryRootId},
    library::{
        LibraryKind, LibraryRecord, LibraryRootRecord, LibraryScraper, LibraryScraperRole,
        RootOverlap, RootPathError, classify_root_overlap, inspect_root_path,
    },
    observability::resources::automatic_probe_concurrency,
    storage::{
        Database, LibrarySettingsUpdate, NewLibrary, NewLibraryRoot, StorageError, StoredLibrary,
        StoredLibraryRoot,
    },
};

const MAX_PROBE_CONCURRENCY: i64 = MAX_EFFECTIVE_PROBE_CONCURRENCY as i64;
const MAX_SCHEDULE_LENGTH: usize = 128;
const MAX_LIBRARY_SCRAPERS: usize = 16;
const LIBRARY_CACHE_TTL: Duration = Duration::from_secs(5);

static GLOBAL_COLLECTION_LIBRARY_UUID: LazyLock<Option<LibraryId>> =
    LazyLock::new(|| crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.parse().ok());

struct CachedLibraries {
    local_generation: u64,
    access_global_epoch: u64,
    library_version: u64,
    loaded_at: Instant,
    by_id: HashMap<LibraryId, LibraryRecord>,
    views: Option<Vec<LibraryView>>,
}

#[derive(Default)]
struct LibraryCache {
    generation: AtomicU64,
    snapshot: RwLock<Option<CachedLibraries>>,
}

impl LibraryCache {
    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut snapshot = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *snapshot = None;
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn lookup(
        &self,
        library_id: LibraryId,
        access_global_epoch: u64,
        library_version: u64,
        now: Instant,
    ) -> Option<Option<LibraryRecord>> {
        let local_generation = self.current_generation();
        let snapshot = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = snapshot.as_ref()?;
        if cached.local_generation != local_generation
            || cached.access_global_epoch != access_global_epoch
            || cached.library_version != library_version
            || now.saturating_duration_since(cached.loaded_at) >= LIBRARY_CACHE_TTL
        {
            return None;
        }
        Some(cached.by_id.get(&library_id).cloned())
    }

    fn lookup_views(
        &self,
        access_global_epoch: u64,
        library_version: u64,
        now: Instant,
    ) -> Option<Vec<LibraryView>> {
        let local_generation = self.current_generation();
        let snapshot = self
            .snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = snapshot.as_ref()?;
        if cached.local_generation != local_generation
            || cached.access_global_epoch != access_global_epoch
            || cached.library_version != library_version
            || now.saturating_duration_since(cached.loaded_at) >= LIBRARY_CACHE_TTL
        {
            return None;
        }
        cached.views.clone()
    }

    fn store_if_current(
        &self,
        expected_local_generation: u64,
        access_global_epoch: u64,
        library_version: u64,
        loaded_at: Instant,
        by_id: HashMap<LibraryId, LibraryRecord>,
    ) {
        let mut snapshot = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.current_generation() != expected_local_generation {
            return;
        }
        // Keep an already-populated full `views` snapshot for the exact same version instead of
        // downgrading it to a record-only snapshot.
        if snapshot.as_ref().is_some_and(|cached| {
            cached.local_generation == expected_local_generation
                && cached.access_global_epoch == access_global_epoch
                && cached.library_version == library_version
                && cached.views.is_some()
        }) {
            return;
        }
        *snapshot = Some(CachedLibraries {
            local_generation: expected_local_generation,
            access_global_epoch,
            library_version,
            loaded_at,
            by_id,
            views: None,
        });
    }

    fn store_views_if_current(
        &self,
        expected_local_generation: u64,
        access_global_epoch: u64,
        library_version: u64,
        loaded_at: Instant,
        views: Vec<LibraryView>,
    ) {
        let mut snapshot = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.current_generation() != expected_local_generation {
            return;
        }
        let by_id = views
            .iter()
            .map(|view| (view.library.id, view.library.clone()))
            .collect();
        *snapshot = Some(CachedLibraries {
            local_generation: expected_local_generation,
            access_global_epoch,
            library_version,
            loaded_at,
            by_id,
            views: Some(views),
        });
    }
}

#[derive(Debug)]
struct NormalizedScraperSettings {
    scraper_id: Option<Option<String>>,
    scrapers: Option<Vec<LibraryScraper>>,
}

#[derive(Clone)]
pub struct LibraryChangeNotifier {
    sender: watch::Sender<u64>,
}

impl LibraryChangeNotifier {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(0_u64);
        Self { sender }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.sender.subscribe()
    }

    fn notify(&self) {
        self.sender.send_modify(|version| {
            *version = version.wrapping_add(1);
        });
    }
}

impl Default for LibraryChangeNotifier {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct LibraryService {
    database: Database,
    change_notifier: LibraryChangeNotifier,
    library_cache: Arc<LibraryCache>,
    default_scan_concurrency: i64,
}

impl LibraryService {
    pub fn new(database: Database) -> Self {
        Self {
            database,
            change_notifier: LibraryChangeNotifier::new(),
            library_cache: Arc::new(LibraryCache::default()),
            default_scan_concurrency: scan_concurrency_from_env()
                .unwrap_or(DEFAULT_SCAN_CONCURRENCY),
        }
    }

    pub fn change_notifier(&self) -> LibraryChangeNotifier {
        self.change_notifier.clone()
    }

    pub(crate) fn notify_library_changed(&self) {
        self.invalidate_library_cache();
        self.change_notifier.notify();
    }

    fn invalidate_library_cache(&self) {
        self.library_cache.invalidate();
        self.database.bump_library_version();
        self.database.access_changes().invalidate_all();
    }

    pub async fn create_library(
        &self,
        name: &str,
        kind: LibraryKind,
        realtime_watch_enabled: bool,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        self.create_library_with_scraper(name, kind, realtime_watch_enabled, None, false)
            .await
    }

    pub async fn create_library_with_scraper(
        &self,
        name: &str,
        kind: LibraryKind,
        realtime_watch_enabled: bool,
        scraper_id: Option<&str>,
        realtime_metadata_auto_match_enabled: bool,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        self.create_library_with_scraper_and_chapter_source(
            name,
            kind,
            realtime_watch_enabled,
            scraper_id,
            None,
            realtime_metadata_auto_match_enabled,
        )
        .await
    }

    pub async fn create_library_with_scrapers(
        &self,
        name: &str,
        kind: LibraryKind,
        realtime_watch_enabled: bool,
        scrapers: &[LibraryScraper],
        realtime_metadata_auto_match_enabled: bool,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        self.create_library_with_scrapers_and_chapter_source(
            name,
            kind,
            realtime_watch_enabled,
            scrapers,
            None,
            realtime_metadata_auto_match_enabled,
        )
        .await
    }

    pub async fn create_library_with_scraper_and_chapter_source(
        &self,
        name: &str,
        kind: LibraryKind,
        realtime_watch_enabled: bool,
        scraper_id: Option<&str>,
        chapter_source_id: Option<&str>,
        realtime_metadata_auto_match_enabled: bool,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        let scrapers = scraper_id
            .map(|scraper_id| LibraryScraper {
                scraper_id: scraper_id.to_owned(),
                position: 0,
                role: LibraryScraperRole::Primary,
            })
            .into_iter()
            .collect::<Vec<_>>();
        self.create_library_with_scrapers_and_chapter_source(
            name,
            kind,
            realtime_watch_enabled,
            &scrapers,
            chapter_source_id,
            realtime_metadata_auto_match_enabled,
        )
        .await
    }

    pub async fn create_library_with_scrapers_and_chapter_source(
        &self,
        name: &str,
        kind: LibraryKind,
        realtime_watch_enabled: bool,
        requested_scrapers: &[LibraryScraper],
        chapter_source_id: Option<&str>,
        realtime_metadata_auto_match_enabled: bool,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 128 {
            return Err(LibraryServiceError::InvalidName);
        }
        let scrapers = normalize_scrapers(requested_scrapers)?;
        if !kind.supports_scrapers() && !scrapers.is_empty() {
            return Err(LibraryServiceError::InvalidScraperId);
        }
        let scraper_id = scrapers.first().map(|scraper| scraper.scraper_id.as_str());
        let chapter_source_id = normalize_chapter_source_id(chapter_source_id)?;
        if chapter_source_id.is_some() && !kind.supports_chapter_source() {
            return Err(LibraryServiceError::InvalidChapterSourceId);
        }
        let id = LibraryId::new();
        self.database
            .insert_library(NewLibrary {
                id: &id.to_string(),
                name,
                kind: kind.as_str(),
                scraper_id,
                scrapers: &scrapers,
                realtime_watch_enabled,
                realtime_metadata_auto_match_enabled,
                reconciliation_schedule: Some(DEFAULT_RECONCILIATION_SCHEDULE),
                metadata_schedule: (!scrapers.is_empty()).then_some(DEFAULT_METADATA_SCHEDULE),
                scan_concurrency: self.default_scan_concurrency,
                probe_concurrency: automatic_probe_concurrency().await as i64,
                chapter_source_id: chapter_source_id.as_deref(),
            })
            .await?;
        let stored = self
            .database
            .find_library(&id.to_string())
            .await?
            .ok_or(LibraryServiceError::LibraryNotFound)?;
        let library = stored_library(stored)?;
        self.notify_library_changed();
        Ok(library)
    }

    pub async fn list_libraries(&self) -> Result<Vec<LibraryView>, LibraryServiceError> {
        let access_global_epoch = self.database.access_changes().snapshot("").global;
        let library_version = self.database.library_version();
        let now = Instant::now();
        if let Some(views) =
            self.library_cache
                .lookup_views(access_global_epoch, library_version, now)
        {
            return Ok(views);
        }

        let local_generation = self.library_cache.current_generation();
        let read_access_epoch = self.database.access_changes().snapshot("").global;
        let read_library_version = self.database.library_version();
        let libraries = self.database.list_libraries().await?;
        let library_ids = libraries
            .iter()
            .map(|library| library.id.clone())
            .collect::<Vec<_>>();
        let mut roots_by_library = self
            .database
            .list_library_roots_by_library_ids(&library_ids)
            .await?;
        let mut views = Vec::with_capacity(libraries.len());
        for library in libraries {
            let id = library.id.clone();
            let library = stored_library(library)?;
            let roots = roots_by_library
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .map(stored_library_root)
                .collect::<Result<Vec<_>, _>>()?;
            views.push(LibraryView { library, roots });
        }
        if self.database.access_changes().snapshot("").global == read_access_epoch
            && self.database.library_version() == read_library_version
        {
            self.library_cache.store_views_if_current(
                local_generation,
                read_access_epoch,
                read_library_version,
                Instant::now(),
                views.clone(),
            );
        }
        Ok(views)
    }

    pub async fn list_libraries_for_user(
        &self,
        user_id: &str,
        is_admin: bool,
        accessible_library_ids: &[String],
    ) -> Result<Vec<LibraryView>, LibraryServiceError> {
        let views = self.list_libraries().await?;
        self.order_views_for_user(user_id, is_admin, accessible_library_ids, views)
            .await
    }

    /// Loads visible libraries and their filtered saved order for `user_id` while resolving
    /// [`Self::effective_library_order`] only once.
    pub async fn list_libraries_and_order_for_user(
        &self,
        user_id: &str,
        is_admin: bool,
        accessible_library_ids: &[String],
    ) -> Result<(Vec<LibraryView>, Vec<String>), LibraryServiceError> {
        let (mut views, effective_order) = tokio::try_join!(
            self.list_libraries(),
            self.effective_library_order(user_id, is_admin),
        )?;
        order_library_views(&mut views, &effective_order);
        let accessible = accessible_library_ids.iter().collect::<HashSet<_>>();
        views.retain(|view| {
            view.library.is_enabled && accessible.contains(&view.library.id.to_string())
        });
        let order = effective_order
            .into_iter()
            .filter(|library_id| accessible.contains(library_id))
            .collect();
        Ok((views, order))
    }

    pub(crate) async fn order_views_for_user(
        &self,
        user_id: &str,
        is_admin: bool,
        accessible_library_ids: &[String],
        mut views: Vec<LibraryView>,
    ) -> Result<Vec<LibraryView>, LibraryServiceError> {
        let order = self.effective_library_order(user_id, is_admin).await?;
        order_library_views(&mut views, &order);
        let accessible = accessible_library_ids.iter().collect::<HashSet<_>>();
        views.retain(|view| {
            view.library.is_enabled && accessible.contains(&view.library.id.to_string())
        });
        Ok(views)
    }

    pub async fn saved_library_order(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, LibraryServiceError> {
        Ok(self.database.user_library_order(user_id).await?)
    }

    pub async fn saved_library_order_for_user(
        &self,
        user_id: &str,
        is_admin: bool,
        accessible_library_ids: &[String],
    ) -> Result<Vec<String>, LibraryServiceError> {
        let accessible = accessible_library_ids.iter().collect::<HashSet<_>>();
        Ok(self
            .effective_library_order(user_id, is_admin)
            .await?
            .into_iter()
            .filter(|library_id| accessible.contains(library_id))
            .collect())
    }

    /// Resolves the effective library order of many users with a bounded number of queries.
    ///
    /// `users` carries the user id, the administrator flag, and the accessible library ids. The
    /// result matches [`Self::saved_library_order_for_user`] per user but reads every order and
    /// preference in one batch, so listing users no longer costs a handful of queries per user.
    pub async fn saved_library_orders_for_users(
        &self,
        users: &[(String, bool, Vec<String>)],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, LibraryServiceError> {
        if users.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let forced = self.database.cached_force_admin_library_order().await?;
        let admin_user_id = self.database.admin_user_id().await?;
        let mut lookup_ids = users
            .iter()
            .map(|(user_id, _, _)| user_id.clone())
            .collect::<Vec<_>>();
        if let Some(admin_user_id) = admin_user_id.as_ref() {
            lookup_ids.push(admin_user_id.clone());
        }
        lookup_ids.sort_unstable();
        lookup_ids.dedup();
        let flags = self
            .database
            .user_admin_library_order_flags(&lookup_ids)
            .await?;
        let orders = self.database.user_library_orders(&lookup_ids).await?;
        let mut resolved = std::collections::HashMap::with_capacity(users.len());
        for (user_id, is_admin, accessible_library_ids) in users {
            let use_admin = forced || flags.get(user_id).copied().unwrap_or(true);
            let order = if use_admin && !is_admin {
                match admin_user_id.as_ref().and_then(|id| orders.get(id)) {
                    Some(order) => order.clone(),
                    None => orders.get(user_id).cloned().unwrap_or_default(),
                }
            } else {
                orders.get(user_id).cloned().unwrap_or_default()
            };
            let accessible = accessible_library_ids.iter().collect::<HashSet<_>>();
            resolved.insert(
                user_id.clone(),
                order
                    .into_iter()
                    .filter(|library_id| accessible.contains(library_id))
                    .collect(),
            );
        }
        Ok(resolved)
    }

    pub(crate) async fn uses_admin_library_order(
        &self,
        user_id: &str,
        is_admin: bool,
    ) -> Result<(bool, bool), LibraryServiceError> {
        let forced = !is_admin && self.database.cached_force_admin_library_order().await?;
        let personal = self.database.user_uses_admin_library_order(user_id).await?;
        Ok((forced || personal, forced))
    }

    async fn effective_library_order(
        &self,
        user_id: &str,
        is_admin: bool,
    ) -> Result<Vec<String>, LibraryServiceError> {
        let (use_admin, _) = self.uses_admin_library_order(user_id, is_admin).await?;
        if use_admin && !is_admin {
            if let Some(admin_user_id) = self.database.admin_user_id().await? {
                return Ok(self.database.user_library_order(&admin_user_id).await?);
            }
        }
        Ok(self.database.user_library_order(user_id).await?)
    }

    pub async fn set_library_order(
        &self,
        user_id: &str,
        requested_library_ids: &[String],
        accessible_library_ids: &[String],
    ) -> Result<Vec<String>, LibraryServiceError> {
        let ordered = self
            .normalize_library_order(requested_library_ids, accessible_library_ids)
            .await?;
        self.database
            .replace_user_library_order(user_id, &ordered)
            .await?;
        Ok(ordered)
    }

    pub async fn normalize_library_order(
        &self,
        requested_library_ids: &[String],
        accessible_library_ids: &[String],
    ) -> Result<Vec<String>, LibraryServiceError> {
        let accessible = accessible_library_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>();
        let mut seen = HashSet::with_capacity(requested_library_ids.len());
        let mut ordered = Vec::with_capacity(accessible.len());
        for library_id in requested_library_ids {
            if !accessible.contains(library_id) {
                return Err(LibraryServiceError::InvalidLibraryOrder(
                    "媒体库不可访问或不存在".to_owned(),
                ));
            }
            if !seen.insert(library_id.clone()) {
                return Err(LibraryServiceError::InvalidLibraryOrder(
                    "媒体库排序不能包含重复项".to_owned(),
                ));
            }
            ordered.push(library_id.clone());
        }
        let views = self.list_libraries().await?;
        for view in views {
            let library_id = view.library.id.to_string();
            if accessible.contains(&library_id) && seen.insert(library_id.clone()) {
                ordered.push(library_id);
            }
        }
        let global_collections_id = crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned();
        if accessible.contains(&global_collections_id) && seen.insert(global_collections_id.clone())
        {
            ordered.push(global_collections_id);
        }
        Ok(ordered)
    }

    pub async fn get_library(
        &self,
        library_id: LibraryId,
    ) -> Result<LibraryRecord, LibraryServiceError> {
        if Some(library_id) == *GLOBAL_COLLECTION_LIBRARY_UUID {
            let stored = self
                .database
                .find_library(&library_id.to_string())
                .await?
                .ok_or(LibraryServiceError::LibraryNotFound)?;
            return stored_library(stored);
        }
        let access_global_epoch = self.database.access_changes().snapshot("").global;
        let library_version = self.database.library_version();
        let now = Instant::now();
        if let Some(cached) =
            self.library_cache
                .lookup(library_id, access_global_epoch, library_version, now)
        {
            return cached.ok_or(LibraryServiceError::LibraryNotFound);
        }

        let local_generation = self.library_cache.current_generation();
        let read_access_epoch = self.database.access_changes().snapshot("").global;
        let read_library_version = self.database.library_version();
        let stored_libraries = self.database.list_libraries().await?;
        let target_id = library_id.to_string();
        let mut by_id = HashMap::with_capacity(stored_libraries.len());
        for stored in stored_libraries {
            let is_target = stored.id == target_id;
            match stored_library(stored) {
                Ok(record) => {
                    by_id.insert(record.id, record);
                }
                Err(error) if is_target => return Err(error),
                Err(_) => {}
            }
        }
        let result = by_id.get(&library_id).cloned();
        if self.database.access_changes().snapshot("").global == read_access_epoch
            && self.database.library_version() == read_library_version
        {
            self.library_cache.store_if_current(
                local_generation,
                read_access_epoch,
                read_library_version,
                Instant::now(),
                by_id,
            );
        }
        result.ok_or(LibraryServiceError::LibraryNotFound)
    }

    pub async fn update_settings(
        &self,
        library_id: LibraryId,
        settings: LibrarySettingsPatch,
    ) -> Result<LibraryView, LibraryServiceError> {
        validate_scan_concurrency(settings.scan_concurrency)?;
        validate_probe_concurrency(settings.probe_concurrency)?;
        let reconciliation_schedule = normalize_schedule(settings.reconciliation_schedule)?;
        let metadata_schedule = normalize_schedule(settings.metadata_schedule)?;
        let name = settings
            .name
            .as_deref()
            .map(normalize_library_name)
            .transpose()?;
        let requested_kind = settings.kind;
        let kind = requested_kind.map(LibraryKind::as_str);
        let mut chapter_source_id = normalize_chapter_source_patch(settings.chapter_source_id)?;
        let current = self
            .database
            .find_library(&library_id.to_string())
            .await?
            .ok_or(LibraryServiceError::LibraryNotFound)?;
        let current_kind = current
            .kind
            .parse::<LibraryKind>()
            .map_err(|error| LibraryServiceError::InvalidKind(error.to_string()))?;
        let effective_kind = requested_kind.unwrap_or(current_kind);
        let scraper_id = normalize_scraper_patch(settings.scraper_id)?;
        let scrapers = settings
            .scrapers
            .as_deref()
            .map(normalize_scrapers)
            .transpose()?;
        let NormalizedScraperSettings {
            scraper_id,
            scrapers,
        } = normalize_scraper_settings_for_kind(effective_kind, scraper_id, scrapers)?;
        if chapter_source_id
            .as_ref()
            .is_some_and(|value| value.is_some())
            && !effective_kind.supports_chapter_source()
        {
            return Err(LibraryServiceError::InvalidChapterSourceId);
        }
        if !effective_kind.supports_chapter_source() {
            chapter_source_id = Some(None);
        }

        let updated = self
            .database
            .update_library_settings(
                &library_id.to_string(),
                LibrarySettingsUpdate {
                    name: name.as_deref(),
                    kind,
                    is_enabled: settings.is_enabled,
                    realtime_watch_enabled: settings.realtime_watch_enabled,
                    realtime_metadata_auto_match_enabled: settings
                        .realtime_metadata_auto_match_enabled,
                    reconciliation_schedule: reconciliation_schedule
                        .as_ref()
                        .map(|value| value.as_deref()),
                    metadata_schedule: metadata_schedule.as_ref().map(|value| value.as_deref()),
                    scraper_id: scraper_id.as_ref().map(|value| value.as_deref()),
                    scrapers: scrapers.as_deref(),
                    chapter_source_id: chapter_source_id.as_ref().map(|value| value.as_deref()),
                    media_strategy_json: settings
                        .media_strategy_json
                        .as_ref()
                        .map(|value| value.as_deref()),
                    scan_concurrency: settings.scan_concurrency,
                    probe_concurrency: settings.probe_concurrency,
                },
            )
            .await?;
        if !updated {
            return Err(LibraryServiceError::LibraryNotFound);
        }
        let library = self
            .database
            .find_library(&library_id.to_string())
            .await?
            .ok_or(LibraryServiceError::LibraryNotFound)
            .and_then(stored_library)?;
        let roots = self
            .database
            .list_library_roots(&library_id.to_string())
            .await?
            .into_iter()
            .map(stored_library_root)
            .collect::<Result<Vec<_>, _>>()?;
        self.notify_library_changed();
        Ok(LibraryView { library, roots })
    }

    pub async fn add_root(
        &self,
        library_id: LibraryId,
        display_path: &str,
    ) -> Result<AddRootResult, LibraryServiceError> {
        let library_id_text = library_id.to_string();
        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_none()
        {
            return Err(LibraryServiceError::LibraryNotFound);
        }

        let inspection = inspect_root_path(Path::new(display_path)).await?;
        let existing_roots = self.database.list_all_library_roots().await?;
        let mut warnings = Vec::new();
        for existing in existing_roots {
            let existing_path = Path::new(&existing.canonical_path);
            let overlap = classify_root_overlap(&inspection.canonical_path, existing_path);
            if overlap == RootOverlap::Disjoint {
                continue;
            }
            if existing.library_id == library_id_text {
                return Err(match overlap {
                    RootOverlap::Exact => LibraryServiceError::DuplicateRoot,
                    // Disjoint roots were skipped above; keep the arm total without panicking.
                    RootOverlap::Nested | RootOverlap::Disjoint => {
                        LibraryServiceError::OverlappingRoot
                    }
                });
            }
            warnings.push(LibraryWarningCode::CrossLibraryOverlap);
        }

        if !inspection.is_writable {
            warnings.push(LibraryWarningCode::PathNotWritable);
        }

        let canonical_path = inspection.canonical_path.to_string_lossy().into_owned();
        let id = self
            .database
            .find_deleted_library_root_id(&library_id_text, &canonical_path)
            .await?
            .map(|value| {
                value
                    .parse::<LibraryRootId>()
                    .map_err(|_| LibraryServiceError::RootNotFoundAfterInsert)
            })
            .transpose()?
            .unwrap_or_else(LibraryRootId::new);
        if !self
            .database
            .insert_library_root(NewLibraryRoot {
                id: &id.to_string(),
                library_id: &library_id_text,
                canonical_path: &canonical_path,
                display_path,
                is_available: inspection.is_available,
                is_writable: inspection.is_writable,
            })
            .await?
        {
            return Err(LibraryServiceError::LibraryNotFound);
        }
        self.database
            .delete_library_root_history(&library_id_text, &canonical_path)
            .await?;
        let root = self
            .database
            .find_library_root(&id.to_string())
            .await?
            .ok_or(LibraryServiceError::RootNotFoundAfterInsert)
            .and_then(stored_library_root)?;
        self.library_cache.invalidate();
        self.database.bump_library_version();
        self.change_notifier.notify();
        Ok(AddRootResult { root, warnings })
    }

    pub async fn delete_root(
        &self,
        library_id: LibraryId,
        root_id: LibraryRootId,
    ) -> Result<(), LibraryServiceError> {
        if !self
            .database
            .delete_library_root(&library_id.to_string(), &root_id.to_string())
            .await?
        {
            return Err(LibraryServiceError::RootNotFound);
        }
        self.library_cache.invalidate();
        self.database.bump_library_version();
        self.change_notifier.notify();
        Ok(())
    }

    pub async fn delete_library(&self, library_id: LibraryId) -> Result<(), LibraryServiceError> {
        let library_id_text = library_id.to_string();
        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_none()
        {
            return Err(LibraryServiceError::LibraryNotFound);
        }
        if !self.database.delete_library(&library_id_text).await? {
            return Err(LibraryServiceError::LibraryNotFound);
        }
        self.notify_library_changed();
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LibraryView {
    pub library: LibraryRecord,
    pub roots: Vec<LibraryRootRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddRootResult {
    pub root: LibraryRootRecord,
    pub warnings: Vec<LibraryWarningCode>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LibrarySettingsPatch {
    pub name: Option<String>,
    pub kind: Option<LibraryKind>,
    pub is_enabled: Option<bool>,
    pub realtime_watch_enabled: Option<bool>,
    pub realtime_metadata_auto_match_enabled: Option<bool>,
    pub reconciliation_schedule: Option<Option<String>>,
    pub metadata_schedule: Option<Option<String>>,
    pub scraper_id: Option<Option<String>>,
    pub scrapers: Option<Vec<LibraryScraper>>,
    pub chapter_source_id: Option<Option<String>>,
    pub media_strategy_json: Option<Option<String>>,
    pub scan_concurrency: Option<i64>,
    pub probe_concurrency: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LibraryWarningCode {
    CrossLibraryOverlap,
    PathNotWritable,
}

impl LibraryWarningCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CrossLibraryOverlap => "CROSS_LIBRARY_OVERLAP",
            Self::PathNotWritable => "LIBRARY_PATH_NOT_WRITABLE",
        }
    }
}

#[derive(Debug)]
pub enum LibraryServiceError {
    InvalidName,
    InvalidSchedule,
    InvalidConcurrency,
    InvalidLibraryId(String),
    InvalidLibraryOrder(String),
    InvalidRootId(String),
    InvalidKind(String),
    InvalidScraperId,
    InvalidScraperRole(String),
    InvalidScraperOrder(String),
    InvalidChapterSourceId,
    LibraryNotFound,
    RootNotFound,
    RootNotFoundAfterInsert,
    DuplicateRoot,
    OverlappingRoot,
    Path(RootPathError),
    Storage(StorageError),
}

impl fmt::Display for LibraryServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str("library name must be 1-128 characters"),
            Self::InvalidSchedule => {
                formatter.write_str("library schedule must be a valid five-field cron expression")
            }
            Self::InvalidConcurrency => {
                write!(
                    formatter,
                    "library scan concurrency must be between 1 and {MAX_SCAN_CONCURRENCY}; probe concurrency must be between 1 and {MAX_PROBE_CONCURRENCY}"
                )
            }
            Self::InvalidLibraryId(error) => write!(formatter, "invalid library ID: {error}"),
            Self::InvalidLibraryOrder(error) => write!(formatter, "invalid library order: {error}"),
            Self::InvalidRootId(error) => write!(formatter, "invalid library root ID: {error}"),
            Self::InvalidKind(error) => write!(formatter, "invalid library kind: {error}"),
            Self::InvalidScraperId => formatter.write_str("invalid library scraper ID"),
            Self::InvalidScraperRole(error) => {
                write!(formatter, "invalid library scraper role: {error}")
            }
            Self::InvalidScraperOrder(error) => {
                write!(formatter, "invalid library scraper order: {error}")
            }
            Self::InvalidChapterSourceId => {
                formatter.write_str("invalid library chapter source ID")
            }
            Self::LibraryNotFound => formatter.write_str("library not found"),
            Self::RootNotFound => formatter.write_str("library root not found"),
            Self::RootNotFoundAfterInsert => {
                formatter.write_str("library root was inserted but could not be read back")
            }
            Self::DuplicateRoot => formatter.write_str("the root path is already in this library"),
            Self::OverlappingRoot => {
                formatter.write_str("the root path overlaps another root in this library")
            }
            Self::Path(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LibraryServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::InvalidName
            | Self::InvalidSchedule
            | Self::InvalidConcurrency
            | Self::InvalidLibraryId(_)
            | Self::InvalidLibraryOrder(_)
            | Self::InvalidRootId(_)
            | Self::InvalidKind(_)
            | Self::InvalidScraperId
            | Self::InvalidScraperRole(_)
            | Self::InvalidScraperOrder(_)
            | Self::InvalidChapterSourceId
            | Self::LibraryNotFound
            | Self::RootNotFound
            | Self::RootNotFoundAfterInsert
            | Self::DuplicateRoot
            | Self::OverlappingRoot => None,
        }
    }
}

fn order_library_views(views: &mut [LibraryView], saved_order: &[String]) {
    let positions = saved_order
        .iter()
        .enumerate()
        .map(|(position, library_id)| (library_id.as_str(), position))
        .collect::<HashMap<_, _>>();
    views.sort_by(|left, right| {
        let left_id = left.library.id.to_string();
        let right_id = right.library.id.to_string();
        positions
            .get(left_id.as_str())
            .unwrap_or(&usize::MAX)
            .cmp(positions.get(right_id.as_str()).unwrap_or(&usize::MAX))
            .then_with(|| left.library.name.cmp(&right.library.name))
            .then_with(|| left_id.cmp(&right_id))
    });
}

fn validate_scan_concurrency(value: Option<i64>) -> Result<(), LibraryServiceError> {
    if value.is_some_and(|value| !(1..=MAX_SCAN_CONCURRENCY).contains(&value)) {
        return Err(LibraryServiceError::InvalidConcurrency);
    }
    Ok(())
}

fn validate_probe_concurrency(value: Option<i64>) -> Result<(), LibraryServiceError> {
    if value.is_some_and(|value| !(1..=MAX_PROBE_CONCURRENCY).contains(&value)) {
        return Err(LibraryServiceError::InvalidConcurrency);
    }
    Ok(())
}

fn normalize_library_name(value: &str) -> Result<String, LibraryServiceError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 128 {
        return Err(LibraryServiceError::InvalidName);
    }
    Ok(value.to_owned())
}

fn normalize_scraper_id(value: Option<&str>) -> Result<Option<String>, LibraryServiceError> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if value.chars().count() > 64
                || !value.chars().all(|character| {
                    character.is_ascii_lowercase()
                        || character.is_ascii_digit()
                        || "-_.".contains(character)
                })
            {
                Err(LibraryServiceError::InvalidScraperId)
            } else {
                Ok(value.to_owned())
            }
        })
        .transpose()
}

fn normalize_scraper_patch(
    value: Option<Option<String>>,
) -> Result<Option<Option<String>>, LibraryServiceError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(value)) => normalize_scraper_id(Some(&value)).map(Some),
    }
}

fn normalize_scrapers(
    requested: &[LibraryScraper],
) -> Result<Vec<LibraryScraper>, LibraryServiceError> {
    if requested.len() > MAX_LIBRARY_SCRAPERS {
        return Err(LibraryServiceError::InvalidScraperOrder(format!(
            "刮削器数量不能超过 {MAX_LIBRARY_SCRAPERS}"
        )));
    }
    let mut seen = HashSet::with_capacity(requested.len());
    let mut normalized = Vec::with_capacity(requested.len());
    for (position, scraper) in requested.iter().enumerate() {
        let scraper_id = normalize_scraper_id(Some(&scraper.scraper_id))?
            .ok_or(LibraryServiceError::InvalidScraperId)?;
        if !seen.insert(scraper_id.clone()) {
            return Err(LibraryServiceError::InvalidScraperOrder(
                "刮削器不能重复".to_owned(),
            ));
        }
        let position = i64::try_from(position).map_err(|_| {
            LibraryServiceError::InvalidScraperOrder("刮削器位置超出范围".to_owned())
        })?;
        if scraper.position != position {
            return Err(LibraryServiceError::InvalidScraperOrder(
                "刮削器位置必须连续且从 0 开始".to_owned(),
            ));
        }
        if position == 0 && scraper.role != LibraryScraperRole::Primary {
            return Err(LibraryServiceError::InvalidScraperRole(
                "首位刮削器必须是 PRIMARY".to_owned(),
            ));
        }
        if position > 0 && scraper.role == LibraryScraperRole::Primary {
            return Err(LibraryServiceError::InvalidScraperRole(
                "只有首位刮削器可以是 PRIMARY".to_owned(),
            ));
        }
        normalized.push(LibraryScraper {
            scraper_id,
            position,
            role: scraper.role,
        });
    }
    Ok(normalized)
}

fn normalize_scraper_settings_for_kind(
    kind: LibraryKind,
    scraper_id: Option<Option<String>>,
    scrapers: Option<Vec<LibraryScraper>>,
) -> Result<NormalizedScraperSettings, LibraryServiceError> {
    if kind.supports_scrapers() {
        return Ok(NormalizedScraperSettings {
            scraper_id,
            scrapers,
        });
    }
    if scraper_id.as_ref().is_some_and(Option::is_some)
        || scrapers.as_ref().is_some_and(|values| !values.is_empty())
    {
        return Err(LibraryServiceError::InvalidScraperId);
    }
    Ok(NormalizedScraperSettings {
        scraper_id: Some(None),
        scrapers: Some(Vec::new()),
    })
}

fn normalize_chapter_source_id(value: Option<&str>) -> Result<Option<String>, LibraryServiceError> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if value.chars().count() > 128
                || !value.chars().all(|character| {
                    character.is_ascii_lowercase()
                        || character.is_ascii_digit()
                        || "-_.".contains(character)
                })
            {
                Err(LibraryServiceError::InvalidChapterSourceId)
            } else {
                Ok(value.to_owned())
            }
        })
        .transpose()
}

fn normalize_chapter_source_patch(
    value: Option<Option<String>>,
) -> Result<Option<Option<String>>, LibraryServiceError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(value)) => normalize_chapter_source_id(Some(&value)).map(Some),
    }
}

fn normalize_schedule(
    value: Option<Option<String>>,
) -> Result<Option<Option<String>>, LibraryServiceError> {
    value
        .map(|schedule| {
            schedule
                .map(|schedule| {
                    let schedule = schedule.trim().to_owned();
                    if schedule.is_empty()
                        || schedule.chars().count() > MAX_SCHEDULE_LENGTH
                        || validate_cron(&schedule).is_err()
                    {
                        Err(LibraryServiceError::InvalidSchedule)
                    } else {
                        Ok(schedule)
                    }
                })
                .transpose()
        })
        .transpose()
}

impl From<RootPathError> for LibraryServiceError {
    fn from(error: RootPathError) -> Self {
        Self::Path(error)
    }
}

impl From<StorageError> for LibraryServiceError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

fn stored_library(stored: StoredLibrary) -> Result<LibraryRecord, LibraryServiceError> {
    let id = stored
        .id
        .parse()
        .map_err(|error: uuid::Error| LibraryServiceError::InvalidLibraryId(error.to_string()))?;
    let kind = stored
        .kind
        .parse()
        .map_err(|error: crate::library::LibraryKindError| {
            LibraryServiceError::InvalidKind(error.to_string())
        })?;
    Ok(LibraryRecord {
        id,
        name: stored.name,
        kind,
        scraper_id: stored.scraper_id,
        scrapers: stored
            .scrapers
            .into_iter()
            .map(|scraper| {
                Ok(LibraryScraper {
                    scraper_id: scraper.scraper_id,
                    position: scraper.position,
                    role: scraper
                        .role
                        .parse::<LibraryScraperRole>()
                        .map_err(|error| {
                            LibraryServiceError::InvalidScraperRole(error.to_string())
                        })?,
                })
            })
            .collect::<Result<Vec<_>, LibraryServiceError>>()?,
        chapter_source_id: stored.chapter_source_id,
        cover_image_path: stored.cover_image_path,
        cover_image_content_type: stored.cover_image_content_type,
        cover_image_size: stored.cover_image_size,
        cover_image_tag: stored.cover_image_tag,
        is_enabled: stored.is_enabled,
        realtime_watch_enabled: stored.realtime_watch_enabled,
        realtime_metadata_auto_match_enabled: stored.realtime_metadata_auto_match_enabled,
        incremental_schedule: stored.incremental_schedule,
        reconciliation_schedule: stored.reconciliation_schedule,
        metadata_schedule: stored.metadata_schedule,
        media_strategy_json: stored.media_strategy_json,
        scan_concurrency: stored.scan_concurrency,
        probe_concurrency: stored.probe_concurrency,
        last_scan_at: stored.last_scan_at,
    })
}

fn stored_library_root(
    stored: StoredLibraryRoot,
) -> Result<LibraryRootRecord, LibraryServiceError> {
    let id = stored
        .id
        .parse()
        .map_err(|error: uuid::Error| LibraryServiceError::InvalidRootId(error.to_string()))?;
    let library_id = stored
        .library_id
        .parse()
        .map_err(|error: uuid::Error| LibraryServiceError::InvalidLibraryId(error.to_string()))?;
    Ok(LibraryRootRecord {
        id,
        library_id,
        canonical_path: stored.canonical_path.into(),
        display_path: stored.display_path.into(),
        is_available: stored.is_available,
        is_writable: stored.is_writable,
        last_checked_at: stored.last_checked_at,
        unavailable_since: stored.unavailable_since,
        scan_cursor: stored.scan_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        LibraryKind, LibraryScraper, LibraryScraperRole, LibraryService, LibraryServiceError,
        normalize_scraper_settings_for_kind,
    };
    use crate::{
        config::Config, observability::resources::automatic_probe_concurrency, storage::Database,
    };

    #[tokio::test]
    async fn new_library_persists_the_automatic_probe_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryService::new(database);
        let expected = i64::try_from(automatic_probe_concurrency().await)?;

        let library = service
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;

        assert_eq!(library.probe_concurrency, expected);
        Ok(())
    }

    #[tokio::test]
    async fn batched_library_orders_match_single_user_lookups()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryService::new(database.clone());
        let libraries = [
            service
                .create_library("A", LibraryKind::Movie, false)
                .await?,
            service
                .create_library("B", LibraryKind::Movie, false)
                .await?,
            service
                .create_library("C", LibraryKind::Movie, false)
                .await?,
        ];
        let library_ids = libraries
            .iter()
            .map(|library| library.id.to_string())
            .collect::<Vec<_>>();
        let admin_id = "batched-order-admin";
        let order_user_id = "batched-order-user";
        let plain_user_id = "batched-order-plain";
        database
            .insert_user(admin_id, admin_id, admin_id, "test-hash", true, true)
            .await?;
        database
            .insert_user(
                order_user_id,
                order_user_id,
                order_user_id,
                "test-hash",
                false,
                true,
            )
            .await?;
        database
            .insert_user(
                plain_user_id,
                plain_user_id,
                plain_user_id,
                "test-hash",
                false,
                true,
            )
            .await?;
        database
            .replace_user_library_order(
                admin_id,
                &[
                    library_ids[2].clone(),
                    library_ids[1].clone(),
                    library_ids[0].clone(),
                ],
            )
            .await?;
        database
            .replace_user_library_order(order_user_id, &[library_ids[1].clone()])
            .await?;
        for (user_id, is_admin, accessible) in [
            (admin_id.to_owned(), true, library_ids.clone()),
            (order_user_id.to_owned(), false, library_ids.clone()),
            (
                plain_user_id.to_owned(),
                false,
                vec![library_ids[1].clone()],
            ),
        ] {
            let batched = service
                .saved_library_orders_for_users(&[(user_id.clone(), is_admin, accessible.clone())])
                .await?;
            assert_eq!(
                batched.get(&user_id).cloned().unwrap_or_default(),
                service
                    .saved_library_order_for_user(&user_id, is_admin, &accessible)
                    .await?,
                "batched order must match the single-user lookup for {user_id}"
            );
        }
        // A plain user who follows the administrator order sees the administrator's order,
        // including when the server forces it for everyone.
        let followed = service
            .saved_library_orders_for_users(&[(
                plain_user_id.to_owned(),
                false,
                library_ids.clone(),
            )])
            .await?;
        assert_eq!(
            followed.get(plain_user_id).cloned(),
            Some(vec![
                library_ids[2].clone(),
                library_ids[1].clone(),
                library_ids[0].clone(),
            ]),
            "a plain user following the administrator order sees the administrator's order"
        );
        database
            .set_server_settings(90, 1_200_000_000, "{}", true, "STATIC")
            .await?;
        let forced = service
            .saved_library_orders_for_users(&[(
                order_user_id.to_owned(),
                false,
                vec![library_ids[0].clone(), library_ids[2].clone()],
            )])
            .await?;
        assert_eq!(
            forced.get(order_user_id).cloned().unwrap_or_default(),
            service
                .saved_library_order_for_user(
                    order_user_id,
                    false,
                    &[library_ids[0].clone(), library_ids[2].clone()],
                )
                .await?
        );
        database.close().await;
        Ok(())
    }

    #[test]
    fn homevideos_library_settings_clear_old_scrapers_and_reject_new_ones() {
        let settings = normalize_scraper_settings_for_kind(LibraryKind::HomeVideos, None, None)
            .expect("changing to HOMEVIDEOS clears existing scraper settings");
        assert_eq!(settings.scraper_id, Some(None));
        assert_eq!(settings.scrapers, Some(Vec::new()));

        let error = normalize_scraper_settings_for_kind(
            LibraryKind::HomeVideos,
            None,
            Some(vec![LibraryScraper {
                scraper_id: "tmdb".to_owned(),
                position: 0,
                role: LibraryScraperRole::Primary,
            }]),
        )
        .expect_err("HOMEVIDEOS cannot accept a scraper");
        assert!(matches!(error, LibraryServiceError::InvalidScraperId));
    }

    #[tokio::test]
    async fn get_library_caches_hits_and_misses_and_invalidates_immediately_on_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{LibraryId, LibrarySettingsPatch};
        use crate::storage::{GLOBAL_COLLECTION_LIBRARY_ID, LibrarySettingsUpdate};

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryService::new(database.clone());
        let peer_service = LibraryService::new(database.clone());

        let movies = service
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;

        // Warm the cache with one lookup, then verify both positive hits and negative lookups
        // (such as media item UUIDs probed as potential libraries) execute zero SQL queries.
        assert_eq!(service.get_library(movies.id).await?.name, "Movies");
        database.reset_query_count();
        assert_eq!(service.get_library(movies.id).await?.name, "Movies");
        assert!(matches!(
            service.get_library(LibraryId::new()).await,
            Err(LibraryServiceError::LibraryNotFound)
        ));
        assert_eq!(
            database.query_count(),
            0,
            "warm LibraryService cache must serve both hits and unknown UUIDs with zero queries"
        );

        // Mutations on the same LibraryService invalidate synchronously before returning.
        service
            .update_settings(
                movies.id,
                LibrarySettingsPatch {
                    name: Some("Films".to_owned()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(service.get_library(movies.id).await?.name, "Films");

        // Mutations through a separate LibraryService clone/instance on the same Database
        // immediately invalidate via AccessChangeEpochs.
        let shows = peer_service
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        assert_eq!(service.get_library(shows.id).await?.name, "Shows");

        // Direct Database visibility writes (e.g. disable / delete) also invalidate immediately.
        database
            .update_library_settings(
                &movies.id.to_string(),
                LibrarySettingsUpdate {
                    name: None,
                    kind: None,
                    is_enabled: Some(false),
                    realtime_watch_enabled: None,
                    realtime_metadata_auto_match_enabled: None,
                    reconciliation_schedule: None,
                    metadata_schedule: None,
                    scraper_id: None,
                    scrapers: None,
                    chapter_source_id: None,
                    media_strategy_json: None,
                    scan_concurrency: None,
                    probe_concurrency: None,
                },
            )
            .await?;
        assert!(!service.get_library(movies.id).await?.is_enabled);

        service.delete_library(shows.id).await?;
        assert!(matches!(
            service.get_library(shows.id).await,
            Err(LibraryServiceError::LibraryNotFound)
        ));

        // The system global collections library is excluded from `list_libraries()` but must
        // remain resolvable via `get_library()`.
        let global_id: LibraryId = GLOBAL_COLLECTION_LIBRARY_ID.parse()?;
        let global_library = service.get_library(global_id).await?;
        assert_eq!(global_library.id, global_id);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn list_libraries_caches_full_views_and_merges_user_views_and_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::LibrarySettingsPatch;

        let temp_dir = tempfile::tempdir()?;
        let root_a = temp_dir.path().join("root-a");
        let root_b = temp_dir.path().join("root-b");
        tokio::fs::create_dir_all(&root_a).await?;
        tokio::fs::create_dir_all(&root_b).await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = LibraryService::new(database.clone());
        let peer = LibraryService::new(database.clone());

        let movies = service
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let shows = service
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        let added_root = service
            .add_root(movies.id, root_a.to_str().ok_or("utf8 path")?)
            .await?;

        // First call populates the full LibraryView cache and also serves `get_library` hits.
        let initial = service.list_libraries().await?;
        assert_eq!(initial.len(), 2);
        database.reset_query_count();
        let cached = service.list_libraries().await?;
        assert_eq!(cached, initial);
        assert_eq!(service.get_library(movies.id).await?.name, "Movies");
        assert_eq!(
            database.query_count(),
            0,
            "warm list_libraries() and get_library() must execute zero SQL queries"
        );

        // Root add/delete invalidates immediately across sibling service instances.
        peer.add_root(shows.id, root_b.to_str().ok_or("utf8 path")?)
            .await?;
        let after_root_add = service.list_libraries().await?;
        assert_eq!(
            after_root_add
                .iter()
                .find(|view| view.library.id == shows.id)
                .map(|view| view.roots.len()),
            Some(1)
        );
        service.delete_root(movies.id, added_root.root.id).await?;
        let after_root_del = service.list_libraries().await?;
        assert_eq!(
            after_root_del
                .iter()
                .find(|view| view.library.id == movies.id)
                .map(|view| view.roots.len()),
            Some(0)
        );

        // Library settings update invalidates immediately.
        service
            .update_settings(
                movies.id,
                LibrarySettingsPatch {
                    name: Some("Cinema".to_owned()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            service
                .list_libraries()
                .await?
                .iter()
                .find(|view| view.library.id == movies.id)
                .map(|view| view.library.name.as_str()),
            Some("Cinema")
        );

        // Merged `list_libraries_and_order_for_user` matches the separate calls while executing
        // `effective_library_order` once.
        let user_id = "views-order-user";
        database
            .insert_user(user_id, user_id, user_id, "hash", true, true)
            .await?;
        let scope = vec![shows.id.to_string(), movies.id.to_string()];
        database.replace_user_library_order(user_id, &scope).await?;
        // Warm cache first so only the order lookup touches the DB.
        let _ = service.list_libraries().await?;
        database.reset_query_count();
        let (merged_views, merged_order) = service
            .list_libraries_and_order_for_user(user_id, true, &scope)
            .await?;
        let merged_queries = database.query_count();

        let expected_views = service
            .list_libraries_for_user(user_id, true, &scope)
            .await?;
        let expected_order = service
            .saved_library_order_for_user(user_id, true, &scope)
            .await?;
        assert_eq!(merged_views, expected_views);
        assert_eq!(merged_order, expected_order);
        assert_eq!(
            merged_views
                .iter()
                .map(|view| view.library.id)
                .collect::<Vec<_>>(),
            vec![shows.id, movies.id]
        );
        assert_eq!(
            merged_queries, 2,
            "merged lookup should only read user_uses_admin_library_order + user_library_order once"
        );

        database.close().await;
        Ok(())
    }
}
