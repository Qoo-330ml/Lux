//! Emby Virtual Catalog & Media Request orchestration service (ADR-058).
//!
//! Surfaces un-ingested external TMDB catalog items inside Emby search, detail, seasons/episodes,
//! images, and favorites endpoints while keeping zero fake files or rows in Lux's core media DB.
//! All mutations and request records live in embedded `hexgate.db` via in-process calls.

pub mod id;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex as StdMutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hexgate_db::{MediaRequestRow, VirtualCatalogSettings, parse_seasons_json};
use hexgate_server::hexgate_organizer::tmdb::{
    TmdbDiscoverItem, TmdbMetadataDetails, TmdbSubscriptionDetails,
};
use hexgate_server::routes::media_requests::{
    MediaRequestActionError, SubmitMediaRequestInput, notify_media_request_fulfilled,
    resolve_effective_policy, submit_media_request, withdraw_media_request,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, RwLock as AsyncRwLock, futures::OwnedNotified};

use crate::application::{
    access::AccessPrincipal,
    catalog::CatalogService,
    discover::{
        DiscoverChartsService,
        images::{CachedDiscoverImage, DiscoverImageError},
    },
    hexgate::EmbeddedHexgateHandle,
};
use crate::storage::Database;

pub use id::{VirtualItemId, VirtualItemKind, VirtualProvider};

const SEARCH_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const DETAIL_CACHE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const SETTINGS_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_SEARCH_CACHE_ENTRIES: usize = 256;
const MAX_DETAIL_CACHE_ENTRIES: usize = 512;
const MAX_INFLIGHT_TMDB_CALLS: usize = 256;
const RECONCILE_MIN_INTERVAL_SECS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualSearchScope {
    All,
    MoviesOnly,
    SeriesOnly,
}

#[derive(Debug, Clone)]
pub enum VirtualFavoriteError {
    NotFound,
    Forbidden(String),
    TooManyRequests(String),
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualImageError {
    Unauthorized,
    NotFound,
    Upstream,
}

#[derive(Clone)]
struct TimedCacheEntry<T> {
    value: T,
    expires_at: Instant,
}

impl<T> TimedCacheEntry<T> {
    fn new(value: T, ttl: Duration) -> Self {
        Self {
            value,
            expires_at: Instant::now() + ttl,
        }
    }

    fn is_fresh(&self) -> bool {
        Instant::now() < self.expires_at
    }
}

type TimedCacheMap<K, V> = Arc<AsyncRwLock<HashMap<K, TimedCacheEntry<V>>>>;

struct SingleFlightSlot<V> {
    notify: Arc<Notify>,
    outcome: StdMutex<Option<V>>,
}

impl<V: Clone> SingleFlightSlot<V> {
    fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            outcome: StdMutex::new(None),
        }
    }

    fn set_outcome(&self, value: V) {
        let mut guard = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(value);
    }

    fn get_outcome(&self) -> Option<V> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct SingleFlightGuard<K: Eq + Hash, V> {
    in_flight: Arc<StdMutex<HashMap<K, Arc<SingleFlightSlot<V>>>>>,
    key: K,
    slot: Arc<SingleFlightSlot<V>>,
}

impl<K: Eq + Hash, V> Drop for SingleFlightGuard<K, V> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                guard.remove(&self.key);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

struct SingleFlightMap<K: Eq + Hash, V> {
    in_flight: Arc<StdMutex<HashMap<K, Arc<SingleFlightSlot<V>>>>>,
}

impl<K: Eq + Hash, V> Clone for SingleFlightMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            in_flight: Arc::clone(&self.in_flight),
        }
    }
}

impl<K: Eq + Hash + Clone, V: Clone> SingleFlightMap<K, V> {
    fn new() -> Self {
        Self {
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    async fn run<F, Fut>(&self, key: K, mut work: F) -> V
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = V>,
    {
        enum Role<K: Eq + Hash, V> {
            Leader(SingleFlightGuard<K, V>),
            Follower {
                slot: Arc<SingleFlightSlot<V>>,
                notified: Pin<Box<OwnedNotified>>,
            },
            Bypass,
        }

        loop {
            let role = {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing) = guard.get(&key) {
                    let slot = Arc::clone(existing);
                    let mut notified = Box::pin(Arc::clone(&slot.notify).notified_owned());
                    notified.as_mut().enable();
                    Role::Follower { slot, notified }
                } else if guard.len() >= MAX_INFLIGHT_TMDB_CALLS {
                    Role::Bypass
                } else {
                    let slot = Arc::new(SingleFlightSlot::new());
                    guard.insert(key.clone(), Arc::clone(&slot));
                    Role::Leader(SingleFlightGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        key: key.clone(),
                        slot,
                    })
                }
            };

            match role {
                Role::Follower { slot, notified } => {
                    notified.await;
                    if let Some(outcome) = slot.get_outcome() {
                        return outcome;
                    }
                }
                Role::Leader(guard) => {
                    let result = work().await;
                    guard.slot.set_outcome(result.clone());
                    drop(guard);
                    return result;
                }
                Role::Bypass => return work().await,
            }
        }
    }
}

#[derive(Clone)]
pub struct VirtualCatalogService {
    database: Database,
    catalog: CatalogService,
    discover: DiscoverChartsService,
    hexgate: Arc<RwLock<Option<EmbeddedHexgateHandle>>>,
    settings_cache: Arc<RwLock<Option<TimedCacheEntry<VirtualCatalogSettings>>>>,
    search_cache: TimedCacheMap<String, Vec<TmdbDiscoverItem>>,
    metadata_cache: TimedCacheMap<(String, i64), TmdbMetadataDetails>,
    sub_detail_cache: TimedCacheMap<(String, i64), TmdbSubscriptionDetails>,
    search_flights: SingleFlightMap<String, Vec<TmdbDiscoverItem>>,
    metadata_flights: SingleFlightMap<(String, i64), Option<TmdbMetadataDetails>>,
    sub_detail_flights: SingleFlightMap<(String, i64), Option<TmdbSubscriptionDetails>>,
    last_reconcile_epoch: Arc<AtomicU64>,
}

impl VirtualCatalogService {
    pub fn new(
        database: Database,
        catalog: CatalogService,
        discover: DiscoverChartsService,
    ) -> Self {
        Self {
            database,
            catalog,
            discover,
            hexgate: Arc::new(RwLock::new(None)),
            settings_cache: Arc::new(RwLock::new(None)),
            search_cache: Arc::new(AsyncRwLock::new(HashMap::new())),
            metadata_cache: Arc::new(AsyncRwLock::new(HashMap::new())),
            sub_detail_cache: Arc::new(AsyncRwLock::new(HashMap::new())),
            search_flights: SingleFlightMap::new(),
            metadata_flights: SingleFlightMap::new(),
            sub_detail_flights: SingleFlightMap::new(),
            last_reconcile_epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_hexgate(&self, handle: Option<EmbeddedHexgateHandle>) {
        let mut guard = self
            .hexgate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = handle;
        self.invalidate_settings_cache();
    }

    /// Invalidates the short-TTL cached `VirtualCatalogSettings` snapshot.
    pub fn invalidate_settings_cache(&self) {
        let mut guard = self
            .settings_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    fn hexgate_handle(&self) -> Option<EmbeddedHexgateHandle> {
        self.hexgate
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn get_virtual_catalog_settings_cached(
        &self,
        handle: &EmbeddedHexgateHandle,
    ) -> Option<VirtualCatalogSettings> {
        {
            let guard = self
                .settings_cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.as_ref()
                && entry.is_fresh()
            {
                return Some(entry.value.clone());
            }
        }
        let settings = handle
            .state()
            .store
            .get_virtual_catalog_settings()
            .await
            .ok()?;
        // Only cache enabled settings so toggling virtual catalog from disabled -> enabled takes
        // effect immediately while steady-state enabled image/search bursts avoid per-request DB reads.
        if settings.enabled {
            let mut guard = self
                .settings_cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(TimedCacheEntry::new(settings.clone(), SETTINGS_CACHE_TTL));
        } else {
            self.invalidate_settings_cache();
        }
        Some(settings)
    }

    /// Loads current virtual catalog settings if Hexgate is mounted and the feature is enabled
    /// for the given user (not disabled by group policy).
    pub async fn enabled_settings_for_user(
        &self,
        principal: AccessPrincipal,
    ) -> Option<(EmbeddedHexgateHandle, VirtualCatalogSettings, String)> {
        let handle = self.hexgate_handle()?;
        let settings = self.get_virtual_catalog_settings_cached(&handle).await?;
        if !settings.enabled {
            return None;
        }
        let user_id = principal.user_id_string();
        let policy = resolve_effective_policy(handle.state(), &user_id, principal.is_admin).await;
        if !principal.is_admin && policy.mode == "disabled" {
            return None;
        }
        Some((handle, settings, policy.mode))
    }

    /// Searches external TMDB for un-ingested movies/TV shows matching `raw_query`, deduplicates
    /// against Lux's `media_item_provider_ids` index, and returns ready-to-serialize Emby
    /// `BaseItemDto` JSON objects. Always returns an empty Vec on timeout, error, or when disabled.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_emby_items(
        &self,
        principal: AccessPrincipal,
        server_id: &str,
        raw_query: &str,
        scope: VirtualSearchScope,
        existing_tmdb_keys: &HashSet<(String, i64)>,
        max_items: usize,
    ) -> Vec<Value> {
        let trimmed = raw_query.trim();
        if trimmed.chars().count() < 2 || max_items == 0 {
            return Vec::new();
        }
        let Some((handle, settings, policy_mode)) = self.enabled_settings_for_user(principal).await
        else {
            return Vec::new();
        };
        let cap = max_items.min(settings.max_virtual_results);
        if cap == 0 {
            return Vec::new();
        }

        let candidates = self
            .fetch_tmdb_search_with_timeout(
                &handle,
                trimmed,
                scope,
                Duration::from_millis(settings.search_timeout_ms),
            )
            .await;
        if candidates.is_empty() {
            return Vec::new();
        }

        let filtered = self
            .dedup_against_local_library(candidates, existing_tmdb_keys, cap)
            .await;
        if filtered.is_empty() {
            return Vec::new();
        }

        let user_id = principal.user_id_string();
        let (user_fav_keys, request_map) = tokio::join!(
            self.load_user_active_request_keys(&handle, &user_id),
            self.load_requests_for_discover_items(&handle, &filtered),
        );

        filtered
            .into_iter()
            .filter_map(|item| {
                let vid = virtual_id_for_discover(&item)?;
                let kind_norm = normalize_kind(&item.kind);
                let is_fav = user_fav_keys.contains(&(kind_norm.to_owned(), item.tmdb_id));
                let req = request_map.get(&(kind_norm.to_owned(), item.tmdb_id));
                Some(project_discover_item_to_emby_dto(
                    &item,
                    vid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    req,
                ))
            })
            .collect()
    }

    /// Searches external TMDB for `/Search/Hints` and returns Emby `SearchHint` JSON objects.
    pub async fn search_emby_hints(
        &self,
        principal: AccessPrincipal,
        raw_query: &str,
        scope: VirtualSearchScope,
        existing_tmdb_keys: &HashSet<(String, i64)>,
        max_items: usize,
    ) -> Vec<Value> {
        let trimmed = raw_query.trim();
        if trimmed.chars().count() < 2 || max_items == 0 {
            return Vec::new();
        }
        let Some((handle, settings, _policy_mode)) =
            self.enabled_settings_for_user(principal).await
        else {
            return Vec::new();
        };
        let cap = max_items.min(settings.max_virtual_results);
        if cap == 0 {
            return Vec::new();
        }
        let candidates = self
            .fetch_tmdb_search_with_timeout(
                &handle,
                trimmed,
                scope,
                Duration::from_millis(settings.search_timeout_ms),
            )
            .await;
        let filtered = self
            .dedup_against_local_library(candidates, existing_tmdb_keys, cap)
            .await;
        filtered
            .into_iter()
            .filter_map(|item| {
                let vid = virtual_id_for_discover(&item)?;
                let display_name = apply_title_badge(&item.title, &settings);
                let mut obj = json!({
                    "Id": vid.to_emby_id(),
                    "ItemId": vid.to_emby_id(),
                    "Name": display_name,
                    "Type": vid.kind.emby_type(),
                    "MediaType": "Video",
                    "ProductionYear": item.year,
                });
                if let Some(tag) = stable_image_tag(&item.poster_path)
                    && let Some(map) = obj.as_object_mut()
                {
                    map.insert("PrimaryImageTag".to_owned(), json!(tag));
                }
                Some(obj)
            })
            .collect()
    }

    /// Builds a complete Emby `BaseItemDto` detail payload for a virtual item ID.
    pub async fn get_emby_item_detail(
        &self,
        principal: AccessPrincipal,
        server_id: &str,
        vid: VirtualItemId,
    ) -> Option<Value> {
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = vid.tmdb_id()?;
        let kind = vid.kind.hexgate_kind();
        let meta = self
            .fetch_metadata_details_cached(&handle, kind, tmdb_id)
            .await?;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request(kind, tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        match vid.kind {
            VirtualItemKind::Movie | VirtualItemKind::Series => {
                Some(project_metadata_detail_to_emby_dto(
                    &meta,
                    vid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
            VirtualItemKind::Season => {
                let sub = self
                    .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
                    .await;
                Some(project_season_detail_to_emby_dto(
                    &meta,
                    sub.as_ref(),
                    vid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
            VirtualItemKind::Episode => {
                let sub = self
                    .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
                    .await;
                Some(project_episode_detail_to_emby_dto(
                    &meta,
                    sub.as_ref(),
                    vid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
        }
    }

    /// Lists virtual seasons for a virtual TV series (`GET /Shows/{series_id}/Seasons`).
    pub async fn list_emby_seasons(
        &self,
        principal: AccessPrincipal,
        server_id: &str,
        series_vid: VirtualItemId,
        offset: usize,
        limit: usize,
    ) -> Option<(Vec<Value>, usize)> {
        if series_vid.kind != VirtualItemKind::Series {
            return None;
        }
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = series_vid.tmdb_id()?;
        let meta = self
            .fetch_metadata_details_cached(&handle, "tv", tmdb_id)
            .await?;
        let sub = self
            .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
            .await;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request("tv", tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        let mut season_numbers: Vec<i32> = if let Some(ref sub_det) = sub
            && !sub_det.seasons.is_empty()
        {
            sub_det
                .seasons
                .iter()
                .map(|s| s.season_number)
                .filter(|&n| n > 0 || (n == 0 && settings.include_specials))
                .collect()
        } else {
            meta.seasons
                .iter()
                .map(|s| s.season_number)
                .filter(|&n| n > 0 || (n == 0 && settings.include_specials))
                .collect()
        };
        season_numbers.sort_unstable();
        season_numbers.dedup();

        let total = season_numbers.len();
        let page_items: Vec<Value> = season_numbers
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter_map(|sn| {
                let svid = VirtualItemId::tmdb_season(tmdb_id, sn)?;
                Some(project_season_detail_to_emby_dto(
                    &meta,
                    sub.as_ref(),
                    svid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            })
            .collect();
        Some((page_items, total))
    }

    /// Lists virtual episodes for a virtual TV series / season (`GET /Shows/{series_id}/Episodes`).
    pub async fn list_emby_episodes(
        &self,
        principal: AccessPrincipal,
        server_id: &str,
        series_vid: VirtualItemId,
        season_filter: Option<VirtualItemId>,
        offset: usize,
        limit: usize,
    ) -> Option<(Vec<Value>, usize)> {
        if series_vid.kind != VirtualItemKind::Series {
            return None;
        }
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = series_vid.tmdb_id()?;
        let meta = self
            .fetch_metadata_details_cached(&handle, "tv", tmdb_id)
            .await?;
        let sub = self
            .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
            .await?;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request("tv", tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        let target_season = season_filter.and_then(|sv| {
            (sv.kind == VirtualItemKind::Season && sv.provider_id == series_vid.provider_id)
                .then_some(sv.season as i32)
        });

        let mut all_episodes: Vec<(i32, i32)> = Vec::new();
        for s in &sub.seasons {
            if s.season_number == 0 && !settings.include_specials && target_season != Some(0) {
                continue;
            }
            if let Some(wanted) = target_season
                && s.season_number != wanted
            {
                continue;
            }
            if !s.episodes.is_empty() {
                for ep in &s.episodes {
                    if ep.number > 0 {
                        all_episodes.push((s.season_number, ep.number));
                    }
                }
            } else if s.episode_count > 0 {
                for ep_num in 1..=s.episode_count.min(200) {
                    all_episodes.push((s.season_number, ep_num));
                }
            }
        }

        let total = all_episodes.len();
        let page_items: Vec<Value> = all_episodes
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter_map(|(sn, en)| {
                let evid = VirtualItemId::tmdb_episode(tmdb_id, sn, en)?;
                Some(project_episode_detail_to_emby_dto(
                    &meta,
                    Some(&sub),
                    evid,
                    server_id,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            })
            .collect();
        Some((page_items, total))
    }

    /// Returns active unfulfilled media requests for `principal` formatted as Emby `BaseItemDto`s
    /// so players' Favorites tab displays pending/subscribed requests live.
    pub async fn list_user_favorite_virtual_items(
        &self,
        principal: AccessPrincipal,
        server_id: &str,
    ) -> Vec<Value> {
        let Some((handle, settings, policy_mode)) = self.enabled_settings_for_user(principal).await
        else {
            return Vec::new();
        };
        if !settings.show_requests_in_favorites {
            return Vec::new();
        }
        self.maybe_reconcile_fulfilled_requests_throttled(&handle, &settings)
            .await;

        let user_id = principal.user_id_string();
        let Ok(rows) = handle
            .state()
            .store
            .list_user_active_media_requests(&user_id)
            .await
        else {
            return Vec::new();
        };
        if rows.is_empty() {
            return Vec::new();
        }

        // Exclude any item that has already landed in Lux library.
        let movie_ids: Vec<i64> = rows
            .iter()
            .filter(|r| r.kind == "movie")
            .map(|r| r.tmdb_id)
            .collect();
        let tv_ids: Vec<i64> = rows
            .iter()
            .filter(|r| r.kind == "tv")
            .map(|r| r.tmdb_id)
            .collect();
        let (owned_movies, owned_tv) = tokio::join!(
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("movie", &movie_ids),
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("tv", &tv_ids),
        );
        let owned_movies = owned_movies.unwrap_or_default();
        let owned_tv = owned_tv.unwrap_or_default();

        rows.into_iter()
            .filter(|r| {
                if r.kind == "movie" {
                    !owned_movies.contains_key(&r.tmdb_id)
                } else {
                    !owned_tv.contains_key(&r.tmdb_id)
                }
            })
            .filter_map(|r| {
                let vid = if r.kind == "movie" {
                    VirtualItemId::tmdb_movie(r.tmdb_id)?
                } else {
                    VirtualItemId::tmdb_series(r.tmdb_id)?
                };
                Some(project_request_row_to_emby_dto(
                    &r,
                    vid,
                    server_id,
                    &settings,
                    &policy_mode,
                ))
            })
            .collect()
    }

    /// Proxies poster/backdrop/season artwork for a virtual item through Lux's `DiscoverImageProxy`.
    ///
    /// When `require_tag` is `Some(expected)` (for unauthenticated Emby clients fetching a tagged
    /// image URL), the request is only served if `expected` matches the deterministic image tag.
    pub async fn fetch_virtual_image(
        &self,
        vid: VirtualItemId,
        image_type: &str,
        _image_index: i64,
        require_tag: Option<&str>,
    ) -> Result<(CachedDiscoverImage, Option<String>), VirtualImageError> {
        let handle = self.hexgate_handle().ok_or(VirtualImageError::NotFound)?;
        let settings = self
            .get_virtual_catalog_settings_cached(&handle)
            .await
            .ok_or(VirtualImageError::NotFound)?;
        if !settings.enabled {
            return Err(VirtualImageError::NotFound);
        }
        let tmdb_id = vid.tmdb_id().ok_or(VirtualImageError::NotFound)?;
        let kind = vid.kind.hexgate_kind();
        let meta = self
            .fetch_metadata_details_cached(&handle, kind, tmdb_id)
            .await
            .ok_or(VirtualImageError::NotFound)?;

        let img_type_lower = image_type.trim().to_ascii_lowercase();
        let (size, raw_path) = match img_type_lower.as_str() {
            "backdrop" | "fanart" | "thumb" | "art" | "banner" => {
                let path = if !meta.backdrop_path.trim().is_empty() {
                    meta.backdrop_path.as_str()
                } else {
                    meta.poster_path.as_str()
                };
                ("w1280", path)
            }
            "logo" => {
                let path = if !meta.logo_path.trim().is_empty() {
                    meta.logo_path.as_str()
                } else {
                    return Err(VirtualImageError::NotFound);
                };
                ("w500", path)
            }
            _ => {
                // Primary / Poster (use season-specific poster if available for Season items)
                let season_poster = if vid.kind == VirtualItemKind::Season {
                    meta.seasons
                        .iter()
                        .find(|s| s.season_number == vid.season as i32)
                        .map(|s| s.poster_path.as_str())
                        .filter(|p| !p.trim().is_empty())
                } else {
                    None
                };
                let path = season_poster.unwrap_or(meta.poster_path.as_str());
                ("w500", path)
            }
        };
        if raw_path.trim().is_empty() {
            return Err(VirtualImageError::NotFound);
        }
        let tag = stable_image_tag(raw_path);
        if let Some(expected_tag) = require_tag
            && tag.as_deref() != Some(expected_tag.trim())
        {
            return Err(VirtualImageError::Unauthorized);
        }
        let clean_path = raw_path.trim().trim_start_matches('/');
        let image = self
            .discover
            .fetch_tmdb_image(size, clean_path)
            .await
            .map_err(|err| match err {
                DiscoverImageError::NotFound => VirtualImageError::NotFound,
                _ => VirtualImageError::Upstream,
            })?;
        Ok((image, tag))
    }

    /// Handles Emby `POST/DELETE /Users/{user_id}/FavoriteItems/{virtual_id}` by creating/voting
    /// on a media request (or directly subscribing for admins / `auto_approve` groups), or safely
    /// withdrawing the user's vote on unfavorite.
    pub async fn handle_emby_favorite(
        &self,
        principal: AccessPrincipal,
        username: &str,
        source_client: &str,
        vid: VirtualItemId,
        favorite: bool,
    ) -> Result<Value, VirtualFavoriteError> {
        let is_fav = self
            .handle_virtual_favorite(
                principal,
                username,
                "emby_favorite",
                source_client,
                vid,
                favorite,
            )
            .await?;
        Ok(emby_virtual_user_data_json(is_fav))
    }

    /// Handles native Lux `PUT /api/v1/items/{virtual_id}/favorite` with the same request /
    /// auto-subscribe workflow as Emby.
    pub async fn handle_lux_favorite(
        &self,
        principal: AccessPrincipal,
        username: &str,
        source_client: &str,
        vid: VirtualItemId,
        favorite: bool,
    ) -> Result<bool, VirtualFavoriteError> {
        self.handle_virtual_favorite(
            principal,
            username,
            "lux_favorite",
            source_client,
            vid,
            favorite,
        )
        .await
    }

    /// Returns whether `principal` currently has an active media request vote for `vid`.
    /// Returns `None` when virtual catalog is disabled for this user or `vid` is unsupported.
    pub async fn is_virtual_item_favorite(
        &self,
        principal: AccessPrincipal,
        vid: VirtualItemId,
    ) -> Option<bool> {
        let (handle, _settings, _policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = vid.tmdb_id()?;
        let kind = vid.kind.hexgate_kind();
        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request(kind, tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };
        Some(is_fav)
    }

    async fn handle_virtual_favorite(
        &self,
        principal: AccessPrincipal,
        username: &str,
        source_channel: &str,
        source_client: &str,
        vid: VirtualItemId,
        favorite: bool,
    ) -> Result<bool, VirtualFavoriteError> {
        let Some((handle, _settings, _policy_mode)) =
            self.enabled_settings_for_user(principal).await
        else {
            return Err(VirtualFavoriteError::NotFound);
        };
        let tmdb_id = vid.tmdb_id().ok_or(VirtualFavoriteError::NotFound)?;
        let kind = vid.kind.hexgate_kind();
        let user_id = principal.user_id_string();

        if !favorite {
            withdraw_media_request(handle.state(), kind, tmdb_id, &user_id)
                .await
                .map_err(|_| VirtualFavoriteError::Unavailable)?;
            return Ok(false);
        }

        // Resolve TMDB metadata so the request row carries rich title, year, poster & backdrop.
        let meta = self
            .fetch_metadata_details_cached(&handle, kind, tmdb_id)
            .await;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("TMDB #{tmdb_id}"));
        let original_title = meta
            .as_ref()
            .map(|m| m.original_title.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| title.clone());
        let year = meta
            .as_ref()
            .and_then(|m| parse_year_from_date(&m.release_date))
            .unwrap_or(0) as i64;
        let poster_path = meta
            .as_ref()
            .map(|m| m.poster_path.clone())
            .unwrap_or_default();
        let backdrop_path = meta
            .as_ref()
            .map(|m| m.backdrop_path.clone())
            .unwrap_or_default();

        // Series/Movie favorite -> [] (all regular seasons / movie).
        // Season or Episode favorite -> [season] (precise season subscription).
        let requested_seasons = match vid.kind {
            VirtualItemKind::Season | VirtualItemKind::Episode => vec![vid.season as i64],
            VirtualItemKind::Movie | VirtualItemKind::Series => Vec::new(),
        };

        match submit_media_request(
            handle.state(),
            SubmitMediaRequestInput {
                kind: kind.to_owned(),
                tmdb_id,
                douban_id: String::new(),
                title,
                original_title,
                year,
                poster_path,
                backdrop_path,
                requested_seasons,
                lux_user_id: user_id,
                lux_username: username.trim().to_owned(),
                is_admin: principal.is_admin,
                source_channel: source_channel.to_owned(),
                source_client: source_client.trim().to_owned(),
            },
        )
        .await
        {
            Ok(_res) => Ok(true),
            Err(MediaRequestActionError::Disabled) => Err(VirtualFavoriteError::NotFound),
            Err(MediaRequestActionError::ViewOnly) => Err(VirtualFavoriteError::Forbidden(
                "当前账号组仅支持浏览，未开放求片/订阅权限".to_owned(),
            )),
            Err(MediaRequestActionError::CooldownActive { days_remaining }) => {
                Err(VirtualFavoriteError::TooManyRequests(format!(
                    "该作品近期未通过审核，请 {days_remaining} 天后再试"
                )))
            }
            Err(MediaRequestActionError::QuotaExceeded(msg)) => {
                Err(VirtualFavoriteError::TooManyRequests(msg))
            }
            Err(MediaRequestActionError::QuotaChargeFailed(msg)) => {
                Err(VirtualFavoriteError::Forbidden(msg))
            }
            Err(MediaRequestActionError::NotFound(_)) => Err(VirtualFavoriteError::NotFound),
            Err(MediaRequestActionError::InvalidInput(msg)) => {
                Err(VirtualFavoriteError::Forbidden(msg))
            }
            Err(MediaRequestActionError::Internal(_)) => Err(VirtualFavoriteError::Unavailable),
        }
    }

    // -------------------------------------------------------------------------
    // Native Lux `/api/v1` Virtual Catalog Endpoints
    // -------------------------------------------------------------------------

    /// Searches external TMDB for un-ingested movies/TV shows matching `raw_query`, deduplicates
    /// against Lux's `media_item_provider_ids` index, and returns ready-to-serialize Lux `/api/v1`
    /// item JSON objects. Always returns an empty Vec on timeout, error, or when disabled.
    pub async fn search_lux_items(
        &self,
        principal: AccessPrincipal,
        raw_query: &str,
        existing_tmdb_keys: &HashSet<(String, i64)>,
        max_items: usize,
    ) -> Vec<Value> {
        let trimmed = raw_query.trim();
        if trimmed.chars().count() < 2 || max_items == 0 {
            return Vec::new();
        }
        let Some((handle, settings, policy_mode)) = self.enabled_settings_for_user(principal).await
        else {
            return Vec::new();
        };
        let cap = max_items.min(settings.max_virtual_results);
        if cap == 0 {
            return Vec::new();
        }

        let candidates = self
            .fetch_tmdb_search_with_timeout(
                &handle,
                trimmed,
                VirtualSearchScope::All,
                Duration::from_millis(settings.search_timeout_ms),
            )
            .await;
        if candidates.is_empty() {
            return Vec::new();
        }

        let filtered = self
            .dedup_against_local_library(candidates, existing_tmdb_keys, cap)
            .await;
        if filtered.is_empty() {
            return Vec::new();
        }

        let user_id = principal.user_id_string();
        let (user_fav_keys, request_map) = tokio::join!(
            self.load_user_active_request_keys(&handle, &user_id),
            self.load_requests_for_discover_items(&handle, &filtered),
        );

        filtered
            .into_iter()
            .filter_map(|item| {
                let vid = virtual_id_for_discover(&item)?;
                let kind_norm = normalize_kind(&item.kind);
                let is_fav = user_fav_keys.contains(&(kind_norm.to_owned(), item.tmdb_id));
                let req = request_map.get(&(kind_norm.to_owned(), item.tmdb_id));
                Some(project_discover_item_to_lux_dto(
                    &item,
                    vid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    req,
                ))
            })
            .collect()
    }

    /// Builds a complete native Lux `/api/v1/items/{id}` detail payload for a virtual item ID.
    pub async fn get_lux_item_detail(
        &self,
        principal: AccessPrincipal,
        vid: VirtualItemId,
    ) -> Option<Value> {
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = vid.tmdb_id()?;
        let kind = vid.kind.hexgate_kind();
        let meta = self
            .fetch_metadata_details_cached(&handle, kind, tmdb_id)
            .await?;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request(kind, tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        match vid.kind {
            VirtualItemKind::Movie | VirtualItemKind::Series => {
                Some(project_metadata_detail_to_lux_dto(
                    &meta,
                    vid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
            VirtualItemKind::Season => {
                let sub = self
                    .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
                    .await;
                Some(project_season_detail_to_lux_dto(
                    &meta,
                    sub.as_ref(),
                    vid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
            VirtualItemKind::Episode => {
                let sub = self
                    .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
                    .await;
                Some(project_episode_detail_to_lux_dto(
                    &meta,
                    sub.as_ref(),
                    vid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            }
        }
    }

    /// Lists virtual seasons for a virtual TV series (`GET /api/v1/items/{series_vid}/children`).
    pub async fn list_lux_seasons(
        &self,
        principal: AccessPrincipal,
        series_vid: VirtualItemId,
        offset: usize,
        limit: usize,
    ) -> Option<(Vec<Value>, usize)> {
        if series_vid.kind != VirtualItemKind::Series {
            return None;
        }
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = series_vid.tmdb_id()?;
        let meta = self
            .fetch_metadata_details_cached(&handle, "tv", tmdb_id)
            .await?;
        let sub = self
            .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
            .await;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request("tv", tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        let mut season_numbers: Vec<i32> = if let Some(ref sub_det) = sub
            && !sub_det.seasons.is_empty()
        {
            sub_det
                .seasons
                .iter()
                .map(|s| s.season_number)
                .filter(|&n| n > 0 || (n == 0 && settings.include_specials))
                .collect()
        } else {
            meta.seasons
                .iter()
                .map(|s| s.season_number)
                .filter(|&n| n > 0 || (n == 0 && settings.include_specials))
                .collect()
        };
        season_numbers.sort_unstable();
        season_numbers.dedup();

        let total = season_numbers.len();
        let page_items: Vec<Value> = season_numbers
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter_map(|sn| {
                let svid = VirtualItemId::tmdb_season(tmdb_id, sn)?;
                Some(project_season_detail_to_lux_dto(
                    &meta,
                    sub.as_ref(),
                    svid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            })
            .collect();
        Some((page_items, total))
    }

    /// Lists virtual episodes for a virtual TV series / season (`GET /api/v1/items/{id}/children`).
    pub async fn list_lux_episodes(
        &self,
        principal: AccessPrincipal,
        series_vid: VirtualItemId,
        season_filter: Option<VirtualItemId>,
        offset: usize,
        limit: usize,
    ) -> Option<(Vec<Value>, usize)> {
        if series_vid.kind != VirtualItemKind::Series {
            return None;
        }
        let (handle, settings, policy_mode) = self.enabled_settings_for_user(principal).await?;
        let tmdb_id = series_vid.tmdb_id()?;
        let meta = self
            .fetch_metadata_details_cached(&handle, "tv", tmdb_id)
            .await?;
        let sub = self
            .fetch_subscription_details_cached(&handle, "tv", tmdb_id)
            .await?;

        let user_id = principal.user_id_string();
        let latest_req = handle
            .state()
            .store
            .find_latest_media_request("tv", tmdb_id)
            .await
            .ok()
            .flatten();
        let is_fav = if let Some(ref req) = latest_req
            && matches!(req.status.as_str(), "pending" | "approved" | "subscribed")
        {
            handle
                .state()
                .store
                .find_user_vote_for_request(req.id, &user_id)
                .await
                .ok()
                .flatten()
                .is_some()
        } else {
            false
        };

        let target_season = season_filter.and_then(|sv| {
            (sv.kind == VirtualItemKind::Season && sv.provider_id == series_vid.provider_id)
                .then_some(sv.season as i32)
        });

        let mut all_episodes: Vec<(i32, i32)> = Vec::new();
        for s in &sub.seasons {
            if s.season_number == 0 && !settings.include_specials && target_season != Some(0) {
                continue;
            }
            if let Some(wanted) = target_season
                && s.season_number != wanted
            {
                continue;
            }
            if !s.episodes.is_empty() {
                for ep in &s.episodes {
                    if ep.number > 0 {
                        all_episodes.push((s.season_number, ep.number));
                    }
                }
            } else if s.episode_count > 0 {
                for ep_num in 1..=s.episode_count.min(200) {
                    all_episodes.push((s.season_number, ep_num));
                }
            }
        }

        let total = all_episodes.len();
        let page_items: Vec<Value> = all_episodes
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter_map(|(sn, en)| {
                let evid = VirtualItemId::tmdb_episode(tmdb_id, sn, en)?;
                Some(project_episode_detail_to_lux_dto(
                    &meta,
                    Some(&sub),
                    evid,
                    &settings,
                    &policy_mode,
                    is_fav,
                    latest_req.as_ref(),
                ))
            })
            .collect();
        Some((page_items, total))
    }

    /// Returns active unfulfilled media requests for `principal` formatted as native Lux
    /// `/api/v1` item JSON objects so Lux clients' Favorites tab displays pending/subscribed
    /// requests live.
    pub async fn list_user_favorite_lux_virtual_items(
        &self,
        principal: AccessPrincipal,
    ) -> Vec<Value> {
        let Some((handle, settings, policy_mode)) = self.enabled_settings_for_user(principal).await
        else {
            return Vec::new();
        };
        if !settings.show_requests_in_favorites {
            return Vec::new();
        }
        self.maybe_reconcile_fulfilled_requests_throttled(&handle, &settings)
            .await;

        let user_id = principal.user_id_string();
        let Ok(rows) = handle
            .state()
            .store
            .list_user_active_media_requests(&user_id)
            .await
        else {
            return Vec::new();
        };
        if rows.is_empty() {
            return Vec::new();
        }

        let movie_ids: Vec<i64> = rows
            .iter()
            .filter(|r| r.kind == "movie")
            .map(|r| r.tmdb_id)
            .collect();
        let tv_ids: Vec<i64> = rows
            .iter()
            .filter(|r| r.kind == "tv")
            .map(|r| r.tmdb_id)
            .collect();
        let (owned_movies, owned_tv) = tokio::join!(
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("movie", &movie_ids),
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("tv", &tv_ids),
        );
        let owned_movies = owned_movies.unwrap_or_default();
        let owned_tv = owned_tv.unwrap_or_default();

        rows.into_iter()
            .filter(|r| {
                if r.kind == "movie" {
                    !owned_movies.contains_key(&r.tmdb_id)
                } else {
                    !owned_tv.contains_key(&r.tmdb_id)
                }
            })
            .filter_map(|r| {
                let vid = if r.kind == "movie" {
                    VirtualItemId::tmdb_movie(r.tmdb_id)?
                } else {
                    VirtualItemId::tmdb_series(r.tmdb_id)?
                };
                Some(project_request_row_to_lux_dto(
                    &r,
                    vid,
                    &settings,
                    &policy_mode,
                ))
            })
            .collect()
    }

    /// Reconciles all unfulfilled media requests against Lux's indexed `media_item_provider_ids`,
    /// marks landed items `fulfilled`, migrates requester favorites to the real Lux item when
    /// enabled, and dispatches fulfillment notifications.
    pub async fn reconcile_fulfilled_requests(&self) -> usize {
        let Some(handle) = self.hexgate_handle() else {
            return 0;
        };
        let Ok(settings) = handle.state().store.get_virtual_catalog_settings().await else {
            return 0;
        };
        self.reconcile_fulfilled_requests_inner(&handle, &settings)
            .await
    }

    async fn maybe_reconcile_fulfilled_requests_throttled(
        &self,
        handle: &EmbeddedHexgateHandle,
        settings: &VirtualCatalogSettings,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prev = self.last_reconcile_epoch.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < RECONCILE_MIN_INTERVAL_SECS {
            return;
        }
        if self
            .last_reconcile_epoch
            .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            let service = self.clone();
            let handle = handle.clone();
            let settings = settings.clone();
            tokio::spawn(async move {
                let _ = service
                    .reconcile_fulfilled_requests_inner(&handle, &settings)
                    .await;
            });
        }
    }

    async fn reconcile_fulfilled_requests_inner(
        &self,
        handle: &EmbeddedHexgateHandle,
        settings: &VirtualCatalogSettings,
    ) -> usize {
        let Ok(unfulfilled) = handle.state().store.list_unfulfilled_media_requests().await else {
            return 0;
        };
        if unfulfilled.is_empty() {
            return 0;
        }

        let movie_ids: Vec<i64> = unfulfilled
            .iter()
            .filter(|r| r.kind == "movie")
            .map(|r| r.tmdb_id)
            .collect();
        let tv_ids: Vec<i64> = unfulfilled
            .iter()
            .filter(|r| r.kind == "tv")
            .map(|r| r.tmdb_id)
            .collect();

        let (owned_movies, owned_tv) = tokio::join!(
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("movie", &movie_ids),
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("tv", &tv_ids),
        );
        let owned_movies = owned_movies.unwrap_or_default();
        let owned_tv = owned_tv.unwrap_or_default();

        let mut fulfilled_count = 0usize;
        for req in unfulfilled {
            let found_lux_id = if req.kind == "movie" {
                owned_movies.get(&req.tmdb_id)
            } else {
                owned_tv.get(&req.tmdb_id)
            };
            let Some(lux_item_id) = found_lux_id else {
                continue;
            };
            let Ok(Some(updated)) = handle
                .state()
                .store
                .mark_media_request_fulfilled(req.id, lux_item_id)
                .await
            else {
                continue;
            };
            fulfilled_count += 1;

            let votes = handle
                .state()
                .store
                .list_media_request_votes(req.id)
                .await
                .unwrap_or_default();

            if settings.auto_migrate_favorite_on_fulfill {
                for vote in &votes {
                    if vote.favorite_migrated == 0
                        && self
                            .catalog
                            .set_user_item_favorite(&vote.lux_user_id, lux_item_id, true)
                            .await
                            .is_ok()
                    {
                        let _ = handle
                            .state()
                            .store
                            .mark_media_request_vote_favorite_migrated(vote.id)
                            .await;
                    }
                }
            }

            let unnotified: Vec<_> = votes
                .into_iter()
                .filter(|v| v.notified_fulfilled_at.is_none())
                .collect();
            if !unnotified.is_empty() {
                notify_media_request_fulfilled(handle.state(), &updated, &unnotified).await;
                for vote in &unnotified {
                    let _ = handle
                        .state()
                        .store
                        .mark_media_request_vote_notified_fulfilled(vote.id)
                        .await;
                }
            }
        }
        fulfilled_count
    }

    // -------------------------------------------------------------------------
    // Internal TMDB Fetchers & Deduplication
    // -------------------------------------------------------------------------

    async fn fetch_tmdb_search_with_timeout(
        &self,
        handle: &EmbeddedHexgateHandle,
        query: &str,
        scope: VirtualSearchScope,
        timeout: Duration,
    ) -> Vec<TmdbDiscoverItem> {
        let kind_str = match scope {
            VirtualSearchScope::MoviesOnly => "movie",
            VirtualSearchScope::SeriesOnly => "tv",
            VirtualSearchScope::All => "multi",
        };
        let cache_key = format!("{kind_str}:{}", query.to_ascii_lowercase());
        {
            let cache = self.search_cache.read().await;
            if let Some(entry) = cache.get(&cache_key)
                && entry.is_fresh()
            {
                return entry.value.clone();
            }
        }
        let Some(tmdb) = handle.state().shared_tmdb_client() else {
            return Vec::new();
        };
        let cache_key_for_flight = cache_key.clone();
        let query_owned = query.to_owned();
        let search_cache = Arc::clone(&self.search_cache);
        self.search_flights
            .run(cache_key_for_flight, || {
                let tmdb = tmdb.clone();
                let search_cache = Arc::clone(&search_cache);
                let cache_key = cache_key.clone();
                let query = query_owned.clone();
                async move {
                    {
                        let cache = search_cache.read().await;
                        if let Some(entry) = cache.get(&cache_key)
                            && entry.is_fresh()
                        {
                            return entry.value.clone();
                        }
                    }
                    let Ok(Ok(mut results)) =
                        tokio::time::timeout(timeout, tmdb.discover_search(kind_str, &query, None))
                            .await
                    else {
                        return Vec::new();
                    };
                    results.retain(|item| {
                        item.tmdb_id > 0
                            && !item.title.trim().is_empty()
                            && matches!(normalize_kind(&item.kind), "movie" | "tv")
                    });
                    {
                        let mut cache = search_cache.write().await;
                        if cache.len() >= MAX_SEARCH_CACHE_ENTRIES
                            && !cache.contains_key(&cache_key)
                        {
                            cache.retain(|_, v| v.is_fresh());
                            if cache.len() >= MAX_SEARCH_CACHE_ENTRIES {
                                cache.clear();
                            }
                        }
                        cache.insert(
                            cache_key,
                            TimedCacheEntry::new(results.clone(), SEARCH_CACHE_TTL),
                        );
                    }
                    results
                }
            })
            .await
    }

    async fn dedup_against_local_library(
        &self,
        candidates: Vec<TmdbDiscoverItem>,
        existing_tmdb_keys: &HashSet<(String, i64)>,
        cap: usize,
    ) -> Vec<TmdbDiscoverItem> {
        let movie_ids: Vec<i64> = candidates
            .iter()
            .filter(|c| normalize_kind(&c.kind) == "movie")
            .map(|c| c.tmdb_id)
            .collect();
        let tv_ids: Vec<i64> = candidates
            .iter()
            .filter(|c| normalize_kind(&c.kind) == "tv")
            .map(|c| c.tmdb_id)
            .collect();

        let (owned_movies, owned_tv) = tokio::join!(
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("movie", &movie_ids),
            self.database
                .find_active_item_ids_by_kind_and_tmdb_ids("tv", &tv_ids),
        );
        let owned_movies = owned_movies.unwrap_or_default();
        let owned_tv = owned_tv.unwrap_or_default();

        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(cap);
        for item in candidates {
            let kind = normalize_kind(&item.kind);
            if kind != "movie" && kind != "tv" {
                continue;
            }
            let key = (kind.to_owned(), item.tmdb_id);
            if existing_tmdb_keys.contains(&key) || !seen.insert(key) {
                continue;
            }
            if kind == "movie" && owned_movies.contains_key(&item.tmdb_id) {
                continue;
            }
            if kind == "tv" && owned_tv.contains_key(&item.tmdb_id) {
                continue;
            }
            out.push(item);
            if out.len() >= cap {
                break;
            }
        }
        out
    }

    async fn fetch_metadata_details_cached(
        &self,
        handle: &EmbeddedHexgateHandle,
        kind: &str,
        tmdb_id: i64,
    ) -> Option<TmdbMetadataDetails> {
        let key = (kind.to_owned(), tmdb_id);
        {
            let cache = self.metadata_cache.read().await;
            if let Some(entry) = cache.get(&key)
                && entry.is_fresh()
            {
                return Some(entry.value.clone());
            }
        }
        let tmdb = handle.state().shared_tmdb_client()?;
        let metadata_cache = Arc::clone(&self.metadata_cache);
        let key_for_flight = key.clone();
        self.metadata_flights
            .run(key_for_flight, || {
                let tmdb = tmdb.clone();
                let metadata_cache = Arc::clone(&metadata_cache);
                let key = key.clone();
                async move {
                    {
                        let cache = metadata_cache.read().await;
                        if let Some(entry) = cache.get(&key)
                            && entry.is_fresh()
                        {
                            return Some(entry.value.clone());
                        }
                    }
                    let details = tmdb.fetch_metadata_details(&key.0, key.1).await.ok()?;
                    {
                        let mut cache = metadata_cache.write().await;
                        if cache.len() >= MAX_DETAIL_CACHE_ENTRIES && !cache.contains_key(&key) {
                            cache.retain(|_, v| v.is_fresh());
                            if cache.len() >= MAX_DETAIL_CACHE_ENTRIES {
                                cache.clear();
                            }
                        }
                        cache.insert(key, TimedCacheEntry::new(details.clone(), DETAIL_CACHE_TTL));
                    }
                    Some(details)
                }
            })
            .await
    }

    async fn fetch_subscription_details_cached(
        &self,
        handle: &EmbeddedHexgateHandle,
        kind: &str,
        tmdb_id: i64,
    ) -> Option<TmdbSubscriptionDetails> {
        let key = (kind.to_owned(), tmdb_id);
        {
            let cache = self.sub_detail_cache.read().await;
            if let Some(entry) = cache.get(&key)
                && entry.is_fresh()
            {
                return Some(entry.value.clone());
            }
        }
        let tmdb = handle.state().shared_tmdb_client()?;
        let sub_detail_cache = Arc::clone(&self.sub_detail_cache);
        let key_for_flight = key.clone();
        self.sub_detail_flights
            .run(key_for_flight, || {
                let tmdb = tmdb.clone();
                let sub_detail_cache = Arc::clone(&sub_detail_cache);
                let key = key.clone();
                async move {
                    {
                        let cache = sub_detail_cache.read().await;
                        if let Some(entry) = cache.get(&key)
                            && entry.is_fresh()
                        {
                            return Some(entry.value.clone());
                        }
                    }
                    let details = tmdb.fetch_subscription_details(&key.0, key.1).await.ok()?;
                    {
                        let mut cache = sub_detail_cache.write().await;
                        if cache.len() >= MAX_DETAIL_CACHE_ENTRIES && !cache.contains_key(&key) {
                            cache.retain(|_, v| v.is_fresh());
                            if cache.len() >= MAX_DETAIL_CACHE_ENTRIES {
                                cache.clear();
                            }
                        }
                        cache.insert(key, TimedCacheEntry::new(details.clone(), DETAIL_CACHE_TTL));
                    }
                    Some(details)
                }
            })
            .await
    }

    async fn load_user_active_request_keys(
        &self,
        handle: &EmbeddedHexgateHandle,
        user_id: &str,
    ) -> HashSet<(String, i64)> {
        handle
            .state()
            .store
            .list_user_active_media_requests(user_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.kind, r.tmdb_id))
            .collect()
    }

    async fn load_requests_for_discover_items(
        &self,
        handle: &EmbeddedHexgateHandle,
        items: &[TmdbDiscoverItem],
    ) -> HashMap<(String, i64), MediaRequestRow> {
        let keys: Vec<(String, i64)> = items
            .iter()
            .filter_map(|item| {
                let kind = normalize_kind(&item.kind);
                (!kind.is_empty() && item.tmdb_id > 0).then(|| (kind.to_owned(), item.tmdb_id))
            })
            .collect();
        if keys.is_empty() {
            return HashMap::new();
        }
        handle
            .state()
            .store
            .find_latest_media_requests_batch(&keys)
            .await
            .unwrap_or_default()
    }
}

// =============================================================================
// Emby DTO Builders & Formatting Helpers
// =============================================================================

fn normalize_kind(raw: &str) -> &'static str {
    if raw.trim().eq_ignore_ascii_case("movie") {
        "movie"
    } else if raw.trim().eq_ignore_ascii_case("tv") || raw.trim().eq_ignore_ascii_case("series") {
        "tv"
    } else {
        ""
    }
}

fn virtual_id_for_discover(item: &TmdbDiscoverItem) -> Option<VirtualItemId> {
    match normalize_kind(&item.kind) {
        "movie" => VirtualItemId::tmdb_movie(item.tmdb_id),
        "tv" => VirtualItemId::tmdb_series(item.tmdb_id),
        _ => None,
    }
}

fn apply_title_badge(title: &str, settings: &VirtualCatalogSettings) -> String {
    let badge = settings.title_badge_text.trim();
    match settings.title_badge_mode.as_str() {
        "prefix" if !badge.is_empty() => format!("{badge} {title}"),
        "suffix" if !badge.is_empty() => format!("{title} {badge}"),
        _ => title.to_owned(),
    }
}

fn stable_image_tag(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

fn parse_year_from_date(date: &str) -> Option<i32> {
    date.trim()
        .get(..4)?
        .parse::<i32>()
        .ok()
        .filter(|&y| y > 1800)
}

fn format_premiere_rfc3339(date: &str) -> Option<String> {
    let trimmed = date.trim();
    if trimmed.len() >= 10 {
        Some(format!("{}T00:00:00Z", &trimmed[..10]))
    } else {
        None
    }
}

fn movie_location_type(settings: &VirtualCatalogSettings) -> &'static str {
    if settings.movie_location_mode == "filesystem_empty" {
        "FileSystem"
    } else {
        "Virtual"
    }
}

pub fn build_status_overview(
    raw_overview: &str,
    policy_mode: &str,
    request: Option<&MediaRequestRow>,
) -> String {
    let banner = match request.map(|r| r.status.as_str()) {
        Some("pending") => {
            let count = request.map(|r| r.requester_count.max(1)).unwrap_or(1);
            format!("【已求片 · 等待管理员审核（当前 {count} 人求片）】")
        }
        Some("approved") | Some("subscribed") => {
            let seasons = request
                .map(|r| parse_seasons_json(&r.requested_seasons_json))
                .unwrap_or_default();
            if seasons.is_empty() {
                "【已加入订阅 · 后台自动搜源入库中】".to_owned()
            } else {
                let s_list = seasons
                    .iter()
                    .map(|s| format!("第{s}季"))
                    .collect::<Vec<_>>()
                    .join("、");
                format!("【已加入订阅（{s_list}）· 后台自动搜源入库中】")
            }
        }
        Some("rejected") => {
            let note = request
                .map(|r| r.review_note.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("暂不入库");
            format!("【求片未通过：{note}】")
        }
        _ => match policy_mode {
            "view_only" => "【未入库 · 仅浏览元数据（当前账号未开放求片权限）】".to_owned(),
            "auto_approve" => "【未入库 · 点 ❤️ 收藏即可立即触发自动订阅入库】".to_owned(),
            _ => "【未入库 · 点 ❤️ 收藏即可提交求片】".to_owned(),
        },
    };
    let clean_overview = raw_overview.trim();
    if clean_overview.is_empty() {
        banner
    } else {
        format!("{banner}\n\n{clean_overview}")
    }
}

pub fn emby_virtual_user_data_json(is_favorite: bool) -> Value {
    json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": 0,
        "IsFavorite": is_favorite,
        "Played": false,
    })
}

fn build_image_tags(poster_path: &str, backdrop_path: &str) -> (Value, Vec<String>) {
    let mut tags = serde_json::Map::new();
    let mut backdrop_tags = Vec::new();
    if let Some(tag) = stable_image_tag(poster_path) {
        tags.insert("Primary".to_owned(), json!(tag));
    }
    if let Some(tag) = stable_image_tag(backdrop_path) {
        tags.insert("Backdrop".to_owned(), json!(tag));
        backdrop_tags.push(tag);
    }
    (Value::Object(tags), backdrop_tags)
}

fn project_discover_item_to_emby_dto(
    item: &TmdbDiscoverItem,
    vid: VirtualItemId,
    server_id: &str,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let is_folder = vid.kind.is_folder();
    let location_type = if is_folder {
        "Virtual"
    } else {
        movie_location_type(settings)
    };
    let (image_tags, backdrop_tags) = build_image_tags(&item.poster_path, &item.backdrop_path);
    let mut obj = json!({
        "Id": vid.to_emby_id(),
        "ServerId": server_id,
        "Name": apply_title_badge(&item.title, settings),
        "OriginalTitle": item.original_title,
        "Type": vid.kind.emby_type(),
        "MediaType": if is_folder { Value::Null } else { json!("Video") },
        "IsFolder": is_folder,
        "LocationType": location_type,
        "Overview": build_status_overview(&item.overview, policy_mode, request),
        "ProductionYear": item.year,
        "CommunityRating": if item.vote_average > 0.0 { json!(item.vote_average) } else { Value::Null },
        "ProviderIds": { "Tmdb": item.tmdb_id.to_string() },
        "ImageTags": image_tags,
        "BackdropImageTags": backdrop_tags,
        "UserData": emby_virtual_user_data_json(is_favorite),
        "CanDownload": false,
        "CanDelete": false,
    });
    if let Some(premiere) = format_premiere_rfc3339(&item.release_date)
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("PremiereDate".to_owned(), json!(premiere));
    }
    if !is_folder && let Some(map) = obj.as_object_mut() {
        map.insert("MediaSources".to_owned(), json!([]));
    }
    obj
}

fn project_metadata_detail_to_emby_dto(
    meta: &TmdbMetadataDetails,
    vid: VirtualItemId,
    server_id: &str,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let is_folder = vid.kind.is_folder();
    let location_type = if is_folder {
        "Virtual"
    } else {
        movie_location_type(settings)
    };
    let (image_tags, backdrop_tags) = build_image_tags(&meta.poster_path, &meta.backdrop_path);
    let mut provider_ids = serde_json::Map::new();
    provider_ids.insert("Tmdb".to_owned(), json!(meta.id.to_string()));
    if !meta.imdb_id.trim().is_empty() {
        provider_ids.insert("Imdb".to_owned(), json!(meta.imdb_id.trim()));
    }
    if meta.tvdb_id > 0 {
        provider_ids.insert("Tvdb".to_owned(), json!(meta.tvdb_id.to_string()));
    }

    let mut people: Vec<Value> = Vec::new();
    for crew in meta.crew.iter().take(6) {
        let role_type = match crew.job.as_str() {
            "Director" => "Director",
            "Writer" | "Screenplay" => "Writer",
            _ => continue,
        };
        people.push(json!({
            "Name": crew.name,
            "Id": format!("virtual-person-{}", stable_image_tag(&crew.name).unwrap_or_default()),
            "Type": role_type,
        }));
    }
    for actor in meta.cast.iter().take(20) {
        people.push(json!({
            "Name": actor.name,
            "Id": format!("virtual-person-{}", actor.id),
            "Role": actor.character,
            "Type": "Actor",
        }));
    }

    let year = parse_year_from_date(&meta.release_date);
    let runtime_ticks = (meta.runtime > 0).then_some(meta.runtime as i64 * 60 * 10_000_000);
    let mut obj = json!({
        "Id": vid.to_emby_id(),
        "ServerId": server_id,
        "Name": apply_title_badge(&meta.title, settings),
        "OriginalTitle": meta.original_title,
        "Type": vid.kind.emby_type(),
        "MediaType": if is_folder { Value::Null } else { json!("Video") },
        "IsFolder": is_folder,
        "LocationType": location_type,
        "Overview": build_status_overview(&meta.overview, policy_mode, request),
        "Taglines": if meta.tagline.trim().is_empty() { json!([]) } else { json!([meta.tagline.trim()]) },
        "ProductionYear": year,
        "CommunityRating": if meta.vote_average > 0.0 { json!(meta.vote_average) } else { Value::Null },
        "RunTimeTicks": runtime_ticks,
        "Genres": meta.genres,
        "People": people,
        "ProviderIds": Value::Object(provider_ids),
        "ImageTags": image_tags,
        "BackdropImageTags": backdrop_tags,
        "UserData": emby_virtual_user_data_json(is_favorite),
        "CanDownload": false,
        "CanDelete": false,
    });
    if let Some(premiere) = format_premiere_rfc3339(&meta.release_date)
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("PremiereDate".to_owned(), json!(premiere));
    }
    if !is_folder && let Some(map) = obj.as_object_mut() {
        map.insert("MediaSources".to_owned(), json!([]));
    }
    obj
}

#[allow(clippy::too_many_arguments)]
fn project_season_detail_to_emby_dto(
    meta: &TmdbMetadataDetails,
    sub: Option<&TmdbSubscriptionDetails>,
    vid: VirtualItemId,
    server_id: &str,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let sn = vid.season as i32;
    let artwork = meta.seasons.iter().find(|s| s.season_number == sn);
    let sub_season = sub.and_then(|d| d.seasons.iter().find(|s| s.season_number == sn));
    let name = artwork
        .map(|s| s.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            sub_season
                .map(|s| s.name.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if sn == 0 {
                "特别篇".to_owned()
            } else {
                format!("第 {sn} 季")
            }
        });
    let overview = artwork.map(|s| s.overview.as_str()).unwrap_or("");
    let poster = artwork
        .map(|s| s.poster_path.as_str())
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(&meta.poster_path);
    let (image_tags, backdrop_tags) = build_image_tags(poster, &meta.backdrop_path);
    let series_id = vid.series_parent().map(VirtualItemId::to_emby_id);
    let child_count = sub_season
        .map(|s| s.episode_count.max(s.episodes.len() as i32))
        .unwrap_or(0);
    json!({
        "Id": vid.to_emby_id(),
        "ServerId": server_id,
        "Name": name,
        "Type": "Season",
        "IsFolder": true,
        "LocationType": "Virtual",
        "IndexNumber": sn,
        "SeriesId": series_id,
        "SeriesName": apply_title_badge(&meta.title, settings),
        "ChildCount": child_count,
        "Overview": build_status_overview(overview, policy_mode, request),
        "ProviderIds": { "Tmdb": meta.id.to_string() },
        "ImageTags": image_tags,
        "BackdropImageTags": backdrop_tags,
        "UserData": emby_virtual_user_data_json(is_favorite),
        "CanDownload": false,
        "CanDelete": false,
    })
}

#[allow(clippy::too_many_arguments)]
fn project_episode_detail_to_emby_dto(
    meta: &TmdbMetadataDetails,
    sub: Option<&TmdbSubscriptionDetails>,
    vid: VirtualItemId,
    server_id: &str,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let sn = vid.season as i32;
    let en = vid.episode as i32;
    let sub_ep = sub
        .and_then(|d| d.seasons.iter().find(|s| s.season_number == sn))
        .and_then(|s| s.episodes.iter().find(|e| e.number == en));
    let ep_name = sub_ep
        .map(|e| e.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("第 {en} 集"));
    let (image_tags, backdrop_tags) = build_image_tags(&meta.poster_path, &meta.backdrop_path);
    let series_id = vid.series_parent().map(VirtualItemId::to_emby_id);
    let season_id = vid.season_parent().map(VirtualItemId::to_emby_id);
    let mut obj = json!({
        "Id": vid.to_emby_id(),
        "ServerId": server_id,
        "Name": ep_name,
        "Type": "Episode",
        "MediaType": "Video",
        "IsFolder": false,
        "LocationType": "Virtual",
        "ParentIndexNumber": sn,
        "IndexNumber": en,
        "SeriesId": series_id,
        "SeriesName": apply_title_badge(&meta.title, settings),
        "SeasonId": season_id,
        "Overview": build_status_overview("", policy_mode, request),
        "ProviderIds": { "Tmdb": meta.id.to_string() },
        "ImageTags": image_tags,
        "BackdropImageTags": backdrop_tags,
        "MediaSources": [],
        "UserData": emby_virtual_user_data_json(is_favorite),
        "CanDownload": false,
        "CanDelete": false,
    });
    if let Some(air_date) = sub_ep.and_then(|e| format_premiere_rfc3339(&e.air_date))
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("PremiereDate".to_owned(), json!(air_date));
    }
    obj
}

fn project_request_row_to_emby_dto(
    req: &MediaRequestRow,
    vid: VirtualItemId,
    server_id: &str,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
) -> Value {
    let is_folder = vid.kind.is_folder();
    let location_type = if is_folder {
        "Virtual"
    } else {
        movie_location_type(settings)
    };
    let (image_tags, backdrop_tags) = build_image_tags(&req.poster_path, &req.backdrop_path);
    let mut obj = json!({
        "Id": vid.to_emby_id(),
        "ServerId": server_id,
        "Name": apply_title_badge(&req.title, settings),
        "OriginalTitle": req.original_title,
        "Type": vid.kind.emby_type(),
        "MediaType": if is_folder { Value::Null } else { json!("Video") },
        "IsFolder": is_folder,
        "LocationType": location_type,
        "Overview": build_status_overview("", policy_mode, Some(req)),
        "ProductionYear": (req.year > 0).then_some(req.year),
        "ProviderIds": { "Tmdb": req.tmdb_id.to_string() },
        "ImageTags": image_tags,
        "BackdropImageTags": backdrop_tags,
        "UserData": emby_virtual_user_data_json(true),
        "CanDownload": false,
        "CanDelete": false,
    });
    if !is_folder && let Some(map) = obj.as_object_mut() {
        map.insert("MediaSources".to_owned(), json!([]));
    }
    obj
}

// =============================================================================
// Native Lux `/api/v1` DTO Builders
// =============================================================================

const VIRTUAL_LUX_LIBRARY_ID: &str = "virtual";

fn lux_virtual_user_data_json(is_favorite: bool) -> Value {
    json!({
        "isFavorite": is_favorite,
        "isPlayed": false,
        "lastPlayedAt": Value::Null,
        "playCount": 0,
        "positionTicks": 0,
    })
}

fn build_lux_image_tags(poster_path: &str, backdrop_path: &str, logo_path: &str) -> Value {
    let poster = stable_image_tag(poster_path);
    let fanart = stable_image_tag(backdrop_path);
    let logo = stable_image_tag(logo_path);
    let thumb = fanart.clone();
    json!({
        "fanart": fanart,
        "logo": logo,
        "poster": poster,
        "thumb": thumb,
    })
}

fn project_discover_item_to_lux_dto(
    item: &TmdbDiscoverItem,
    vid: VirtualItemId,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let display_title = apply_title_badge(&item.title, settings);
    let rating = (item.vote_average > 0.0).then_some(item.vote_average);
    json!({
        "id": vid.to_emby_id(),
        "libraryId": VIRTUAL_LUX_LIBRARY_ID,
        "itemType": vid.kind.lux_item_type(),
        "title": display_title,
        "sortTitle": item.title,
        "originalTitle": (!item.original_title.trim().is_empty()).then_some(item.original_title.as_str()),
        "overview": build_status_overview(&item.overview, policy_mode, request),
        "productionYear": item.year,
        "premiereDate": (!item.release_date.trim().is_empty()).then_some(item.release_date.as_str()),
        "rating": rating,
        "ratingSource": rating.map(|_| "TMDB"),
        "providerIds": { "tmdb": item.tmdb_id.to_string() },
        "imageTags": build_lux_image_tags(&item.poster_path, &item.backdrop_path, ""),
        "mediaSources": [],
        "userData": lux_virtual_user_data_json(is_favorite),
        "metadataPending": false,
        "localMetadataPending": false,
        "isVirtual": true,
    })
}

fn project_metadata_detail_to_lux_dto(
    meta: &TmdbMetadataDetails,
    vid: VirtualItemId,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let display_title = apply_title_badge(&meta.title, settings);
    let year = parse_year_from_date(&meta.release_date);
    let rating = (meta.vote_average > 0.0).then_some(meta.vote_average);
    let runtime_ticks = (meta.runtime > 0).then_some(meta.runtime as i64 * 60 * 10_000_000);
    let mut provider_ids = serde_json::Map::new();
    provider_ids.insert("tmdb".to_owned(), json!(meta.id.to_string()));
    if !meta.imdb_id.trim().is_empty() {
        provider_ids.insert("imdb".to_owned(), json!(meta.imdb_id.trim()));
    }
    if meta.tvdb_id > 0 {
        provider_ids.insert("tvdb".to_owned(), json!(meta.tvdb_id.to_string()));
    }

    let actors: Vec<Value> = meta
        .cast
        .iter()
        .take(20)
        .map(|actor| {
            json!({
                "id": format!("virtual-person-{}", actor.id),
                "provider": "tmdb",
                "name": actor.name,
                "character": (!actor.character.trim().is_empty()).then_some(actor.character.as_str()),
                "isFavorite": false,
                "providerIds": { "tmdb": actor.id.to_string() },
                "genres": [],
            })
        })
        .collect();

    let season_count = (vid.kind == VirtualItemKind::Series)
        .then(|| {
            meta.seasons
                .iter()
                .filter(|s| s.season_number > 0 || settings.include_specials)
                .count() as i64
        })
        .filter(|&c| c > 0);

    let tagline = meta.tagline.trim();
    let taglines: Vec<&str> = if tagline.is_empty() {
        Vec::new()
    } else {
        vec![tagline]
    };
    let nfo = json!({
        "rating": rating,
        "tagline": (!tagline.is_empty()).then_some(tagline),
        "premiered": (!meta.release_date.trim().is_empty()).then_some(meta.release_date.as_str()),
        "runtime": (meta.runtime > 0).then_some(meta.runtime),
        "genres": meta.genres,
    });

    json!({
        "id": vid.to_emby_id(),
        "libraryId": VIRTUAL_LUX_LIBRARY_ID,
        "itemType": vid.kind.lux_item_type(),
        "title": display_title,
        "sortTitle": meta.title,
        "originalTitle": (!meta.original_title.trim().is_empty()).then_some(meta.original_title.as_str()),
        "overview": build_status_overview(&meta.overview, policy_mode, request),
        "productionYear": year,
        "premiereDate": (!meta.release_date.trim().is_empty()).then_some(meta.release_date.as_str()),
        "rating": rating,
        "ratingSource": rating.map(|_| "TMDB"),
        "runtimeTicks": runtime_ticks,
        "seasonCount": season_count,
        "genres": meta.genres,
        "taglines": taglines,
        "providerIds": Value::Object(provider_ids),
        "imageTags": build_lux_image_tags(&meta.poster_path, &meta.backdrop_path, &meta.logo_path),
        "mediaSources": [],
        "userData": lux_virtual_user_data_json(is_favorite),
        "actors": actors,
        "addedAt": 0,
        "nfo": nfo,
        "metadataPending": false,
        "localMetadataPending": false,
        "isVirtual": true,
    })
}

fn project_season_detail_to_lux_dto(
    meta: &TmdbMetadataDetails,
    sub: Option<&TmdbSubscriptionDetails>,
    vid: VirtualItemId,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let sn = vid.season as i32;
    let artwork = meta.seasons.iter().find(|s| s.season_number == sn);
    let sub_season = sub.and_then(|d| d.seasons.iter().find(|s| s.season_number == sn));
    let name = artwork
        .map(|s| s.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            sub_season
                .map(|s| s.name.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if sn == 0 {
                "特别篇".to_owned()
            } else {
                format!("第 {sn} 季")
            }
        });
    let overview = artwork.map(|s| s.overview.as_str()).unwrap_or("");
    let poster = artwork
        .map(|s| s.poster_path.as_str())
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(&meta.poster_path);
    let series_id = vid.series_parent().map(VirtualItemId::to_emby_id);
    let episode_count = sub_season
        .map(|s| s.episode_count.max(s.episodes.len() as i32))
        .filter(|&c| c > 0);
    json!({
        "id": vid.to_emby_id(),
        "libraryId": VIRTUAL_LUX_LIBRARY_ID,
        "itemType": "SEASON",
        "title": name,
        "sortTitle": name,
        "overview": build_status_overview(overview, policy_mode, request),
        "parentId": series_id,
        "seriesId": series_id,
        "seriesName": apply_title_badge(&meta.title, settings),
        "parentIndexNumber": sn,
        "episodeCount": episode_count,
        "providerIds": { "tmdb": meta.id.to_string() },
        "imageTags": build_lux_image_tags(poster, &meta.backdrop_path, ""),
        "mediaSources": [],
        "userData": lux_virtual_user_data_json(is_favorite),
        "metadataPending": false,
        "localMetadataPending": false,
        "isVirtual": true,
    })
}

fn project_episode_detail_to_lux_dto(
    meta: &TmdbMetadataDetails,
    sub: Option<&TmdbSubscriptionDetails>,
    vid: VirtualItemId,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
    is_favorite: bool,
    request: Option<&MediaRequestRow>,
) -> Value {
    let sn = vid.season as i32;
    let en = vid.episode as i32;
    let sub_ep = sub
        .and_then(|d| d.seasons.iter().find(|s| s.season_number == sn))
        .and_then(|s| s.episodes.iter().find(|e| e.number == en));
    let ep_name = sub_ep
        .map(|e| e.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("第 {en} 集"));
    let series_id = vid.series_parent().map(VirtualItemId::to_emby_id);
    let season_id = vid.season_parent().map(VirtualItemId::to_emby_id);
    let air_date = sub_ep.map(|e| e.air_date.trim()).filter(|s| !s.is_empty());
    json!({
        "id": vid.to_emby_id(),
        "libraryId": VIRTUAL_LUX_LIBRARY_ID,
        "itemType": "EPISODE",
        "title": ep_name,
        "sortTitle": ep_name,
        "overview": build_status_overview("", policy_mode, request),
        "parentId": season_id,
        "seriesId": series_id,
        "seriesName": apply_title_badge(&meta.title, settings),
        "parentIndexNumber": sn,
        "indexNumber": en,
        "premiereDate": air_date,
        "providerIds": { "tmdb": meta.id.to_string() },
        "imageTags": build_lux_image_tags(&meta.poster_path, &meta.backdrop_path, ""),
        "mediaSources": [],
        "userData": lux_virtual_user_data_json(is_favorite),
        "metadataPending": false,
        "localMetadataPending": false,
        "isVirtual": true,
    })
}

fn project_request_row_to_lux_dto(
    req: &MediaRequestRow,
    vid: VirtualItemId,
    settings: &VirtualCatalogSettings,
    policy_mode: &str,
) -> Value {
    let display_title = apply_title_badge(&req.title, settings);
    json!({
        "id": vid.to_emby_id(),
        "libraryId": VIRTUAL_LUX_LIBRARY_ID,
        "itemType": vid.kind.lux_item_type(),
        "title": display_title,
        "sortTitle": req.title,
        "originalTitle": (!req.original_title.trim().is_empty()).then_some(req.original_title.as_str()),
        "overview": build_status_overview("", policy_mode, Some(req)),
        "productionYear": (req.year > 0).then_some(req.year),
        "providerIds": { "tmdb": req.tmdb_id.to_string() },
        "imageTags": build_lux_image_tags(&req.poster_path, &req.backdrop_path, ""),
        "mediaSources": [],
        "userData": lux_virtual_user_data_json(true),
        "metadataPending": false,
        "localMetadataPending": false,
        "isVirtual": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_banner_reflects_policy_and_request_status() {
        assert!(
            build_status_overview("简介", "request_review", None)
                .starts_with("【未入库 · 点 ❤️ 收藏即可提交求片】")
        );
        assert!(
            build_status_overview("简介", "auto_approve", None)
                .starts_with("【未入库 · 点 ❤️ 收藏即可立即触发自动订阅入库】")
        );
        assert!(
            build_status_overview("简介", "view_only", None).starts_with("【未入库 · 仅浏览元数据")
        );

        let pending = MediaRequestRow {
            status: "pending".into(),
            requester_count: 3,
            ..Default::default()
        };
        assert!(
            build_status_overview("简介", "request_review", Some(&pending))
                .contains("当前 3 人求片")
        );

        let sub = MediaRequestRow {
            status: "subscribed".into(),
            requested_seasons_json: "[2]".into(),
            ..Default::default()
        };
        assert!(build_status_overview("", "request_review", Some(&sub)).contains("第2季"));

        let rejected = MediaRequestRow {
            status: "rejected".into(),
            review_note: "暂无高质量片源".into(),
            ..Default::default()
        };
        assert!(
            build_status_overview("", "request_review", Some(&rejected)).contains("暂无高质量片源")
        );
    }

    #[test]
    fn title_badge_modes_format_cleanly() {
        let mut settings = VirtualCatalogSettings::default();
        assert_eq!(apply_title_badge("庆余年", &settings), "庆余年");
        settings.title_badge_mode = "prefix".into();
        assert_eq!(apply_title_badge("庆余年", &settings), "[未入库] 庆余年");
        settings.title_badge_mode = "suffix".into();
        assert_eq!(apply_title_badge("庆余年", &settings), "庆余年 [未入库]");
    }
}
