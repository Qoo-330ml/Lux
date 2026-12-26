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
    MetadataPathError, canonical_person_directory, library_item_directory, lux_person_directory,
    metadata_root, people_directory, people_index_directory, people_index_path,
    people_index_path_for_provider, readable_component,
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
    #[cfg(test)]
    profile_image_blocking_batches: Arc<AtomicUsize>,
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
        Self {
            config_dir,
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
            #[cfg(test)]
            profile_image_blocking_batches: Arc::new(AtomicUsize::new(0)),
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
        let new_path = library_item_directory(&self.config_dir, item_id)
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
        let new_path = library_item_directory(&self.config_dir, item_id)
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
        let path = library_item_directory(&self.config_dir, item_id)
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
        let path = library_item_directory(&self.config_dir, item_id)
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
        let new_path = library_item_directory(&self.config_dir, item_id)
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
        Ok(views)
    }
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
    use crate::config::Config;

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
}
