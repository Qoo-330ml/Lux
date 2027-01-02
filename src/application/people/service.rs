use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    fmt::Write as _,
    io::Cursor,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use quick_xml::{
    escape::{escape, unescape},
    events::Event,
    reader::Reader,
};
use reqwest::{Url, header::CONTENT_TYPE};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    sync::{Mutex as AsyncMutex, OnceCell, Semaphore},
    time::{Duration, sleep},
};
use uuid::Uuid;

use crate::application::images::{ImageDownloadConfig, ImageHttpClient};
use crate::application::metadata_paths::{
    MetadataPathError, canonical_person_directory_at_root, library_item_directory_at_root,
    lux_person_directory_at_root, metadata_root, people_directory_at_root,
    people_index_directory_at_root, people_index_path_at_root,
    people_index_path_for_provider_at_root, readable_component,
};
use crate::application::remote_body::{LimitedBodyError, read_response_body_limited};
use crate::storage::{
    Database, NewPersonCredit, PersonListOptions, PersonMatchCandidateRestore, StoredPersonCredit,
    StoredPersonIndexRebuildJob, StoredPersonMatchCandidate,
};

#[path = "helpers.rs"]
mod helpers;
#[allow(unused_imports)]
use helpers::*;
#[path = "assets.rs"]
mod assets;
use assets::{ProfileImageCache, ProfileImageCacheKey};
#[path = "matching.rs"]
mod matching;
#[path = "metadata.rs"]
mod metadata;
#[path = "rebuild.rs"]
mod rebuild;
#[path = "relations.rs"]
mod relations;

const LEGACY_PEOPLE_DIR: &str = "people";
const LEGACY_ITEMS_DIR: &str = "items";
const LEGACY_PROFILES_DIR: &str = "profiles";
const PERSON_NFO: &str = "person.nfo";
const PERSON_MANIFEST: &str = "person.json";
const PERSON_IMAGE: &str = "folder";
const PEOPLE_RELATION_SCHEMA_VERSION: u32 = 5;
const PERSON_MANIFEST_SCHEMA_VERSION: u32 = 3;
const LEGACY_PERSON_MIGRATION_SCHEMA_VERSION: i64 = 1;
const PENDING_PERSON_DIRECTORY: &str = "personDirectory";
const PENDING_PERSON_NFO: &str = "personNfo";
const PENDING_PERSON_MANIFEST: &str = "personManifest";
const PENDING_PROFILE_IMAGE: &str = "profileImage";
const PENDING_PERSON_INDEX: &str = "personIndex";
const PERSON_MATCH_SNAPSHOT_SCHEMA_VERSION: u32 = 1;
const PERSON_MATCH_SNAPSHOT_DIR: &str = "matches";
const PEOPLE_RELATION_QUARANTINE_DIR: &str = "people-relations";
const PERSON_DECISION_OPERATION_SCHEMA_VERSION: u32 = 1;
const PERSON_DECISION_OPERATION_DIR: &str = "operations";
const MAX_ACTORS: usize = 100;
const MAX_PEOPLE_FILE_BYTES: u64 = 256 * 1024;
const MAX_PROFILE_BYTES: usize = 10 * 1024 * 1024;
const PROFILE_EXTENSIONS: [&str; 3] = ["jpg", "png", "webp"];
const PERSON_INDEX_REBUILD_BATCH_SIZE: i64 = 100;
const PERSON_INDEX_REBUILD_SCHEMA_VERSION: i64 = 4;
const PERSON_LOCKABLE_FIELDS: [&str; 14] = [
    "name",
    "biography",
    "birthday",
    "deathday",
    "knownForDepartment",
    "placeOfBirth",
    "providerIds",
    "genres",
    "tags",
    "productionLocations",
    "premiereDate",
    "productionYear",
    "taglines",
    "aliases",
];
const MAX_LOCAL_LEGACY_RELATION_DIRECTORY_ENTRIES: usize = 4096;
const LOCAL_NFO_PERSON_ASSET_BATCH_CONCURRENCY: usize = 4;
const PERSISTED_PERSON_ASSET_CACHE_MAX_ENTRIES: usize = 16_384;
const ENSURED_PRIVATE_DIR_CACHE_MAX_ENTRIES: usize = 4096;
const PREFETCHED_SOURCE_LOCATOR_CACHE_MAX_ENTRIES: usize = 512;
const PREFETCHED_SOURCE_LOCATOR_TTL: Duration = Duration::from_secs(60);
const PREFETCHED_SOURCE_LOCATOR_CONCURRENCY: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PersonDirStamp {
    modified_at_nanos: u128,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: i64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
}

impl PersonDirStamp {
    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_dir() {
            return None;
        }
        let modified_at_nanos = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                modified_at_nanos,
                ctime_secs: metadata.ctime(),
                ctime_nanos: metadata.ctime_nsec(),
                inode: metadata.ino(),
                device: metadata.dev(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self { modified_at_nanos })
        }
    }
}

#[derive(Clone)]
struct CachedPersistedPersonAsset {
    metadata_fingerprint: [u8; 32],
    person_dir: PathBuf,
    dir_stamp: PersonDirStamp,
    result: PersonAssetResult,
    access_seq: u64,
}

#[derive(Default)]
struct PersistedPersonAssetCacheState {
    entries: HashMap<String, CachedPersistedPersonAsset>,
    lru_order: BTreeMap<u64, String>,
    next_seq: u64,
}

pub(super) struct PersistedPersonAssetCache {
    state: std::sync::Mutex<PersistedPersonAssetCacheState>,
    max_entries: usize,
}

impl Default for PersistedPersonAssetCache {
    fn default() -> Self {
        Self::new(PERSISTED_PERSON_ASSET_CACHE_MAX_ENTRIES)
    }
}

impl PersistedPersonAssetCache {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(PersistedPersonAssetCacheState::default()),
            max_entries,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PersistedPersonAssetCacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(
        &self,
        lux_person_id: &str,
        metadata_fingerprint: &[u8; 32],
        person_dir: &Path,
        dir_stamp: PersonDirStamp,
    ) -> Option<PersonAssetResult> {
        let mut state = self.lock_state();
        let (old_seq, result) = {
            let entry = state.entries.get(lux_person_id)?;
            if &entry.metadata_fingerprint != metadata_fingerprint
                || entry.person_dir != person_dir
                || entry.dir_stamp != dir_stamp
            {
                return None;
            }
            (entry.access_seq, entry.result.clone())
        };
        state.lru_order.remove(&old_seq);
        state.next_seq = state.next_seq.wrapping_add(1);
        let new_seq = state.next_seq;
        if let Some(entry) = state.entries.get_mut(lux_person_id) {
            entry.access_seq = new_seq;
        }
        state.lru_order.insert(new_seq, lux_person_id.to_owned());
        Some(result)
    }

    fn insert(
        &self,
        lux_person_id: String,
        metadata_fingerprint: [u8; 32],
        person_dir: PathBuf,
        dir_stamp: PersonDirStamp,
        result: PersonAssetResult,
    ) {
        if self.max_entries == 0 {
            return;
        }
        let mut state = self.lock_state();
        if let Some(previous) = state.entries.remove(&lux_person_id) {
            state.lru_order.remove(&previous.access_seq);
        }
        while state.entries.len() >= self.max_entries {
            let Some((_, oldest_id)) = state.lru_order.pop_first() else {
                break;
            };
            state.entries.remove(&oldest_id);
        }
        state.next_seq = state.next_seq.wrapping_add(1);
        let seq = state.next_seq;
        state.lru_order.insert(seq, lux_person_id.clone());
        state.entries.insert(
            lux_person_id,
            CachedPersistedPersonAsset {
                metadata_fingerprint,
                person_dir,
                dir_stamp,
                result,
                access_seq: seq,
            },
        );
    }

    pub(super) fn invalidate(&self, lux_person_id: &str) {
        let mut state = self.lock_state();
        if let Some(removed) = state.entries.remove(lux_person_id) {
            state.lru_order.remove(&removed.access_seq);
        }
    }

    pub(super) fn clear(&self) {
        let mut state = self.lock_state();
        state.entries.clear();
        state.lru_order.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock_state().entries.len()
    }
}

struct CachedSourceLocatorEntry {
    locator: Option<crate::storage::StoredItemSourceLocator>,
    cached_at: Instant,
    seq: u64,
}

#[derive(Default)]
struct PrefetchedSourceLocatorCacheState {
    entries: HashMap<String, CachedSourceLocatorEntry>,
    order: BTreeMap<u64, String>,
    next_seq: u64,
}

struct PrefetchedSourceLocatorCache {
    state: std::sync::Mutex<PrefetchedSourceLocatorCacheState>,
    max_entries: usize,
    ttl: Duration,
}

impl Default for PrefetchedSourceLocatorCache {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(PrefetchedSourceLocatorCacheState::default()),
            max_entries: PREFETCHED_SOURCE_LOCATOR_CACHE_MAX_ENTRIES,
            ttl: PREFETCHED_SOURCE_LOCATOR_TTL,
        }
    }
}

impl PrefetchedSourceLocatorCache {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, PrefetchedSourceLocatorCacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn contains_fresh(&self, item_id: &str) -> bool {
        let state = self.lock_state();
        state
            .entries
            .get(item_id)
            .is_some_and(|entry| entry.cached_at.elapsed() < self.ttl)
    }

    fn insert(&self, item_id: String, locator: Option<crate::storage::StoredItemSourceLocator>) {
        if self.max_entries == 0 {
            return;
        }
        let mut state = self.lock_state();
        if let Some(previous) = state.entries.remove(&item_id) {
            state.order.remove(&previous.seq);
        }
        while state.entries.len() >= self.max_entries {
            let Some((_, oldest_id)) = state.order.pop_first() else {
                break;
            };
            state.entries.remove(&oldest_id);
        }
        state.next_seq = state.next_seq.wrapping_add(1);
        let seq = state.next_seq;
        state.order.insert(seq, item_id.clone());
        state.entries.insert(
            item_id,
            CachedSourceLocatorEntry {
                locator,
                cached_at: Instant::now(),
                seq,
            },
        );
    }

    fn take(&self, item_id: &str) -> Option<Option<crate::storage::StoredItemSourceLocator>> {
        let mut state = self.lock_state();
        let entry = state.entries.remove(item_id)?;
        state.order.remove(&entry.seq);
        (entry.cached_at.elapsed() < self.ttl).then_some(entry.locator)
    }
}

#[path = "models.rs"]
mod models;
pub use models::{
    ActorCredit, ActorPersistReport, ActorView, CanonicalPersonMergeResult, ItemActorRelationState,
    PersonIdentity, PersonIdentityMove, PersonImage, PersonMatchCandidateView, PersonMetadata,
    PersonMetadataUpdate,
};
use models::{
    CachedManifestDirIndex, LegacyItemDirectorySnapshot, PendingNfoActorCredits, PersonAssetResult,
    PersonDecisionOperation, PersonManifest, PersonManifestIdentityEvent,
    PersonManifestMetadataEvent, PersonManifestRestoreReport, PersonManifestWriteOptions,
    PersonMatchCandidateSnapshot, StoredActor, StoredPeopleRelation, StoredPersonIndex,
    item_actor_relation_state_from_relation, metadata_update_respecting_locks,
    stored_actor_missing_profile_image,
};
pub(crate) use models::{
    DeferredNfoActorCredits, LocalActorRelationPageCache, NfoActorCreditsFlushFailure,
};
#[cfg(test)]
use models::{LocalNfoPersonAssetConcurrencyProbe, MANIFEST_DIR_INDEX_TTL};

type KeyedAsyncLocks = crate::application::keyed_lock::KeyedAsyncLocks<String>;

#[derive(Clone)]
pub struct PeopleService {
    config_dir: PathBuf,
    metadata_dir: PathBuf,
    /// The checked image download client for actor profile images. It shares the image writer's
    /// proxy and timeout policy, and every request is pinned to the addresses checked for it.
    image_http: Option<ImageHttpClient>,
    allow_loopback_http: bool,
    database: Option<Database>,
    rebuild_lock: Arc<AsyncMutex<()>>,
    person_asset_locks: KeyedAsyncLocks,
    relation_locks: KeyedAsyncLocks,
    manifest_dir_index: Arc<AsyncMutex<Option<CachedManifestDirIndex>>>,
    manifest_dir_index_scan_lock: Arc<AsyncMutex<()>>,
    rebuild_coordinator: PersonIndexRebuildCoordinator,
    profile_image_cache: Arc<ProfileImageCache>,
    persisted_asset_cache: Arc<PersistedPersonAssetCache>,
    prefetched_source_locators: Arc<PrefetchedSourceLocatorCache>,
    ensured_private_dirs: Arc<std::sync::Mutex<HashSet<PathBuf>>>,
    #[cfg(test)]
    profile_image_blocking_batches: Arc<AtomicUsize>,
    #[cfg(test)]
    persisted_asset_disk_writes: Arc<AtomicUsize>,
}

#[derive(Clone, Default)]
struct PersonIndexRebuildCoordinator {
    state: Arc<AsyncMutex<PersonIndexRebuildCoordinatorState>>,
}

#[derive(Default)]
struct PersonIndexRebuildCoordinatorState {
    running: bool,
    pending: bool,
}

impl PersonIndexRebuildCoordinator {
    async fn begin(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.running {
            state.pending = true;
            return false;
        }
        state.running = true;
        true
    }

    async fn finish(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.pending {
            state.pending = false;
            true
        } else {
            state.running = false;
            false
        }
    }
}

impl PeopleService {
    pub fn new(config_dir: PathBuf) -> Self {
        Self::with_proxy(config_dir, None)
    }

    pub fn new_with_proxy(config_dir: PathBuf, proxy_url: Option<String>) -> Self {
        Self::with_proxy(config_dir, proxy_url)
    }

    pub fn with_image_download_config(
        config_dir: PathBuf,
        download_config: ImageDownloadConfig,
        proxy_url: Option<String>,
    ) -> Self {
        Self::with_download_config(config_dir, download_config, proxy_url)
    }

    pub fn with_database(mut self, database: Database) -> Self {
        self.database = Some(database);
        self
    }

    pub fn with_metadata_dir(mut self, metadata_dir: PathBuf) -> Self {
        self.metadata_dir = metadata_dir;
        if let Ok(mut dirs) = self.ensured_private_dirs.lock() {
            dirs.clear();
        }
        self
    }

    pub(super) async fn ensure_private_dir_once(&self, path: &Path) -> Result<(), PeopleError> {
        if let Ok(dirs) = self.ensured_private_dirs.lock()
            && dirs.contains(path)
        {
            return Ok(());
        }
        create_private_dir(path).await?;
        if let Ok(mut dirs) = self.ensured_private_dirs.lock() {
            if dirs.len() >= ENSURED_PRIVATE_DIR_CACHE_MAX_ENTRIES {
                dirs.clear();
            }
            dirs.insert(path.to_owned());
        }
        Ok(())
    }

    pub(crate) async fn find_user_person_favorite(
        &self,
        user_id: &str,
        person_id: &str,
    ) -> Result<bool, crate::storage::StorageError> {
        let Some(database) = self.database.as_ref() else {
            return Ok(false);
        };
        database.find_user_person_favorite(user_id, person_id).await
    }

    pub(crate) async fn set_user_person_favorite(
        &self,
        user_id: &str,
        person_id: &str,
        favorite: bool,
    ) -> Result<(), crate::storage::StorageError> {
        let Some(database) = self.database.as_ref() else {
            return Err(crate::storage::StorageError::Conflict(
                "people database is unavailable".to_owned(),
            ));
        };
        database
            .set_user_person_favorite(user_id, person_id, favorite)
            .await
    }

    async fn mark_person_manifest_restore_pending(&self) -> Result<(), PeopleError> {
        if let Some(database) = &self.database {
            database
                .mark_person_manifest_restore_pending(PERSON_MANIFEST_SCHEMA_VERSION as i64)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }
        Ok(())
    }

    async fn ensure_person_manifest_restore_pending(
        &self,
        deferred: Option<&DeferredNfoActorCredits>,
    ) -> Result<(), PeopleError> {
        if let Some(deferred) = deferred {
            let mut marked = deferred.manifest_restore_pending.lock().await;
            if !*marked {
                self.mark_person_manifest_restore_pending().await?;
                *marked = true;
            }
            Ok(())
        } else {
            self.mark_person_manifest_restore_pending().await
        }
    }

    pub(super) async fn person_asset_lock_for(&self, key: &str) -> Arc<AsyncMutex<()>> {
        self.person_asset_locks.lock_for(key).await
    }

    pub(super) async fn relation_lock_for(&self, relation_path: &Path) -> Arc<AsyncMutex<()>> {
        let key = relation_path.to_string_lossy();
        self.relation_locks.lock_for(key.as_ref()).await
    }

    #[cfg(test)]
    async fn relation_locks_len(&self) -> usize {
        self.relation_locks.len().await
    }

    #[cfg(test)]
    async fn person_asset_locks_len(&self) -> usize {
        self.person_asset_locks.len().await
    }

    #[cfg(test)]
    pub(super) fn with_profile_image_cache_config(
        mut self,
        max_entries: usize,
        ttl: Duration,
    ) -> Self {
        self.profile_image_cache = Arc::new(ProfileImageCache::new(max_entries, ttl));
        self
    }

    #[cfg(test)]
    pub(super) fn profile_image_blocking_batches(&self) -> usize {
        self.profile_image_blocking_batches.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(super) fn profile_image_cache_len(&self) -> usize {
        self.profile_image_cache.len()
    }

    pub(crate) fn clear_persisted_asset_cache(&self) {
        self.persisted_asset_cache.clear();
    }

    pub(super) fn invalidate_persisted_asset_cache(&self, lux_person_id: &str) {
        if lux_person_id.starts_with("lux-") {
            self.persisted_asset_cache.invalidate(lux_person_id);
        }
    }

    #[cfg(test)]
    pub(super) fn with_persisted_asset_cache_capacity(mut self, max_entries: usize) -> Self {
        self.persisted_asset_cache = Arc::new(PersistedPersonAssetCache::new(max_entries));
        self
    }

    #[cfg(test)]
    pub(super) fn persisted_asset_cache_len(&self) -> usize {
        self.persisted_asset_cache.len()
    }

    #[cfg(test)]
    pub(super) fn persisted_asset_disk_writes(&self) -> usize {
        self.persisted_asset_disk_writes.load(Ordering::SeqCst)
    }

    /// Concurrently prefetches source locators for a page of NFO items before per-item relation
    /// locks are acquired, storing one-shot entries consumed by `persist_item_actors_with_source_locked`.
    pub(crate) async fn prefetch_item_source_locators(&self, item_ids: &[String]) {
        let Some(database) = &self.database else {
            return;
        };
        if item_ids.is_empty() {
            return;
        }
        let mut unique_ids = Vec::with_capacity(item_ids.len());
        let mut seen = HashSet::with_capacity(item_ids.len());
        for item_id in item_ids {
            if seen.insert(item_id.as_str())
                && !self.prefetched_source_locators.contains_fresh(item_id)
            {
                unique_ids.push(item_id.clone());
            }
        }
        if unique_ids.is_empty() {
            return;
        }
        let mut tasks = tokio::task::JoinSet::new();
        let mut iter = unique_ids.into_iter();
        for _ in 0..PREFETCHED_SOURCE_LOCATOR_CONCURRENCY {
            let Some(item_id) = iter.next() else {
                break;
            };
            let db = database.clone();
            tasks.spawn(async move {
                let result = db.find_item_source_locator(&item_id).await;
                (item_id, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok((item_id, Ok(locator))) = joined {
                self.prefetched_source_locators.insert(item_id, locator);
            }
            if let Some(item_id) = iter.next() {
                let db = database.clone();
                tasks.spawn(async move {
                    let result = db.find_item_source_locator(&item_id).await;
                    (item_id, result)
                });
            }
        }
    }

    pub(super) fn take_prefetched_item_source_locator(
        &self,
        item_id: &str,
    ) -> Option<Option<crate::storage::StoredItemSourceLocator>> {
        self.prefetched_source_locators.take(item_id)
    }

    fn with_proxy(config_dir: PathBuf, proxy_url: Option<String>) -> Self {
        Self::with_download_config(config_dir, ImageDownloadConfig::default(), proxy_url)
    }

    fn with_download_config(
        config_dir: PathBuf,
        download_config: ImageDownloadConfig,
        proxy_url: Option<String>,
    ) -> Self {
        // Actor profile images download through the image writer's checked client, which pins the
        // request to the addresses the host check approved. An unusable proxy falls back to a
        // direct client; a broken TLS backend leaves the download unavailable instead of silently
        // fetching through an unchecked client.
        let image_http = ImageHttpClient::new(
            proxy_url,
            download_config.timeout,
            download_config.direct_connection_only,
        )
        .or_else(|_| {
            ImageHttpClient::new(
                None,
                download_config.timeout,
                download_config.direct_connection_only,
            )
        })
        .ok();
        let metadata_dir = metadata_root(&config_dir);
        Self {
            config_dir,
            metadata_dir,
            image_http,
            allow_loopback_http: download_config.allow_loopback_http,
            database: None,
            rebuild_lock: Arc::new(AsyncMutex::new(())),
            person_asset_locks: KeyedAsyncLocks::default(),
            relation_locks: KeyedAsyncLocks::default(),
            manifest_dir_index: Arc::new(AsyncMutex::new(None)),
            manifest_dir_index_scan_lock: Arc::new(AsyncMutex::new(())),
            rebuild_coordinator: PersonIndexRebuildCoordinator::default(),
            profile_image_cache: Arc::new(ProfileImageCache::default()),
            persisted_asset_cache: Arc::new(PersistedPersonAssetCache::default()),
            prefetched_source_locators: Arc::new(PrefetchedSourceLocatorCache::default()),
            ensured_private_dirs: Arc::new(std::sync::Mutex::new(HashSet::new())),
            #[cfg(test)]
            profile_image_blocking_batches: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            persisted_asset_disk_writes: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub async fn item_actor_relation_exists(&self, item_id: &str) -> Result<bool, PeopleError> {
        self.item_actor_relation_state(item_id)
            .await
            .map(|state| state.exists)
    }

    pub async fn item_actor_relation_state(
        &self,
        item_id: &str,
    ) -> Result<ItemActorRelationState, PeopleError> {
        let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        if let Some(relation) = read_people_relation_blocking(new_path).await? {
            return Ok(item_actor_relation_state_from_relation(Some(relation)));
        }
        let legacy_path = self
            .legacy_people_dir()
            .join(LEGACY_ITEMS_DIR)
            .join(format!("{item_id}.json"));
        Ok(item_actor_relation_state_from_relation(
            read_people_relation_blocking(legacy_path).await?,
        ))
    }

    #[cfg(test)]
    pub(crate) async fn item_actor_relation_exists_with_page_cache(
        &self,
        item_id: &str,
        cache: &LocalActorRelationPageCache,
    ) -> Result<(bool, bool), PeopleError> {
        let (state, loaded) = self
            .item_actor_relation_state_with_page_cache(item_id, cache)
            .await?;
        Ok((state.exists, loaded))
    }

    pub(crate) async fn item_actor_relation_state_with_page_cache(
        &self,
        item_id: &str,
        cache: &LocalActorRelationPageCache,
    ) -> Result<(ItemActorRelationState, bool), PeopleError> {
        let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        if let Some(relation) = read_people_relation_blocking(new_path).await? {
            return Ok((
                item_actor_relation_state_from_relation(Some(relation)),
                false,
            ));
        }

        let mut loaded = false;
        let legacy_item_ids = cache
            .legacy_item_ids
            .get_or_init(|| async {
                loaded = true;
                self.read_legacy_item_relation_ids(&cache.relevant_item_ids)
                    .await
            })
            .await;
        let legacy_path = self
            .legacy_people_dir()
            .join(LEGACY_ITEMS_DIR)
            .join(format!("{item_id}.json"));
        let relation = match legacy_item_ids {
            Ok(snapshot) if snapshot.item_ids.contains(item_id) => {
                read_people_relation_blocking(legacy_path).await?
            }
            Ok(snapshot) if snapshot.complete => None,
            Ok(_) => read_people_relation_blocking(legacy_path).await?,
            Err(_directory_error) => read_people_relation_blocking(legacy_path).await?,
        };
        Ok((item_actor_relation_state_from_relation(relation), loaded))
    }

    async fn read_legacy_item_relation_ids(
        &self,
        relevant_item_ids: &HashSet<String>,
    ) -> Result<LegacyItemDirectorySnapshot, String> {
        let directory = self.legacy_people_dir().join(LEGACY_ITEMS_DIR);
        let mut entries = match fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LegacyItemDirectorySnapshot {
                    item_ids: HashSet::new(),
                    complete: true,
                });
            }
            Err(error) => return Err(error.to_string()),
        };
        let mut item_ids = HashSet::new();
        let mut entry_count = 0;
        let mut complete = true;
        loop {
            if entry_count >= MAX_LOCAL_LEGACY_RELATION_DIRECTORY_ENTRIES {
                complete = false;
                break;
            }
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(error) => return Err(error.to_string()),
            };
            entry_count += 1;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(item_id) = name.strip_suffix(".json") {
                if relevant_item_ids.contains(item_id) {
                    item_ids.insert(item_id.to_owned());
                    if item_ids.len() == relevant_item_ids.len() {
                        complete = false;
                        break;
                    }
                }
            }
        }
        Ok(LegacyItemDirectorySnapshot { item_ids, complete })
    }

    pub async fn item_actor_relation_is_current(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
    ) -> Result<bool, PeopleError> {
        let path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        let Some((relation, relation_checksum)) = read_people_relation_with_checksum(path).await?
        else {
            return Ok(false);
        };
        if relation.schema_version < PEOPLE_RELATION_SCHEMA_VERSION {
            return Ok(false);
        }
        let relation_is_current = relation
            .source_fingerprint
            .as_deref()
            .and_then(decode_fingerprint)
            .is_some_and(|stored| stored == source_fingerprint);
        let legacy_relation_is_current = if !relation_is_current
            && crate::application::scanner::is_supported_scan_fingerprint(source_fingerprint)
            && source_fingerprint.len() == 25
        {
            let stored = relation
                .source_fingerprint
                .as_deref()
                .and_then(decode_fingerprint);
            let Some(database) = &self.database else {
                return Ok(false);
            };
            let mut locator = match (
                relation.source_root.as_deref(),
                relation.source_relative_path.as_deref(),
            ) {
                (Some(root), Some(relative)) => database
                    .find_item_by_source_locator(root, relative)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?,
                _ => None,
            };
            if locator.is_none()
                && let (Some(media_fingerprint), Some(size), Some(modified_at)) = (
                    relation
                        .media_fingerprint
                        .as_deref()
                        .and_then(decode_fingerprint),
                    relation.media_size,
                    relation.media_modified_at,
                )
            {
                let mut matches = database
                    .find_items_by_source_fingerprint(
                        &media_fingerprint,
                        Some(size),
                        Some(modified_at),
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?
                    .into_iter()
                    .filter(|candidate| relation_media_snapshot_matches(&relation, candidate));
                locator = matches.next();
                if matches.next().is_some() {
                    locator = None;
                }
            }
            match (stored, locator, relation.source_relative_path.as_deref()) {
                (Some(stored), Some(locator), Some(old_relative_path)) => {
                    legacy_scan_fingerprint_for_path(&locator, old_relative_path)
                        .is_some_and(|legacy| stored == legacy)
                        || (stored.len() == 32
                            && relation_source_snapshot_matches(&relation, &locator))
                }
                _ => false,
            }
        } else {
            false
        };
        if !relation_is_current && !legacy_relation_is_current {
            return Ok(false);
        }
        if let Some(database) = &self.database {
            return database
                .person_index_item_state_matches_snapshot(
                    item_id,
                    relation.source_fingerprint.as_deref(),
                    Some(&relation_checksum),
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()));
        }
        Ok(true)
    }

    /// Batch-loads `person_index_item_state` markers for a page of items when a database is
    /// configured, returning `Ok(None)` when this service has no attached database.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn load_person_index_item_states_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Option<HashMap<String, (Option<String>, i64, Option<String>)>>, PeopleError> {
        let Some(database) = &self.database else {
            return Ok(None);
        };
        database
            .list_person_index_item_states_by_ids(item_ids)
            .await
            .map(Some)
            .map_err(|error| PeopleError::Storage(error.to_string()))
    }

    pub async fn nfo_relation_snapshot_is_current(
        &self,
        item_id: &str,
    ) -> Result<bool, PeopleError> {
        self.nfo_relation_snapshot_is_current_with_state(item_id, None)
            .await
    }

    /// Checks whether an item's local `people.json` relation snapshot is current, offloading disk
    /// read, SHA-256 checksum, and JSON parse onto a blocking thread.
    ///
    /// When `preloaded_state` is `Some(...)`, compares against the batch-loaded
    /// `person_index_item_state` row instead of issuing a per-item database query.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn nfo_relation_snapshot_is_current_with_state(
        &self,
        item_id: &str,
        preloaded_state: Option<Option<&(Option<String>, i64, Option<String>)>>,
    ) -> Result<bool, PeopleError> {
        let path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        let Some((relation, relation_checksum)) = read_people_relation_with_checksum(path).await?
        else {
            return Ok(false);
        };
        if relation.schema_version < PEOPLE_RELATION_SCHEMA_VERSION {
            return Ok(false);
        }
        let source_fingerprint = relation
            .source_fingerprint
            .as_deref()
            .and_then(decode_fingerprint)
            .filter(|fingerprint| {
                crate::application::scanner::is_supported_scan_fingerprint(fingerprint)
            });
        let Some(source_fingerprint) = source_fingerprint else {
            return Ok(false);
        };
        if let Some(database) = &self.database {
            if let Some(preloaded) = preloaded_state {
                let Some(expected_source_fingerprint) = relation.source_fingerprint.as_deref()
                else {
                    return Ok(false);
                };
                return Ok(preloaded.is_some_and(
                    |(stored_source_fingerprint, stored_schema_version, stored_checksum)| {
                        stored_source_fingerprint.as_deref() == Some(expected_source_fingerprint)
                            && stored_checksum.as_deref() == Some(relation_checksum.as_str())
                            && *stored_schema_version == 2
                    },
                ));
            }
            return database
                .person_index_item_state_matches_snapshot(
                    item_id,
                    relation.source_fingerprint.as_deref(),
                    Some(&relation_checksum),
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()));
        }
        Ok(crate::application::scanner::is_supported_scan_fingerprint(
            &source_fingerprint,
        ))
    }

    pub async fn list_item_actors(&self, item_id: &str) -> Result<Vec<ActorView>, PeopleError> {
        let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        let legacy_path = self
            .legacy_people_dir()
            .join(LEGACY_ITEMS_DIR)
            .join(format!("{item_id}.json"));
        let error_path = new_path.clone();
        let Some(relation) = tokio::task::spawn_blocking(move || {
            let bytes = match read_people_file_sync(&new_path)? {
                Some(bytes) => bytes,
                None => match read_people_file_sync(&legacy_path)? {
                    Some(bytes) => bytes,
                    None => return Ok(None),
                },
            };
            parse_relation(&bytes).map(Some)
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: error_path,
            source: std::io::Error::other(source.to_string()),
        })??
        else {
            return Ok(Vec::new());
        };
        let actors = relation
            .actors
            .into_iter()
            .take(MAX_ACTORS)
            .filter(|actor| !actor.name.trim().is_empty())
            .collect::<Vec<_>>();
        let actor_identities = actors
            .iter()
            .map(|actor| {
                let id = actor_id_from_stored_actor(actor);
                let provider = actor_provider_from_stored_actor(actor);
                (provider, id)
            })
            .collect::<Vec<_>>();
        let resolved_images = self
            .resolve_profile_images_batch(actor_identities.iter().cloned())
            .await;
        Ok(build_actor_views_from_stored(
            actors,
            actor_identities,
            &resolved_images,
        ))
    }

    /// Reads actor relations for a page of items in a single blocking pass, deduplicates the union
    /// of actor identities across the page, and resolves their profile images in one batch.
    pub(crate) async fn list_items_actors(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<ActorView>>, PeopleError> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut unique_items = Vec::with_capacity(item_ids.len());
        let mut seen = HashSet::with_capacity(item_ids.len());
        let legacy_dir = self.legacy_people_dir().join(LEGACY_ITEMS_DIR);
        for item_id in item_ids {
            if !seen.insert(item_id.as_str()) {
                continue;
            }
            let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
                .map_err(PeopleError::from)?
                .join("people.json");
            let legacy_path = legacy_dir.join(format!("{item_id}.json"));
            unique_items.push((item_id.clone(), new_path, legacy_path));
        }
        let error_path = unique_items
            .first()
            .map(|(_, path, _)| path.clone())
            .unwrap_or_else(|| self.metadata_dir.clone());
        let loaded_relations = tokio::task::spawn_blocking(move || {
            let mut results = Vec::with_capacity(unique_items.len());
            for (item_id, new_path, legacy_path) in unique_items {
                let bytes = match read_people_file_sync(&new_path)? {
                    Some(bytes) => Some(bytes),
                    None => read_people_file_sync(&legacy_path)?,
                };
                let relation = match bytes {
                    Some(bytes) => Some(parse_relation(&bytes)?),
                    None => None,
                };
                results.push((item_id, relation));
            }
            Ok::<_, PeopleError>(results)
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: error_path,
            source: std::io::Error::other(source.to_string()),
        })??;

        let mut per_item_actors = Vec::with_capacity(loaded_relations.len());
        let mut all_actor_identities = Vec::new();
        let mut seen_identities = HashSet::new();
        for (item_id, relation) in loaded_relations {
            let actors = relation
                .map(|relation| {
                    relation
                        .actors
                        .into_iter()
                        .take(MAX_ACTORS)
                        .filter(|actor| !actor.name.trim().is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let identities = actors
                .iter()
                .map(|actor| {
                    let id = actor_id_from_stored_actor(actor);
                    let provider = actor_provider_from_stored_actor(actor);
                    (provider, id)
                })
                .collect::<Vec<_>>();
            for identity in &identities {
                if seen_identities.insert(identity.clone()) {
                    all_actor_identities.push(identity.clone());
                }
            }
            per_item_actors.push((item_id, actors, identities));
        }
        let resolved_images = self
            .resolve_profile_images_batch(all_actor_identities)
            .await;

        let mut views_by_item = HashMap::with_capacity(per_item_actors.len());
        for (item_id, actors, identities) in per_item_actors {
            let views = build_actor_views_from_stored(actors, identities, &resolved_images);
            views_by_item.insert(item_id, views);
        }
        Ok(views_by_item)
    }
}

fn build_actor_views_from_stored(
    actors: Vec<StoredActor>,
    actor_identities: Vec<(Option<String>, String)>,
    resolved_images: &HashMap<ProfileImageCacheKey, Option<PersonImage>>,
) -> Vec<ActorView> {
    let mut views = Vec::with_capacity(actors.len());
    for (actor, (provider, id)) in actors.into_iter().zip(actor_identities) {
        let lookup_id = actor.lux_person_id.clone().unwrap_or_else(|| id.clone());
        let cache_key = ProfileImageCacheKey::for_provider(provider.as_deref(), &id);
        let image_url = resolved_images
            .get(&cache_key)
            .is_some_and(Option::is_some)
            .then(|| {
                provider
                    .as_deref()
                    .and_then(|provider| actor_image_url(provider, &id))
                    .unwrap_or_else(|| format!("/api/v1/people/{id}/image"))
            });
        views.push(ActorView {
            id,
            lookup_id,
            provider,
            name: actor.name,
            character: actor.character,
            is_favorite: false,
            date_created: None,
            image_url,
            biography: actor
                .person
                .as_ref()
                .and_then(|person| person.biography.clone()),
            birthday: actor
                .person
                .as_ref()
                .and_then(|person| person.birthday.clone()),
            deathday: actor
                .person
                .as_ref()
                .and_then(|person| person.deathday.clone()),
            known_for_department: actor
                .person
                .as_ref()
                .and_then(|person| person.known_for_department.clone()),
            place_of_birth: actor
                .person
                .as_ref()
                .and_then(|person| person.place_of_birth.clone()),
            provider_ids: actor
                .person
                .as_ref()
                .map(|person| person.provider_ids.clone())
                .unwrap_or_default(),
            genres: actor
                .person
                .as_ref()
                .map(|person| person.genres.clone())
                .unwrap_or_default(),
            tags: actor
                .person
                .as_ref()
                .map(|person| person.tags.clone())
                .unwrap_or_default(),
            production_locations: actor
                .person
                .as_ref()
                .map(|person| person.production_locations.clone())
                .unwrap_or_default(),
            premiere_date: actor
                .person
                .as_ref()
                .and_then(|person| person.premiere_date.clone()),
            production_year: actor
                .person
                .as_ref()
                .and_then(|person| person.production_year.map(i64::from)),
            taglines: actor
                .person
                .as_ref()
                .map(|person| person.taglines.clone())
                .unwrap_or_default(),
        });
    }
    views
}

#[derive(Debug)]
pub enum PeopleError {
    InvalidComponent(String),
    MetadataPath(String),
    InvalidUrl(String),
    InvalidImage(String),
    UpstreamStatus(u16),
    Download(String),
    Serialization(String),
    NotFound(String),
    Conflict(String),
    Storage(String),
    Symlink(PathBuf),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for PeopleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidComponent(_) => formatter.write_str("invalid people path component"),
            Self::MetadataPath(message) => formatter.write_str(message),
            Self::InvalidUrl(message) | Self::InvalidImage(message) | Self::Download(message) => {
                formatter.write_str(message)
            }
            Self::UpstreamStatus(status) => {
                write!(formatter, "people image upstream returned {status}")
            }
            Self::Serialization(message) => write!(formatter, "people data is invalid: {message}"),
            Self::NotFound(message) | Self::Conflict(message) => formatter.write_str(message),
            Self::Storage(message) => write!(formatter, "people index storage failed: {message}"),
            Self::Symlink(path) => {
                write!(formatter, "people path is a symlink: {}", path.display())
            }
            Self::Io { path, source } => {
                write!(formatter, "people file {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for PeopleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidComponent(_)
            | Self::MetadataPath(_)
            | Self::InvalidUrl(_)
            | Self::InvalidImage(_)
            | Self::UpstreamStatus(_)
            | Self::Download(_)
            | Self::Serialization(_)
            | Self::NotFound(_)
            | Self::Conflict(_)
            | Self::Storage(_)
            | Self::Symlink(_) => None,
        }
    }
}

impl From<MetadataPathError> for PeopleError {
    fn from(error: MetadataPathError) -> Self {
        Self::MetadataPath(error.to_string())
    }
}

fn read_people_file_sync(path: &Path) -> Result<Option<Vec<u8>>, PeopleError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(PeopleError::Symlink(path.to_owned()));
        }
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(PeopleError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Err(PeopleError::Serialization(
            "people data path is not a file".to_owned(),
        ));
    }
    if metadata.len() > MAX_PEOPLE_FILE_BYTES {
        return Err(PeopleError::Serialization(
            "people data is too large".to_owned(),
        ));
    }
    std::fs::read(path)
        .map(Some)
        .map_err(|source| PeopleError::Io {
            path: path.to_owned(),
            source,
        })
}

async fn read_people_relation_blocking(
    path: PathBuf,
) -> Result<Option<StoredPeopleRelation>, PeopleError> {
    let error_path = path.clone();
    tokio::task::spawn_blocking(move || {
        let Some(bytes) = read_people_file_sync(&path)? else {
            return Ok(None);
        };
        parse_relation(&bytes).map(Some)
    })
    .await
    .map_err(|source| PeopleError::Io {
        path: error_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

async fn read_people_relation_with_checksum(
    path: PathBuf,
) -> Result<Option<(StoredPeopleRelation, String)>, PeopleError> {
    let error_path = path.clone();
    tokio::task::spawn_blocking(move || {
        let Some(relation_bytes) = read_people_file_sync(&path)? else {
            return Ok(None);
        };
        let relation_checksum = relation_snapshot_checksum(&relation_bytes);
        let relation = parse_relation(&relation_bytes)?;
        Ok(Some((relation, relation_checksum)))
    })
    .await
    .map_err(|source| PeopleError::Io {
        path: error_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

fn profile_image_format(
    content_type: Option<&str>,
    bytes: &[u8],
) -> Option<(&'static str, &'static str)> {
    let content_type = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .map(str::to_ascii_lowercase);
    let detected = detected_profile_image_format(bytes);
    match content_type.as_deref() {
        Some("image/jpeg") | Some("image/jpg") | Some("image/png") | Some("image/webp") => detected,
        Some(_) => None,
        None => detected,
    }
}

fn detected_profile_image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if valid_image("image/jpeg", bytes) {
        Some(("jpg", "image/jpeg"))
    } else if valid_image("image/png", bytes) {
        Some(("png", "image/png"))
    } else if valid_image("image/webp", bytes) {
        Some(("webp", "image/webp"))
    } else {
        None
    }
}

#[cfg(all(test, unix))]
#[cfg(all(test, unix))]
#[path = "service_tests.rs"]
mod tests;

#[cfg(test)]
mod relation_snapshot_tests {
    use super::*;
    use crate::{
        application::metadata_paths::{library_item_directory, people_directory},
        config::Config,
    };

    #[tokio::test]
    async fn nfo_relation_snapshot_is_current_offloads_read_and_matches_preloaded_states()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-p', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        for item_id in ["item-current", "item-missing"] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'lib-p', 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        let service = PeopleService::new(config_dir.clone()).with_database(database.clone());
        let no_db_service = PeopleService::new(config_dir.clone());

        // Missing file returns Ok(false).
        assert!(
            !service
                .nfo_relation_snapshot_is_current("item-missing")
                .await?
        );
        assert!(
            !no_db_service
                .nfo_relation_snapshot_is_current("item-missing")
                .await?
        );

        let source_fingerprint = [0x42_u8; 32];
        service
            .persist_nfo_item_actors(
                "item-current",
                "tmdb",
                &[ActorCredit {
                    id: "101".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Alice".to_owned(),
                    character: Some("Lead".to_owned()),
                    order: Some(0),
                    profile_url: None,
                    person: None,
                }],
                &source_fingerprint,
            )
            .await?;

        assert!(
            service
                .nfo_relation_snapshot_is_current("item-current")
                .await?
        );
        assert!(
            no_db_service
                .nfo_relation_snapshot_is_current("item-current")
                .await?
        );

        // Preloaded batch state avoids per-item DB queries and matches identical results.
        let ids = vec!["item-current".to_owned(), "item-missing".to_owned()];
        let states = service
            .load_person_index_item_states_by_ids(&ids)
            .await?
            .expect("database attached");
        assert!(states.contains_key("item-current"));
        assert!(!states.contains_key("item-missing"));

        database.reset_query_count();
        assert!(
            service
                .nfo_relation_snapshot_is_current_with_state(
                    "item-current",
                    Some(states.get("item-current")),
                )
                .await?
        );
        assert!(
            !service
                .nfo_relation_snapshot_is_current_with_state(
                    "item-missing",
                    Some(states.get("item-missing")),
                )
                .await?
        );
        assert_eq!(
            database.query_count(),
            0,
            "preloaded person index states must not issue per-item DB queries"
        );

        // Stale checksum in preloaded state returns false without querying DB.
        let stale_state = (
            Some(encode_fingerprint(&source_fingerprint)),
            2_i64,
            Some("wrong".to_owned()),
        );
        assert!(
            !service
                .nfo_relation_snapshot_is_current_with_state(
                    "item-current",
                    Some(Some(&stale_state))
                )
                .await?
        );

        // Symlink people.json is still rejected.
        #[cfg(unix)]
        {
            let link_dir = library_item_directory(&config_dir, "item-symlink")?;
            tokio::fs::create_dir_all(&link_dir).await?;
            let real_file = temp_dir.path().join("other.json");
            tokio::fs::write(&real_file, b"{}").await?;
            std::os::unix::fs::symlink(&real_file, link_dir.join("people.json"))?;
            let error = service
                .nfo_relation_snapshot_is_current("item-symlink")
                .await
                .expect_err("symlink people.json must be rejected");
            assert!(matches!(error, PeopleError::Symlink(_)));
        }

        Ok(())
    }

    #[tokio::test]
    async fn persisted_person_asset_lru_cache_skips_repeat_disk_io_and_invalidates_on_mutations()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let service = PeopleService::new(config_dir.clone()).with_persisted_asset_cache_capacity(2);
        let identities = [PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "1001".to_owned(),
        }];
        let actor_a = ActorCredit {
            id: "1001".to_owned(),
            provider: Some("tmdb".to_owned()),
            identities: identities.to_vec(),
            name: "Actor One".to_owned(),
            character: None,
            order: Some(0),
            profile_url: None,
            person: None,
        };

        // First persist writes to disk and caches entry.
        let first = service
            .persist_person_assets(&actor_a, "tmdb", "1001", Some("lux-000001"), &identities)
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), 1);
        assert_eq!(service.persisted_asset_cache_len(), 1);

        // Repeat appearance across pages skips disk I/O completely.
        let second = service
            .persist_person_assets(&actor_a, "tmdb", "1001", Some("lux-000001"), &identities)
            .await;
        assert_eq!(second.image_file, first.image_file);
        assert_eq!(second.pending_assets, first.pending_assets);
        assert_eq!(
            service.persisted_asset_disk_writes(),
            1,
            "identical repeat lux_person_id must hit in-memory LRU cache without disk persistence"
        );

        // Metadata change alters fingerprint and forces disk update.
        let updated_actor_a = ActorCredit {
            person: Some(PersonMetadata {
                biography: Some("Updated bio".to_owned()),
                ..PersonMetadata::default()
            }),
            ..actor_a.clone()
        };
        service
            .persist_person_assets(
                &updated_actor_a,
                "tmdb",
                "1001",
                Some("lux-000001"),
                &identities,
            )
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), 2);

        // Explicit invalidation (e.g., edit/merge/locks) forces next call to re-persist.
        service.invalidate_persisted_asset_cache("lux-000001");
        assert_eq!(service.persisted_asset_cache_len(), 0);
        service
            .persist_person_assets(
                &updated_actor_a,
                "tmdb",
                "1001",
                Some("lux-000001"),
                &identities,
            )
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), 3);

        // Explicit clear_persisted_asset_cache empties the cache cleanly.
        service.clear_persisted_asset_cache();
        assert_eq!(service.persisted_asset_cache_len(), 0);
        service
            .persist_person_assets(
                &updated_actor_a,
                "tmdb",
                "1001",
                Some("lux-000001"),
                &identities,
            )
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), 4);

        // Avatar upload via update_person_image invalidates negative profile cache and forces refresh.
        let png_1x1: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        service
            .update_person_image(
                "1001",
                "Actor One",
                Some("tmdb"),
                Some("image/png"),
                png_1x1,
            )
            .await?;
        let after_upload = service
            .persist_person_assets(
                &updated_actor_a,
                "tmdb",
                "1001",
                Some("lux-000001"),
                &identities,
            )
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), 5);
        assert!(after_upload.image_file.is_some());

        // LRU capacity (2) evicts oldest entry cleanly.
        for (lux_id, provider_id, name) in [
            ("lux-000002", "1002", "Actor Two"),
            ("lux-000003", "1003", "Actor Three"),
        ] {
            let ids = [PersonIdentity {
                provider: "tmdb".to_owned(),
                id: provider_id.to_owned(),
            }];
            let actor = ActorCredit {
                id: provider_id.to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: ids.to_vec(),
                name: name.to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            };
            service
                .persist_person_assets(&actor, "tmdb", provider_id, Some(lux_id), &ids)
                .await;
        }
        assert_eq!(service.persisted_asset_cache_len(), 2);
        // lux-000001 was evicted, so persisting it again hits disk.
        let writes_before = service.persisted_asset_disk_writes();
        service
            .persist_person_assets(
                &updated_actor_a,
                "tmdb",
                "1001",
                Some("lux-000001"),
                &identities,
            )
            .await;
        assert_eq!(service.persisted_asset_disk_writes(), writes_before + 1);
        Ok(())
    }

    #[tokio::test]
    async fn list_items_actors_reads_in_single_batch_and_deduplicates_profile_lookups()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        let writer = PeopleService::new(config_dir.clone());
        let png_1x1: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let shared_dir = people_directory(&config_dir, "Shared Star", "tmdb", "501")?;
        tokio::fs::create_dir_all(&shared_dir).await?;
        tokio::fs::write(shared_dir.join("folder.png"), png_1x1).await?;

        let shared_actor = ActorCredit {
            id: "501".to_owned(),
            provider: Some("tmdb".to_owned()),
            identities: Vec::new(),
            name: "Shared Star".to_owned(),
            character: Some("Lead".to_owned()),
            order: Some(0),
            profile_url: None,
            person: None,
        };
        let unique_actor = ActorCredit {
            id: "502".to_owned(),
            provider: Some("tmdb".to_owned()),
            identities: Vec::new(),
            name: "No Avatar Actor".to_owned(),
            character: Some("Support".to_owned()),
            order: Some(1),
            profile_url: None,
            person: None,
        };
        writer
            .persist_item_actors(
                "batch-item-1",
                "tmdb",
                &[shared_actor.clone(), unique_actor.clone()],
            )
            .await?;
        writer
            .persist_item_actors("batch-item-2", "tmdb", &[shared_actor])
            .await?;

        let reader = PeopleService::new(config_dir);
        let ids = vec![
            "batch-item-1".to_owned(),
            "batch-item-2".to_owned(),
            "batch-item-empty".to_owned(),
            "batch-item-1".to_owned(),
        ];
        let batch_result = reader.list_items_actors(&ids).await?;
        assert_eq!(
            reader.profile_image_blocking_batches(),
            1,
            "all actors across all requested items must resolve in one deduplicated profile batch"
        );
        assert_eq!(batch_result.len(), 3);
        assert_eq!(
            batch_result["batch-item-1"],
            reader.list_item_actors("batch-item-1").await?
        );
        assert_eq!(
            batch_result["batch-item-2"],
            reader.list_item_actors("batch-item-2").await?
        );
        assert!(batch_result["batch-item-empty"].is_empty());
        assert_eq!(
            batch_result["batch-item-1"][0].image_url.as_deref(),
            Some("/api/v1/people/501/image")
        );
        assert_eq!(batch_result["batch-item-1"][1].image_url, None);
        assert_eq!(
            batch_result["batch-item-2"][0].image_url.as_deref(),
            Some("/api/v1/people/501/image")
        );
        Ok(())
    }
}
