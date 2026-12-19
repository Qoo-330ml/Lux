use super::*;

#[derive(Clone, Default)]
pub(crate) struct LocalActorRelationPageCache {
    pub(super) relevant_item_ids: Arc<HashSet<String>>,
    pub(super) legacy_item_ids: Arc<OnceCell<Result<LegacyItemDirectorySnapshot, String>>>,
}

impl LocalActorRelationPageCache {
    pub(crate) fn new(item_ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            relevant_item_ids: Arc::new(item_ids.into_iter().collect()),
            legacy_item_ids: Arc::new(OnceCell::new()),
        }
    }
}

pub(super) struct LegacyItemDirectorySnapshot {
    pub(super) item_ids: HashSet<String>,
    pub(super) complete: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorCredit {
    #[serde(default, deserialize_with = "deserialize_person_id")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<PersonIdentity>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<PersonMetadata>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biography: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birthday: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deathday: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_for_department: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place_of_birth: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_ids: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub production_locations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premiere_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production_year: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taglines: Vec<String>,
}

impl PersonMetadata {
    pub(super) fn supplement_missing_from(mut self, fallback: Self) -> Self {
        if self.biography.is_none() {
            self.biography = fallback.biography;
        }
        if self.birthday.is_none() {
            self.birthday = fallback.birthday;
        }
        if self.deathday.is_none() {
            self.deathday = fallback.deathday;
        }
        if self.known_for_department.is_none() {
            self.known_for_department = fallback.known_for_department;
        }
        if self.place_of_birth.is_none() {
            self.place_of_birth = fallback.place_of_birth;
        }
        if self.provider_ids.is_empty() {
            self.provider_ids = fallback.provider_ids;
        }
        if self.genres.is_empty() {
            self.genres = fallback.genres;
        }
        if self.tags.is_empty() {
            self.tags = fallback.tags;
        }
        if self.production_locations.is_empty() {
            self.production_locations = fallback.production_locations;
        }
        if self.premiere_date.is_none() {
            self.premiere_date = fallback.premiere_date;
        }
        if self.production_year.is_none() {
            self.production_year = fallback.production_year;
        }
        if self.taglines.is_empty() {
            self.taglines = fallback.taglines;
        }
        self
    }
}

pub(super) fn metadata_update_respecting_locks(
    existing: &PersonMetadata,
    update: &PersonMetadataUpdate,
    locked_fields: &BTreeSet<String>,
) -> PersonMetadata {
    let locked = |field: &str| locked_fields.contains(field);
    PersonMetadata {
        biography: (locked("biography") && existing.biography.is_some())
            .then(|| existing.biography.clone())
            .flatten()
            .or_else(|| update.biography.clone()),
        birthday: (locked("birthday") && existing.birthday.is_some())
            .then(|| existing.birthday.clone())
            .flatten()
            .or_else(|| update.birthday.clone()),
        deathday: (locked("deathday") && existing.deathday.is_some())
            .then(|| existing.deathday.clone())
            .flatten()
            .or_else(|| update.deathday.clone()),
        known_for_department: (locked("knownForDepartment")
            && existing.known_for_department.is_some())
        .then(|| existing.known_for_department.clone())
        .flatten()
        .or_else(|| update.known_for_department.clone()),
        place_of_birth: (locked("placeOfBirth") && existing.place_of_birth.is_some())
            .then(|| existing.place_of_birth.clone())
            .flatten()
            .or_else(|| update.place_of_birth.clone()),
        provider_ids: if locked("providerIds") && !existing.provider_ids.is_empty() {
            existing.provider_ids.clone()
        } else {
            update.provider_ids.clone()
        },
        genres: if locked("genres") && !existing.genres.is_empty() {
            existing.genres.clone()
        } else {
            update.genres.clone()
        },
        tags: if locked("tags") && !existing.tags.is_empty() {
            existing.tags.clone()
        } else {
            update.tags.clone()
        },
        production_locations: if locked("productionLocations")
            && !existing.production_locations.is_empty()
        {
            existing.production_locations.clone()
        } else {
            update.production_locations.clone()
        },
        premiere_date: (locked("premiereDate") && existing.premiere_date.is_some())
            .then(|| existing.premiere_date.clone())
            .flatten()
            .or_else(|| update.premiere_date.clone()),
        production_year: (locked("productionYear") && existing.production_year.is_some())
            .then_some(existing.production_year)
            .flatten()
            .or(update.production_year),
        taglines: if locked("taglines") && !existing.taglines.is_empty() {
            existing.taglines.clone()
        } else {
            update.taglines.clone()
        },
    }
}

/// Metadata supplied by an Emby-compatible person update request.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PersonMetadataUpdate {
    pub name: String,
    pub biography: Option<String>,
    pub birthday: Option<String>,
    pub deathday: Option<String>,
    pub known_for_department: Option<String>,
    pub place_of_birth: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub production_locations: Vec<String>,
    pub premiere_date: Option<String>,
    pub production_year: Option<i32>,
    pub taglines: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonIdentity {
    pub provider: String,
    pub id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalPersonMergeResult {
    pub source_person_id: String,
    pub target_person_id: String,
    pub moved_identities: Vec<PersonIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredActor {
    #[serde(default, deserialize_with = "deserialize_optional_person_id")]
    pub(super) id: Option<String>,
    pub(super) name: String,
    #[serde(default = "default_provider")]
    pub(super) provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) person_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lux_person_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) identities: Vec<PersonIdentity>,
    #[serde(default)]
    pub(super) character: Option<String>,
    #[serde(default)]
    pub(super) order: Option<i32>,
    #[serde(default)]
    pub(super) image_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) pending_assets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) person: Option<PersonMetadata>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredPeopleRelation {
    #[serde(default = "default_relation_schema_version")]
    pub(super) schema_version: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub(super) generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) source_relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_modified_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_production_year: Option<i32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) online_profiles_synced: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub(super) profile_sync_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) profile_sync_retry_after: Option<i64>,
    #[serde(default)]
    pub(super) actors: Vec<StoredActor>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ItemActorRelationState {
    pub exists: bool,
    pub missing_profile_images: bool,
    pub profile_sync_retry_after: Option<i64>,
}

pub(super) fn is_false(value: &bool) -> bool {
    !*value
}

pub(super) fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

pub(super) fn item_actor_relation_state_from_relation(
    relation: Option<StoredPeopleRelation>,
) -> ItemActorRelationState {
    let Some(relation) = relation else {
        return ItemActorRelationState::default();
    };
    let has_actor_missing_image = relation
        .actors
        .iter()
        .any(stored_actor_missing_profile_image);
    ItemActorRelationState {
        exists: true,
        missing_profile_images: !relation.online_profiles_synced && has_actor_missing_image,
        profile_sync_retry_after: relation.profile_sync_retry_after,
    }
}

pub(super) fn stored_actor_missing_profile_image(actor: &StoredActor) -> bool {
    !actor.name.trim().is_empty()
        && (actor
            .image_file
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
            || actor
                .pending_assets
                .iter()
                .any(|asset| asset == PENDING_PROFILE_IMAGE))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActorPersistReport {
    pub stored_count: usize,
    pub pending_assets: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct DeferredNfoActorCredits {
    pub(super) pending: Arc<AsyncMutex<Vec<PendingNfoActorCredits>>>,
    pub(super) merged_redirects: Arc<AsyncMutex<HashMap<String, String>>>,
    pub(super) flush_lock: Arc<AsyncMutex<()>>,
    pub(super) manifest_restore_pending: Arc<AsyncMutex<bool>>,
    pub(super) person_asset_results:
        Arc<AsyncMutex<HashMap<String, Arc<OnceCell<PersonAssetResult>>>>>,
    pub(super) person_asset_permits: Arc<Semaphore>,
    #[cfg(test)]
    pub(super) person_asset_test_probe: Option<LocalNfoPersonAssetConcurrencyProbe>,
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct LocalNfoPersonAssetConcurrencyProbe {
    pub(super) started: tokio::sync::mpsc::UnboundedSender<()>,
    pub(super) release: Arc<Semaphore>,
    pub(super) active: Arc<AtomicUsize>,
    pub(super) max_active: Arc<AtomicUsize>,
}

#[cfg(test)]
impl LocalNfoPersonAssetConcurrencyProbe {
    pub(super) async fn hold_after_permit(&self) {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        let _ = self.started.send(());
        if let Ok(permit) = self.release.acquire().await {
            drop(permit);
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for DeferredNfoActorCredits {
    fn default() -> Self {
        Self {
            pending: Arc::default(),
            merged_redirects: Arc::default(),
            flush_lock: Arc::new(AsyncMutex::new(())),
            manifest_restore_pending: Arc::default(),
            person_asset_results: Arc::default(),
            person_asset_permits: Arc::new(Semaphore::new(
                LOCAL_NFO_PERSON_ASSET_BATCH_CONCURRENCY,
            )),
            #[cfg(test)]
            person_asset_test_probe: None,
        }
    }
}

pub(super) struct PersonManifestWriteOptions<'a> {
    pub metadata: Option<&'a PersonMetadata>,
    pub deferred_restore_pending: Option<&'a DeferredNfoActorCredits>,
}

#[derive(Clone)]
pub(super) struct PendingNfoActorCredits {
    pub(super) item_id: String,
    pub(super) credits: Vec<NewPersonCredit>,
    pub(super) source_fingerprint: Option<String>,
    pub(super) relation_checksum: String,
}

pub(crate) struct NfoActorCreditsFlushFailure {
    pub item_ids: Vec<String>,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonMatchCandidateView {
    pub id: String,
    pub item_id: String,
    pub provider: String,
    pub provider_id: String,
    pub candidate_person_ids: Vec<String>,
    pub status: String,
    pub score: Option<f64>,
    pub evidence: Value,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonIdentityMove {
    pub previous_person_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonMatchCandidateSnapshot {
    pub(super) schema_version: u32,
    pub(super) id: String,
    pub(super) item_id: String,
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) candidate_person_ids: Vec<String>,
    pub(super) status: String,
    pub(super) score: Option<f64>,
    pub(super) evidence: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) target_person_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) previous_person_id: Option<String>,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    #[serde(default)]
    pub(super) checksum: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonDecisionOperation {
    pub(super) schema_version: u32,
    pub(super) operation_id: String,
    pub(super) operation: String,
    pub(super) candidate_id: String,
    pub(super) item_id: String,
    pub(super) candidate_person_ids_json: String,
    pub(super) score: Option<f64>,
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) target_person_id: String,
    pub(super) previous_person_id: Option<String>,
    pub(super) state: String,
    pub(super) evidence_json: String,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    #[serde(default)]
    pub(super) checksum: String,
}

#[derive(Clone, Default)]
pub(super) struct PersonAssetResult {
    pub(super) image_file: Option<String>,
    pub(super) pending_assets: Vec<String>,
    pub(super) profile_download_failed: bool,
}

impl PersonAssetResult {
    pub(super) fn failed() -> Self {
        Self {
            image_file: None,
            pending_assets: vec![
                PENDING_PERSON_DIRECTORY.to_owned(),
                PENDING_PERSON_NFO.to_owned(),
                PENDING_PERSON_MANIFEST.to_owned(),
                PENDING_PROFILE_IMAGE.to_owned(),
                PENDING_PERSON_INDEX.to_owned(),
            ],
            profile_download_failed: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredPersonIndex {
    pub(super) image_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) person_key: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonManifest {
    pub(super) schema_version: u32,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub(super) generation: u64,
    pub(super) lux_person_id: String,
    pub(super) display_name: String,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) aliases: BTreeSet<String>,
    pub(super) identities: Vec<PersonIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) merged_into_person_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) person: Option<PersonMetadata>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) field_sources: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) locked_fields: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) identity_events: Vec<PersonManifestIdentityEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) metadata_events: Vec<PersonManifestMetadataEvent>,
    pub(super) checksum: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonManifestIdentityEvent {
    pub(super) event_id: String,
    pub(super) event_type: String,
    pub(super) provider: String,
    pub(super) provider_id: String,
    pub(super) from_person_id: Option<String>,
    pub(super) to_person_id: Option<String>,
    pub(super) evidence_json: String,
    pub(super) created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PersonManifestMetadataEvent {
    pub(super) event_id: String,
    pub(super) event_type: String,
    pub(super) fields: Vec<String>,
    pub(super) evidence_json: String,
    pub(super) created_at: i64,
}

#[derive(Default)]
pub(super) struct PersonManifestRestoreReport {
    pub(super) restored: usize,
    pub(super) failed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub struct ActorView {
    pub id: String,
    #[serde(skip)]
    pub(crate) lookup_id: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub provider: Option<String>,
    pub name: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub character: Option<String>,
    pub is_favorite: bool,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub date_created: Option<i64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub image_url: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub biography: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub birthday: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub deathday: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub known_for_department: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub place_of_birth: Option<String>,
    pub provider_ids: BTreeMap<String, String>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub production_locations: Vec<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub premiere_date: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub production_year: Option<i64>,
    pub taglines: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PersonImage {
    pub path: PathBuf,
    pub content_type: &'static str,
    pub content_length: u64,
}

pub(super) const MANIFEST_DIR_INDEX_TTL: Duration = Duration::from_secs(5 * 60);

pub(super) struct CachedManifestDirIndex {
    pub(super) entries: HashMap<String, PathBuf>,
    pub(super) refreshed_at: Instant,
}

impl CachedManifestDirIndex {
    pub(super) fn new(entries: HashMap<String, PathBuf>) -> Self {
        Self {
            entries,
            refreshed_at: Instant::now(),
        }
    }

    pub(super) fn is_fresh(&self) -> bool {
        self.refreshed_at.elapsed() < MANIFEST_DIR_INDEX_TTL
    }
}
