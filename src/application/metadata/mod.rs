use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Instant,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    sync::{Mutex, OnceCell, Semaphore},
    task::JoinSet,
};

use crate::{
    application::background_work::{BackgroundWorkStage, run_process_background_blocking},
    application::scanner::{compute_file_fingerprint, parse_season_directory},
    application::{
        images::{
            background_image_content_tag_and_dimensions_from_bytes,
            image_content_tag_and_dimensions_from_bytes,
        },
        nfo::{
            LocalNfoMetadataStore, LocalNfoMetadataStoreError, MAX_LOCAL_NFO_BYTES,
            merge_complementary_movie_nfo_projections, nfo_content_fingerprint,
            parse_local_nfo_projection, parse_local_nfo_projection_with_semantic_fingerprint,
        },
        people::{DeferredNfoActorCredits, PeopleService},
    },
    domain::ids::LibraryId,
    observability::resources::ResourceMetrics,
    storage::{
        Database, GlobalMovieCollectionReference, GlobalMovieCollectionReferenceUpdate,
        ItemImageBatchInsert, ItemImageInsert, LocalNfoDefaultsRepair, MediaMetadataUpdate,
        StorageError, StoredItemImage, StoredMediaMetadata, StoredMediaSourcePath,
        StoredScanJobMetadataPage, StoredScanJobMetadataSources, StoredScanLocalMetadataSource,
        StoredSeriesMetadataSource,
    },
};

const LIBRARY_SOURCE_PAGE_SIZE: usize = 500;
pub const DEFAULT_SCAN_JOB_METADATA_BATCH_SIZE: usize = 16;
const MIN_SCAN_JOB_METADATA_BATCH_SIZE: usize = 8;
const MAX_SCAN_JOB_METADATA_BATCH_SIZE: usize = 32;
const LOCAL_IMAGE_READ_CONCURRENCY: usize = 16;
const LOCAL_IMAGE_ITEM_BATCH_SIZE: usize = 16;
const LOCAL_NFO_METADATA_UPDATE_BATCH_SIZE: usize = 16;
const LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY: usize = 4;
const LOCAL_NFO_PATH_DISCOVERY_CONCURRENCY: usize = 4;
static LOCAL_IMAGE_READ_PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();

#[cfg(test)]
#[derive(Clone)]
struct ScanLocalMovieNfoConcurrencyProbe {
    active: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
    identity_conflict_gate: Option<Arc<ScanLocalMovieIdentityConflictGate>>,
}

#[cfg(test)]
struct ScanLocalMovieIdentityConflictGate {
    contenders: tokio::sync::Barrier,
    ready_contenders: tokio::sync::Semaphore,
    release_contenders: tokio::sync::Semaphore,
    conflict_checks_passed: tokio::sync::Semaphore,
    release_first_check: tokio::sync::Semaphore,
    hold_first_check: std::sync::atomic::AtomicBool,
    identity_guard_held_after_first_check: std::sync::atomic::AtomicBool,
    metadata_updates_pushed: tokio::sync::Semaphore,
}

#[cfg(test)]
impl ScanLocalMovieIdentityConflictGate {
    fn new(contenders: usize) -> Self {
        Self {
            contenders: tokio::sync::Barrier::new(contenders),
            ready_contenders: tokio::sync::Semaphore::new(0),
            release_contenders: tokio::sync::Semaphore::new(0),
            conflict_checks_passed: tokio::sync::Semaphore::new(0),
            release_first_check: tokio::sync::Semaphore::new(0),
            hold_first_check: std::sync::atomic::AtomicBool::new(true),
            identity_guard_held_after_first_check: std::sync::atomic::AtomicBool::new(false),
            metadata_updates_pushed: tokio::sync::Semaphore::new(0),
        }
    }

    async fn meet_contenders_before_guard(&self) {
        self.contenders.wait().await;
        self.ready_contenders.add_permits(1);
        if let Ok(release) = self.release_contenders.acquire().await {
            release.forget();
        }
    }

    async fn hold_first_successful_conflict_check(
        &self,
        identity_update_guard: Option<&Arc<Mutex<()>>>,
    ) {
        self.identity_guard_held_after_first_check.store(
            identity_update_guard.is_some_and(|guard| guard.try_lock().is_err()),
            std::sync::atomic::Ordering::SeqCst,
        );
        self.conflict_checks_passed.add_permits(1);
        if self
            .hold_first_check
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            if let Ok(release) = self.release_first_check.acquire().await {
                release.forget();
            }
        }
    }
}

#[cfg(test)]
struct ScanLocalMovieNfoConcurrencyGuard {
    active: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl ScanLocalMovieNfoConcurrencyProbe {
    fn new() -> Self {
        Self {
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            peak: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            identity_conflict_gate: None,
        }
    }

    fn with_identity_conflict_gate(mut self, contenders: usize) -> Self {
        self.identity_conflict_gate = Some(Arc::new(ScanLocalMovieIdentityConflictGate::new(
            contenders,
        )));
        self
    }

    async fn enter(&self) -> ScanLocalMovieNfoConcurrencyGuard {
        let active = self
            .active
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.peak
            .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
        let guard = ScanLocalMovieNfoConcurrencyGuard {
            active: Arc::clone(&self.active),
        };
        tokio::task::yield_now().await;
        guard
    }
}

#[cfg(test)]
impl Drop for ScanLocalMovieNfoConcurrencyGuard {
    fn drop(&mut self) {
        self.active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn spawn_bounded_task<I, F, Fut, T>(
    pending: &mut JoinSet<(usize, T)>,
    task_indices: &mut HashMap<tokio::task::Id, usize>,
    items: &mut impl Iterator<Item = (usize, I)>,
    operation: &F,
) -> bool
where
    I: Send + 'static,
    F: Fn(I) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let Some((index, item)) = items.next() else {
        return false;
    };
    let operation = operation.clone();
    let task = pending.spawn(async move { (index, operation(item).await) });
    task_indices.insert(task.id(), index);
    true
}

async fn run_bounded_tasks_in_order<I, F, Fut, T>(
    items: Vec<I>,
    concurrency_limit: usize,
    operation: F,
) -> Vec<Result<T, tokio::task::JoinError>>
where
    I: Send + 'static,
    F: Fn(I) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let concurrency_limit = concurrency_limit.max(1);
    let item_count = items.len();
    let mut pending = JoinSet::new();
    let mut task_indices = HashMap::with_capacity(items.len());
    let mut item_iter = items.into_iter().enumerate();
    let mut results = (0..item_count)
        .map(|_| None)
        .collect::<Vec<Option<Result<T, tokio::task::JoinError>>>>();

    for _ in 0..concurrency_limit {
        if !spawn_bounded_task(&mut pending, &mut task_indices, &mut item_iter, &operation) {
            break;
        }
    }
    while let Some(result) = pending.join_next_with_id().await {
        match result {
            Ok((task_id, (index, value))) => {
                task_indices.remove(&task_id);
                results[index] = Some(Ok(value));
            }
            Err(error) => {
                let task_id = error.id();
                if let Some(index) = task_indices.remove(&task_id) {
                    results[index] = Some(Err(error));
                }
            }
        }
        spawn_bounded_task(&mut pending, &mut task_indices, &mut item_iter, &operation);
    }
    results.into_iter().flatten().collect()
}

/// Normalizes `provider_ids` keys to trimmed lowercase while deduplicating case variants.
///
/// Exact-lowercase keys with non-empty values take precedence over mixed-case duplicates so
/// canonical lowercase entries win deterministically over legacy capitalized keys.
pub(crate) fn normalize_provider_ids(
    provider_ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut normalized = BTreeMap::new();
    for (provider, provider_id) in provider_ids {
        let trimmed_key = provider.trim();
        let trimmed_value = provider_id.trim();
        if trimmed_key.is_empty() || trimmed_value.is_empty() {
            continue;
        }
        let lower_key = trimmed_key.to_ascii_lowercase();
        if trimmed_key == lower_key {
            normalized.insert(lower_key, trimmed_value.to_owned());
        }
    }
    for (provider, provider_id) in provider_ids {
        let trimmed_key = provider.trim();
        let trimmed_value = provider_id.trim();
        if trimmed_key.is_empty() || trimmed_value.is_empty() {
            continue;
        }
        normalized
            .entry(trimmed_key.to_ascii_lowercase())
            .or_insert_with(|| trimmed_value.to_owned());
    }
    normalized
}

pub(crate) fn parse_normalized_provider_ids_json(raw: Option<&str>) -> BTreeMap<String, String> {
    let parsed = raw
        .and_then(|value| serde_json::from_str::<BTreeMap<String, String>>(value).ok())
        .unwrap_or_default();
    normalize_provider_ids(&parsed)
}

pub(crate) fn insert_normalized_provider_id_if_missing(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) -> bool {
    let provider = provider.trim();
    let provider_id = provider_id.trim();
    if provider.is_empty()
        || provider_id.is_empty()
        || provider_ids.iter().any(|(existing, value)| {
            existing.trim().eq_ignore_ascii_case(provider) && !value.trim().is_empty()
        })
    {
        return false;
    }
    provider_ids.retain(|existing, _| !existing.trim().eq_ignore_ascii_case(provider));
    provider_ids.insert(provider.to_ascii_lowercase(), provider_id.to_owned());
    true
}

/// Inserts `provider -> provider_id` under its trimmed lowercase key, removing any existing
/// case-insensitive entry so authoritative candidate IDs replace stale values cleanly.
pub(crate) fn replace_normalized_provider_id(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) {
    let provider = provider.trim().to_ascii_lowercase();
    let provider_id = provider_id.trim();
    if provider.is_empty() || provider_id.is_empty() {
        return;
    }
    provider_ids.retain(|existing, _| !existing.trim().eq_ignore_ascii_case(&provider));
    provider_ids.insert(provider, provider_id.to_owned());
}

pub(crate) fn merge_normalized_provider_ids_if_missing(
    target: &mut BTreeMap<String, String>,
    incoming: &BTreeMap<String, String>,
) -> bool {
    let mut changed = false;
    for (provider, provider_id) in normalize_provider_ids(incoming) {
        if insert_normalized_provider_id_if_missing(target, &provider, &provider_id) {
            changed = true;
        }
    }
    changed
}

pub(crate) fn merge_normalized_provider_ids_replacing(
    target: &mut BTreeMap<String, String>,
    incoming: &BTreeMap<String, String>,
) {
    for (provider, provider_id) in normalize_provider_ids(incoming) {
        replace_normalized_provider_id(target, &provider, &provider_id);
    }
}

fn merged_provider_ids_json(
    current_json: Option<&str>,
    incoming: &BTreeMap<String, String>,
) -> Option<String> {
    let raw_current = current_json
        .and_then(|value| serde_json::from_str::<BTreeMap<String, String>>(value).ok())
        .unwrap_or_default();
    let mut merged = normalize_provider_ids(&raw_current);
    // Only treat the existing JSON as needing self-healing when deduplication collapsed case
    // variants or dropped blank entries; a single clean capitalized key like `{"Tmdb":"603"}`
    // is normalized when new IDs are written without triggering spurious repairs on clean items.
    let mut changed = merged.len() != raw_current.len()
        || raw_current
            .iter()
            .any(|(key, value)| key.trim().is_empty() || value.trim().is_empty());
    if merge_normalized_provider_ids_if_missing(&mut merged, incoming) {
        changed = true;
    }
    changed
        .then(|| serde_json::to_string(&merged).ok())
        .flatten()
}

fn lookup_provider_id<'a>(
    provider_ids: &'a BTreeMap<String, String>,
    target: &str,
) -> Option<&'a str> {
    if let Some(exact) = provider_ids
        .get(target)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(exact);
    }
    provider_ids
        .iter()
        .find(|(key, value)| key.trim().eq_ignore_ascii_case(target) && !value.trim().is_empty())
        .map(|(_, value)| value.trim())
}

/// Conservatively determines whether two provider ID maps identify different works.
///
/// Compares `tmdb` when present on both sides; only when at least one side lacks `tmdb` does it
/// compare `imdb` (case-insensitively). Missing IDs on either side never trigger a conflict.
pub(crate) fn provider_ids_conflict(
    expected: &BTreeMap<String, String>,
    local_nfo: &BTreeMap<String, String>,
) -> bool {
    match (
        lookup_provider_id(expected, "tmdb"),
        lookup_provider_id(local_nfo, "tmdb"),
    ) {
        (Some(expected_tmdb), Some(local_tmdb)) => expected_tmdb != local_tmdb,
        _ => match (
            lookup_provider_id(expected, "imdb"),
            lookup_provider_id(local_nfo, "imdb"),
        ) {
            (Some(expected_imdb), Some(local_imdb)) => {
                !expected_imdb.eq_ignore_ascii_case(local_imdb)
            }
            _ => false,
        },
    }
}

fn path_authoritative_provider_ids(
    item_type: &str,
    nfo_path: &Path,
    media_path: Option<&Path>,
) -> BTreeMap<String, String> {
    let mut ids = BTreeMap::new();
    let mut collect_from_name =
        |name: &str, kind: crate::application::media_matching::MediaKind| {
            if let Some(parsed) = crate::application::media_matching::parse_media_name(name, kind) {
                merge_normalized_provider_ids_if_missing(&mut ids, &parsed.provider_ids);
            }
        };
    match item_type {
        "SERIES" => {
            if let Some(folder_name) = nfo_path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
            {
                collect_from_name(
                    folder_name,
                    crate::application::media_matching::MediaKind::Series,
                );
            }
        }
        "MOVIE" => {
            let nfo_file_name = nfo_path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.eq_ignore_ascii_case("movie.nfo"));
            if let Some(file_name) = nfo_file_name {
                collect_from_name(
                    file_name,
                    crate::application::media_matching::MediaKind::Movie,
                );
            }
            if let Some(file_name) = media_path
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
            {
                collect_from_name(
                    file_name,
                    crate::application::media_matching::MediaKind::Movie,
                );
            }
            if let Some(folder_name) = nfo_path
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
            {
                collect_from_name(
                    folder_name,
                    crate::application::media_matching::MediaKind::Movie,
                );
            }
        }
        _ => {}
    }
    ids
}

fn authoritative_provider_ids_for_nfo(
    current: &StoredMediaMetadata,
    nfo_path: &Path,
    media_path: Option<&Path>,
) -> Option<BTreeMap<String, String>> {
    let mut authoritative = if current.identification_status == "ONLINE_CONFIRMED" {
        parse_normalized_provider_ids_json(current.provider_ids_json.as_deref())
    } else {
        BTreeMap::new()
    };
    merge_normalized_provider_ids_if_missing(
        &mut authoritative,
        &path_authoritative_provider_ids(&current.item_type, nfo_path, media_path),
    );
    (!authoritative.is_empty()).then_some(authoritative)
}

fn provider_ids_for_nfo_collection_reference(
    current_json: Option<&str>,
    incoming: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut provider_ids = parse_normalized_provider_ids_json(current_json);
    merge_normalized_provider_ids_if_missing(&mut provider_ids, incoming);
    provider_ids
}

fn nfo_movie_collection_reference(
    metadata: &StoredMediaMetadata,
    details: &crate::application::nfo::LocalNfoDetails,
    production_year: Option<i64>,
) -> Option<GlobalMovieCollectionReference> {
    if metadata.item_type != "MOVIE" {
        return None;
    }
    let provider_ids = provider_ids_for_nfo_collection_reference(
        metadata.provider_ids_json.as_deref(),
        &details.provider_ids,
    );
    GlobalMovieCollectionReference::from_nfo(
        &provider_ids,
        metadata
            .metadata_scraper_id
            .as_deref()
            .or(metadata.scraper_id.as_deref()),
        details.set_id.as_deref(),
        details.set_name.as_deref(),
        production_year.or(metadata.production_year),
    )
}

fn nfo_collection_reference_key(reference: Option<&GlobalMovieCollectionReference>) -> String {
    reference
        .map(GlobalMovieCollectionReference::identity_key)
        .unwrap_or_default()
}

fn unqualified_nfo_set_id_from_details(
    details: &crate::application::nfo::LocalNfoDetails,
) -> Option<String> {
    details
        .set_id
        .as_deref()
        .map(str::trim)
        .filter(|set_id| !set_id.is_empty() && !set_id.contains(':'))
        .map(str::to_owned)
}

fn local_image_read_permits() -> Arc<Semaphore> {
    LOCAL_IMAGE_READ_PERMITS
        .get_or_init(|| Arc::new(Semaphore::new(LOCAL_IMAGE_READ_CONCURRENCY)))
        .clone()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NfoMetadata {
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub production_year: Option<i32>,
    pub overview: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub enum MetadataField {
    Title,
    OriginalTitle,
    Overview,
    ProductionYear,
}

impl MetadataField {
    pub(crate) const ALL: [Self; 4] = [
        Self::Title,
        Self::OriginalTitle,
        Self::Overview,
        Self::ProductionYear,
    ];
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MetadataSource {
    LocalNfo,
    #[serde(alias = "TMDB_LOCALIZED")]
    ScraperLocalized,
    Fallback,
    LockedLocal,
}

impl MetadataSource {
    const fn priority(self) -> u8 {
        match self {
            Self::Fallback => 1,
            Self::ScraperLocalized => 2,
            Self::LocalNfo => 3,
            Self::LockedLocal => 4,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataCandidate {
    pub source: MetadataSource,
    pub metadata: NfoMetadata,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MetadataState {
    pub metadata: NfoMetadata,
    pub provenance: BTreeMap<MetadataField, MetadataSource>,
    pub locked_fields: BTreeSet<MetadataField>,
}

impl MetadataState {
    pub(crate) fn from_stored(current: &StoredMediaMetadata) -> Self {
        Self::from_persisted(
            NfoMetadata {
                title: Some(current.title.clone()),
                original_title: current.original_title.clone(),
                overview: current.overview.clone(),
                production_year: current
                    .production_year
                    .and_then(|year| i32::try_from(year).ok()),
            },
            current.provenance_json.as_deref(),
            current.locked_fields_json.as_deref(),
        )
    }

    pub fn from_metadata(metadata: NfoMetadata) -> Self {
        let mut state = Self {
            metadata,
            ..Self::default()
        };
        for field in MetadataField::ALL {
            if state.has_value(field) {
                state.provenance.insert(field, MetadataSource::Fallback);
            }
        }
        state
    }

    pub fn from_persisted(
        metadata: NfoMetadata,
        provenance_json: Option<&str>,
        locked_fields_json: Option<&str>,
    ) -> Self {
        let mut state = Self::from_metadata(metadata);
        if let Some(raw) = provenance_json {
            if let Ok(provenance) =
                serde_json::from_str::<BTreeMap<MetadataField, MetadataSource>>(raw)
            {
                state.provenance.extend(provenance);
            } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                let legacy_source = value
                    .get("source")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<MetadataSource>(value).ok());
                if let Some(source) = legacy_source {
                    for field in MetadataField::ALL {
                        if state.has_value(field) {
                            state.provenance.insert(field, source);
                        }
                    }
                }
            }
        }
        if let Some(raw) = locked_fields_json {
            if let Ok(locked_fields) = serde_json::from_str::<BTreeSet<MetadataField>>(raw) {
                for field in locked_fields {
                    state.lock(field);
                }
            }
        }
        state
    }

    pub fn lock(&mut self, field: MetadataField) {
        self.locked_fields.insert(field);
        self.provenance.insert(field, MetadataSource::LockedLocal);
    }

    pub fn apply_automatic(&mut self, candidate: &MetadataCandidate) {
        for field in MetadataField::ALL {
            if self.locked_fields.contains(&field) {
                continue;
            }
            match field {
                MetadataField::Title => {
                    if let Some(value) = non_empty(candidate.metadata.title.as_deref()) {
                        self.apply_text(field, value, candidate.source);
                    }
                }
                MetadataField::OriginalTitle => {
                    if let Some(value) = non_empty(candidate.metadata.original_title.as_deref()) {
                        self.apply_text(field, value, candidate.source);
                    }
                }
                MetadataField::Overview => {
                    if let Some(value) = non_empty(candidate.metadata.overview.as_deref()) {
                        self.apply_text(field, value, candidate.source);
                    }
                }
                MetadataField::ProductionYear => {
                    if let Some(value) = candidate.metadata.production_year
                        && self.can_apply(field, candidate.source)
                    {
                        self.metadata.production_year = Some(value);
                        self.provenance.insert(field, candidate.source);
                    }
                }
            }
        }
    }

    pub fn apply_fill_missing(&mut self, candidate: &MetadataCandidate) {
        for field in MetadataField::ALL {
            if self.locked_fields.contains(&field) {
                continue;
            }
            self.apply_value(field, candidate, false);
        }
    }

    pub fn apply_refresh_unlocked(&mut self, candidate: &MetadataCandidate) {
        for field in MetadataField::ALL {
            if self.locked_fields.contains(&field) {
                continue;
            }
            self.apply_value(field, candidate, true);
        }
    }

    fn apply_value(&mut self, field: MetadataField, candidate: &MetadataCandidate, force: bool) {
        let source = candidate.source;
        match field {
            MetadataField::Title => {
                if let Some(value) = non_empty(candidate.metadata.title.as_deref())
                    && (force || self.can_fill(field, source))
                {
                    self.metadata.title = Some(value.to_owned());
                    self.provenance.insert(field, source);
                }
            }
            MetadataField::OriginalTitle => {
                if let Some(value) = non_empty(candidate.metadata.original_title.as_deref())
                    && (force || self.can_fill(field, source))
                {
                    self.metadata.original_title = Some(value.to_owned());
                    self.provenance.insert(field, source);
                }
            }
            MetadataField::Overview => {
                if let Some(value) = non_empty(candidate.metadata.overview.as_deref())
                    && (force || self.can_fill(field, source))
                {
                    self.metadata.overview = Some(value.to_owned());
                    self.provenance.insert(field, source);
                }
            }
            MetadataField::ProductionYear => {
                if let Some(value) = candidate.metadata.production_year
                    && (force || self.can_fill(field, source))
                {
                    self.metadata.production_year = Some(value);
                    self.provenance.insert(field, source);
                }
            }
        }
    }

    pub fn provenance_json(&self) -> String {
        serde_json::to_string(&self.provenance).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn locked_fields_json(&self) -> String {
        serde_json::to_string(&self.locked_fields).unwrap_or_else(|_| "[]".to_owned())
    }

    pub fn has_complete_fill_values(&self, fields: &[MetadataField]) -> bool {
        fields.iter().all(|field| {
            self.locked_fields.contains(field)
                || (self.has_value(*field)
                    && self
                        .provenance
                        .get(field)
                        .is_some_and(|source| *source != MetadataSource::Fallback))
        })
    }

    fn has_value(&self, field: MetadataField) -> bool {
        match field {
            MetadataField::Title => self
                .metadata
                .title
                .as_deref()
                .is_some_and(|v| !v.is_empty()),
            MetadataField::OriginalTitle => self
                .metadata
                .original_title
                .as_deref()
                .is_some_and(|v| !v.is_empty()),
            MetadataField::Overview => self
                .metadata
                .overview
                .as_deref()
                .is_some_and(|v| !v.is_empty()),
            MetadataField::ProductionYear => self.metadata.production_year.is_some(),
        }
    }

    fn can_apply(&self, field: MetadataField, source: MetadataSource) -> bool {
        let current = self
            .provenance
            .get(&field)
            .copied()
            .unwrap_or(MetadataSource::Fallback);
        !self.has_value(field) || source.priority() >= current.priority()
    }

    fn can_fill(&self, field: MetadataField, source: MetadataSource) -> bool {
        if !self.has_value(field) {
            return true;
        }
        let current = self
            .provenance
            .get(&field)
            .copied()
            .unwrap_or(MetadataSource::Fallback);
        source.priority() > current.priority()
    }

    fn apply_text(&mut self, field: MetadataField, value: &str, source: MetadataSource) {
        if !self.can_apply(field, source) {
            return;
        }
        match field {
            MetadataField::Title => self.metadata.title = Some(value.to_owned()),
            MetadataField::OriginalTitle => self.metadata.original_title = Some(value.to_owned()),
            MetadataField::Overview => self.metadata.overview = Some(value.to_owned()),
            MetadataField::ProductionYear => return,
        }
        self.provenance.insert(field, source);
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub fn parse_nfo(bytes: &[u8]) -> Result<NfoMetadata, NfoError> {
    parse_local_nfo_projection(bytes).map(|projection| projection.metadata)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageType {
    Poster,
    Fanart,
    Logo,
    Thumb,
    Banner,
    Disc,
    Art,
    Wallpaper,
}

impl ImageType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poster => "POSTER",
            Self::Fanart => "FANART",
            Self::Logo => "LOGO",
            Self::Thumb => "THUMB",
            Self::Banner => "BANNER",
            Self::Disc => "DISC",
            Self::Art => "ART",
            Self::Wallpaper => "WALLPAPER",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalImage {
    pub image_type: ImageType,
    pub path: PathBuf,
}

pub fn find_local_images<I, P>(paths: I) -> Vec<LocalImage>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    collect_local_images(paths, None)
}

pub(crate) fn find_local_images_for_media<I, P>(paths: I, media_stem: &str) -> Vec<LocalImage>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    collect_local_images(paths, Some(media_stem))
}

fn push_changed_local_image_candidate(
    candidates: &mut Vec<(String, LocalImage)>,
    item_id: &str,
    image_type: ImageType,
    path: &Path,
) {
    if item_id.is_empty()
        || candidates.iter().any(|(existing_item_id, existing)| {
            existing_item_id == item_id
                && existing.image_type == image_type
                && existing.path == path
        })
    {
        return;
    }
    candidates.push((
        item_id.to_owned(),
        LocalImage {
            image_type,
            path: path.to_owned(),
        },
    ));
}

fn collect_local_images<I, P>(paths: I, media_stem: Option<&str>) -> Vec<LocalImage>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let paths = paths
        .into_iter()
        .map(|path| path.as_ref().to_owned())
        .collect::<Vec<_>>();
    let mut images = Vec::new();
    if let Some(media_stem) = media_stem {
        for path in &paths {
            let Some(image_type) = image_type_for_media(path, media_stem) else {
                continue;
            };
            if image_type != ImageType::Fanart
                && images
                    .iter()
                    .any(|image: &LocalImage| image.image_type == image_type)
            {
                continue;
            }
            images.push(LocalImage {
                image_type,
                path: path.to_owned(),
            });
        }
    }
    for path in paths {
        let Some(image_type) = image_type_for(&path) else {
            continue;
        };
        if image_type != ImageType::Fanart
            && images
                .iter()
                .any(|image: &LocalImage| image.image_type == image_type)
        {
            continue;
        }
        images.push(LocalImage { image_type, path });
    }
    images
}

fn image_type_for(path: &Path) -> Option<ImageType> {
    if !is_supported_local_image_path(path) {
        return None;
    }
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    image_type_for_stem(&stem)
}

fn is_supported_local_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        })
}

fn is_resource_extrafanart_image(path: &Path, resource_directory: &Path) -> bool {
    if !is_supported_local_image_path(path) {
        return false;
    }
    let Some(extrafanart_directory) = path.parent() else {
        return false;
    };
    extrafanart_directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"))
        && extrafanart_directory.parent() == Some(resource_directory)
}

fn is_extrafanart_image_path(path: &Path) -> bool {
    is_supported_local_image_path(path)
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"))
}

async fn is_regular_extrafanart_image_path(path: &Path) -> Result<bool, MetadataError> {
    if !is_extrafanart_image_path(path) {
        return Ok(false);
    }
    let Some(directory) = path.parent() else {
        return Ok(false);
    };
    let directory_metadata =
        fs::symlink_metadata(directory)
            .await
            .map_err(|source| MetadataError::Io {
                path: directory.to_owned(),
                source,
            })?;
    if !directory_metadata.file_type().is_dir() {
        return Ok(false);
    }
    let image_metadata = fs::symlink_metadata(path)
        .await
        .map_err(|source| MetadataError::Io {
            path: path.to_owned(),
            source,
        })?;
    Ok(image_metadata.file_type().is_file())
}

fn extrafanart_local_images(paths: &[PathBuf], resource_directory: &Path) -> Vec<LocalImage> {
    paths
        .iter()
        .filter(|path| is_resource_extrafanart_image(path, resource_directory))
        .map(|path| LocalImage {
            image_type: ImageType::Fanart,
            path: path.clone(),
        })
        .collect()
}

fn image_type_for_media(path: &Path, media_stem: &str) -> Option<ImageType> {
    if !is_supported_local_image_path(path) {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    [
        ("poster", ImageType::Poster),
        ("fanart", ImageType::Fanart),
        ("backdrop", ImageType::Fanart),
        ("logo", ImageType::Logo),
        ("clearlogo", ImageType::Logo),
        ("thumb", ImageType::Thumb),
        ("thumbnail", ImageType::Thumb),
        ("banner", ImageType::Banner),
        ("disc", ImageType::Disc),
        ("discart", ImageType::Disc),
        ("art", ImageType::Art),
        ("artwork", ImageType::Art),
        ("wallpaper", ImageType::Wallpaper),
    ]
    .into_iter()
    .find_map(|(suffix, image_type)| {
        let expected = format!("{media_stem}-{suffix}");
        matches_indexed_stem(stem, &expected).then_some(image_type)
    })
}

fn image_type_for_stem(stem: &str) -> Option<ImageType> {
    let stem = indexed_stem_base(stem);
    match stem {
        "poster" => Some(ImageType::Poster),
        "fanart" | "backdrop" => Some(ImageType::Fanart),
        "logo" | "clearlogo" => Some(ImageType::Logo),
        "thumb" | "thumbnail" => Some(ImageType::Thumb),
        "banner" => Some(ImageType::Banner),
        "disc" | "discart" => Some(ImageType::Disc),
        "art" | "artwork" => Some(ImageType::Art),
        "wallpaper" => Some(ImageType::Wallpaper),
        _ => None,
    }
}

fn indexed_stem_base(stem: &str) -> &str {
    if let Some((base, suffix)) = stem.rsplit_once('-')
        && !suffix.is_empty()
        && suffix.chars().all(|character| character.is_ascii_digit())
    {
        return base;
    }
    let digit_start = stem
        .char_indices()
        .find(|(_, character)| character.is_ascii_digit())
        .map(|(index, _)| index);
    if let Some(index) = digit_start
        && index > 0
        && stem[index..]
            .chars()
            .all(|character| character.is_ascii_digit())
    {
        return &stem[..index];
    }
    stem
}

fn matches_indexed_stem(stem: &str, base: &str) -> bool {
    if stem.eq_ignore_ascii_case(base) {
        return true;
    }
    let Some(suffix) = stem.get(base.len()..) else {
        return false;
    };
    if !stem[..base.len()].eq_ignore_ascii_case(base) {
        return false;
    }
    let suffix = suffix.strip_prefix('-').unwrap_or(suffix);
    !suffix.is_empty() && suffix.chars().all(|character| character.is_ascii_digit())
}

#[derive(Debug)]
pub enum NfoError {
    TooLarge,
    TooManyEvents,
    FieldTooLarge,
    DocTypeNotAllowed,
    Unbalanced,
    Xml(String),
    Io(std::io::Error),
}

impl fmt::Display for NfoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("NFO exceeds size limit"),
            Self::TooManyEvents => formatter.write_str("NFO exceeds XML event limit"),
            Self::FieldTooLarge => formatter.write_str("NFO field exceeds size limit"),
            Self::DocTypeNotAllowed => formatter.write_str("NFO doctype is not allowed"),
            Self::Unbalanced => formatter.write_str("NFO XML tags are unbalanced"),
            Self::Xml(error) => write!(formatter, "invalid NFO XML: {error}"),
            Self::Io(error) => write!(formatter, "NFO read failed: {error}"),
        }
    }
}

impl std::error::Error for NfoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::TooLarge
            | Self::TooManyEvents
            | Self::FieldTooLarge
            | Self::DocTypeNotAllowed
            | Self::Unbalanced
            | Self::Xml(_) => None,
        }
    }
}

impl From<std::io::Error> for NfoError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone)]
pub struct MetadataEnricher {
    database: Database,
    people: Option<PeopleService>,
    local_nfo: Option<LocalNfoMetadataStore>,
    metadata_dir: Option<PathBuf>,
    resources: ResourceMetrics,
    #[cfg(test)]
    scan_local_movie_nfo_concurrency_probe: Option<ScanLocalMovieNfoConcurrencyProbe>,
}

#[derive(Default)]
struct SeriesEnrichmentContext {
    last_series_id: Option<String>,
    last_season_id: Option<String>,
    last_episode_id: Option<String>,
    directory_cache: DirectoryPathCache,
    series_paths_cache: HashMap<PathBuf, Arc<Vec<PathBuf>>>,
}

impl SeriesEnrichmentContext {
    fn tracking_hierarchy() -> Self {
        Self {
            last_series_id: Some(String::new()),
            last_season_id: Some(String::new()),
            last_episode_id: Some(String::new()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
enum SeriesEnrichmentMode {
    ImagesAndNfo,
    ImagesOnly,
    NfoOnly,
}

impl SeriesEnrichmentMode {
    const fn process_images(self) -> bool {
        matches!(self, Self::ImagesAndNfo | Self::ImagesOnly)
    }

    const fn process_nfo(self) -> bool {
        matches!(self, Self::ImagesAndNfo | Self::NfoOnly)
    }
}

struct SeriesEnrichmentOptions<'a> {
    mode: SeriesEnrichmentMode,
    nfo_snapshot: Option<&'a mut ScanLocalMetadataNfoSnapshot>,
    deferred_actor_credits: Option<DeferredNfoActorCredits>,
    background_cpu_budgeted: bool,
}

impl<'a> SeriesEnrichmentOptions<'a> {
    fn new(mode: SeriesEnrichmentMode, background_cpu_budgeted: bool) -> Self {
        Self {
            mode,
            nfo_snapshot: None,
            deferred_actor_credits: None,
            background_cpu_budgeted,
        }
    }

    fn with_nfo_snapshot(mut self, snapshot: &'a mut ScanLocalMetadataNfoSnapshot) -> Self {
        self.nfo_snapshot = Some(snapshot);
        self
    }

    fn with_deferred_actor_credits(
        mut self,
        deferred_actor_credits: Option<DeferredNfoActorCredits>,
    ) -> Self {
        self.deferred_actor_credits = deferred_actor_credits;
        self
    }
}

fn local_metadata_source_path(source: &StoredScanLocalMetadataSource) -> StoredMediaSourcePath {
    StoredMediaSourcePath {
        source_id: source.source_id.clone(),
        item_id: source.item_id.clone(),
        probe_status: source.probe_status.clone(),
        root_path: source.root_path.clone(),
        relative_path: source.relative_path.clone(),
    }
}

fn split_scan_local_metadata_sources(
    sources: &[StoredScanLocalMetadataSource],
) -> (
    Vec<StoredMediaSourcePath>,
    Vec<StoredMediaSourcePath>,
    Vec<StoredSeriesMetadataSource>,
) {
    let mut movies = Vec::new();
    let mut home_videos = Vec::new();
    let mut episodes = Vec::new();
    for source in sources {
        match source.item_type.as_str() {
            "MOVIE" => movies.push(local_metadata_source_path(source)),
            "VIDEO" => home_videos.push(local_metadata_source_path(source)),
            "EPISODE" => {
                if let (Some(series_id), Some(season_id)) =
                    (source.series_id.as_ref(), source.season_id.as_ref())
                {
                    episodes.push(StoredSeriesMetadataSource {
                        series_id: series_id.clone(),
                        season_id: season_id.clone(),
                        episode_id: source.item_id.clone(),
                        season_number: source.season_number,
                        root_path: source.root_path.clone(),
                        relative_path: source.relative_path.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    episodes.sort_by(|left, right| {
        (&left.series_id, &left.season_id, &left.episode_id).cmp(&(
            &right.series_id,
            &right.season_id,
            &right.episode_id,
        ))
    });
    (movies, home_videos, episodes)
}

#[derive(Default)]
struct ScanLocalMetadataNfoSnapshot {
    nfo_paths_by_item: HashMap<String, PathBuf>,
    complementary_nfo_paths_by_item: HashMap<String, Option<PathBuf>>,
    nfo_errors_by_item: HashMap<String, MetadataError>,
    metadata_by_item: HashMap<String, StoredMediaMetadata>,
    deferred_metadata_updates: DeferredLocalNfoMetadataUpdates,
    #[cfg(test)]
    nfo_candidate_probe_count: usize,
    #[cfg(test)]
    nfo_candidate_max_concurrency: usize,
}

#[derive(Clone, Default)]
struct DeferredLocalNfoMetadataUpdates {
    state: Arc<Mutex<DeferredLocalNfoMetadataState>>,
    identity_update_guard: Arc<Mutex<()>>,
    #[cfg(test)]
    identity_conflict_gate: Option<Arc<ScanLocalMovieIdentityConflictGate>>,
}

#[derive(Default)]
struct DeferredLocalNfoMetadataState {
    pending: Vec<DeferredLocalNfoMetadataUpdate>,
    pending_nfo_writes: Vec<DeferredLocalNfoWrite>,
    pending_default_repairs: Vec<DeferredLocalNfoDefaultsRepair>,
    failed_updates: Vec<DeferredLocalNfoMetadataFailure>,
}

#[derive(Clone)]
struct DeferredLocalNfoWrite {
    item_id: String,
    json: String,
    source_fingerprint: Vec<u8>,
}

#[derive(Clone)]
struct DeferredLocalNfoMetadataUpdate {
    item_id: String,
    title: String,
    original_title: Option<String>,
    overview: Option<String>,
    production_year: Option<i64>,
    premiere_date: Option<String>,
    rating: Option<f64>,
    rating_source: Option<String>,
    provider_ids_json: Option<String>,
    metadata_fingerprint: Vec<u8>,
    provenance_json: String,
    locked_fields_json: String,
    collection_reference: Option<Option<GlobalMovieCollectionReference>>,
    unqualified_nfo_set_id: Option<String>,
    nfo_collection_reference_key: Option<String>,
}

#[derive(Clone)]
struct DeferredLocalNfoDefaultsRepair {
    item_id: String,
    provider_ids: BTreeMap<String, String>,
    premiere_date: Option<String>,
}

impl DeferredLocalNfoDefaultsRepair {
    fn new(
        item_id: &str,
        provider_ids: &BTreeMap<String, String>,
        premiere_date: Option<&str>,
    ) -> Self {
        Self {
            item_id: item_id.to_owned(),
            provider_ids: provider_ids.clone(),
            premiere_date: premiere_date.map(str::to_owned),
        }
    }

    fn as_repair(&self) -> LocalNfoDefaultsRepair<'_> {
        LocalNfoDefaultsRepair {
            item_id: &self.item_id,
            provider_ids: &self.provider_ids,
            premiere_date: self.premiere_date.as_deref(),
        }
    }
}

#[derive(Clone, Copy)]
enum DeferredLocalNfoFailureStage {
    Loaded,
    Skipped,
}

struct DeferredLocalNfoMetadataFailure {
    item_id: String,
    error: String,
    stage: DeferredLocalNfoFailureStage,
}

impl DeferredLocalNfoMetadataUpdate {
    fn from_update(
        update: MediaMetadataUpdate<'_>,
        collection_reference: Option<Option<GlobalMovieCollectionReference>>,
        unqualified_nfo_set_id: Option<String>,
        nfo_collection_reference_key: Option<String>,
    ) -> Self {
        Self {
            item_id: update.item_id.to_owned(),
            title: update.title.to_owned(),
            original_title: update.original_title.map(str::to_owned),
            overview: update.overview.map(str::to_owned),
            production_year: update.production_year,
            premiere_date: update.premiere_date.map(str::to_owned),
            rating: update.rating,
            rating_source: update.rating_source.map(str::to_owned),
            provider_ids_json: update.provider_ids_json.map(str::to_owned),
            metadata_fingerprint: update.metadata_fingerprint.to_vec(),
            provenance_json: update.provenance_json.to_owned(),
            locked_fields_json: update.locked_fields_json.to_owned(),
            collection_reference,
            unqualified_nfo_set_id,
            nfo_collection_reference_key,
        }
    }

    fn as_update(&self) -> MediaMetadataUpdate<'_> {
        MediaMetadataUpdate {
            item_id: &self.item_id,
            title: &self.title,
            original_title: self.original_title.as_deref(),
            overview: self.overview.as_deref(),
            production_year: self.production_year,
            premiere_date: self.premiere_date.as_deref(),
            rating: self.rating,
            rating_source: self.rating_source.as_deref(),
            provider_ids_json: self.provider_ids_json.as_deref(),
            metadata_fingerprint: &self.metadata_fingerprint,
            provenance_json: &self.provenance_json,
            locked_fields_json: &self.locked_fields_json,
        }
    }
}

impl DeferredLocalNfoMetadataUpdates {
    async fn defer_nfo_write(&self, item_id: &str, json: String, source_fingerprint: &[u8]) {
        self.state
            .lock()
            .await
            .pending_nfo_writes
            .push(DeferredLocalNfoWrite {
                item_id: item_id.to_owned(),
                json,
                source_fingerprint: source_fingerprint.to_vec(),
            });
    }

    async fn take_nfo_writes(&self) -> Vec<DeferredLocalNfoWrite> {
        std::mem::take(&mut self.state.lock().await.pending_nfo_writes)
    }

    async fn push(
        &self,
        update: MediaMetadataUpdate<'_>,
        collection_reference: Option<Option<GlobalMovieCollectionReference>>,
        unqualified_nfo_set_id: Option<String>,
        nfo_collection_reference_key: Option<String>,
    ) {
        self.state
            .lock()
            .await
            .pending
            .push(DeferredLocalNfoMetadataUpdate::from_update(
                update,
                collection_reference,
                unqualified_nfo_set_id,
                nfo_collection_reference_key,
            ));
        #[cfg(test)]
        if let Some(gate) = self.identity_conflict_gate.as_ref() {
            gate.metadata_updates_pushed.add_permits(1);
        }
    }

    async fn pending_identity_item_ids(
        &self,
        item_id: &str,
        sort_title: &str,
        production_year: i64,
    ) -> Vec<String> {
        self.state
            .lock()
            .await
            .pending
            .iter()
            .filter(|update| {
                update.item_id != item_id
                    && update.title.to_lowercase() == sort_title
                    && update.production_year == Some(production_year)
            })
            .map(|update| update.item_id.clone())
            .collect()
    }

    async fn take_pending(&self) -> Vec<DeferredLocalNfoMetadataUpdate> {
        std::mem::take(&mut self.state.lock().await.pending)
    }

    async fn push_default_repair(
        &self,
        item_id: &str,
        provider_ids: &BTreeMap<String, String>,
        premiere_date: Option<&str>,
    ) {
        self.state
            .lock()
            .await
            .pending_default_repairs
            .push(DeferredLocalNfoDefaultsRepair::new(
                item_id,
                provider_ids,
                premiere_date,
            ));
    }

    async fn take_default_repairs(&self) -> Vec<DeferredLocalNfoDefaultsRepair> {
        std::mem::take(&mut self.state.lock().await.pending_default_repairs)
    }

    async fn record_failure(
        &self,
        item_id: String,
        error: String,
        stage: DeferredLocalNfoFailureStage,
    ) {
        self.state
            .lock()
            .await
            .failed_updates
            .push(DeferredLocalNfoMetadataFailure {
                item_id,
                error,
                stage,
            });
    }

    async fn take_failures(&self) -> Vec<DeferredLocalNfoMetadataFailure> {
        std::mem::take(&mut self.state.lock().await.failed_updates)
    }
}

struct SeriesNfoRequest {
    item_id: String,
    nfo_path: PathBuf,
    metadata: Option<StoredMediaMetadata>,
    is_episode: bool,
    background_cpu_budgeted: bool,
    deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
}

struct ScanLocalMovieNfoRequest {
    item_id: String,
    nfo_path: PathBuf,
    media_path: PathBuf,
    metadata: Option<StoredMediaMetadata>,
    deferred_metadata_updates: DeferredLocalNfoMetadataUpdates,
}

#[derive(Clone, Copy)]
enum ScanNfoPathSourceKind {
    Movie,
    Video,
    Episode,
}

struct ScanNfoPathDiscoveryRequest {
    item_id: String,
    media_path: PathBuf,
    kind: ScanNfoPathSourceKind,
    series_lookup: Option<(String, PathBuf)>,
    season_lookup: Option<(String, PathBuf, PathBuf, i64)>,
}

struct ScanNfoPathDiscoveryResult {
    item_id: String,
    item_nfo_path: Option<PathBuf>,
    complementary_nfo_path: Option<Option<PathBuf>>,
    item_error: Option<MetadataError>,
    series_lookup: Option<(String, Option<PathBuf>)>,
    season_lookup: Option<(String, Option<PathBuf>)>,
}

enum NfoMetadataLookup<'a> {
    Snapshot {
        metadata_by_item: &'a mut HashMap<String, StoredMediaMetadata>,
        deferred_metadata_updates: Option<DeferredLocalNfoMetadataUpdates>,
    },
    OwnedSnapshot {
        metadata: Option<Box<StoredMediaMetadata>>,
        deferred_metadata_updates: DeferredLocalNfoMetadataUpdates,
    },
}

#[cfg(test)]
async fn scan_local_metadata_nfo_paths(
    sources: &[StoredScanLocalMetadataSource],
) -> ScanLocalMetadataNfoSnapshot {
    scan_local_metadata_nfo_paths_with_directory_cache(sources, None).await
}

async fn scan_local_metadata_nfo_paths_with_directory_cache(
    sources: &[StoredScanLocalMetadataSource],
    directory_cache: Option<&DirectoryPathCache>,
) -> ScanLocalMetadataNfoSnapshot {
    let mut snapshot = ScanLocalMetadataNfoSnapshot::default();
    let mut seen_series = HashSet::<&str>::new();
    let mut seen_seasons = HashSet::<&str>::new();
    let mut requests = Vec::with_capacity(sources.len());
    for source in sources {
        let root = Path::new(&source.root_path);
        let media_path = root.join(&source.relative_path);
        let kind = match source.item_type.as_str() {
            "MOVIE" => ScanNfoPathSourceKind::Movie,
            "VIDEO" => ScanNfoPathSourceKind::Video,
            "EPISODE" => ScanNfoPathSourceKind::Episode,
            _ => continue,
        };
        let mut series_lookup = None;
        let mut season_lookup = None;
        if matches!(kind, ScanNfoPathSourceKind::Episode)
            && let Some(series_dir) = series_directory(root, &source.relative_path)
        {
            if let Some(series_id) = source.series_id.as_deref()
                && seen_series.insert(series_id)
            {
                series_lookup = Some((series_id.to_owned(), series_dir.clone()));
            }
            if let (Some(season_id), Some(season_number)) =
                (source.season_id.as_deref(), source.season_number)
                && seen_seasons.insert(season_id)
            {
                let season_dir = media_path.parent().unwrap_or(&series_dir).to_owned();
                season_lookup = Some((season_id.to_owned(), series_dir, season_dir, season_number));
            }
        }
        requests.push(ScanNfoPathDiscoveryRequest {
            item_id: source.item_id.clone(),
            media_path,
            kind,
            series_lookup,
            season_lookup,
        });
    }

    // Even without an incoming image-stage cache, pre-warm unique movie directories once so
    // flat movie directories resolve NFOs in O(N) instead of O(N^2) `read_dir` storms.
    let shared_cache = match directory_cache {
        Some(cache) => Arc::new(cache.clone()),
        None => {
            let mut movie_cache = DirectoryPathCache::default();
            let mut movie_dirs = Vec::new();
            let mut seen_movie_dirs = HashSet::new();
            for request in &requests {
                if matches!(request.kind, ScanNfoPathSourceKind::Movie)
                    && let Some(parent) = request.media_path.parent()
                    && seen_movie_dirs.insert(parent.to_owned())
                {
                    movie_dirs.push(parent.to_owned());
                }
            }
            if !movie_dirs.is_empty() {
                let _ = movie_cache
                    .prewarm(movie_dirs, LOCAL_NFO_PATH_DISCOVERY_CONCURRENCY)
                    .await;
            }
            Arc::new(movie_cache)
        }
    };

    let sidecar_existence = Arc::new(NfoSidecarExistenceCache::default());
    let item_ids = requests
        .iter()
        .map(|request| request.item_id.clone())
        .collect::<Vec<_>>();
    let media_paths = requests
        .iter()
        .map(|request| request.media_path.clone())
        .collect::<Vec<_>>();
    let results = run_bounded_tasks_in_order(requests, LOCAL_NFO_PATH_DISCOVERY_CONCURRENCY, {
        let sidecar_existence = Arc::clone(&sidecar_existence);
        let shared_cache = Arc::clone(&shared_cache);
        move |request| {
            let sidecar_existence = Arc::clone(&sidecar_existence);
            let shared_cache = Arc::clone(&shared_cache);
            async move {
                discover_scan_nfo_paths(request, sidecar_existence.as_ref(), shared_cache.as_ref())
                    .await
            }
        }
    })
    .await;
    for ((item_id, media_path), result) in item_ids.into_iter().zip(media_paths).zip(results) {
        let discovery = match result {
            Ok(discovery) => discovery,
            Err(error) => {
                snapshot.nfo_errors_by_item.insert(
                    item_id,
                    MetadataError::Io {
                        path: media_path,
                        source: std::io::Error::other(format!(
                            "local metadata NFO path discovery task failed: {error}"
                        )),
                    },
                );
                continue;
            }
        };
        if let Some(path) = discovery.item_nfo_path {
            snapshot
                .nfo_paths_by_item
                .insert(discovery.item_id.clone(), path);
        }
        if let Some(complementary) = discovery.complementary_nfo_path {
            snapshot
                .complementary_nfo_paths_by_item
                .insert(discovery.item_id.clone(), complementary);
        }
        if let Some(error) = discovery.item_error {
            snapshot
                .nfo_errors_by_item
                .insert(discovery.item_id.clone(), error);
        }
        if let Some((series_id, Some(path))) = discovery.series_lookup {
            snapshot.nfo_paths_by_item.insert(series_id, path);
        }
        if let Some((season_id, Some(path))) = discovery.season_lookup {
            snapshot.nfo_paths_by_item.insert(season_id, path);
        }
    }
    #[cfg(test)]
    {
        snapshot.nfo_candidate_probe_count = sidecar_existence
            .probe_stats
            .probe_count
            .load(std::sync::atomic::Ordering::SeqCst);
        snapshot.nfo_candidate_max_concurrency = sidecar_existence
            .probe_stats
            .max_concurrency
            .load(std::sync::atomic::Ordering::SeqCst);
    }
    snapshot
}

async fn discover_scan_nfo_paths(
    request: ScanNfoPathDiscoveryRequest,
    sidecar_existence: &NfoSidecarExistenceCache,
    directory_cache: &DirectoryPathCache,
) -> ScanNfoPathDiscoveryResult {
    let mut result = ScanNfoPathDiscoveryResult {
        item_id: request.item_id,
        item_nfo_path: None,
        complementary_nfo_path: None,
        item_error: None,
        series_lookup: None,
        season_lookup: None,
    };
    match request.kind {
        ScanNfoPathSourceKind::Movie => {
            let nfo_path = match directory_cache.find_nfo_path_cached(&request.media_path) {
                Some(found) => found,
                None => find_nfo_path(&request.media_path).await,
            };
            if let Some(nfo_path) = nfo_path {
                result.complementary_nfo_path =
                    directory_cache.find_movie_complementary_nfo_cached(&nfo_path);
                result.item_nfo_path = Some(nfo_path);
            }
        }
        ScanNfoPathSourceKind::Video => {
            if let Some(found) = directory_cache.find_video_nfo_cached(&request.media_path) {
                result.item_nfo_path = found;
            } else {
                let path = request.media_path.with_extension("nfo");
                match fs::try_exists(&path).await {
                    Ok(true) => result.item_nfo_path = Some(path),
                    Ok(false) => {}
                    Err(source) => result.item_error = Some(MetadataError::Io { path, source }),
                }
            }
        }
        ScanNfoPathSourceKind::Episode => {
            result.item_nfo_path = match directory_cache
                .find_episode_nfo_cached(&request.media_path)
            {
                Some(found) => found,
                None => find_episode_nfo_with_cache(&request.media_path, sidecar_existence).await,
            };
            if let Some((series_id, series_dir)) = request.series_lookup {
                let path = match directory_cache.find_tvshow_nfo_cached(&series_dir) {
                    Some(found) => found,
                    None => find_tvshow_nfo_with_cache(&series_dir, sidecar_existence).await,
                };
                result.series_lookup = Some((series_id, path));
            }
            if let Some((season_id, series_dir, season_dir, season_number)) = request.season_lookup
            {
                let path = match directory_cache.find_season_nfo_cached(
                    &series_dir,
                    &season_dir,
                    season_number,
                ) {
                    Some(found) => found,
                    None => {
                        find_season_nfo_with_cache(
                            &series_dir,
                            &season_dir,
                            season_number,
                            sidecar_existence,
                        )
                        .await
                    }
                };
                result.season_lookup = Some((season_id, path));
            }
        }
    }
    result
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MetadataReport {
    pub nfo_loaded: usize,
    pub nfo_failed: usize,
    pub nfo_skipped: usize,
    pub images_found: usize,
    pub items_processed: usize,
    // Includes successfully checked episode hierarchy rows as well as direct scan items.
    pub(crate) locally_enriched_item_ids: Vec<String>,
    pub(crate) failed_item_ids: Vec<String>,
    pub(crate) non_retryable_failed_item_ids: Vec<String>,
    /// Items whose image metadata was skipped because one or more image files
    /// could not be read. These are not batch failures.
    pub(crate) skipped_image_item_ids: Vec<String>,
}

pub(crate) struct ScanLocalMetadataNfoBatch {
    pub(crate) report: MetadataReport,
    // Each pair is (item_id, preferred source_id) from the NFO stage's source snapshot.
    pub(crate) source_identities: Vec<(String, String)>,
}

pub(crate) struct ScanLocalMetadataImageBatch {
    pub(crate) report: MetadataReport,
    // Reused by NFO processing after a lightweight preferred-source validation.
    pub(crate) sources: Vec<StoredScanLocalMetadataSource>,
    #[cfg(test)]
    pub(in crate::application::metadata) directory_cache: DirectoryPathCache,
}

impl MetadataReport {
    fn merge(&mut self, other: Self) {
        self.nfo_loaded += other.nfo_loaded;
        self.nfo_failed += other.nfo_failed;
        self.nfo_skipped += other.nfo_skipped;
        self.images_found += other.images_found;
        self.items_processed += other.items_processed;
        self.locally_enriched_item_ids
            .extend(other.locally_enriched_item_ids);
        for item_id in other.failed_item_ids {
            self.mark_item_failed(&item_id);
        }
        for item_id in other.non_retryable_failed_item_ids {
            self.mark_item_non_retryable_failed(&item_id);
        }
        for item_id in other.skipped_image_item_ids {
            self.mark_item_image_skipped(&item_id);
        }
    }

    fn mark_item_image_skipped(&mut self, item_id: &str) {
        if !self
            .skipped_image_item_ids
            .iter()
            .any(|skipped| skipped == item_id)
        {
            self.skipped_image_item_ids.push(item_id.to_owned());
        }
    }

    fn mark_item_failed(&mut self, item_id: &str) {
        if !self.failed_item_ids.iter().any(|failed| failed == item_id) {
            self.failed_item_ids.push(item_id.to_owned());
        }
    }

    fn mark_item_non_retryable_failed(&mut self, item_id: &str) {
        self.mark_item_failed(item_id);
        if !self
            .non_retryable_failed_item_ids
            .iter()
            .any(|failed| failed == item_id)
        {
            self.non_retryable_failed_item_ids.push(item_id.to_owned());
        }
    }

    fn mark_item_error(&mut self, item_id: &str, error: &MetadataError) {
        if error.is_retryable() {
            self.mark_item_failed(item_id);
        } else {
            self.mark_item_non_retryable_failed(item_id);
        }
    }

    pub(crate) fn retryable_failed_item_count(&self) -> usize {
        self.failed_item_ids
            .iter()
            .filter(|item_id| {
                !self
                    .non_retryable_failed_item_ids
                    .iter()
                    .any(|failed| failed == *item_id)
            })
            .count()
    }
}

pub(crate) async fn nfo_fingerprint(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    let metadata = fs::metadata(path).await?;
    let modified_at = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    Ok(nfo_fingerprint_from_stamp(
        path,
        metadata.len(),
        modified_at,
    ))
}

pub(crate) fn nfo_fingerprint_from_stamp(path: &Path, size: u64, modified_at: u128) -> Vec<u8> {
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    let modified_at = i64::try_from(modified_at).unwrap_or(0);
    let path = path.to_string_lossy();
    compute_file_fingerprint(&path, size, modified_at, None, None)
}

async fn movie_complementary_nfo_path(
    nfo_path: &Path,
    metadata: Option<&StoredMediaMetadata>,
) -> Option<PathBuf> {
    if !metadata.is_some_and(|item| item.item_type == "MOVIE") {
        return None;
    }
    if nfo_path.file_name() == Some(std::ffi::OsStr::new("movie.nfo")) {
        return None;
    }
    let movie_nfo = nfo_path.parent()?.join("movie.nfo");
    fs::try_exists(&movie_nfo)
        .await
        .ok()
        .filter(|exists| *exists)
        .map(|_| movie_nfo)
}

async fn combined_nfo_fingerprint(
    primary_path: &Path,
    complementary_path: Option<&Path>,
) -> Option<Vec<u8>> {
    let primary = nfo_fingerprint(primary_path).await.ok()?;
    let Some(complementary_path) = complementary_path else {
        return Some(primary);
    };
    let Ok(complementary) = nfo_fingerprint(complementary_path).await else {
        return Some(primary);
    };
    let mut hasher = Sha256::new();
    hasher.update(&primary);
    hasher.update(b"\0movie.nfo\0");
    hasher.update(&complementary);
    Some(hasher.finalize().to_vec())
}

async fn read_local_nfo_bytes_bounded(path: &Path) -> Result<Arc<[u8]>, NfoError> {
    use tokio::io::AsyncReadExt;

    let file = fs::File::open(path).await.map_err(NfoError::Io)?;
    let max_bytes = MAX_LOCAL_NFO_BYTES;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(NfoError::Io)?;
    if bytes.len() > max_bytes {
        return Err(NfoError::TooLarge);
    }
    Ok(Arc::from(bytes))
}

async fn read_complementary_movie_nfo_bytes(path: &Path) -> Option<Arc<[u8]>> {
    let metadata = fs::metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LOCAL_NFO_BYTES as u64 {
        return None;
    }
    read_local_nfo_bytes_bounded(path).await.ok()
}

fn combined_content_fingerprint(
    primary_bytes: &[u8],
    complementary_bytes: Option<&[u8]>,
) -> Vec<u8> {
    let primary = nfo_content_fingerprint(primary_bytes);
    let Some(complementary_bytes) = complementary_bytes else {
        return primary;
    };
    let complementary = nfo_content_fingerprint(complementary_bytes);
    let mut hasher = Sha256::new();
    hasher.update(&primary);
    hasher.update(b"\0movie.nfo\0");
    hasher.update(&complementary);
    hasher.finalize().to_vec()
}

fn parse_movie_nfo_with_complementary(
    primary_bytes: &[u8],
    complementary_bytes: Option<&[u8]>,
    needs_semantic_fingerprint: bool,
) -> Result<(crate::application::nfo::LocalNfoProjection, Vec<u8>), NfoError> {
    let (mut projection, mut semantic_fingerprint) = if needs_semantic_fingerprint {
        parse_local_nfo_projection_with_semantic_fingerprint(primary_bytes)?
    } else {
        (parse_local_nfo_projection(primary_bytes)?, Vec::new())
    };
    let Some(complementary_bytes) = complementary_bytes else {
        return Ok((projection, semantic_fingerprint));
    };
    let complementary_parsed = if needs_semantic_fingerprint {
        parse_local_nfo_projection_with_semantic_fingerprint(complementary_bytes)
    } else {
        parse_local_nfo_projection(complementary_bytes).map(|projection| (projection, Vec::new()))
    };
    match complementary_parsed {
        Ok((complementary_projection, complementary_semantic)) => {
            merge_complementary_movie_nfo_projections(&mut projection, &complementary_projection);
            if needs_semantic_fingerprint {
                let mut hasher = Sha256::new();
                hasher.update(&semantic_fingerprint);
                hasher.update(b"\0movie.nfo\0");
                hasher.update(&complementary_semantic);
                semantic_fingerprint = hasher.finalize().to_vec();
            }
        }
        Err(_) if needs_semantic_fingerprint => {
            let mut hasher = Sha256::new();
            hasher.update(&semantic_fingerprint);
            hasher.update(b"\0movie.nfo-error\0");
            hasher.update(nfo_content_fingerprint(complementary_bytes));
            semantic_fingerprint = hasher.finalize().to_vec();
        }
        Err(_) => {}
    }
    Ok((projection, semantic_fingerprint))
}

pub(crate) async fn find_nfo_path(media_path: &Path) -> Option<PathBuf> {
    let directory = media_path.parent()?;
    // A per-file `<video>.nfo` describes exactly this source. Prefer it over a folder-level
    // `movie.nfo`, which is often written by another tool and may describe a different film.
    let same_name = media_path.with_extension("nfo");
    if fs::try_exists(&same_name).await.ok()? {
        return Some(same_name);
    }
    let movie_nfo = directory.join("movie.nfo");
    if fs::try_exists(&movie_nfo).await.ok()? {
        return Some(movie_nfo);
    }
    find_directory_nfo(directory).await
}

type NfoSidecarProbeCell = Arc<OnceCell<Option<bool>>>;
type NfoSidecarProbeCache = Arc<Mutex<HashMap<PathBuf, NfoSidecarProbeCell>>>;

#[derive(Clone, Default)]
struct NfoSidecarExistenceCache {
    entries: NfoSidecarProbeCache,
    #[cfg(test)]
    probe_stats: Arc<NfoSidecarProbeStats>,
}

#[cfg(test)]
#[derive(Default)]
struct NfoSidecarProbeStats {
    probe_count: std::sync::atomic::AtomicUsize,
    active: std::sync::atomic::AtomicUsize,
    max_concurrency: std::sync::atomic::AtomicUsize,
}

impl NfoSidecarExistenceCache {
    async fn try_exists(&self, path: &Path) -> Option<bool> {
        let result = {
            let mut entries = self.entries.lock().await;
            Arc::clone(
                entries
                    .entry(path.to_owned())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        };
        *result
            .get_or_init(|| async {
                #[cfg(test)]
                {
                    self.probe_stats
                        .probe_count
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let active = self
                        .probe_stats
                        .active
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1;
                    self.probe_stats
                        .max_concurrency
                        .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                let result = fs::try_exists(path).await.ok();
                #[cfg(test)]
                self.probe_stats
                    .active
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                result
            })
            .await
    }
}

async fn find_directory_nfo(directory: &Path) -> Option<PathBuf> {
    let mut entries = fs::read_dir(directory).await.ok()?;
    let mut candidates = Vec::new();
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let file_type = entry.file_type().await.ok()?;
                let is_nfo = file_type.is_file()
                    && entry
                        .path()
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("nfo"));
                if is_nfo {
                    candidates.push(entry.path());
                }
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    candidates.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    candidates.into_iter().next()
}

#[derive(Clone)]
struct CachedDirectoryEntries {
    paths: Arc<Vec<PathBuf>>,
    nfo_exact_paths: Arc<HashSet<PathBuf>>,
    regular_nfo_files: Arc<Vec<PathBuf>>,
}

async fn read_directory_entries(directory: &Path) -> Result<CachedDirectoryEntries, MetadataError> {
    let mut entries = fs::read_dir(directory)
        .await
        .map_err(|source| MetadataError::Io {
            path: directory.to_owned(),
            source,
        })?;
    let mut paths = Vec::new();
    let mut nfo_exact_paths = HashSet::new();
    let mut regular_nfo_files = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| MetadataError::Io {
            path: directory.to_owned(),
            source,
        })?
    {
        let path = entry.path();
        let is_nfo_ext = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("nfo"));
        if is_nfo_ext {
            match entry.file_type().await {
                Ok(file_type) if file_type.is_file() => {
                    nfo_exact_paths.insert(path.clone());
                    regular_nfo_files.push(path.clone());
                }
                Ok(file_type) if file_type.is_symlink() => {
                    if fs::try_exists(&path).await.ok() == Some(true) {
                        nfo_exact_paths.insert(path.clone());
                    }
                }
                Ok(file_type) if !file_type.is_dir() => {
                    nfo_exact_paths.insert(path.clone());
                }
                Ok(_) => {}
                Err(_) => {
                    if fs::metadata(&path)
                        .await
                        .ok()
                        .is_some_and(|metadata| !metadata.is_dir())
                    {
                        nfo_exact_paths.insert(path.clone());
                    }
                }
            }
        }
        paths.push(path);
    }
    paths.sort();
    regular_nfo_files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(CachedDirectoryEntries {
        paths: Arc::new(paths),
        nfo_exact_paths: Arc::new(nfo_exact_paths),
        regular_nfo_files: Arc::new(regular_nfo_files),
    })
}

#[derive(Clone, Default)]
struct DirectoryPathCache {
    entries: HashMap<PathBuf, CachedDirectoryEntries>,
}

impl DirectoryPathCache {
    async fn get(&mut self, directory: &Path) -> Result<Arc<Vec<PathBuf>>, MetadataError> {
        if let Some(entry) = self.entries.get(directory) {
            return Ok(Arc::clone(&entry.paths));
        }
        let entry = read_directory_entries(directory).await?;
        let paths = Arc::clone(&entry.paths);
        self.entries.insert(directory.to_owned(), entry);
        Ok(paths)
    }

    fn get_cached(&self, directory: &Path) -> Option<Arc<Vec<PathBuf>>> {
        self.entries
            .get(directory)
            .map(|entry| Arc::clone(&entry.paths))
    }

    fn contains(&self, directory: &Path) -> bool {
        self.entries.contains_key(directory)
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn merge_from(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    async fn prewarm(
        &mut self,
        directories: Vec<PathBuf>,
        concurrency: usize,
    ) -> HashMap<PathBuf, MetadataError> {
        let mut missing_dirs = Vec::new();
        let mut seen = HashSet::new();
        for directory in directories {
            if !self.entries.contains_key(&directory) && seen.insert(directory.clone()) {
                missing_dirs.push(directory);
            }
        }
        let mut directory_errors = HashMap::new();
        if missing_dirs.is_empty() {
            return directory_errors;
        }
        let results =
            run_bounded_tasks_in_order(missing_dirs.clone(), concurrency, |directory| async move {
                read_directory_entries(&directory).await
            })
            .await;
        for (directory, result) in missing_dirs.into_iter().zip(results) {
            match result {
                Ok(Ok(entry)) => {
                    self.entries.insert(directory, entry);
                }
                Ok(Err(error)) => {
                    directory_errors.insert(directory, error);
                }
                Err(error) => {
                    directory_errors.insert(
                        directory.clone(),
                        MetadataError::Io {
                            path: directory,
                            source: std::io::Error::other(format!(
                                "local metadata directory listing task failed: {error}"
                            )),
                        },
                    );
                }
            }
        }
        directory_errors
    }

    fn find_nfo_path_cached(&self, media_path: &Path) -> Option<Option<PathBuf>> {
        let directory = media_path.parent()?;
        let entry = self.entries.get(directory)?;
        let same_name = media_path.with_extension("nfo");
        if entry.nfo_exact_paths.contains(&same_name) {
            return Some(Some(same_name));
        }
        let movie_nfo = directory.join("movie.nfo");
        if entry.nfo_exact_paths.contains(&movie_nfo) {
            return Some(Some(movie_nfo));
        }
        Some(entry.regular_nfo_files.first().cloned())
    }

    fn find_movie_complementary_nfo_cached(&self, nfo_path: &Path) -> Option<Option<PathBuf>> {
        if nfo_path.file_name() == Some(std::ffi::OsStr::new("movie.nfo")) {
            return Some(None);
        }
        let directory = nfo_path.parent()?;
        let entry = self.entries.get(directory)?;
        let movie_nfo = directory.join("movie.nfo");
        Some(
            entry
                .nfo_exact_paths
                .contains(&movie_nfo)
                .then_some(movie_nfo),
        )
    }

    fn find_video_nfo_cached(&self, media_path: &Path) -> Option<Option<PathBuf>> {
        let directory = media_path.parent()?;
        let entry = self.entries.get(directory)?;
        let same_name = media_path.with_extension("nfo");
        Some(
            entry
                .nfo_exact_paths
                .contains(&same_name)
                .then_some(same_name),
        )
    }

    fn find_tvshow_nfo_cached(&self, series_dir: &Path) -> Option<Option<PathBuf>> {
        let entry = self.entries.get(series_dir)?;
        let path = series_dir.join("tvshow.nfo");
        Some(entry.nfo_exact_paths.contains(&path).then_some(path))
    }

    fn find_season_nfo_cached(
        &self,
        series_dir: &Path,
        season_dir: &Path,
        season_number: i64,
    ) -> Option<Option<PathBuf>> {
        let names = if season_number == 0 {
            vec!["season00.nfo".to_owned(), "specials.nfo".to_owned()]
        } else {
            vec![
                format!("season{season_number:02}.nfo"),
                format!("season{season_number}.nfo"),
            ]
        };
        let mut candidates = Vec::with_capacity(5);
        for name in names {
            candidates.push((season_dir, season_dir.join(&name)));
            candidates.push((series_dir, series_dir.join(&name)));
        }
        candidates.push((season_dir, season_dir.join("season.nfo")));
        for (dir, candidate) in candidates {
            let entry = self.entries.get(dir)?;
            if entry.nfo_exact_paths.contains(&candidate) {
                return Some(Some(candidate));
            }
        }
        Some(None)
    }

    fn find_episode_nfo_cached(&self, media_path: &Path) -> Option<Option<PathBuf>> {
        let directory = media_path.parent()?;
        let entry = self.entries.get(directory)?;
        let same_name = media_path.with_extension("nfo");
        if entry.nfo_exact_paths.contains(&same_name) {
            return Some(Some(same_name));
        }
        let episode_nfo = directory.join("episode.nfo");
        Some(
            entry
                .nfo_exact_paths
                .contains(&episode_nfo)
                .then_some(episode_nfo),
        )
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

const SCAN_BATCH_DIRECTORY_HANDOFF_MAX_ENTRIES: usize = 64;
const SCAN_BATCH_DIRECTORY_HANDOFF_TTL: std::time::Duration = std::time::Duration::from_secs(60);

struct ScanBatchDirectoryHandoffEntry {
    cache: DirectoryPathCache,
    stored_at: Instant,
    seq: u64,
}

#[derive(Default)]
struct ScanBatchDirectoryHandoffState {
    entries: HashMap<[u8; 32], ScanBatchDirectoryHandoffEntry>,
    order: BTreeMap<u64, [u8; 32]>,
    next_seq: u64,
}

static SCAN_BATCH_DIRECTORY_HANDOFF: OnceLock<std::sync::Mutex<ScanBatchDirectoryHandoffState>> =
    OnceLock::new();

fn scan_batch_directory_handoff_key(sources: &[StoredScanLocalMetadataSource]) -> [u8; 32] {
    let mut identities = sources
        .iter()
        .map(|source| {
            (
                source.item_id.as_str(),
                source.source_id.as_str(),
                source.root_path.as_str(),
                source.relative_path.as_str(),
            )
        })
        .collect::<Vec<_>>();
    identities.sort_unstable();
    let mut hasher = Sha256::new();
    for (item_id, source_id, root_path, relative_path) in identities {
        hasher.update(item_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(source_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(root_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(relative_path.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().into()
}

fn store_scan_batch_directory_cache(
    sources: &[StoredScanLocalMetadataSource],
    cache: DirectoryPathCache,
) {
    if sources.is_empty() || cache.is_empty() {
        return;
    }
    let key = scan_batch_directory_handoff_key(sources);
    let state_lock = SCAN_BATCH_DIRECTORY_HANDOFF
        .get_or_init(|| std::sync::Mutex::new(ScanBatchDirectoryHandoffState::default()));
    let mut state = state_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let expired_keys = state
        .entries
        .iter()
        .filter(|(_, entry)| {
            now.duration_since(entry.stored_at) >= SCAN_BATCH_DIRECTORY_HANDOFF_TTL
        })
        .map(|(entry_key, entry)| (*entry_key, entry.seq))
        .collect::<Vec<_>>();
    for (expired_key, seq) in expired_keys {
        state.entries.remove(&expired_key);
        state.order.remove(&seq);
    }
    if let Some(previous) = state.entries.remove(&key) {
        state.order.remove(&previous.seq);
    }
    while state.entries.len() >= SCAN_BATCH_DIRECTORY_HANDOFF_MAX_ENTRIES {
        let Some((_, oldest_key)) = state.order.pop_first() else {
            break;
        };
        state.entries.remove(&oldest_key);
    }
    state.next_seq = state.next_seq.wrapping_add(1);
    let seq = state.next_seq;
    state.order.insert(seq, key);
    state.entries.insert(
        key,
        ScanBatchDirectoryHandoffEntry {
            cache,
            stored_at: now,
            seq,
        },
    );
}

fn take_scan_batch_directory_cache(
    sources: &[StoredScanLocalMetadataSource],
) -> Option<DirectoryPathCache> {
    if sources.is_empty() {
        return None;
    }
    let key = scan_batch_directory_handoff_key(sources);
    let state_lock = SCAN_BATCH_DIRECTORY_HANDOFF.get()?;
    let mut state = state_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = state.entries.remove(&key)?;
    state.order.remove(&entry.seq);
    (entry.stored_at.elapsed() < SCAN_BATCH_DIRECTORY_HANDOFF_TTL).then_some(entry.cache)
}

async fn append_extrafanart_image_paths(
    resource_paths: &mut Vec<PathBuf>,
    resource_directory: &Path,
    directory_cache: &mut DirectoryPathCache,
) -> Result<(), MetadataError> {
    let extrafanart_directories = resource_paths
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"))
        })
        .cloned()
        .collect::<Vec<_>>();

    for directory in extrafanart_directories {
        let metadata =
            fs::symlink_metadata(&directory)
                .await
                .map_err(|source| MetadataError::Io {
                    path: directory.clone(),
                    source,
                })?;
        if !metadata.file_type().is_dir() || directory.parent() != Some(resource_directory) {
            continue;
        }
        let child_paths = directory_cache.get(&directory).await?;
        for path in child_paths.iter() {
            if !is_supported_local_image_path(path) {
                continue;
            }
            let metadata =
                fs::symlink_metadata(path)
                    .await
                    .map_err(|source| MetadataError::Io {
                        path: path.clone(),
                        source,
                    })?;
            if metadata.file_type().is_file() {
                resource_paths.push(path.clone());
            }
        }
    }

    resource_paths.sort();
    resource_paths.dedup();
    Ok(())
}

pub(crate) fn series_directory(root: &Path, relative_path: &str) -> Option<PathBuf> {
    let mut series_dir = root.to_owned();
    let mut saw_series_component = false;
    for component in Path::new(relative_path).parent()?.components() {
        let value = component.as_os_str();
        let value_text = value.to_str()?;
        if parse_season_directory(value_text).is_some() {
            return saw_series_component.then_some(series_dir);
        }
        series_dir.push(value);
        saw_series_component = true;
    }
    None
}

async fn find_tvshow_nfo(series_dir: &Path) -> Option<PathBuf> {
    find_tvshow_nfo_with_cache(series_dir, &NfoSidecarExistenceCache::default()).await
}

async fn find_tvshow_nfo_with_cache(
    series_dir: &Path,
    sidecar_existence: &NfoSidecarExistenceCache,
) -> Option<PathBuf> {
    let path = series_dir.join("tvshow.nfo");
    sidecar_existence.try_exists(&path).await?.then_some(path)
}

async fn find_season_nfo(
    series_dir: &Path,
    season_dir: &Path,
    season_number: i64,
) -> Option<PathBuf> {
    find_season_nfo_with_cache(
        series_dir,
        season_dir,
        season_number,
        &NfoSidecarExistenceCache::default(),
    )
    .await
}

async fn find_season_nfo_with_cache(
    series_dir: &Path,
    season_dir: &Path,
    season_number: i64,
    sidecar_existence: &NfoSidecarExistenceCache,
) -> Option<PathBuf> {
    let names = if season_number == 0 {
        vec!["season00.nfo".to_owned(), "specials.nfo".to_owned()]
    } else {
        vec![
            format!("season{season_number:02}.nfo"),
            format!("season{season_number}.nfo"),
        ]
    };
    let mut candidates = Vec::new();
    for name in names {
        candidates.push(season_dir.join(&name));
        candidates.push(series_dir.join(&name));
    }
    candidates.push(season_dir.join("season.nfo"));
    for candidate in candidates {
        if sidecar_existence.try_exists(&candidate).await? {
            return Some(candidate);
        }
    }
    None
}

async fn find_episode_nfo(media_path: &Path) -> Option<PathBuf> {
    find_episode_nfo_with_cache(media_path, &NfoSidecarExistenceCache::default()).await
}

async fn find_episode_nfo_with_cache(
    media_path: &Path,
    sidecar_existence: &NfoSidecarExistenceCache,
) -> Option<PathBuf> {
    let same_name = media_path.with_extension("nfo");
    if sidecar_existence.try_exists(&same_name).await? {
        return Some(same_name);
    }
    let episode_nfo = media_path.parent()?.join("episode.nfo");
    sidecar_existence
        .try_exists(&episode_nfo)
        .await?
        .then_some(episode_nfo)
}

fn find_series_images(paths: &[PathBuf], season_number: Option<i64>) -> Vec<LocalImage> {
    let mut images = Vec::new();
    for path in paths {
        if !is_supported_local_image_path(path) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let stem = stem.to_ascii_lowercase();
        let image_type = match season_number {
            None => {
                let Some(image_type) = image_type_for_stem(&stem) else {
                    continue;
                };
                image_type
            }
            Some(number) => {
                let prefix = format!("season{number}");
                let padded_prefix = format!("season{number:02}");
                let is_poster = matches_indexed_stem(&stem, "poster")
                    || matches_indexed_stem(&stem, &format!("{prefix}-poster"))
                    || matches_indexed_stem(&stem, &format!("{padded_prefix}-poster"));
                let is_fanart = matches_indexed_stem(&stem, "fanart")
                    || matches_indexed_stem(&stem, "backdrop")
                    || matches_indexed_stem(&stem, &format!("{prefix}-fanart"))
                    || matches_indexed_stem(&stem, &format!("{padded_prefix}-fanart"))
                    || matches_indexed_stem(&stem, &format!("{prefix}-backdrop"))
                    || matches_indexed_stem(&stem, &format!("{padded_prefix}-backdrop"));
                if is_poster {
                    ImageType::Poster
                } else if is_fanart {
                    ImageType::Fanart
                } else {
                    continue;
                }
            }
        };
        if image_type != ImageType::Fanart
            && images
                .iter()
                .any(|image: &LocalImage| image.image_type == image_type)
        {
            continue;
        }
        images.push(LocalImage {
            image_type,
            path: path.clone(),
        });
    }
    images
}

fn prefers_canonical_episode_thumbnail(
    candidate: &Path,
    existing: &Path,
    episode_prefix: &str,
) -> bool {
    let candidate_suffix = candidate
        .file_stem()
        .and_then(|value| value.to_str())
        .and_then(|value| {
            value
                .to_ascii_lowercase()
                .strip_prefix(episode_prefix)
                .map(str::to_owned)
        });
    let existing_suffix = existing
        .file_stem()
        .and_then(|value| value.to_str())
        .and_then(|value| {
            value
                .to_ascii_lowercase()
                .strip_prefix(episode_prefix)
                .map(str::to_owned)
        });
    candidate_suffix
        .as_deref()
        .is_some_and(|suffix| matches_indexed_stem(suffix, "thumbnail"))
        && existing_suffix
            .as_deref()
            .is_some_and(|suffix| matches_indexed_stem(suffix, "thumb"))
}

fn find_episode_images(paths: &[PathBuf], media_path: &Path) -> Vec<LocalImage> {
    let Some(episode_stem) = media_path.file_stem().and_then(|value| value.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{}-", episode_stem.to_ascii_lowercase());
    let mut images = Vec::new();
    for path in paths {
        if !is_supported_local_image_path(path) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let stem = stem.to_ascii_lowercase();
        let Some(suffix) = stem.strip_prefix(&prefix) else {
            continue;
        };
        let Some(image_type) = image_type_for_stem(suffix) else {
            continue;
        };
        if image_type != ImageType::Fanart {
            if let Some(existing) = images
                .iter_mut()
                .find(|image: &&mut LocalImage| image.image_type == image_type)
            {
                if image_type == ImageType::Thumb
                    && prefers_canonical_episode_thumbnail(path, &existing.path, &prefix)
                {
                    existing.path = path.clone();
                }
                continue;
            }
        }
        images.push(LocalImage {
            image_type,
            path: path.clone(),
        });
    }
    images
}

fn is_prefixed_season_image(path: &Path, season_number: i64) -> bool {
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let stem = stem.to_ascii_lowercase();
    let prefix = format!("season{season_number}");
    let padded_prefix = format!("season{season_number:02}");
    [
        format!("{prefix}-poster"),
        format!("{prefix}-fanart"),
        format!("{prefix}-backdrop"),
        format!("{padded_prefix}-poster"),
        format!("{padded_prefix}-fanart"),
        format!("{padded_prefix}-backdrop"),
    ]
    .into_iter()
    .any(|candidate| matches_indexed_stem(&stem, &candidate))
}

#[derive(Debug)]
pub enum MetadataError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    FileSizeOutOfRange {
        path: PathBuf,
        size: u64,
    },
    Storage(StorageError),
    NfoCache(LocalNfoMetadataStoreError),
    ConflictingMovieIdentity {
        item_id: String,
        conflicting_item_id: String,
    },
}

impl MetadataError {
    fn is_retryable(&self) -> bool {
        !matches!(
            self,
            Self::ConflictingMovieIdentity { .. }
                | Self::FileSizeOutOfRange { .. }
                | Self::NfoCache(LocalNfoMetadataStoreError::TooLarge)
        )
    }
}

impl fmt::Display for MetadataError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "metadata path '{}': {source}", path.display())
            }
            Self::FileSizeOutOfRange { path, size } => write!(
                formatter,
                "metadata file '{}' is too large for storage: {size} bytes",
                path.display()
            ),
            Self::Storage(error) => error.fmt(formatter),
            Self::NfoCache(error) => error.fmt(formatter),
            Self::ConflictingMovieIdentity {
                item_id,
                conflicting_item_id,
            } => write!(
                formatter,
                "local movie NFO conflicts with another movie identity: current_item_id={item_id}, conflicting_item_id={conflicting_item_id}"
            ),
        }
    }
}

impl std::error::Error for MetadataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::FileSizeOutOfRange { .. } => None,
            Self::Storage(error) => Some(error),
            Self::NfoCache(error) => Some(error),
            Self::ConflictingMovieIdentity { .. } => None,
        }
    }
}

impl From<StorageError> for MetadataError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

#[cfg(test)]
mod nfo_path_selection_tests {
    use super::find_nfo_path;

    #[tokio::test]
    async fn same_name_nfo_wins_over_folder_movie_nfo() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let media = directory.path().join("银翼杀手2049 (2017).strm");
        tokio::fs::write(&media, b"https://example.invalid/video").await?;
        tokio::fs::write(
            directory.path().join("movie.nfo"),
            b"<movie><title>Wrong film</title></movie>",
        )
        .await?;
        let same_name = directory.path().join("银翼杀手2049 (2017).nfo");
        tokio::fs::write(&same_name, b"<movie><title>Right film</title></movie>").await?;

        assert_eq!(
            find_nfo_path(&media).await.as_deref(),
            Some(same_name.as_path())
        );
        Ok(())
    }

    #[tokio::test]
    async fn folder_movie_nfo_remains_the_fallback() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let media = directory.path().join("Movie (2017).strm");
        tokio::fs::write(&media, b"https://example.invalid/video").await?;
        let movie_nfo = directory.path().join("movie.nfo");
        tokio::fs::write(&movie_nfo, b"<movie><title>Film</title></movie>").await?;

        assert_eq!(
            find_nfo_path(&media).await.as_deref(),
            Some(movie_nfo.as_path())
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_directory_nfo_is_the_last_fallback() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let media = directory.path().join("Movie (2017).strm");
        tokio::fs::write(&media, b"https://example.invalid/video").await?;
        let directory_nfo = directory.path().join("Movie (2017) - 2160p.nfo");
        tokio::fs::write(&directory_nfo, b"<movie><title>Film</title></movie>").await?;

        assert_eq!(
            find_nfo_path(&media).await.as_deref(),
            Some(directory_nfo.as_path())
        );
        Ok(())
    }
}

mod enricher;
use enricher::{
    local_nfo_defaults_missing, local_nfo_premiere_date, next_local_image_index,
    prepare_local_image, prepare_scan_local_movie_image_batch_item,
};
#[cfg(test)]
mod metadata_tests;
