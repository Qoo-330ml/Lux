use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{OwnedMutexGuard, Semaphore},
    task::JoinSet,
};

use crate::{
    application::{
        home::HomeService,
        images::{ImageWriteError, ImageWriteService, MAX_IMAGE_VARIANTS, image_no_candidate_key},
        media_matching::{MediaKind, parse_media_name, title_candidates},
        metadata::{MetadataCandidate, MetadataField, MetadataSource, MetadataState, NfoMetadata},
        nfo::{
            LocalNfoCredit, LocalNfoDetails, LocalNfoProjectionCache, MovieNfoCredit,
            MovieNfoMetadata, NfoWriteError, NfoWriteService, local_nfo_details_from_cache_json,
        },
        people::{ActorCredit, LocalActorRelationPageCache, PeopleError},
        scraper::{
            ScraperError, ScraperFailureCause, ScraperGetRequest, ScraperImageRequest,
            ScraperItemType, ScraperMetadata, ScraperProvider, ScraperSearchResponse,
            ScraperSearchResult, provider_id_for_key, provider_key_from_plugin_id,
        },
        thumbnail_policy::ThumbnailScrapingMode,
    },
    observability::resources::ResourceMetrics,
    storage::{
        Database, MetadataCapabilityResult, MetadataCapabilityWrite, MetadataImageUnavailable,
        NewMetadataCandidate, SelectedMetadataUpdate, StorageError, StoredMediaMetadata,
        StoredMetadataCandidate, StoredMetadataCapabilityAttempt,
    },
};

const MAX_MOVIE_NFO_ACTORS: usize = 100;
// Keep optional per-person RPCs bounded while retaining the full cast list.
const MAX_ACTOR_DETAIL_FETCHES: usize = 12;
const ACTOR_METADATA_FETCH_CONCURRENCY: usize = 4;
const IMAGE_ITEM_CONCURRENCY: usize = 4;
const COMPLETENESS_PLAN_ITEM_CONCURRENCY: usize = 4;
const SCRAPER_IMAGE_TYPES: [&str; 8] = [
    "POSTER",
    "FANART",
    "LOGO",
    "THUMB",
    "BANNER",
    "DISC",
    "ART",
    "WALLPAPER",
];
const CAPABILITY_CREDITS: &str = "CREDITS";
const CAPABILITY_EXTERNAL_IDS: &str = "EXTERNAL_IDS";
const CAPABILITY_TRAILERS: &str = "TRAILERS";
const CANDIDATE_METADATA_DETAILS_VERSION: u64 = 2;
const COMPLETENESS_INPUT_VERSION: u64 = 1;

static METADATA_SELECTION_ITEM_LOCKS: std::sync::LazyLock<
    crate::application::keyed_lock::KeyedAsyncLocks<String>,
> = std::sync::LazyLock::new(crate::application::keyed_lock::KeyedAsyncLocks::new);

/// Serializes the complete read/write/select sequence for one item across every service clone.
/// The database update remains the final cross-process guard; this lock prevents another Lux
/// writer in the same process from turning an ordinary concurrent confirmation into an NFO race.
async fn acquire_metadata_selection_lock(item_id: &str) -> OwnedMutexGuard<()> {
    METADATA_SELECTION_ITEM_LOCKS.acquire(item_id).await
}

/// Capability and image attempt history for one item.
///
/// Same shape as `Database::list_metadata_attempts` and the per-item entries of
/// `list_metadata_attempts_by_item_ids`, so a plan computed from a prefetched batch entry and one
/// computed from the single-item read are interchangeable
/// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S4).
pub(crate) type MetadataAttemptHistory = (
    Vec<StoredMetadataCapabilityAttempt>,
    Vec<crate::storage::StoredMetadataImageAttempt>,
);

#[derive(Clone)]
struct LocalCompletenessPlanningCaches {
    nfo_projection: LocalNfoProjectionCache,
    actor_relation: LocalActorRelationPageCache,
}

impl LocalCompletenessPlanningCaches {
    fn new(item_ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            nfo_projection: LocalNfoProjectionCache::default(),
            actor_relation: LocalActorRelationPageCache::new(item_ids),
        }
    }
}

type CompletenessPlanTask<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'static>>;

async fn run_bounded_completeness_plan_tasks<T: Send + 'static>(
    tasks: Vec<(usize, CompletenessPlanTask<T>)>,
) -> Result<Vec<(usize, T)>, tokio::task::JoinError> {
    let mut queued = tasks.into_iter();
    let mut pending = JoinSet::new();
    let mut results = Vec::new();

    while pending.len() < COMPLETENESS_PLAN_ITEM_CONCURRENCY {
        let Some((index, task)) = queued.next() else {
            break;
        };
        pending.spawn(async move { (index, task.await) });
    }
    while let Some(result) = pending.join_next().await {
        results.push(result?);
        if let Some((index, task)) = queued.next() {
            pending.spawn(async move { (index, task.await) });
        }
    }
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(results)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MetadataRequestPlan {
    pub(crate) needs_metadata: bool,
    pub(crate) needs_images: bool,
    pub(crate) needs_credits: bool,
    pub(crate) needs_actor_profiles: bool,
    pub(crate) needs_external_ids: bool,
    pub(crate) needs_trailers: bool,
    pub(crate) image_policy: Option<ImageSelectionPolicy>,
    pub(crate) missing_image_mask: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LocalMetadataCompletenessPlan {
    pub(crate) input_fingerprint: Vec<u8>,
    pub(crate) capabilities: Vec<(String, bool)>,
    pub(crate) has_requestable_capability: bool,
}

impl MetadataRequestPlan {
    pub(crate) const fn full() -> Self {
        Self {
            needs_metadata: true,
            needs_images: true,
            needs_credits: true,
            needs_actor_profiles: true,
            needs_external_ids: true,
            needs_trailers: true,
            image_policy: None,
            missing_image_mask: 0,
        }
    }

    fn capability_count(self) -> usize {
        [
            self.needs_metadata,
            self.needs_images,
            self.needs_credits || self.needs_actor_profiles,
            self.needs_external_ids,
            self.needs_trailers,
        ]
        .into_iter()
        .filter(|needed| *needed)
        .count()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct FillMissingRequestPlan {
    pub(crate) requestable: MetadataRequestPlan,
    pub(crate) actual_missing_image_mask: u16,
}

#[derive(Clone, Copy)]
enum MetadataAttemptMode {
    RespectRetryState,
    IgnoreRetryState,
}

fn metadata_request_plan(
    current: &StoredMediaMetadata,
    images_missing: bool,
    credits_missing: bool,
    details: Option<&crate::application::nfo::LocalNfoDetails>,
) -> MetadataRequestPlan {
    let Some(fields) = fill_missing_fields(&current.item_type) else {
        return MetadataRequestPlan::full();
    };
    let state = metadata_state(current);
    MetadataRequestPlan {
        needs_metadata: !state.has_complete_fill_values(fields)
            || !fill_missing_scalar_values_complete(current),
        needs_images: images_missing,
        needs_credits: credits_missing,
        needs_actor_profiles: false,
        needs_external_ids: current.item_type == "MOVIE" && !has_complete_external_ids(current),
        needs_trailers: matches!(current.item_type.as_str(), "MOVIE" | "SERIES")
            && details.is_none_or(|details| details.trailers.is_empty()),
        image_policy: None,
        missing_image_mask: 0,
    }
}

fn completeness_capabilities(
    current: &StoredMediaMetadata,
    plan: MetadataRequestPlan,
) -> Vec<(String, bool)> {
    if fill_missing_fields(&current.item_type).is_none() {
        return Vec::new();
    }
    let mut capabilities = vec![("METADATA".to_owned(), plan.needs_metadata)];
    if let Some(image_policy) = plan.image_policy {
        for image_type in image_policy.enabled_types_for_item_type(&current.item_type) {
            let missing = SCRAPER_IMAGE_TYPES
                .iter()
                .position(|candidate| *candidate == image_type)
                .is_some_and(|index| plan.missing_image_mask & (1_u16 << index) != 0);
            capabilities.push((image_type.to_owned(), missing));
        }
    }
    if matches!(current.item_type.as_str(), "MOVIE" | "SERIES") {
        capabilities.push(("CREDITS".to_owned(), plan.needs_credits));
        capabilities.push(("ACTOR_PROFILES".to_owned(), plan.needs_actor_profiles));
        capabilities.push(("TRAILERS".to_owned(), plan.needs_trailers));
    }
    if current.item_type == "MOVIE" {
        capabilities.push(("EXTERNAL_IDS".to_owned(), plan.needs_external_ids));
    }
    capabilities
}

fn metadata_completeness_fingerprint(
    item_id: &str,
    current: &StoredMediaMetadata,
    actual_plan: MetadataRequestPlan,
    requestable_plan: MetadataRequestPlan,
) -> Vec<u8> {
    let input = json!({
        "version": COMPLETENESS_INPUT_VERSION,
        "itemId": item_id,
        "current": {
            "itemType": current.item_type,
            "providerIds": normalized_json(current.provider_ids_json.as_deref()),
            "metadataScraperId": current.metadata_scraper_id,
            "scraperId": current.scraper_id,
            "identificationStatus": current.identification_status,
            "provenance": normalized_json(current.provenance_json.as_deref()),
            "lockedFields": normalized_json(current.locked_fields_json.as_deref()),
            "seriesItemId": current.series_item_id,
            "seriesProviderName": current.series_provider_name,
            "seriesProviderId": current.series_provider_id,
            "seasonNumber": current.season_number,
            "episodeNumber": current.episode_number,
        },
        "actualPlan": request_plan_json(actual_plan),
        "requestablePlan": request_plan_json(requestable_plan),
    });
    let serialized = serde_json::to_vec(&input).unwrap_or_default();
    Sha256::digest(&serialized).to_vec()
}

fn normalized_json(value: Option<&str>) -> Value {
    value
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or(Value::Null)
}

fn request_plan_json(plan: MetadataRequestPlan) -> Value {
    json!({
        "needsMetadata": plan.needs_metadata,
        "needsImages": plan.needs_images,
        "needsCredits": plan.needs_credits,
        "needsActorProfiles": plan.needs_actor_profiles,
        "needsExternalIds": plan.needs_external_ids,
        "needsTrailers": plan.needs_trailers,
        "imagePolicy": plan.image_policy.map(|policy| json!({
            "poster": policy.poster,
            "artwork": policy.artwork,
            "banner": policy.banner,
            "logo": policy.logo,
            "thumbnail": policy.thumbnail,
            "disc": policy.disc,
            "wallpaper": policy.wallpaper,
            "thumbnailScrapingMode": format!("{:?}", policy.thumbnail_scraping_mode),
        })),
        "missingImageMask": plan.missing_image_mask,
    })
}

fn metadata_request_plan_has_work(plan: MetadataRequestPlan) -> bool {
    plan.needs_metadata
        || plan.needs_images
        || plan.needs_credits
        || plan.needs_actor_profiles
        || plan.needs_external_ids
        || plan.needs_trailers
}

fn automatic_fill_missing_plan_has_work(plan: MetadataRequestPlan) -> bool {
    // Optional provider extras are collected when real fill work runs, but do not
    // start an automatic scan job by themselves.
    plan.needs_metadata || plan.needs_images || plan.needs_credits || plan.needs_actor_profiles
}

fn missing_image_mask(image_types: &[&str], local_image_types: &BTreeSet<String>) -> u16 {
    image_types.iter().fold(0_u16, |mask, image_type| {
        if local_image_types.contains(*image_type) {
            return mask;
        }
        SCRAPER_IMAGE_TYPES
            .iter()
            .position(|candidate| *candidate == *image_type)
            .map_or(mask, |index| mask | (1_u16 << index))
    })
}

fn requestable_metadata_plan(
    actual_plan: MetadataRequestPlan,
    image_types: &[&str],
    capability_identity: Option<&(String, String)>,
    attempts: Option<&MetadataAttemptHistory>,
    actor_profile_retry_after: Option<i64>,
) -> MetadataRequestPlan {
    let (capability_states, image_attempts) =
        attempts.map_or((&[][..], &[][..]), |(capability_states, image_attempts)| {
            (capability_states.as_slice(), image_attempts.as_slice())
        });
    let unavailable_image_attempts = image_attempts
        .iter()
        .filter(|attempt| attempt.status.eq_ignore_ascii_case("UNAVAILABLE"))
        .map(|attempt| (attempt.image_type.clone(), attempt.candidate_key.clone()))
        .collect::<BTreeSet<_>>();
    let image_attempt_identities = if attempts.is_some() {
        image_attempt_identities(capability_identity)
    } else {
        Vec::new()
    };
    let mut requestable_missing_image_mask = actual_plan.missing_image_mask;
    for image_type in image_types {
        let Some(index) = SCRAPER_IMAGE_TYPES
            .iter()
            .position(|candidate| *candidate == *image_type)
        else {
            continue;
        };
        let image_mask = 1_u16 << index;
        if actual_plan.missing_image_mask & image_mask == 0 {
            continue;
        }
        let explicitly_unavailable = !image_attempt_identities.is_empty()
            && image_attempt_identities
                .iter()
                .all(|(source, provider_id)| {
                    unavailable_image_attempts.contains(&(
                        (*image_type).to_owned(),
                        image_no_candidate_key(source, image_type, provider_id),
                    ))
                });
        if explicitly_unavailable {
            requestable_missing_image_mask &= !image_mask;
        }
    }
    let mut requestable_plan = actual_plan;
    requestable_plan.needs_images = requestable_missing_image_mask != 0;
    requestable_plan.missing_image_mask = requestable_missing_image_mask;
    requestable_plan.needs_credits = requestable_plan.needs_credits
        && capability_needs_request(capability_states, capability_identity, CAPABILITY_CREDITS);
    requestable_plan.needs_actor_profiles = requestable_plan.needs_actor_profiles
        && actor_profile_retry_after.is_none_or(|retry_at| retry_at <= current_unix_timestamp())
        && credits_capability_allows_actor_profiles(capability_states, capability_identity);
    requestable_plan.needs_external_ids = requestable_plan.needs_external_ids
        && capability_needs_request(
            capability_states,
            capability_identity,
            CAPABILITY_EXTERNAL_IDS,
        );
    requestable_plan.needs_trailers = requestable_plan.needs_trailers
        && capability_needs_request(capability_states, capability_identity, CAPABILITY_TRAILERS);
    requestable_plan
}

fn local_metadata_completeness_plan(
    item_id: &str,
    current: &StoredMediaMetadata,
    actual_plan: MetadataRequestPlan,
    requestable_plan: MetadataRequestPlan,
) -> Option<LocalMetadataCompletenessPlan> {
    fill_missing_fields(&current.item_type)?;
    Some(LocalMetadataCompletenessPlan {
        input_fingerprint: metadata_completeness_fingerprint(
            item_id,
            current,
            actual_plan,
            requestable_plan,
        ),
        capabilities: completeness_capabilities(current, actual_plan),
        has_requestable_capability: automatic_fill_missing_plan_has_work(requestable_plan),
    })
}

fn credits_need_actor_relation_check(
    details: Option<&crate::application::nfo::LocalNfoDetails>,
) -> bool {
    details.is_some_and(|value| !value.directors.is_empty() && !value.writers.is_empty())
}

fn has_complete_external_ids(current: &StoredMediaMetadata) -> bool {
    let Some(raw) = current.provider_ids_json.as_deref() else {
        return false;
    };
    serde_json::from_str::<BTreeMap<String, String>>(raw)
        .ok()
        .is_some_and(|ids| ids.values().filter(|id| !id.trim().is_empty()).count() > 1)
}

#[derive(Clone)]
pub struct MetadataCandidateService {
    database: Database,
}

impl MetadataCandidateService {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    pub async fn list_pending(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let total = self.database.count_pending_metadata_candidates().await?;
        let rows = self
            .database
            .list_pending_metadata_candidates(offset, limit)
            .await?;
        let item_ids = rows
            .iter()
            .map(|row| row.item_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let current_by_item = self
            .database
            .list_media_item_metadata_by_ids(&item_ids)
            .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let current = current_by_item.get(&row.item_id);
            items.push(candidate_view(row, current)?);
        }
        Ok(MetadataCandidatePage {
            items,
            total,
            offset,
            limit,
        })
    }

    pub async fn list_for_item(
        &self,
        item_id: &str,
        search: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let current = self
            .database
            .find_media_item_metadata(item_id)
            .await?
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        let search = search.map(str::trim).filter(|value| !value.is_empty());
        if search.is_some_and(|value| value.chars().count() > 128) {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        let total = self
            .database
            .count_pending_metadata_candidates_for_item(item_id, search)
            .await?;
        let rows = self
            .database
            .list_pending_metadata_candidates_for_item(item_id, search, offset, limit)
            .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(candidate_view(row, Some(&current))?);
        }
        Ok(MetadataCandidatePage {
            items,
            total,
            offset,
            limit,
        })
    }

    async fn list_pending_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let limit = 50;
        let (rows, total) = self
            .database
            .list_pending_metadata_candidates_for_item_with_count(item_id, 0, limit)
            .await?;
        let items = rows
            .into_iter()
            .map(|row| candidate_view(row, Some(current)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(MetadataCandidatePage {
            items,
            total,
            offset: 0,
            limit,
        })
    }

    async fn list_pending_after_search(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        reuse_current_snapshot: bool,
        automatic_match: bool,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let refreshed_current;
        let current = if reuse_current_snapshot {
            current
        } else {
            refreshed_current = self
                .database
                .find_media_item_metadata(item_id)
                .await?
                .ok_or(MetadataCandidateError::ItemNotFound)?;
            &refreshed_current
        };
        if automatic_match {
            let limit = 50;
            let (rows, total) = self
                .database
                .list_best_pending_metadata_candidates_for_item(item_id, limit, 2)
                .await?;
            let items = rows
                .into_iter()
                .map(|row| candidate_view(row, Some(current)))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(MetadataCandidatePage {
                items,
                total,
                offset: 0,
                limit,
            });
        }
        self.list_pending_for_current(item_id, current).await
    }

    /// Manual candidate searches reject items that are soft-deleted or whose library is
    /// disabled. This used to fall out of the media-strategy lookup that also supplied the
    /// (now removed) image-width policy; only its availability result remains. Automatic
    /// plans already carry a resolved policy and deliberately skip this read.
    async fn ensure_candidate_item_available(
        &self,
        item_id: &str,
        plan: MetadataRequestPlan,
    ) -> Result<(), MetadataCandidateError> {
        if plan.image_policy.is_some() {
            return Ok(());
        }
        self.database
            .find_item_media_strategy_settings(item_id)
            .await?
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        Ok(())
    }

    pub async fn search_and_store(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::Manual,
                plan: MetadataRequestPlan::full(),
                current: None,
                explicit_provider_ids: None,
            },
        )
        .await
    }

    pub async fn search_and_store_for_automatic_match(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_for_automatic_match_with_plan(
            item_id,
            query,
            year,
            scraper,
            MetadataRequestPlan::full(),
        )
        .await
    }

    /// Manual candidate search on the caller's snapshot of the item.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S3: the manual entry point already read
    /// the item (to reject `VIDEO` items), so the search must not read it a second time.
    #[cfg(test)]
    pub(crate) async fn search_and_store_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_for_current_with_provider_ids(
            item_id,
            Some(query),
            year,
            None,
            scraper,
            current,
        )
        .await
    }

    pub(crate) async fn search_and_store_for_current_with_provider_ids(
        &self,
        item_id: &str,
        query: Option<&str>,
        year: Option<i32>,
        explicit_provider_ids: Option<&BTreeMap<String, String>>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query.unwrap_or_default(),
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::Manual,
                plan: MetadataRequestPlan::full(),
                current: Some(current),
                explicit_provider_ids,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_with_plan(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticReuse,
                plan,
                current: None,
                explicit_provider_ids: None,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_with_plan_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticReuse,
                plan,
                current: Some(current),
                explicit_provider_ids: None,
            },
        )
        .await
    }

    pub(crate) async fn search_and_store_for_automatic_match_fresh_for_current(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        self.search_and_store_with_mode(
            item_id,
            query,
            year,
            scraper,
            CandidateSearchOptions {
                mode: CandidateSearchMode::AutomaticFresh,
                plan: MetadataRequestPlan::full(),
                current: Some(current),
                explicit_provider_ids: None,
            },
        )
        .await
    }

    async fn search_and_store_with_mode(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        options: CandidateSearchOptions<'_>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let CandidateSearchOptions {
            mode,
            plan,
            current,
            explicit_provider_ids,
        } = options;
        let automatic_match = matches!(
            mode,
            CandidateSearchMode::AutomaticReuse | CandidateSearchMode::AutomaticFresh
        );
        let reuse_current_snapshot = current.is_some();
        let fetched_current = if current.is_none() {
            Some(
                self.database
                    .find_media_item_metadata(item_id)
                    .await?
                    .ok_or(MetadataCandidateError::ItemNotFound)?,
            )
        } else {
            None
        };
        let current = current
            .or(fetched_current.as_ref())
            .ok_or(MetadataCandidateError::ItemNotFound)?;
        if matches!(mode, CandidateSearchMode::AutomaticReuse)
            && let Some(page) = self
                .reuse_unexpired_automatic_candidates(item_id, current, scraper, plan)
                .await?
        {
            return Ok(page);
        }
        let kind = match current.item_type.as_str() {
            "MOVIE" => MediaKind::Movie,
            "SERIES" => MediaKind::Series,
            "SEASON" | "EPISODE" => {
                return self
                    .search_child_and_store(
                        item_id,
                        query,
                        year,
                        scraper,
                        CandidateSearchContext {
                            current,
                            plan,
                            reuse_current_snapshot,
                            automatic_match,
                        },
                    )
                    .await;
            }
            _ => return Err(MetadataCandidateError::InvalidSearch),
        };
        let explicit_direct_id = explicit_provider_ids
            .and_then(|ids| provider_id_for_key(ids, scraper.provider_key()))
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.chars().count() <= 128
                    && !value.chars().any(char::is_control)
            })
            .map(str::to_owned);
        let parsed = parse_media_name(query, kind);
        let query = parsed
            .as_ref()
            .map(|value| value.title.as_str())
            .unwrap_or_else(|| query.trim());
        let year = year.or_else(|| parsed.as_ref().and_then(|value| value.production_year));
        if explicit_direct_id.is_none() && (query.is_empty() || query.chars().count() > 128) {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        if year.is_some_and(|value| !(1800..=2200).contains(&value)) {
            return Err(MetadataCandidateError::InvalidSearch);
        }

        let item_type = match kind {
            MediaKind::Movie => crate::application::scraper::ScraperItemType::Movie,
            MediaKind::Series => crate::application::scraper::ScraperItemType::Series,
            MediaKind::Episode => return Err(MetadataCandidateError::InvalidSearch),
        };
        self.ensure_candidate_item_available(item_id, plan).await?;
        let direct_provider_id = explicit_direct_id.or_else(|| {
            selected_scraper_provider_id(current, scraper).filter(|_| {
                if plan != MetadataRequestPlan::full() {
                    return true;
                }
                let same_title = crate::application::media_matching::normalize_title(query)
                    == crate::application::media_matching::normalize_title(&current.title);
                let same_year =
                    year.is_none_or(|year| current.production_year == Some(i64::from(year)));
                same_title && same_year
            })
        });
        let (response, direct_details) = if let Some(provider_id) = direct_provider_id.as_deref() {
            let details = if plan.needs_metadata || plan == MetadataRequestPlan::full() {
                Some(
                    scraper
                        .get_generic(ScraperGetRequest::new(item_type, provider_id, "zh-CN"))
                        .await
                        .map_err(MetadataCandidateError::Scraper)?,
                )
            } else {
                None
            };
            let mut provider_ids = current_provider_ids(current);
            if let Some(details) = details.as_ref() {
                provider_ids.extend(details.provider_ids.clone());
            }
            provider_ids
                .entry(scraper.provider_key().to_owned())
                .or_insert_with(|| provider_id.to_owned());
            (
                ScraperSearchResponse {
                    items: vec![ScraperSearchResult {
                        item_type: Some(item_type.as_str().to_owned()),
                        title: details
                            .as_ref()
                            .and_then(|value| value.title.clone())
                            .or_else(|| Some(current.title.clone())),
                        original_title: details
                            .as_ref()
                            .and_then(|value| value.original_title.clone())
                            .or_else(|| current.original_title.clone()),
                        overview: details
                            .as_ref()
                            .and_then(|value| value.overview.clone())
                            .or_else(|| current.overview.clone()),
                        production_year: details
                            .as_ref()
                            .and_then(|value| value.production_year)
                            .or_else(|| {
                                current
                                    .production_year
                                    .and_then(|value| i32::try_from(value).ok())
                            }),
                        premiere_date: details
                            .as_ref()
                            .and_then(|value| value.premiere_date.clone())
                            .or_else(|| current.premiere_date.clone()),
                        original_language: details
                            .as_ref()
                            .and_then(|value| value.original_language.clone())
                            .or_else(|| current.original_language.clone()),
                        provider_ids,
                        ..ScraperSearchResult::default()
                    }],
                },
                details,
            )
        } else {
            (
                search_generic(scraper, item_type, query, year, automatic_match)
                    .await
                    .map_err(MetadataCandidateError::Scraper)?,
                None,
            )
        };
        if automatic_match && response.items.is_empty() {
            return Ok(empty_candidate_page());
        }
        let expires_at = candidate_expiry();
        let automatic_search = matches!(
            mode,
            CandidateSearchMode::AutomaticReuse | CandidateSearchMode::AutomaticFresh
        );
        let mut results = response
            .items
            .into_iter()
            .take(20)
            .map(|result| {
                let score = automatic_search.then(|| search_result_score(current, &result));
                (result, score)
            })
            .collect::<Vec<_>>();
        if automatic_search {
            results.sort_by(|(_, left_score), (_, right_score)| {
                right_score
                    .unwrap_or_default()
                    .total_cmp(&left_score.unwrap_or_default())
            });
            results.truncate(2);
        }
        let mut pending_candidates = Vec::with_capacity(results.len());
        // One transaction for the whole loop (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`
        // S1): each candidate used to commit its own capability rows. A failure while resolving a
        // later candidate still commits what the earlier ones produced, so the flush runs before
        // the error leaves this function.
        let mut capability_writes = Vec::with_capacity(results.len());
        for (result_index, (result, precomputed_score)) in results.into_iter().enumerate() {
            let Some((provider, provider_id)) = scraper.selected_provider_entry(&result) else {
                continue;
            };
            let provider = provider.to_owned();
            let provider_id = provider_id.to_owned();
            if matches!(
                mode,
                CandidateSearchMode::AutomaticReuse | CandidateSearchMode::AutomaticFresh
            ) && result_index > 0
                && !plan.needs_metadata
                && plan != MetadataRequestPlan::full()
            {
                let score =
                    precomputed_score.unwrap_or_else(|| search_result_score(current, &result));
                let mut provider_ids = result.provider_ids.clone();
                provider_ids
                    .entry(scraper.provider_key().to_owned())
                    .or_insert_with(|| provider_id.clone());
                pending_candidates.push((
                    CandidateMetadata {
                        title: result
                            .title
                            .clone()
                            .or_else(|| result.original_title.clone())
                            .unwrap_or_else(|| query.to_owned()),
                        original_title: result.original_title,
                        overview: result.overview,
                        tagline: None,
                        website: None,
                        release_date: result.premiere_date,
                        end_date: None,
                        status: None,
                        set_name: None,
                        set_id: None,
                        collection_name: None,
                        collection_provider_id: None,
                        poster_url: result.image_url,
                        backdrop_url: result.backdrop_image_url,
                        production_year: result.production_year,
                        rating: result.rating,
                        original_language: result.original_language,
                        runtime: None,
                        votes: None,
                        certification: None,
                        countries: Vec::new(),
                        genres: Vec::new(),
                        studios: Vec::new(),
                        provider_ids,
                        directors: Vec::new(),
                        writers: Vec::new(),
                        trailers: Vec::new(),
                        provider,
                        provider_id,
                        images: BTreeMap::new(),
                        actors: Vec::new(),
                        metadata_fetched: false,
                        score: Some(score),
                    },
                    expires_at,
                ));
                continue;
            }
            let bundle = if direct_details.is_none()
                && plan.capability_count() > 1
                && matches!(
                    item_type,
                    crate::application::scraper::ScraperItemType::Movie
                        | crate::application::scraper::ScraperItemType::Series
                ) {
                scraper
                    .bundle_generic(ScraperGetRequest::new(
                        item_type,
                        provider_id.clone(),
                        "zh-CN",
                    ))
                    .await
                    .ok()
            } else {
                None
            };
            let details = if direct_details.is_some() {
                direct_details.clone()
            } else if let Some(bundle) = bundle.as_ref() {
                Some(bundle.metadata.clone())
            } else if plan.needs_metadata {
                match scraper
                    .get_generic(crate::application::scraper::ScraperGetRequest::new(
                        item_type,
                        provider_id.clone(),
                        "zh-CN",
                    ))
                    .await
                {
                    Ok(details) => Some(details),
                    Err(error) => {
                        self.record_capability_writes(item_id, &capability_writes)
                            .await?;
                        return Err(MetadataCandidateError::Scraper(error));
                    }
                }
            } else {
                None
            };
            let title = result
                .title
                .clone()
                .or_else(|| details.as_ref().and_then(|value| value.title.clone()))
                .or_else(|| result.original_title.clone())
                .unwrap_or_else(|| query.to_owned());
            let mut capability_results = Vec::new();
            let mut capability_failures = Vec::new();
            let image_original_language = details
                .as_ref()
                .and_then(|value| value.original_language.clone())
                .or_else(|| result.original_language.clone());
            let (images_response, credits, external_ids, trailers) = if let Some(bundle) = bundle {
                let bundle_images = bundle.images;
                capability_results.extend([
                    MetadataCapabilityResult {
                        capability: CAPABILITY_CREDITS,
                        has_data: !bundle.credits.cast.is_empty()
                            || !bundle.credits.crew.is_empty(),
                    },
                    MetadataCapabilityResult {
                        capability: CAPABILITY_EXTERNAL_IDS,
                        has_data: !bundle.external_ids.provider_ids.is_empty(),
                    },
                    MetadataCapabilityResult {
                        capability: CAPABILITY_TRAILERS,
                        has_data: bundle.trailers.trailers.iter().any(|trailer| {
                            trailer.url.as_deref().is_some_and(|url| !url.is_empty())
                        }),
                    },
                ]);
                (
                    Some(bundle_images),
                    bundle.credits,
                    Some(bundle.external_ids),
                    bundle
                        .trailers
                        .trailers
                        .into_iter()
                        .filter_map(|trailer| trailer.url)
                        .collect(),
                )
            } else {
                let (images_response, credits_result, external_ids_result, trailers_result) = tokio::join!(
                    async {
                        if plan.needs_images {
                            let mut image_request =
                                crate::application::scraper::ScraperImageRequest::new(
                                    item_type,
                                    provider_id.clone(),
                                    "zh-CN",
                                );
                            image_request.original_language = image_original_language.clone();
                            scraper.images_generic(image_request).await.ok()
                        } else {
                            None
                        }
                    },
                    async {
                        if (plan.needs_credits || plan.needs_actor_profiles)
                            && matches!(
                                item_type,
                                crate::application::scraper::ScraperItemType::Movie
                                    | crate::application::scraper::ScraperItemType::Series
                            )
                        {
                            Some(
                                scraper
                                    .credits_generic(
                                        crate::application::scraper::ScraperGetRequest::new(
                                            item_type,
                                            provider_id.clone(),
                                            "zh-CN",
                                        ),
                                    )
                                    .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if plan.needs_external_ids && item_type == ScraperItemType::Movie {
                            Some(
                                scraper
                                    .external_ids_generic(ScraperGetRequest::new(
                                        item_type,
                                        provider_id.clone(),
                                        "zh-CN",
                                    ))
                                    .await,
                            )
                        } else {
                            None
                        }
                    },
                    async {
                        if plan.needs_trailers
                            && matches!(item_type, ScraperItemType::Movie | ScraperItemType::Series)
                        {
                            Some(
                                scraper
                                    .trailers_generic(ScraperGetRequest::new(
                                        item_type,
                                        provider_id.clone(),
                                        "zh-CN",
                                    ))
                                    .await,
                            )
                        } else {
                            None
                        }
                    }
                );
                let credits = match credits_result {
                    Some(Ok(value)) => {
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_CREDITS,
                            has_data: !value.cast.is_empty() || !value.crew.is_empty(),
                        });
                        value
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_CREDITS, error));
                        crate::application::scraper::ScraperCreditsResponse::default()
                    }
                    None => crate::application::scraper::ScraperCreditsResponse::default(),
                };
                let external_ids = match external_ids_result {
                    Some(Ok(value)) => {
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_EXTERNAL_IDS,
                            has_data: !value.provider_ids.is_empty(),
                        });
                        Some(value)
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_EXTERNAL_IDS, error));
                        None
                    }
                    None => None,
                };
                let trailers = match trailers_result {
                    Some(Ok(response)) => {
                        let trailers = response
                            .trailers
                            .into_iter()
                            .filter_map(|trailer| trailer.url)
                            .collect::<Vec<_>>();
                        capability_results.push(MetadataCapabilityResult {
                            capability: CAPABILITY_TRAILERS,
                            has_data: !trailers.is_empty(),
                        });
                        trailers
                    }
                    Some(Err(error)) => {
                        capability_failures.push((CAPABILITY_TRAILERS, error));
                        Vec::new()
                    }
                    None => Vec::new(),
                };
                (images_response, credits, external_ids, trailers)
            };
            let now = current_unix_timestamp();
            let mut transient_capability_failures = Vec::new();
            for (capability, error) in capability_failures {
                if capability_error_is_permanent(&error) {
                    capability_results.push(MetadataCapabilityResult {
                        capability,
                        has_data: false,
                    });
                } else {
                    transient_capability_failures.push(capability);
                }
            }
            if !capability_results.is_empty() || !transient_capability_failures.is_empty() {
                capability_writes.push(MetadataCapabilityWrite {
                    provider: scraper.provider_key().to_owned(),
                    provider_id: provider_id.clone(),
                    results: capability_results,
                    transient_failures: transient_capability_failures,
                    now,
                });
            }
            if plan.needs_images
                && images_response
                    .as_ref()
                    .is_some_and(|response| response.images.is_empty())
                && let Err(error) = self
                    .record_explicitly_unavailable_images(
                        item_id,
                        scraper,
                        &provider_id,
                        details
                            .as_ref()
                            .and_then(|value| value.poster_url.as_deref()),
                        details
                            .as_ref()
                            .and_then(|value| value.backdrop_url.as_deref()),
                    )
                    .await
            {
                self.record_capability_writes(item_id, &capability_writes)
                    .await?;
                return Err(error);
            }
            let actors = generic_candidate_actors(&credits.cast);
            let mut provider_ids = details
                .as_ref()
                .map(|value| value.provider_ids.clone())
                .unwrap_or_default();
            provider_ids
                .entry(scraper.provider_key().to_owned())
                .or_insert_with(|| provider_id.clone());
            if let Some(external_ids) = external_ids {
                provider_ids.extend(external_ids.provider_ids);
            }
            pending_candidates.push((
                CandidateMetadata {
                    title,
                    original_title: details
                        .as_ref()
                        .and_then(|value| value.original_title.clone())
                        .or(result.original_title),
                    overview: details
                        .as_ref()
                        .and_then(|value| value.overview.clone())
                        .or(result.overview),
                    tagline: details.as_ref().and_then(|value| value.tagline.clone()),
                    website: details.as_ref().and_then(|value| value.website.clone()),
                    release_date: details
                        .as_ref()
                        .and_then(|value| value.premiere_date.clone())
                        .or(result.premiere_date),
                    end_date: details.as_ref().and_then(|value| value.end_date.clone()),
                    status: details.as_ref().and_then(|value| value.status.clone()),
                    set_name: details.as_ref().and_then(|value| value.set_name.clone()),
                    set_id: details.as_ref().and_then(|value| value.set_id.clone()),
                    collection_name: details
                        .as_ref()
                        .and_then(|value| value.collection.as_ref()?.name.clone()),
                    collection_provider_id: details
                        .as_ref()
                        .and_then(|value| value.collection.as_ref()?.provider_id.clone()),
                    poster_url: details.as_ref().and_then(|value| value.poster_url.clone()),
                    backdrop_url: details
                        .as_ref()
                        .and_then(|value| value.backdrop_url.clone()),
                    production_year: details
                        .as_ref()
                        .and_then(|value| value.production_year)
                        .or(result.production_year),
                    rating: details
                        .as_ref()
                        .and_then(|value| value.rating)
                        .or(result.rating),
                    original_language: details
                        .as_ref()
                        .and_then(|value| value.original_language.clone())
                        .or(result.original_language),
                    runtime: details.as_ref().and_then(|value| value.runtime),
                    votes: details.as_ref().and_then(|value| value.votes),
                    certification: details
                        .as_ref()
                        .and_then(|value| value.certification.clone()),
                    countries: details
                        .as_ref()
                        .map(|value| value.countries.clone())
                        .unwrap_or_default(),
                    genres: details
                        .as_ref()
                        .map(|value| value.genres.clone())
                        .unwrap_or_default(),
                    studios: details
                        .as_ref()
                        .map(|value| value.studios.clone())
                        .unwrap_or_default(),
                    provider_ids,
                    directors: generic_candidate_crew(&credits.crew, CrewRole::Director),
                    writers: generic_candidate_crew(&credits.crew, CrewRole::Writer),
                    trailers,
                    provider,
                    provider_id,
                    images: images_response
                        .as_ref()
                        .map(|response| candidate_images_by_type(&response.images, item_type))
                        .unwrap_or_default(),
                    actors,
                    metadata_fetched: details.is_some(),
                    score: direct_provider_id.as_ref().map(|_| 100.0),
                },
                expires_at,
            ));
        }
        self.record_capability_writes(item_id, &capability_writes)
            .await?;
        self.store_candidates(item_id, current, pending_candidates)
            .await?;
        self.list_pending_after_search(item_id, current, reuse_current_snapshot, automatic_match)
            .await
    }

    /// Commits every candidate's capability rows in one transaction.
    ///
    /// The candidate loop collects `(provider, provider_id)` writes and calls this once, so a
    /// manual search of 20 results costs one metadata write transaction instead of one per
    /// result (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S1).
    async fn record_capability_writes(
        &self,
        item_id: &str,
        writes: &[MetadataCapabilityWrite<'_>],
    ) -> Result<(), MetadataCandidateError> {
        self.database
            .record_metadata_capability_writes(item_id, writes)
            .await
            .map_err(MetadataCandidateError::Storage)
    }

    async fn reuse_unexpired_automatic_candidates(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        scraper: &ScraperProvider,
        plan: MetadataRequestPlan,
    ) -> Result<Option<MetadataCandidatePage>, MetadataCandidateError> {
        let provider_key = provider_key_from_plugin_id(scraper.provider_key());
        let mut rows = self
            .database
            .list_unexpired_pending_metadata_candidates_for_item(item_id, &provider_key, 50)
            .await?;
        rows.retain(|row| provider_key_from_plugin_id(&row.provider) == provider_key);
        rows.truncate(2);
        if rows.is_empty() {
            return Ok(None);
        }
        let mut candidate_values = Vec::with_capacity(rows.len());
        if plan.needs_metadata {
            let item_type = match current.item_type.as_str() {
                "MOVIE" => ScraperItemType::Movie,
                "SERIES" => ScraperItemType::Series,
                _ => return Ok(None),
            };
            for row in &mut rows {
                let mut value =
                    serde_json::from_str::<Value>(&row.candidate_json).map_err(|error| {
                        MetadataCandidateError::InvalidCandidateJson(error.to_string())
                    })?;
                if !Self::candidate_metadata_was_fetched(&value) {
                    let details = scraper
                        .get_generic(ScraperGetRequest::new(
                            item_type,
                            row.provider_id.clone(),
                            "zh-CN",
                        ))
                        .await
                        .map_err(MetadataCandidateError::Scraper)?;
                    value = Self::merge_scraper_metadata_into_candidate(value, &details)?;
                    let candidate_json = serde_json::to_string(&value).map_err(|error| {
                        MetadataCandidateError::InvalidCandidateJson(error.to_string())
                    })?;
                    if !self
                        .database
                        .update_pending_metadata_candidate_json(item_id, &row.id, &candidate_json)
                        .await?
                    {
                        return Ok(None);
                    }
                    row.candidate_json = candidate_json;
                }
                candidate_values.push(Some(value));
            }
        }
        let items = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let candidate = candidate_values.get_mut(index).and_then(Option::take);
                match candidate {
                    Some(candidate) => Ok(candidate_view_with_value(row, Some(current), candidate)),
                    None => candidate_view(row, Some(current)),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let total = i64::try_from(items.len()).unwrap_or(i64::MAX);
        Ok(Some(MetadataCandidatePage {
            items,
            total,
            offset: 0,
            limit: 50,
        }))
    }

    fn candidate_metadata_was_fetched(candidate: &Value) -> bool {
        candidate
            .get("metadataFetched")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && candidate
                .get("metadataDetailsVersion")
                .and_then(Value::as_u64)
                .is_some_and(|version| version >= CANDIDATE_METADATA_DETAILS_VERSION)
    }

    fn merge_scraper_metadata_into_candidate(
        mut value: Value,
        details: &ScraperMetadata,
    ) -> Result<Value, MetadataCandidateError> {
        let mut provider_ids = candidate_provider_ids(&value)
            .map_err(|error| MetadataCandidateError::InvalidCandidateJson(error.to_string()))?;
        provider_ids.extend(details.provider_ids.clone());
        let object = value.as_object_mut().ok_or_else(|| {
            MetadataCandidateError::InvalidCandidateJson("candidate must be an object".to_owned())
        })?;

        macro_rules! set_optional {
            ($field:ident, $key:literal) => {
                if let Some(value) = details.$field.as_ref() {
                    object.insert($key.to_owned(), json!(value));
                }
            };
        }
        set_optional!(title, "title");
        set_optional!(original_title, "originalTitle");
        set_optional!(overview, "overview");
        set_optional!(tagline, "tagline");
        set_optional!(website, "website");
        set_optional!(production_year, "productionYear");
        set_optional!(rating, "rating");
        set_optional!(votes, "votes");
        set_optional!(runtime, "runtime");
        set_optional!(premiere_date, "premiereDate");
        set_optional!(original_language, "originalLanguage");
        set_optional!(end_date, "endDate");
        set_optional!(status, "status");
        set_optional!(set_name, "setName");
        set_optional!(set_id, "setId");
        set_optional!(poster_url, "posterUrl");
        set_optional!(backdrop_url, "backdropUrl");
        set_optional!(certification, "certification");
        if !details.genres.is_empty() {
            object.insert("genres".to_owned(), json!(details.genres));
        }
        if !details.countries.is_empty() {
            object.insert("countries".to_owned(), json!(details.countries));
        }
        if !details.studios.is_empty() {
            object.insert("studios".to_owned(), json!(details.studios));
        }
        object.insert("providerIds".to_owned(), json!(provider_ids));
        object.insert("metadataFetched".to_owned(), Value::Bool(true));
        object.insert(
            "metadataDetailsVersion".to_owned(),
            Value::from(CANDIDATE_METADATA_DETAILS_VERSION),
        );
        Ok(value)
    }

    async fn search_child_and_store(
        &self,
        item_id: &str,
        query: &str,
        year: Option<i32>,
        scraper: &ScraperProvider,
        context: CandidateSearchContext<'_>,
    ) -> Result<MetadataCandidatePage, MetadataCandidateError> {
        let CandidateSearchContext {
            current,
            plan,
            reuse_current_snapshot,
            automatic_match,
        } = context;
        let item_type = match current.item_type.as_str() {
            "SEASON" => ScraperItemType::Season,
            "EPISODE" => ScraperItemType::Episode,
            _ => return Err(MetadataCandidateError::InvalidSearch),
        };
        self.ensure_candidate_item_available(item_id, plan).await?;
        let season_number = current
            .season_number
            .and_then(|value| i32::try_from(value).ok())
            .filter(|value| (-1..=1000).contains(value))
            .ok_or(MetadataCandidateError::InvalidSearch)?;
        let episode_number = match item_type {
            ScraperItemType::Episode => Some(
                current
                    .episode_number
                    .and_then(|value| i32::try_from(value).ok())
                    .filter(|value| (0..=10000).contains(value))
                    .ok_or(MetadataCandidateError::InvalidSearch)?,
            ),
            ScraperItemType::Season => None,
            _ => None,
        };
        let raw_series_query = current
            .series_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(query.trim());
        let parsed = parse_media_name(raw_series_query, MediaKind::Series);
        let series_query = parsed
            .as_ref()
            .map(|value| value.title.as_str())
            .unwrap_or_else(|| raw_series_query.trim());
        let series_year = year.or_else(|| {
            current
                .series_production_year
                .and_then(|value| i32::try_from(value).ok())
        });
        if series_query.is_empty() || series_query.chars().count() > 128 {
            return Err(MetadataCandidateError::InvalidSearch);
        }
        if series_year.is_some_and(|value| !(1800..=2200).contains(&value)) {
            return Err(MetadataCandidateError::InvalidSearch);
        }

        let parents = self
            .parent_providers(current, scraper, series_query, series_year, automatic_match)
            .await?;
        if parents.is_empty() {
            if automatic_match {
                return Ok(empty_candidate_page());
            }
            return Err(MetadataCandidateError::Scraper(ScraperError::Provider(
                "series scraper returned no candidates".to_owned(),
            )));
        }
        let expires_at = candidate_expiry();
        let mut stored_candidates = Vec::with_capacity(parents.len());
        let mut last_error = None;
        for parent in parents {
            let request = match item_type {
                ScraperItemType::Season => {
                    ScraperGetRequest::for_season(&parent.provider_id, season_number, "zh-CN")
                }
                ScraperItemType::Episode => ScraperGetRequest::for_episode(
                    &parent.provider_id,
                    season_number,
                    episode_number.unwrap_or_default(),
                    "zh-CN",
                ),
                _ => continue,
            };
            let selected_child_provider_id = selected_scraper_provider_id(current, scraper);
            let metadata = if plan.needs_metadata || selected_child_provider_id.is_none() {
                match scraper.get_generic(request).await {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        last_error = Some(error.to_string());
                        continue;
                    }
                }
            } else {
                ScraperMetadata {
                    item_type: Some(item_type.as_str().to_owned()),
                    title: Some(current.title.clone()),
                    original_title: current.original_title.clone(),
                    overview: current.overview.clone(),
                    production_year: current
                        .production_year
                        .and_then(|value| i32::try_from(value).ok()),
                    premiere_date: current.premiere_date.clone(),
                    original_language: current.original_language.clone(),
                    provider_ids: current_provider_ids(current),
                    ..ScraperMetadata::default()
                }
            };
            let metadata_fetched = plan.needs_metadata || selected_child_provider_id.is_none();
            let Some(provider_id) = selected_child_provider_id
                .or_else(|| selected_metadata_provider_id(&metadata, &parent.provider))
            else {
                continue;
            };
            let images_response = if plan.needs_images {
                let mut image_request =
                    ScraperImageRequest::new(item_type, &parent.provider_id, "zh-CN");
                image_request.original_language = current
                    .original_language
                    .clone()
                    .or_else(|| metadata.original_language.clone());
                image_request.season_number = Some(season_number);
                image_request.episode_number = episode_number;
                scraper.images_generic(image_request).await.ok()
            } else {
                None
            };
            if images_response
                .as_ref()
                .is_some_and(|response| response.images.is_empty())
            {
                self.record_explicitly_unavailable_images(
                    item_id,
                    scraper,
                    &parent.provider_id,
                    metadata.poster_url.as_deref(),
                    metadata.backdrop_url.as_deref(),
                )
                .await?;
            }
            let images = images_response.unwrap_or_default();
            let title = metadata
                .title
                .clone()
                .or_else(|| metadata.original_title.clone())
                .unwrap_or_else(|| current.title.clone());
            let mut provider_ids = metadata.provider_ids;
            provider_ids
                .entry(parent.provider.clone())
                .or_insert_with(|| parent.provider_id.clone());
            stored_candidates.push((
                CandidateMetadata {
                    title,
                    original_title: metadata.original_title,
                    overview: metadata.overview,
                    release_date: metadata.premiere_date,
                    end_date: metadata.end_date,
                    status: metadata.status,
                    production_year: metadata.production_year,
                    rating: metadata.rating,
                    original_language: metadata.original_language,
                    tagline: metadata.tagline,
                    website: metadata.website,
                    set_name: metadata.set_name,
                    set_id: metadata.set_id,
                    collection_name: metadata
                        .collection
                        .as_ref()
                        .and_then(|collection| collection.name.clone()),
                    collection_provider_id: metadata
                        .collection
                        .as_ref()
                        .and_then(|collection| collection.provider_id.clone()),
                    poster_url: metadata.poster_url,
                    backdrop_url: metadata.backdrop_url,
                    runtime: metadata.runtime,
                    votes: metadata.votes,
                    certification: metadata.certification,
                    countries: metadata.countries,
                    genres: metadata.genres,
                    studios: metadata.studios,
                    provider_ids,
                    directors: Vec::new(),
                    writers: Vec::new(),
                    trailers: Vec::new(),
                    provider: parent.provider,
                    provider_id,
                    images: candidate_images_by_type(&images.images, item_type),
                    actors: Vec::new(),
                    metadata_fetched,
                    score: Some(parent.score),
                },
                expires_at,
            ));
        }
        if stored_candidates.is_empty() {
            return Err(MetadataCandidateError::Scraper(ScraperError::Provider(
                last_error.unwrap_or_else(|| "scraper returned no child metadata".to_owned()),
            )));
        }
        self.store_candidates(item_id, current, stored_candidates)
            .await?;
        self.list_pending_after_search(item_id, current, reuse_current_snapshot, automatic_match)
            .await
    }

    async fn parent_providers(
        &self,
        current: &StoredMediaMetadata,
        scraper: &ScraperProvider,
        series_query: &str,
        series_year: Option<i32>,
        allow_empty_result: bool,
    ) -> Result<Vec<ParentProvider>, MetadataCandidateError> {
        if let (Some(provider), Some(provider_id)) = (
            current.series_provider_name.as_deref(),
            current.series_provider_id.as_deref(),
        ) {
            return Ok(vec![ParentProvider {
                provider: provider.to_owned(),
                provider_id: provider_id.to_owned(),
                score: 100.0,
            }]);
        }
        if let Some(series_item_id) = current.series_item_id.as_deref() {
            let candidates = self
                .database
                .list_pending_metadata_candidates_for_item(series_item_id, None, 0, 20)
                .await?;
            // Keep each child bounded to one parent identity; alternatives remain on the series.
            if let Some(candidate) = candidates
                .into_iter()
                .max_by(|left, right| left.score.total_cmp(&right.score))
            {
                return Ok(vec![ParentProvider {
                    provider: candidate.provider,
                    provider_id: candidate.provider_id,
                    score: candidate.score,
                }]);
            }
        }
        let response = search_generic(
            scraper,
            ScraperItemType::Series,
            series_query,
            series_year,
            allow_empty_result,
        )
        .await
        .map_err(MetadataCandidateError::Scraper)?;
        let best = response
            .items
            .into_iter()
            .filter_map(|result| {
                let (provider, provider_id) = scraper.selected_provider_entry(&result)?;
                Some(ParentProvider {
                    provider: provider.to_owned(),
                    provider_id: provider_id.to_owned(),
                    score: metadata_match_score(
                        current.series_title.as_deref().unwrap_or(series_query),
                        current.series_production_year,
                        result.title.as_deref(),
                        result.original_title.as_deref(),
                        result.production_year,
                    ),
                })
            })
            .max_by(|left, right| left.score.total_cmp(&right.score));
        Ok(best.into_iter().collect())
    }

    async fn store_candidates(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        candidates: Vec<(CandidateMetadata, Option<i64>)>,
    ) -> Result<(), MetadataCandidateError> {
        let prepared = candidates
            .into_iter()
            .map(|(candidate, expires_at)| {
                let score = candidate.score.unwrap_or_else(|| {
                    metadata_match_score(
                        &current.title,
                        current.production_year,
                        Some(&candidate.title),
                        candidate.original_title.as_deref(),
                        candidate.production_year,
                    )
                });
                let provider = candidate.provider.clone();
                let provider_id = candidate.provider_id.clone();
                let candidate_json = json!({
                    "title": candidate.title,
                    "originalTitle": candidate.original_title,
                    "overview": candidate.overview,
                    "tagline": candidate.tagline,
                    "website": candidate.website,
                    "releaseDate": candidate.release_date,
                    "premiereDate": candidate.release_date,
                    "endDate": candidate.end_date,
                    "status": candidate.status,
                    "setName": candidate.set_name,
                    "setId": candidate.set_id,
                    "collectionName": candidate.collection_name,
                    "collectionProviderId": candidate.collection_provider_id,
                    "posterUrl": candidate.poster_url,
                    "backdropUrl": candidate.backdrop_url,
                    "productionYear": candidate.production_year,
                    "rating": candidate.rating,
                    "votes": candidate.votes,
                    "runtime": candidate.runtime,
                    "certification": candidate.certification,
                    "countries": candidate.countries,
                    "genres": candidate.genres,
                    "studios": candidate.studios,
                    "providerIds": candidate.provider_ids,
                    "directors": candidate.directors,
                    "writers": candidate.writers,
                    "trailers": candidate.trailers,
                    "originalLanguage": candidate.original_language,
                    "images": candidate.images,
                    "actors": candidate.actors,
                    "metadataFetched": candidate.metadata_fetched,
                    "metadataDetailsVersion": candidate
                        .metadata_fetched
                        .then_some(CANDIDATE_METADATA_DETAILS_VERSION),
                })
                .to_string();
                PreparedMetadataCandidate {
                    id: uuid::Uuid::now_v7().to_string(),
                    provider,
                    provider_id,
                    candidate_json,
                    score,
                    expires_at,
                }
            })
            .collect::<Vec<_>>();
        let inputs = prepared
            .iter()
            .map(|candidate| NewMetadataCandidate {
                id: &candidate.id,
                item_id,
                provider: &candidate.provider,
                provider_id: &candidate.provider_id,
                candidate_json: &candidate.candidate_json,
                score: candidate.score,
                expires_at: candidate.expires_at,
            })
            .collect::<Vec<_>>();
        self.database
            .insert_metadata_candidates(&inputs)
            .await
            .map_err(MetadataCandidateError::Storage)
    }

    async fn record_explicitly_unavailable_images(
        &self,
        item_id: &str,
        scraper: &ScraperProvider,
        provider_id: &str,
        poster_url: Option<&str>,
        backdrop_url: Option<&str>,
    ) -> Result<(), MetadataCandidateError> {
        let image_types = explicitly_unavailable_image_types(poster_url, backdrop_url);
        if image_types.is_empty() {
            return Ok(());
        }
        let sources = [
            scraper.plugin_id().unwrap_or(scraper.provider_key()),
            scraper.provider_key(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or_default();
        let mut candidate_keys = Vec::with_capacity(sources.len() * image_types.len());
        for source in &sources {
            for image_type in &image_types {
                candidate_keys.push((
                    *image_type,
                    image_no_candidate_key(source, image_type, provider_id),
                ));
            }
        }
        let unavailable = candidate_keys
            .iter()
            .map(|(image_type, candidate_key)| MetadataImageUnavailable {
                image_type,
                candidate_key,
            })
            .collect::<Vec<_>>();
        self.database
            .mark_metadata_images_unavailable(item_id, &unavailable, now)
            .await
            .map_err(MetadataCandidateError::Storage)
    }
}

/// Image types an empty typed-image response may mark as unavailable for good.
///
/// An empty `metadata.images` result only means the provider has no *typed* image entries. When
/// the same response's metadata payload still carries a poster or backdrop URL, that artwork is
/// not missing: the candidate keeps the URL and Lux downloads it as a fallback. Recording
/// `NO_IMAGE` for those types would drop the artwork and make every later fill-missing run skip
/// the item, because the missing image is treated as settled.
fn explicitly_unavailable_image_types(
    poster_url: Option<&str>,
    backdrop_url: Option<&str>,
) -> Vec<&'static str> {
    let has_poster = poster_url.is_some_and(|url| !url.trim().is_empty());
    let has_backdrop = backdrop_url.is_some_and(|url| !url.trim().is_empty());
    SCRAPER_IMAGE_TYPES
        .into_iter()
        .filter(|image_type| match *image_type {
            // `Primary` typed images feed both POSTER and DISC (DISC only as a fallback for an
            // item that has no disc artwork), so a poster URL covers both.
            "POSTER" | "DISC" => !has_poster,
            // `Backdrop` typed images feed FANART/THUMB/BANNER/ART/WALLPAPER.
            "FANART" | "THUMB" | "BANNER" | "ART" | "WALLPAPER" => !has_backdrop,
            _ => true,
        })
        .collect()
}

struct CandidateMetadata {
    title: String,
    original_title: Option<String>,
    overview: Option<String>,
    tagline: Option<String>,
    website: Option<String>,
    release_date: Option<String>,
    end_date: Option<String>,
    status: Option<String>,
    set_name: Option<String>,
    set_id: Option<String>,
    collection_name: Option<String>,
    collection_provider_id: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    production_year: Option<i32>,
    rating: Option<f64>,
    original_language: Option<String>,
    runtime: Option<i32>,
    votes: Option<i64>,
    certification: Option<String>,
    countries: Vec<String>,
    genres: Vec<String>,
    studios: Vec<String>,
    provider_ids: BTreeMap<String, String>,
    directors: Vec<MovieNfoCredit>,
    writers: Vec<MovieNfoCredit>,
    trailers: Vec<String>,
    provider: String,
    provider_id: String,
    images: BTreeMap<String, Vec<String>>,
    actors: Vec<ActorCredit>,
    metadata_fetched: bool,
    score: Option<f64>,
}

struct PreparedMetadataCandidate {
    id: String,
    provider: String,
    provider_id: String,
    candidate_json: String,
    score: f64,
    expires_at: Option<i64>,
}

#[derive(Clone, Copy)]
enum CandidateSearchMode {
    Manual,
    AutomaticReuse,
    AutomaticFresh,
}

struct CandidateSearchOptions<'a> {
    mode: CandidateSearchMode,
    plan: MetadataRequestPlan,
    current: Option<&'a StoredMediaMetadata>,
    explicit_provider_ids: Option<&'a BTreeMap<String, String>>,
}

struct CandidateSearchContext<'a> {
    current: &'a StoredMediaMetadata,
    plan: MetadataRequestPlan,
    reuse_current_snapshot: bool,
    automatic_match: bool,
}

struct ParentProvider {
    provider: String,
    provider_id: String,
    score: f64,
}

async fn search_generic(
    scraper: &ScraperProvider,
    item_type: crate::application::scraper::ScraperItemType,
    query: &str,
    year: Option<i32>,
    allow_empty_result: bool,
) -> Result<
    crate::application::scraper::ScraperSearchResponse,
    crate::application::scraper::ScraperError,
> {
    let terms = title_candidates(query);
    let years = match year {
        Some(year) => vec![Some(year), None],
        None => vec![None],
    };
    let mut last_empty_response = None;
    for search_year in years {
        for term in &terms {
            let response = scraper
                .search_generic(crate::application::scraper::ScraperSearchRequest::new(
                    item_type,
                    term,
                    search_year,
                    "zh-CN",
                ))
                .await?;
            if !response.items.is_empty() {
                return Ok(response);
            }
            last_empty_response = Some(response);
        }
    }
    if allow_empty_result {
        return Ok(last_empty_response.unwrap_or_default());
    }
    Err(crate::application::scraper::ScraperError::Provider(
        "scraper returned no candidates".to_owned(),
    ))
}

fn empty_candidate_page() -> MetadataCandidatePage {
    MetadataCandidatePage {
        items: Vec::new(),
        total: 0,
        offset: 0,
        limit: 50,
    }
}

fn candidate_expiry() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .and_then(|now| now.checked_add(24 * 60 * 60))
}

fn current_unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

fn capability_error_is_permanent(error: &ScraperError) -> bool {
    match error {
        ScraperError::UnsupportedCapability(_) => true,
        ScraperError::Provider(message) => {
            let message = message.to_ascii_lowercase();
            message.contains("not found") || message.contains("404")
        }
        _ => false,
    }
}

fn selected_metadata_provider_id(metadata: &ScraperMetadata, provider: &str) -> Option<String> {
    let short_provider = provider.rsplit(['.', ':', '/']).next().unwrap_or(provider);
    metadata
        .provider_id(provider)
        .or_else(|| {
            (short_provider != provider)
                .then(|| metadata.provider_id(short_provider))
                .flatten()
        })
        .map(str::to_owned)
}

fn current_provider_ids(current: &StoredMediaMetadata) -> BTreeMap<String, String> {
    current
        .provider_ids_json
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default()
}

fn insert_provider_id_if_missing(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) {
    if provider_ids
        .keys()
        .any(|key| key.eq_ignore_ascii_case(provider))
    {
        return;
    }
    provider_ids.insert(provider.to_ascii_lowercase(), provider_id.to_owned());
}

/// Candidate payloads carry the identity Lux resolved itself, so they win over any provider id
/// read from a sidecar NFO. Removing the old key before inserting also covers case variants such
/// as `Imdb` versus `imdb`.
fn replace_provider_id_with_candidate(
    provider_ids: &mut BTreeMap<String, String>,
    provider: &str,
    provider_id: &str,
) {
    let provider = provider.trim();
    let provider_id = provider_id.trim();
    if provider.is_empty() || provider_id.is_empty() {
        return;
    }
    provider_ids.retain(|key, _| !key.eq_ignore_ascii_case(provider));
    provider_ids.insert(provider.to_owned(), provider_id.to_owned());
}

fn image_attempt_identities(
    capability_identity: Option<&(String, String)>,
) -> Vec<(String, String)> {
    capability_identity
        .map(|(source, provider_id)| {
            vec![(provider_key_from_plugin_id(source), provider_id.clone())]
        })
        .unwrap_or_default()
}

fn selected_capability_identity(current: &StoredMediaMetadata) -> Option<(String, String)> {
    let provider = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())?
        .trim();
    let provider_ids = current_provider_ids(current);
    let provider_id = provider_id_for_key(&provider_ids, provider)?.trim();
    (!provider_id.is_empty()).then(|| (provider.to_owned(), provider_id.to_owned()))
}

fn capability_needs_request(
    states: &[StoredMetadataCapabilityAttempt],
    identity: Option<&(String, String)>,
    capability: &str,
) -> bool {
    let Some((provider, provider_id)) = identity else {
        return true;
    };
    let Some(state) = states.iter().find(|state| {
        state.capability.eq_ignore_ascii_case(capability)
            && state.provider_id == *provider_id
            && provider_key_from_plugin_id(&state.provider) == provider_key_from_plugin_id(provider)
    }) else {
        return true;
    };
    match state.status.as_str() {
        "AVAILABLE" | "UNAVAILABLE" => false,
        "FAILED" => state
            .next_retry_at
            .is_none_or(|retry_at| retry_at <= current_unix_timestamp()),
        _ => true,
    }
}

fn credits_capability_allows_actor_profiles(
    states: &[StoredMetadataCapabilityAttempt],
    identity: Option<&(String, String)>,
) -> bool {
    let Some((provider, provider_id)) = identity else {
        return true;
    };
    let Some(state) = states.iter().find(|state| {
        state.capability.eq_ignore_ascii_case(CAPABILITY_CREDITS)
            && state.provider_id == *provider_id
            && provider_key_from_plugin_id(&state.provider) == provider_key_from_plugin_id(provider)
    }) else {
        return true;
    };
    match state.status.as_str() {
        "UNAVAILABLE" => false,
        "FAILED" => state
            .next_retry_at
            .is_none_or(|retry_at| retry_at <= current_unix_timestamp()),
        _ => true,
    }
}

fn selected_scraper_provider_id(
    current: &StoredMediaMetadata,
    scraper: &ScraperProvider,
) -> Option<String> {
    let selected_scraper = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())
        .map(str::trim);
    if selected_scraper
        .is_some_and(|selected| !selected.is_empty() && !scraper.matches_scraper_id(selected))
    {
        return None;
    }
    let raw = current.provider_ids_json.as_deref()?;
    let provider_ids = serde_json::from_str::<BTreeMap<String, String>>(raw).ok()?;
    provider_id_for_key(&provider_ids, scraper.provider_key())
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.chars().count() <= 128
                && !value.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

fn metadata_match_score(
    current_title: &str,
    current_year: Option<i64>,
    candidate_title: Option<&str>,
    candidate_original_title: Option<&str>,
    candidate_year: Option<i32>,
) -> f64 {
    let current_normalized = crate::application::media_matching::normalize_title(current_title);
    let title_score = [candidate_title, candidate_original_title]
        .into_iter()
        .flatten()
        .map(crate::application::media_matching::normalize_title)
        .filter(|title| !title.is_empty())
        .map(|candidate_normalized| {
            title_similarity_score(&current_normalized, &candidate_normalized)
        })
        .max_by(f64::total_cmp)
        .unwrap_or(0.0);
    if title_score == 0.0 {
        return 0.0;
    }

    let year_score = match (
        current_year.and_then(|value| i32::try_from(value).ok()),
        candidate_year,
    ) {
        (Some(current), Some(candidate)) => match current.abs_diff(candidate) {
            0 => 30.0,
            1 => 20.0,
            2..=3 => 5.0,
            _ => -20.0,
        },
        _ => 0.0,
    };
    (title_score + year_score).max(0.0)
}

fn search_result_score(current: &StoredMediaMetadata, result: &ScraperSearchResult) -> f64 {
    metadata_match_score(
        &current.title,
        current.production_year,
        result.title.as_deref(),
        result.original_title.as_deref(),
        result.production_year,
    )
}

fn title_similarity_score(current: &str, candidate: &str) -> f64 {
    if current == candidate {
        return 65.0;
    }
    if candidate.contains(current) || current.contains(candidate) {
        return 45.0;
    }
    match similarity_percent(current, candidate) {
        90..=100 => 50.0,
        80..=89 => 35.0,
        _ => 0.0,
    }
}

fn similarity_percent(left: &str, right: &str) -> u8 {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    let max_length = left.len().max(right.len());
    if max_length == 0 {
        return 100;
    }
    let distance = levenshtein(&left, &right);
    let similarity = 100_usize.saturating_sub(distance.saturating_mul(100) / max_length);
    u8::try_from(similarity).unwrap_or(0)
}

fn levenshtein(left: &[char], right: &[char]) -> usize {
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (left_index, left_character) in left.iter().enumerate() {
        let mut current = vec![left_index + 1; right.len() + 1];
        for (right_index, right_character) in right.iter().enumerate() {
            current[right_index + 1] = if left_character == right_character {
                previous[right_index]
            } else {
                1 + previous[right_index]
                    .min(previous[right_index + 1])
                    .min(current[right_index])
            };
        }
        previous = current;
    }
    previous[right.len()]
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataCandidatePage {
    pub items: Vec<MetadataCandidateView>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataCandidateView {
    pub id: String,
    pub item_id: String,
    pub item_title: String,
    pub provider: String,
    pub provider_id: String,
    pub candidate: Value,
    pub score: f64,
    pub status: String,
    pub expires_at: Option<i64>,
    pub field_diffs: Vec<MetadataFieldDiff>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetadataFieldDiff {
    pub field: String,
    pub current: Value,
    pub candidate: Value,
    pub provenance: Option<String>,
}

/// One configured scraper that could not answer a candidate search.
#[derive(Debug)]
pub struct ScraperAttemptFailure {
    /// The configured scraper id (the plugin id when the plugin store resolved it).
    pub scraper_id: String,
    /// The plugin's display name when the host knows it, so the administrator can act on the right
    /// plugin instead of reading a raw id.
    pub label: Option<String>,
    pub cause: ScraperFailureCause,
}

#[derive(Debug)]
pub enum MetadataCandidateError {
    ItemNotFound,
    InvalidSearch,
    InvalidCandidateJson(String),
    /// A single scraper call failed before the caller aggregated per-source failures.
    Scraper(crate::application::scraper::ScraperError),
    /// Every configured scraper failed; each entry names the source and the stable cause.
    ScraperFailed(Vec<ScraperAttemptFailure>),
    /// The item has no usable online scraper: none is configured for the library, or the library
    /// fell back to the host's unconfigured placeholder.
    ScraperNotConfigured,
    /// Home video items never have an online metadata source.
    VideoItemUnsupported,
    Storage(StorageError),
}

impl fmt::Display for MetadataCandidateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemNotFound => formatter.write_str("media item not found"),
            Self::InvalidSearch => formatter.write_str("candidate search is too long"),
            Self::InvalidCandidateJson(error) => {
                write!(formatter, "candidate JSON is invalid: {error}")
            }
            Self::Scraper(error) => error.fmt(formatter),
            Self::ScraperFailed(failures) => {
                formatter.write_str("every configured scraper failed")?;
                for failure in failures {
                    let source = failure
                        .label
                        .as_deref()
                        .filter(|label| !label.trim().is_empty())
                        .unwrap_or(&failure.scraper_id);
                    write!(formatter, " [{source}: {}]", failure.cause)?;
                }
                Ok(())
            }
            Self::ScraperNotConfigured => {
                formatter.write_str("no usable metadata scraper is configured for the item")
            }
            Self::VideoItemUnsupported => {
                formatter.write_str("home video items have no online metadata source")
            }
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MetadataCandidateError {}

impl From<StorageError> for MetadataCandidateError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

fn candidate_image_targets(
    image_type: &str,
    item_type: ScraperItemType,
) -> &'static [&'static str] {
    match image_type {
        "Primary" | "Poster" | "POSTER" => &["POSTER", "DISC"],
        "Logo" | "LOGO" => &["LOGO"],
        "Backdrop" | "Fanart" | "FANART" if item_type == ScraperItemType::Episode => &["FANART"],
        "Backdrop" | "Fanart" | "FANART" => &["FANART", "THUMB", "BANNER", "ART", "WALLPAPER"],
        "Thumb" | "THUMB" if item_type == ScraperItemType::Episode => &["FANART"],
        "Thumb" | "THUMB" => &["THUMB"],
        "Banner" | "BANNER" => &["BANNER"],
        "Disc" | "DISC" => &["DISC"],
        "Art" | "ART" => &["ART"],
        "Wallpaper" | "WALLPAPER" => &["WALLPAPER"],
        _ => &[],
    }
}

fn candidate_image_entries(
    images: &[crate::application::scraper::ScraperImage],
    item_type: ScraperItemType,
) -> Vec<(&'static str, &str)> {
    let mut entries = Vec::new();
    for image in images {
        for image_type in candidate_image_targets(&image.image_type, item_type) {
            entries.push((*image_type, image.url.as_str()));
        }
    }
    entries
}

/// Candidate images grouped by the local image type they can fill. Every URL the
/// scraper returned is kept: the minimum width moved to the scraper plugin, so the width
/// the upstream reports no longer affects what is stored.
fn candidate_images_by_type(
    images: &[crate::application::scraper::ScraperImage],
    scraper_item_type: ScraperItemType,
) -> BTreeMap<String, Vec<String>> {
    let mut result = BTreeMap::<String, Vec<String>>::new();
    for (image_type, url) in candidate_image_entries(images, scraper_item_type) {
        result
            .entry(image_type.to_owned())
            .or_default()
            .push(url.to_owned());
    }
    result
}

/// `DISC` candidate URLs separated by where the candidate got them from.
#[derive(Default)]
struct CandidateDiscUrls {
    /// URLs an upstream `Disc` typed image supplied; they are tried first and keep the normal
    /// overwrite rules.
    explicit: Vec<String>,
    /// URLs that only reached `DISC` because a `Primary`/`Poster` typed image fills both types.
    /// They are the fallback for an item without disc artwork, used only when no explicit disc
    /// candidate produced an image.
    poster_fallback: Vec<String>,
}

/// Splits the stored `DISC` bucket into explicit disc artwork and poster-derived fallbacks.
///
/// `Primary`/`Poster` typed images are stored under both `POSTER` and `DISC`, so the candidate
/// map cannot tell the two apart by key alone: a poster URL appears in both buckets. The poster
/// bucket is the marker. Both lists are kept because the fallback is still needed when every
/// explicit disc URL fails.
fn candidate_disc_urls(images: &BTreeMap<String, Vec<String>>) -> CandidateDiscUrls {
    let poster_urls = images.get("POSTER").map(Vec::as_slice).unwrap_or_default();
    let mut urls = CandidateDiscUrls::default();
    for url in images.get("DISC").into_iter().flatten() {
        if poster_urls.iter().any(|poster| poster == url) {
            urls.poster_fallback.push(url.clone());
        } else {
            urls.explicit.push(url.clone());
        }
    }
    urls
}

fn generic_candidate_actors(
    cast: &[crate::application::scraper::ScraperActorCredit],
) -> Vec<ActorCredit> {
    cast.iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .filter_map(|member| {
            let id = member.provider_id.trim();
            if !id.is_empty() && !valid_person_id(id) {
                return None;
            }
            let name = member.name.as_deref()?.trim();
            (!name.is_empty()).then(|| ActorCredit {
                id: id.to_owned(),
                provider: None,
                identities: Vec::new(),
                name: name.to_owned(),
                character: member
                    .character
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                order: member.order,
                profile_url: member.profile_url.clone(),
                person: None,
            })
        })
        .collect()
}

async fn enrich_actor_metadata(scraper: &ScraperProvider, actors: &mut [ActorCredit]) {
    let requests = actors
        .iter()
        .take(MAX_ACTOR_DETAIL_FETCHES)
        .enumerate()
        .filter_map(|(index, actor)| {
            let provider_id = actor.id.trim();
            (!provider_id.is_empty()).then(|| (index, provider_id.to_owned()))
        })
        .collect::<Vec<_>>();
    let mut next_request = 0;
    let mut pending = JoinSet::new();
    while next_request < requests.len() || !pending.is_empty() {
        while next_request < requests.len() && pending.len() < ACTOR_METADATA_FETCH_CONCURRENCY {
            let (index, provider_id) = &requests[next_request];
            let index = *index;
            let scraper = scraper.clone();
            let provider_id = provider_id.clone();
            pending.spawn(async move {
                let request = ScraperGetRequest::new(ScraperItemType::Person, provider_id, "zh-CN");
                (index, scraper.get_generic(request).await.ok())
            });
            next_request += 1;
        }
        let Some(result) = pending.join_next().await else {
            break;
        };
        let Ok((index, Some(metadata))) = result else {
            continue;
        };
        let person = crate::application::people::PersonMetadata {
            biography: metadata.overview,
            birthday: metadata.birthday,
            deathday: metadata.deathday,
            known_for_department: metadata.known_for_department,
            place_of_birth: metadata.place_of_birth,
            provider_ids: std::collections::BTreeMap::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            production_locations: Vec::new(),
            premiere_date: None,
            production_year: None,
            taglines: Vec::new(),
        };
        if person.biography.is_some()
            || person.birthday.is_some()
            || person.deathday.is_some()
            || person.known_for_department.is_some()
            || person.place_of_birth.is_some()
        {
            actors[index].person = Some(person);
        }
    }
}

#[derive(Clone, Copy)]
enum CrewRole {
    Director,
    Writer,
}

fn generic_candidate_crew(
    crew: &[crate::application::scraper::ScraperCrewCredit],
    role: CrewRole,
) -> Vec<MovieNfoCredit> {
    crew.iter()
        .filter(|credit| {
            let department = credit.department.as_deref().unwrap_or_default();
            let job = credit.job.as_deref().unwrap_or_default();
            match role {
                CrewRole::Director => {
                    department.eq_ignore_ascii_case("Directing")
                        && job.eq_ignore_ascii_case("Director")
                }
                CrewRole::Writer => {
                    department.eq_ignore_ascii_case("Writing")
                        && matches!(
                            job.to_ascii_lowercase().as_str(),
                            "writer" | "screenplay" | "story" | "author"
                        )
                }
            }
        })
        .filter_map(|credit| {
            let id = credit.provider_id.trim();
            let name = credit.name.as_deref()?.trim();
            (valid_person_id(id) && !name.is_empty()).then(|| MovieNfoCredit {
                provider_id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect()
}

fn valid_person_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataSelectionMode {
    FillMissing,
    RefreshUnlocked,
}

impl MetadataSelectionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FillMissing => "fillMissing",
            Self::RefreshUnlocked => "refreshUnlocked",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataSelectionReport {
    pub item_id: String,
    pub candidate_id: String,
    pub mode: MetadataSelectionMode,
    pub status: &'static str,
    pub image_types: Vec<&'static str>,
    pub actor_count: usize,
}

/// Optional selection inputs a caller may already hold.
///
/// Bundles the two optional arguments of the `select_*` entry points so they stay within the
/// argument-count budget.
#[derive(Clone, Copy, Default)]
pub(crate) struct SelectionInputs<'a> {
    pub(crate) image_policy: Option<ImageSelectionPolicy>,
    /// The caller's item snapshot, when nothing has rewritten the row since it was read
    /// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M8).
    pub(crate) current: Option<&'a StoredMediaMetadata>,
}

struct MetadataSelectionOptions<'a> {
    keep_pending: bool,
    scraper_id: Option<&'a str>,
    supplemental: bool,
    preserve_identity: bool,
    image_policy: Option<ImageSelectionPolicy>,
    /// The caller's snapshot of the item, when it can prove nothing rewrote the row since.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M8: selection re-read the same
    /// `media_items` row (wide projection, NFO cache columns) the caller already held.
    current: Option<&'a StoredMediaMetadata>,
}

#[derive(Clone)]
pub struct MetadataSelectionService {
    database: Database,
    nfo: NfoWriteService,
    images: ImageWriteService,
    people: crate::application::people::PeopleService,
    resources: ResourceMetrics,
    home: Option<HomeService>,
}

impl MetadataSelectionService {
    pub fn new(database: Database, images: ImageWriteService) -> Self {
        Self::with_config_dir(database, images, std::path::PathBuf::from("./config"))
    }

    pub fn with_config_dir(
        database: Database,
        images: ImageWriteService,
        config_dir: std::path::PathBuf,
    ) -> Self {
        Self {
            nfo: NfoWriteService::new_with_config_dir(database.clone(), config_dir.clone()),
            database: database.clone(),
            images,
            people: crate::application::people::PeopleService::new(config_dir)
                .with_database(database.clone()),
            resources: ResourceMetrics::new(),
            home: None,
        }
    }

    pub fn with_people(mut self, people: crate::application::people::PeopleService) -> Self {
        self.people = people;
        self
    }

    pub(crate) fn with_home(mut self, home: HomeService) -> Self {
        self.home = Some(home);
        self
    }

    pub(crate) fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.images = self.images.clone().with_resource_metrics(resources.clone());
        self.resources = resources;
        self
    }

    pub(crate) async fn fill_missing_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        prefetched_attempts: Option<&MetadataAttemptHistory>,
    ) -> Result<FillMissingRequestPlan, MetadataSelectionError> {
        let (_, requestable, actual_missing_image_mask) = self
            .fill_missing_request_plans_for_current(
                item_id,
                current,
                MetadataAttemptMode::RespectRetryState,
                prefetched_attempts,
            )
            .await?;
        Ok(FillMissingRequestPlan {
            requestable,
            actual_missing_image_mask,
        })
    }

    pub(crate) async fn fallback_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
    ) -> Result<MetadataRequestPlan, MetadataSelectionError> {
        let (actual_plan, _, _) = self
            .fill_missing_request_plans_for_current(
                item_id,
                current,
                MetadataAttemptMode::IgnoreRetryState,
                None,
            )
            .await?;
        Ok(actual_plan)
    }

    pub(crate) async fn local_metadata_completeness_plans(
        &self,
        items: &[(&str, &StoredMediaMetadata)],
    ) -> Result<HashMap<String, Option<LocalMetadataCompletenessPlan>>, MetadataSelectionError>
    {
        let supported_items = items
            .iter()
            .filter(|(_, current)| fill_missing_fields(&current.item_type).is_some())
            .collect::<Vec<_>>();
        if supported_items.is_empty() {
            return Ok(items
                .iter()
                .map(|(item_id, _)| ((*item_id).to_owned(), None))
                .collect());
        }
        let item_ids = supported_items
            .iter()
            .map(|(item_id, _)| (*item_id).to_owned())
            .collect::<Vec<_>>();
        let strategies = self
            .database
            .list_item_media_strategy_settings_by_ids(&item_ids)
            .await?;
        let indexed_images = self.database.list_item_images_by_ids(&item_ids).await?;
        let writeback_contexts = self
            .database
            .list_media_item_writeback_contexts_by_ids(&item_ids)
            .await?;

        let mut actual_plans = Vec::with_capacity(supported_items.len());
        let mut attempt_item_ids = Vec::new();
        let page_caches = LocalCompletenessPlanningCaches::new(
            supported_items
                .iter()
                .map(|(item_id, _)| (*item_id).to_owned()),
        );
        for (chunk_index, supported_chunk) in supported_items
            .chunks(COMPLETENESS_PLAN_ITEM_CONCURRENCY)
            .enumerate()
        {
            let chunk_start = chunk_index * COMPLETENESS_PLAN_ITEM_CONCURRENCY;
            let mut planning_tasks = Vec::with_capacity(supported_chunk.len());
            for (chunk_offset, supported_item) in supported_chunk.iter().enumerate() {
                let index = chunk_start + chunk_offset;
                let (item_id, current) = **supported_item;
                let Some((library_strategy, global_strategy)) = strategies.get(item_id) else {
                    return Err(MetadataSelectionError::ItemNotFound);
                };
                let image_policy = ImageSelectionPolicy::from_json(
                    library_strategy.as_deref(),
                    global_strategy.as_deref(),
                );
                let image_types = image_policy.enabled_types_for_item_type(&current.item_type);
                let indexed_item_images = indexed_images.get(item_id).cloned().unwrap_or_default();
                let writeback_context = writeback_contexts
                    .get(item_id)
                    .cloned()
                    .ok_or(MetadataSelectionError::ItemNotFound)?;
                let item_id = item_id.to_owned();
                let current = (*current).clone();
                let page_caches = page_caches.clone();
                let service = self.clone();
                let task: CompletenessPlanTask<Result<_, MetadataSelectionError>> =
                    Box::pin(async move {
                        let local_image_types = service
                            .images
                            .local_image_types_with_indexed_images_and_context(
                                &item_id,
                                &image_types,
                                image_policy
                                    .thumbnail_scraping_mode_for_item_type(&current.item_type)
                                    .prefers_screenshots(),
                                &indexed_item_images,
                                &writeback_context,
                            )
                            .await?;
                        let actual_missing_image_mask =
                            missing_image_mask(&image_types, &local_image_types);
                        let (actual_plan, capability_identity, actor_profile_retry_after) = service
                            .actual_request_plan_for_current(
                                &item_id,
                                &current,
                                image_policy,
                                actual_missing_image_mask,
                                Some(&writeback_context),
                                Some(page_caches),
                            )
                            .await?;
                        let should_read_attempt_state = capability_identity.is_some()
                            && automatic_fill_missing_plan_has_work(actual_plan);
                        Ok((
                            item_id,
                            image_types,
                            actual_plan,
                            capability_identity,
                            actor_profile_retry_after,
                            should_read_attempt_state,
                        ))
                    });
                planning_tasks.push((index, task));
            }
            let chunk_plans = run_bounded_completeness_plan_tasks(planning_tasks)
                .await
                .map_err(|_| {
                    MetadataSelectionError::InvalidCandidate(
                        "local completeness planning task failed".to_owned(),
                    )
                })?
                .into_iter()
                .map(|(index, result)| result.map(|plan| (index, plan)))
                .collect::<Result<Vec<_>, _>>()?;
            actual_plans.extend(chunk_plans);
        }
        attempt_item_ids.extend(
            actual_plans
                .iter()
                .filter(|(_, (_, _, _, _, _, should_read_attempt_state))| {
                    *should_read_attempt_state
                })
                .map(|(_, (item_id, _, _, _, _, _))| item_id.clone()),
        );

        let attempts = self
            .database
            .list_metadata_attempts_by_item_ids(&attempt_item_ids)
            .await?;
        let mut plans = HashMap::with_capacity(items.len());
        for (
            index,
            (
                item_id,
                image_types,
                actual_plan,
                capability_identity,
                actor_profile_retry_after,
                should_read_attempt_state,
            ),
        ) in actual_plans
        {
            let (_, current) = **supported_items
                .get(index)
                .ok_or(MetadataSelectionError::ItemNotFound)?;
            let attempt_state = should_read_attempt_state
                .then(|| attempts.get(&item_id))
                .flatten();
            let requestable_plan = requestable_metadata_plan(
                actual_plan,
                &image_types,
                capability_identity.as_ref(),
                attempt_state,
                actor_profile_retry_after,
            );
            plans.insert(
                item_id.clone(),
                local_metadata_completeness_plan(&item_id, current, actual_plan, requestable_plan),
            );
        }
        for (item_id, _current) in items {
            plans.entry((*item_id).to_owned()).or_insert_with(|| None);
        }
        Ok(plans)
    }

    async fn actual_request_plan_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        image_policy: ImageSelectionPolicy,
        actual_missing_image_mask: u16,
        writeback_context: Option<&crate::storage::StoredMediaWritebackContext>,
        page_caches: Option<LocalCompletenessPlanningCaches>,
    ) -> Result<(MetadataRequestPlan, Option<(String, String)>, Option<i64>), MetadataSelectionError>
    {
        let details = current
            .nfo_metadata_json
            .as_deref()
            .and_then(local_nfo_details_from_cache_json);
        let details = if details.is_some() {
            details
        } else if let (Some(page_caches), Some(context)) = (page_caches.as_ref(), writeback_context)
        {
            self.nfo
                .read_item_projection_with_writeback_context_cached(
                    current.season_number,
                    context,
                    &page_caches.nfo_projection,
                )
                .await?
                .0
                .map(|projection| projection.details)
        } else if let Some(context) = writeback_context {
            self.nfo
                .read_item_projection_with_writeback_context(current.season_number, context)
                .await?
                .map(|projection| projection.details)
        } else {
            self.nfo
                .read_item_projection(item_id)
                .await?
                .map(|projection| projection.details)
        };
        let (credits_missing, actor_profiles_missing, actor_profile_retry_after) =
            match current.item_type.as_str() {
                "MOVIE" | "SERIES" => {
                    let relation_state = if let Some(page_caches) = page_caches.as_ref() {
                        self.people
                            .item_actor_relation_state_with_page_cache(
                                item_id,
                                &page_caches.actor_relation,
                            )
                            .await?
                            .0
                    } else {
                        self.people.item_actor_relation_state(item_id).await?
                    };
                    let credits_missing = !credits_need_actor_relation_check(details.as_ref())
                        || !relation_state.exists;
                    (
                        credits_missing,
                        relation_state.missing_profile_images,
                        relation_state.profile_sync_retry_after,
                    )
                }
                _ => (false, false, None),
            };
        let mut actual_plan = metadata_request_plan(
            current,
            actual_missing_image_mask != 0,
            credits_missing,
            details.as_ref(),
        );
        actual_plan.needs_actor_profiles = actor_profiles_missing;
        actual_plan.image_policy = Some(image_policy);
        actual_plan.missing_image_mask = actual_missing_image_mask;
        if !has_selected_provider_id(current) {
            actual_plan.needs_metadata = true;
        }
        Ok((
            actual_plan,
            selected_capability_identity(current),
            actor_profile_retry_after,
        ))
    }

    pub(crate) async fn supplemental_request_plan(
        &self,
        item_id: &str,
    ) -> Result<MetadataRequestPlan, MetadataSelectionError> {
        let image_policy = self.image_selection_policy(item_id).await?;
        Ok(MetadataRequestPlan {
            image_policy: Some(image_policy),
            ..MetadataRequestPlan::full()
        })
    }

    pub(crate) fn should_schedule_thumbnail_scraper_retry(
        request_plan: FillMissingRequestPlan,
    ) -> bool {
        let Some(image_policy) = request_plan.requestable.image_policy else {
            return false;
        };
        if image_policy.thumbnail_scraping_mode != ThumbnailScrapingMode::ScraperFirst {
            return false;
        }
        let mut thumbnail_mask = 0_u16;
        for image_type in image_policy
            .enabled_types()
            .filter(|image_type| matches!(*image_type, "POSTER" | "THUMB"))
        {
            if let Some(index) = SCRAPER_IMAGE_TYPES
                .iter()
                .position(|candidate| *candidate == image_type)
            {
                thumbnail_mask |= 1_u16 << index;
            }
        }
        request_plan.actual_missing_image_mask & thumbnail_mask != 0
    }

    async fn fill_missing_request_plans_for_current(
        &self,
        item_id: &str,
        current: &StoredMediaMetadata,
        attempt_mode: MetadataAttemptMode,
        prefetched_attempts: Option<&MetadataAttemptHistory>,
    ) -> Result<(MetadataRequestPlan, MetadataRequestPlan, u16), MetadataSelectionError> {
        if fill_missing_fields(&current.item_type).is_none() {
            return Ok((MetadataRequestPlan::full(), MetadataRequestPlan::full(), 0));
        }
        let image_policy = self.image_selection_policy(item_id).await?;
        let image_types = image_policy.enabled_types_for_item_type(&current.item_type);
        let local_image_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(&current.item_type)
            .prefers_screenshots()
        {
            self.images
                .local_image_types_including_fallback(item_id, &image_types)
                .await?
        } else {
            self.images.local_image_types(item_id, &image_types).await?
        };
        let actual_missing_image_mask = missing_image_mask(&image_types, &local_image_types);
        let (actual_plan, selected_identity, actor_profile_retry_after) = self
            .actual_request_plan_for_current(
                item_id,
                current,
                image_policy,
                actual_missing_image_mask,
                None,
                None,
            )
            .await?;
        let capability_identity = matches!(attempt_mode, MetadataAttemptMode::RespectRetryState)
            .then_some(selected_identity)
            .flatten();
        let actor_profile_retry_after =
            matches!(attempt_mode, MetadataAttemptMode::RespectRetryState)
                .then_some(actor_profile_retry_after)
                .flatten();
        // Retry history only affects work that is actually missing and has a
        // confirmed provider identity. Backups use actual missing data only.
        let should_read_attempt_state =
            capability_identity.is_some() && metadata_request_plan_has_work(actual_plan);
        // A claim batch already read this item's history (audit S4); that snapshot is taken before
        // the item's first search, so it is the state the single-item read would have returned here.
        // Later reads must not reuse it -- the item's own attempts changed by then.
        let read_attempts;
        let attempts: Option<&MetadataAttemptHistory> = if !should_read_attempt_state {
            None
        } else if let Some(prefetched_attempts) = prefetched_attempts {
            Some(prefetched_attempts)
        } else {
            read_attempts = self.database.list_metadata_attempts(item_id).await?;
            Some(&read_attempts)
        };
        let requestable_plan = requestable_metadata_plan(
            actual_plan,
            &image_types,
            capability_identity.as_ref(),
            attempts,
            actor_profile_retry_after,
        );
        Ok((actual_plan, requestable_plan, actual_missing_image_mask))
    }

    pub async fn select(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id: None,
                supplemental: false,
                preserve_identity: false,
                image_policy: None,
                current: None,
            },
        )
        .await
    }

    pub async fn select_with_scraper(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_with_scraper_and_policy(
            item_id,
            candidate_id,
            mode,
            scraper_id,
            supplemental,
            SelectionInputs::default(),
        )
        .await
    }

    pub(crate) async fn select_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id,
                supplemental,
                preserve_identity: false,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    pub(crate) async fn select_for_review_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        scraper_id: Option<&str>,
        supplemental: bool,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: true,
                scraper_id,
                supplemental,
                preserve_identity: false,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    pub async fn select_for_review(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            mode,
            MetadataSelectionOptions {
                keep_pending: true,
                scraper_id: None,
                supplemental: false,
                preserve_identity: false,
                image_policy: None,
                current: None,
            },
        )
        .await
    }

    pub(crate) async fn enrich_selected_actors(
        &self,
        item_id: &str,
        candidate_id: &str,
        scraper: &ScraperProvider,
    ) -> Result<usize, MetadataSelectionError> {
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        let mut actors = candidate_actor_credits(&candidate.candidate_json)?;
        if actors.is_empty() {
            return Ok(0);
        }
        enrich_actor_metadata(scraper, &mut actors).await;
        for actor in &mut actors {
            if actor.provider.is_none() && !actor.id.trim().is_empty() {
                actor.provider = Some(candidate.provider.to_ascii_lowercase());
            }
        }
        self.people
            .update_item_actor_metadata(item_id, &candidate.provider, &actors)
            .await
            .map_err(MetadataSelectionError::People)
    }

    pub async fn confirm_best_pending(
        &self,
        item_id: &str,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        let candidate = self
            .database
            .find_best_pending_metadata_candidate(item_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        self.select(item_id, &candidate.id, MetadataSelectionMode::FillMissing)
            .await
    }

    pub(crate) async fn select_fallback_with_scraper_and_policy(
        &self,
        item_id: &str,
        candidate_id: &str,
        scraper_id: &str,
        inputs: SelectionInputs<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        self.select_internal(
            item_id,
            candidate_id,
            MetadataSelectionMode::FillMissing,
            MetadataSelectionOptions {
                keep_pending: false,
                scraper_id: Some(scraper_id),
                supplemental: false,
                preserve_identity: true,
                image_policy: inputs.image_policy,
                current: inputs.current,
            },
        )
        .await
    }

    async fn select_internal(
        &self,
        item_id: &str,
        candidate_id: &str,
        mode: MetadataSelectionMode,
        options: MetadataSelectionOptions<'_>,
    ) -> Result<MetadataSelectionReport, MetadataSelectionError> {
        let _selection_guard = acquire_metadata_selection_lock(item_id).await;
        let fetched_current;
        let current = match options.current {
            Some(current) => current,
            None => {
                fetched_current = self
                    .database
                    .find_media_item_metadata(item_id)
                    .await?
                    .ok_or(MetadataSelectionError::ItemNotFound)?;
                &fetched_current
            }
        };
        let candidate = self
            .database
            .find_metadata_candidate(item_id, candidate_id)
            .await?
            .ok_or(MetadataSelectionError::CandidateNotFound)?;
        if candidate.status != "PENDING" {
            return Err(MetadataSelectionError::CandidateNotPending(
                candidate.status,
            ));
        }
        let mut payload = candidate_payload(&candidate)?;
        let collection_reference = (current.item_type == "MOVIE")
            .then(|| {
                let current_provider_ids = current_provider_ids(current);
                let (movie_provider, movie_provider_id) = if options.preserve_identity {
                    Some((
                        candidate.provider.as_str(),
                        provider_id_for_key(&current_provider_ids, &candidate.provider)?,
                    ))
                } else if options.supplemental {
                    Some((
                        candidate.provider.as_str(),
                        provider_id_for_key(&current_provider_ids, &candidate.provider)
                            .unwrap_or(candidate.provider.as_str()),
                    ))
                } else {
                    Some((candidate.provider.as_str(), candidate.provider_id.as_str()))
                }?;
                crate::storage::GlobalMovieCollectionReference::from_scraper(
                    movie_provider,
                    movie_provider_id,
                    payload
                        .movie_nfo
                        .set_id
                        .as_deref()
                        .or(payload.collection_provider_id.as_deref()),
                    payload
                        .movie_nfo
                        .set_name
                        .as_deref()
                        .or(payload.collection_name.as_deref()),
                    payload
                        .metadata
                        .production_year
                        .map(i64::from)
                        .or(current.production_year),
                )
            })
            .flatten();
        let candidate_provider = candidate.provider.trim().to_ascii_lowercase();
        for actor in &mut payload.actors {
            if actor.provider.is_none() && !actor.id.trim().is_empty() {
                actor.provider = Some(candidate_provider.clone());
            }
        }
        let candidate_supplied_actors = !payload.actors.is_empty();
        payload.movie_nfo.actors = payload.actors.clone();
        if matches!(mode, MetadataSelectionMode::FillMissing) || options.supplemental {
            let projection = self.nfo.read_item_projection(item_id).await?;
            merge_supplemental_movie_nfo(
                &mut payload.movie_nfo,
                projection.as_ref(),
                options.supplemental,
            );
            payload.actors = payload.movie_nfo.actors.clone();
            payload.end_date = payload.movie_nfo.last_air_date.clone();
            if options.supplemental {
                preserve_supplemental_scalar_values(&mut payload, current);
            }
        }
        let image_source = options.scraper_id.unwrap_or(candidate.provider.as_str());
        let image_policy = match options.image_policy {
            Some(image_policy) => image_policy,
            None => self.image_selection_policy(item_id).await?,
        };
        let mut state = metadata_state(current);
        let metadata_candidate = MetadataCandidate {
            source: MetadataSource::ScraperLocalized,
            metadata: payload.metadata.clone(),
        };
        let application_mode = if options.supplemental || options.preserve_identity {
            MetadataSelectionMode::FillMissing
        } else {
            mode
        };
        match application_mode {
            MetadataSelectionMode::FillMissing => state.apply_fill_missing(&metadata_candidate),
            MetadataSelectionMode::RefreshUnlocked => {
                state.apply_refresh_unlocked(&metadata_candidate)
            }
        }
        let mut movie_nfo = payload.movie_nfo.clone();
        movie_nfo.base = state.metadata.clone();
        let image_types = self
            .write_selected_images(
                item_id,
                &payload,
                image_policy,
                SelectedImageWrite {
                    item_type: &current.item_type,
                    source: image_source,
                    mode: application_mode,
                    supplemental: options.supplemental,
                },
            )
            .await?;
        let screenshot_fallback_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(&current.item_type)
            .prefers_screenshots()
        {
            self.images
                .fallback_image_types(item_id, &["POSTER", "THUMB"])
                .await?
        } else {
            BTreeSet::new()
        };
        let has_primary_artwork = image_types
            .iter()
            .any(|image_type| matches!(*image_type, "POSTER" | "THUMB"))
            || !screenshot_fallback_types.is_empty()
            || self.images.has_local_image(item_id, "POSTER").await?
            || self.images.has_local_image(item_id, "THUMB").await?;
        // An empty credits response means the provider did not supply cast data;
        // avoid rewriting the persisted relation (and its database index) on
        // every fill-missing refresh. Existing local/NFO credits remain intact.
        // Full refresh keeps its replacement semantics for an explicit empty
        // credits result.
        let actor_count = if payload.actors.is_empty()
            && matches!(application_mode, MetadataSelectionMode::FillMissing)
        {
            0
        } else {
            self.people
                .persist_item_actors_with_profile_sync(
                    item_id,
                    &candidate.provider,
                    &payload.actors,
                    candidate_supplied_actors,
                )
                .await?
        };
        let nfo_started = std::time::Instant::now();
        let nfo_report = match match current.item_type.as_str() {
            "MOVIE" => self.nfo.write_item_movie_nfo(item_id, &movie_nfo).await,
            "SERIES" => self.nfo.write_item_series_nfo(item_id, &movie_nfo).await,
            _ => self.nfo.write_item_nfo(item_id, &state.metadata).await,
        } {
            Ok(report) => Some(report),
            // Items without a sidecar NFO directory (such as a root-level series or an item with
            // no active local source) still persist their database metadata without failing.
            Err(NfoWriteError::ItemNotFound) => None,
            Err(error) => return Err(MetadataSelectionError::Nfo(error)),
        };
        self.resources
            .record_metadata_stage("nfo_write", nfo_started.elapsed());
        let mut provider_ids = current_provider_ids(current);
        if options.supplemental || options.preserve_identity {
            for (provider, provider_id) in &movie_nfo.provider_ids {
                insert_provider_id_if_missing(&mut provider_ids, provider, provider_id);
            }
            insert_provider_id_if_missing(
                &mut provider_ids,
                &candidate.provider,
                &candidate.provider_id,
            );
        } else {
            // The candidate payload carries the identity Lux resolved itself. Replace stale
            // provider ids that came from a sidecar NFO with the same provider namespace instead
            // of keeping both: a leftover IMDb/TVDB id from another film would otherwise feed the
            // automatic merge with a false identity key.
            for (provider, provider_id) in &movie_nfo.provider_ids {
                replace_provider_id_with_candidate(&mut provider_ids, provider, provider_id);
            }
            replace_provider_id_with_candidate(
                &mut provider_ids,
                &candidate.provider,
                &candidate.provider_id,
            );
        }
        let provider_ids_json = serde_json::to_string(&provider_ids)
            .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
        let metadata_fingerprint = nfo_report
            .as_ref()
            .map(|report| report.fingerprint.as_slice())
            .unwrap_or_else(|| current.metadata_fingerprint.as_deref().unwrap_or(&[]));
        let update = SelectedMetadataUpdate {
            item_id,
            candidate_id,
            title: state.metadata.title.as_deref().unwrap_or(&current.title),
            original_title: state.metadata.original_title.as_deref(),
            overview: state.metadata.overview.as_deref(),
            production_year: state.metadata.production_year.map(i64::from),
            premiere_date: payload.premiere_date.as_deref(),
            last_air_date: payload.end_date.as_deref(),
            status: payload.status.as_deref(),
            original_language: payload.original_language.as_deref(),
            rating: payload.rating,
            rating_source: payload.rating.as_ref().map(|_| candidate.provider.as_str()),
            provider_ids_json: &provider_ids_json,
            metadata_scraper_id: (!options.supplemental
                && !options.preserve_identity
                && !options.keep_pending)
                .then_some(options.scraper_id)
                .flatten(),
            metadata_fingerprint,
            provenance_json: &state.provenance_json(),
            locked_fields_json: &state.locked_fields_json(),
            poster_fallback_required: !has_primary_artwork,
            keep_pending: options.keep_pending,
        };
        let nfo_details_json = matches!(current.item_type.as_str(), "MOVIE" | "SERIES")
            .then(|| selected_nfo_details(current, &movie_nfo))
            .map(|details| {
                serde_json::to_string(&details)
                    .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))
            })
            .transpose()?;
        let content_fingerprint = nfo_report
            .as_ref()
            .map(|report| report.content_fingerprint.as_slice());
        let selected = if let Some(nfo_details_json) = nfo_details_json.as_deref() {
            self.database
                .select_metadata_candidate_with_nfo_cache_and_collection_reference(
                    update,
                    collection_reference.as_ref(),
                    nfo_details_json,
                    content_fingerprint,
                )
                .await?
        } else {
            self.database
                .select_metadata_candidate_with_collection_reference(
                    update,
                    collection_reference.as_ref(),
                )
                .await?
        };
        if !selected {
            return Err(MetadataSelectionError::CandidateNotPending(
                "CONCURRENTLY_SELECTED".to_owned(),
            ));
        }
        if let Some(home) = &self.home {
            home.invalidate_directory();
        }
        Ok(MetadataSelectionReport {
            item_id: item_id.to_owned(),
            candidate_id: candidate_id.to_owned(),
            mode,
            status: if options.keep_pending {
                "PENDING"
            } else {
                "ONLINE_CONFIRMED"
            },
            image_types,
            actor_count,
        })
    }

    async fn write_selected_images(
        &self,
        item_id: &str,
        payload: &CandidatePayload,
        image_policy: ImageSelectionPolicy,
        context: SelectedImageWrite<'_>,
    ) -> Result<Vec<&'static str>, MetadataSelectionError> {
        let SelectedImageWrite {
            item_type,
            source,
            mode,
            supplemental,
        } = context;
        let mut specs = Vec::new();
        let screenshot_fallback_types = if image_policy
            .thumbnail_scraping_mode_for_item_type(item_type)
            .prefers_screenshots()
        {
            self.images
                .fallback_image_types(item_id, &["POSTER", "THUMB"])
                .await?
        } else {
            BTreeSet::new()
        };
        // A level/type cell may forbid online images; local-only cells keep
        // whatever the media directory already has.
        let source_role = if image_policy.has_scraper_role_restrictions(item_type) {
            self.database
                .find_item_scraper_role(item_id, source)
                .await
                .map_err(MetadataSelectionError::Storage)?
        } else {
            None
        };
        let scraper_allowed = |image_type: &str| {
            let cell = image_policy.type_policy_for_item_type(item_type, image_type);
            cell.sources.scraper
                && source_role
                    .as_deref()
                    .is_none_or(|role| cell.scraper_roles.allows(role))
        };
        macro_rules! add_spec {
            ($image_type:expr, $urls:expr) => {
                let urls = $urls;
                if !urls.is_empty()
                    && !screenshot_fallback_types.contains($image_type)
                    && scraper_allowed($image_type)
                    && image_policy
                        .type_policy_for_item_type(item_type, $image_type)
                        .enabled
                {
                    specs.push(($image_type, urls, 0_i64));
                }
            };
        }
        let max_count_for = |image_type: &str| {
            image_policy
                .type_policy_for_item_type(item_type, image_type)
                .max_count
                .min(MAX_IMAGE_VARIANTS)
        };
        // Episode stills only belong to FANART, and only when the episode image
        // policy wants an online still instead of a local screenshot.
        let episode_still_allowed = item_type != "EPISODE"
            || matches!(
                image_policy.episode_image_policy(),
                EpisodeImagePolicy::ScraperStill
            );
        // A `Primary`/`Poster` typed image also fills `DISC`, but only as a fallback: it may fill
        // an item that has no disc artwork and must never replace one that exists. Explicit
        // `Disc` candidates keep the normal overwrite rules.
        let disc_urls = candidate_disc_urls(&payload.images);
        if payload.typed_images_present {
            for image_type in image_policy.enabled_types_for_item_type(item_type) {
                if screenshot_fallback_types.contains(image_type) || !scraper_allowed(image_type) {
                    continue;
                }
                if image_type == "FANART" && !episode_still_allowed {
                    continue;
                }
                let max_count = max_count_for(image_type);
                if max_count == 0 {
                    continue;
                }
                let candidate_urls = if image_type == "DISC" {
                    (!disc_urls.explicit.is_empty()).then(|| disc_urls.explicit.clone())
                } else {
                    payload.images.get(image_type).cloned()
                };
                if let Some(urls) = candidate_urls {
                    if image_type == "FANART" && supplemental {
                        let urls = self
                            .filter_new_supplemental_image_urls(item_id, image_type, urls)
                            .await?;
                        let start = self.images.next_image_index(item_id, image_type).await?;
                        let remaining =
                            max_count.saturating_sub(usize::try_from(start).unwrap_or(usize::MAX));
                        for (offset, url) in urls.into_iter().take(remaining).enumerate() {
                            specs.push((
                                image_type,
                                vec![url],
                                start.saturating_add(i64::try_from(offset).unwrap_or(0)),
                            ));
                        }
                    } else if image_type == "FANART" {
                        for (offset, url) in urls.into_iter().take(max_count).enumerate() {
                            specs.push((image_type, vec![url], i64::try_from(offset).unwrap_or(0)));
                        }
                    } else {
                        add_spec!(image_type, urls);
                    }
                }
            }
        }
        // Typed images are authoritative only for the types they actually carry. A provider can
        // return an empty or partial image map (no image in the requested language, a failed
        // images call, or a scraper that only fills the legacy poster/backdrop fields) while the
        // metadata payload still carries a poster or backdrop URL, so fall back per missing type
        // instead of dropping artwork the provider already supplied.
        let poster_is_typed = specs.iter().any(|(kind, _, _)| *kind == "POSTER");
        if !poster_is_typed
            && max_count_for("POSTER") > 0
            && let Some(url) = payload.poster_url.clone()
        {
            add_spec!("POSTER", vec![url]);
        }
        let fanart_is_typed = specs.iter().any(|(kind, _, _)| *kind == "FANART");
        if !fanart_is_typed
            && let Some(url) = payload.fanart_url.clone()
            && scraper_allowed("FANART")
            && episode_still_allowed
            && !screenshot_fallback_types.contains("FANART")
        {
            let max_count = max_count_for("FANART");
            if supplemental {
                let mut urls = self
                    .filter_new_supplemental_image_urls(item_id, "FANART", vec![url])
                    .await?;
                if let Some(url) = urls.pop() {
                    let start = self.images.next_image_index(item_id, "FANART").await?;
                    if usize::try_from(start).unwrap_or(usize::MAX) < max_count {
                        specs.push(("FANART", vec![url], start));
                    }
                }
            } else if max_count > 0 {
                specs.push(("FANART", vec![url], 0));
            }
        }
        // A poster stands in for disc artwork only as the last attempt: the explicit `Disc`
        // candidates are written first, and the poster URLs are used only when none of them
        // produced an image and the item still has no disc artwork. Whether the item already has
        // disc artwork is checked right before that attempt, where a failed probe can be handled
        // without failing the selection.
        let disc_policy = image_policy.type_policy_for_item_type(item_type, "DISC");
        let poster_disc_fallback = (!disc_urls.poster_fallback.is_empty()
            && disc_policy.enabled
            && max_count_for("DISC") > 0
            && scraper_allowed("DISC")
            && !screenshot_fallback_types.contains("DISC"))
        .then(|| disc_urls.poster_fallback.clone());
        if specs.is_empty() && poster_disc_fallback.is_none() {
            return Ok(Vec::new());
        }
        if !self.images.has_local_writeback_directory(item_id).await? {
            return Ok(Vec::new());
        }
        let item_permits = Arc::new(Semaphore::new(IMAGE_ITEM_CONCURRENCY));
        let mut tasks = JoinSet::new();
        for (index, (image_type, urls, image_index)) in specs.into_iter().enumerate() {
            let permit = item_permits.clone().acquire_owned().await.map_err(|_| {
                MetadataSelectionError::InvalidCandidate("image semaphore closed".to_owned())
            })?;
            let images = self.images.clone();
            let item_id = item_id.to_owned();
            let source = source.to_owned();
            let overwrite = image_policy
                .type_policy_for_item_type(item_type, image_type)
                .overwrite;
            tasks.spawn(async move {
                let _permit = permit;
                if matches!(overwrite, ArtworkOverwrite::Keep) {
                    match images.has_local_image(&item_id, image_type).await {
                        Ok(true) => return Ok(None),
                        Ok(false) => {}
                        Err(error) => return Err(error),
                    }
                }
                // The job mode is a ceiling: fill-missing never replaces, even
                // when a cell asks for OVERWRITE.
                let replace = matches!(mode, MetadataSelectionMode::RefreshUnlocked)
                    && matches!(
                        overwrite,
                        ArtworkOverwrite::Inherit | ArtworkOverwrite::Overwrite
                    );
                let mut last_error = None;
                for url in urls.into_iter().take(4) {
                    let result = if replace {
                        if image_index == 0 {
                            images
                                .download_item_image_from_scraper(
                                    &item_id, image_type, &url, &source,
                                )
                                .await
                        } else {
                            images
                                .download_item_image_from_scraper_at_index(
                                    &item_id,
                                    image_type,
                                    &url,
                                    &source,
                                    image_index,
                                )
                                .await
                        }
                    } else {
                        images
                            .try_download_item_image_if_missing_from_scraper_at_index(
                                &item_id,
                                image_type,
                                &url,
                                &source,
                                image_index,
                            )
                            .await
                    };
                    match result {
                        Ok(Some(report)) => {
                            let _ = report;
                            return Ok(Some((index, image_type)));
                        }
                        Ok(None) => continue,
                        Err(error) => {
                            last_error = Some(error);
                        }
                    }
                }
                if last_error.is_some() {
                    tracing::warn!(
                        item_id,
                        image_type,
                        "metadata image candidates were unavailable"
                    );
                }
                Ok(None)
            });
        }
        let mut image_types = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result.map_err(|_| {
                MetadataSelectionError::InvalidCandidate("image task failed".to_owned())
            })? {
                Ok(Some(image_type)) => image_types.push(image_type),
                Ok(None) => {}
                Err(error) => return Err(MetadataSelectionError::Image(error)),
            }
        }
        image_types.sort_unstable_by_key(|(index, _)| *index);
        let mut result = Vec::new();
        for (_, image_type) in image_types {
            if !result.contains(&image_type) {
                result.push(image_type);
            }
        }
        // Last attempt for disc artwork: every explicit `Disc` candidate failed (or the candidate
        // only had poster-derived URLs), so use the poster when the item still has no disc. A
        // failed probe must not fail the whole selection, so `disc_artwork_present` reports
        // "present" on errors and only logs a desensitized warning.
        if let Some(poster_urls) = poster_disc_fallback
            && !result.contains(&"DISC")
            && !self.disc_artwork_present(item_id).await
        {
            let mut written = false;
            let mut failed = false;
            for url in poster_urls.into_iter().take(4) {
                match self
                    .images
                    .try_download_item_image_if_missing_from_scraper_at_index(
                        item_id, "DISC", &url, source, 0,
                    )
                    .await
                {
                    Ok(Some(_)) => {
                        written = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => failed = true,
                }
            }
            if written {
                result.push("DISC");
            } else if failed {
                tracing::warn!(
                    item_id,
                    image_type = "DISC",
                    "metadata image candidates were unavailable"
                );
            }
        }
        Ok(result)
    }

    /// Whether the item already has disc artwork.
    ///
    /// The probe is optional groundwork for the poster fallback, and it can fail on paths the
    /// writer deliberately refuses to follow (for example a symlinked `disc.jpg`). Such a failure
    /// counts as "present" so the fallback is skipped and the selection keeps going; the warning
    /// carries no path or URL.
    async fn disc_artwork_present(&self, item_id: &str) -> bool {
        match self.images.has_local_image(item_id, "DISC").await {
            Ok(present) => present,
            Err(_) => {
                tracing::warn!(
                    item_id,
                    image_type = "DISC",
                    "could not check existing disc artwork; skipping the poster fallback"
                );
                true
            }
        }
    }

    async fn filter_new_supplemental_image_urls(
        &self,
        item_id: &str,
        image_type: &str,
        urls: Vec<String>,
    ) -> Result<Vec<String>, MetadataSelectionError> {
        const IMAGE_SOURCE_URL_LOOKUP_BATCH_SIZE: usize = 100;

        let mut seen = HashSet::new();
        let mut filtered = Vec::with_capacity(MAX_IMAGE_VARIANTS);
        for chunk in urls.chunks(IMAGE_SOURCE_URL_LOOKUP_BATCH_SIZE) {
            let candidates = chunk
                .iter()
                .map(|url| url.trim())
                .filter(|url| !url.is_empty())
                .filter(|url| seen.insert((*url).to_owned()))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                continue;
            }
            let existing = self
                .images
                .existing_image_source_urls(item_id, image_type, &candidates)
                .await?;
            for url in candidates {
                if !existing.contains(&url) {
                    filtered.push(url);
                    if filtered.len() == MAX_IMAGE_VARIANTS {
                        return Ok(filtered);
                    }
                }
            }
        }
        Ok(filtered)
    }

    async fn image_selection_policy(
        &self,
        item_id: &str,
    ) -> Result<ImageSelectionPolicy, MetadataSelectionError> {
        let Some((library_strategy, global_strategy)) = self
            .database
            .find_item_media_strategy_settings(item_id)
            .await?
        else {
            return Err(MetadataSelectionError::ItemNotFound);
        };
        Ok(ImageSelectionPolicy::from_json(
            library_strategy.as_deref(),
            global_strategy.as_deref(),
        ))
    }
}

fn merge_supplemental_movie_nfo(
    candidate: &mut MovieNfoMetadata,
    existing: Option<&crate::application::nfo::LocalNfoProjection>,
    append_lists: bool,
) {
    let Some(existing) = existing else {
        return;
    };
    let details = &existing.details;
    macro_rules! preserve {
        ($field:ident) => {
            if candidate.$field.is_none() {
                candidate.$field = details.$field.clone();
            }
        };
    }
    if append_lists {
        replace_if_present(&mut candidate.rating, details.rating);
        replace_if_present(&mut candidate.votes, details.votes);
        replace_if_present(&mut candidate.tagline, details.tagline.clone());
        replace_if_present(&mut candidate.premiered, details.premiered.clone());
        replace_if_present(&mut candidate.last_air_date, details.last_air_date.clone());
    } else {
        preserve!(rating);
        preserve!(votes);
        preserve!(tagline);
        preserve!(premiered);
        preserve!(last_air_date);
    }
    if candidate.releasedate.is_none() {
        candidate.releasedate = details.release_date.clone();
    }
    if append_lists {
        replace_if_present(&mut candidate.releasedate, details.release_date.clone());
        replace_if_present(&mut candidate.runtime, details.runtime);
        replace_if_present(&mut candidate.status, details.status.clone());
        replace_if_present(
            &mut candidate.original_language,
            details.original_language.clone(),
        );
        replace_if_present(&mut candidate.website, details.website.clone());
        replace_if_present(&mut candidate.set_name, details.set_name.clone());
        replace_if_present(&mut candidate.set_id, details.set_id.clone());
        replace_if_present(&mut candidate.certification, details.certification.clone());
        candidate.countries = merge_string_values(&details.countries, &candidate.countries);
        candidate.genres = merge_string_values(&details.genres, &candidate.genres);
        candidate.studios = merge_string_values(&details.studios, &candidate.studios);
        candidate.directors = merge_credit_values(&details.directors, &candidate.directors);
        candidate.writers = merge_credit_values(&details.writers, &candidate.writers);
        candidate.trailers = merge_string_values(&details.trailers, &candidate.trailers);
        candidate.actors = merge_actor_values(&existing.actors, &candidate.actors);
    } else {
        preserve!(runtime);
        preserve!(status);
        preserve!(original_language);
        preserve!(website);
        preserve!(set_name);
        preserve!(set_id);
        preserve!(certification);
        if !details.countries.is_empty() {
            candidate.countries = details.countries.clone();
        }
        if !details.genres.is_empty() {
            candidate.genres = details.genres.clone();
        }
        if !details.studios.is_empty() {
            candidate.studios = details.studios.clone();
        }
        if !details.directors.is_empty() {
            candidate.directors = details
                .directors
                .iter()
                .map(|credit| MovieNfoCredit {
                    provider_id: credit.provider_id.clone(),
                    name: credit.name.clone(),
                })
                .collect();
        }
        if !details.writers.is_empty() {
            candidate.writers = details
                .writers
                .iter()
                .map(|credit| MovieNfoCredit {
                    provider_id: credit.provider_id.clone(),
                    name: credit.name.clone(),
                })
                .collect();
        }
        if !details.trailers.is_empty() {
            candidate.trailers = details.trailers.clone();
        }
        if !existing.actors.is_empty() {
            candidate.actors = fill_missing_actor_values(&existing.actors, &candidate.actors);
        }
    }
    for (provider, id) in &details.provider_ids {
        candidate
            .provider_ids
            .entry(provider.clone())
            .or_insert_with(|| id.clone());
    }
}

fn selected_nfo_details(
    current: &StoredMediaMetadata,
    selected: &MovieNfoMetadata,
) -> LocalNfoDetails {
    let mut details = current
        .nfo_metadata_json
        .as_deref()
        .and_then(local_nfo_details_from_cache_json)
        .unwrap_or_default();
    merge_nfo_detail_text(&mut details.tagline, selected.tagline.as_deref());
    merge_nfo_detail_text(&mut details.premiered, selected.premiered.as_deref());
    merge_nfo_detail_text(&mut details.release_date, selected.releasedate.as_deref());
    merge_nfo_detail_text(
        &mut details.last_air_date,
        selected.last_air_date.as_deref(),
    );
    merge_nfo_detail_text(&mut details.status, selected.status.as_deref());
    merge_nfo_detail_text(
        &mut details.original_language,
        selected.original_language.as_deref(),
    );
    merge_nfo_detail_text(&mut details.website, selected.website.as_deref());
    merge_nfo_detail_text(&mut details.set_name, selected.set_name.as_deref());
    merge_nfo_detail_text(&mut details.set_id, selected.set_id.as_deref());
    merge_nfo_detail_text(
        &mut details.certification,
        selected.certification.as_deref(),
    );
    if let Some(rating) = selected.rating {
        details.rating = Some(rating);
    }
    if let Some(votes) = selected.votes {
        details.votes = Some(votes);
    }
    if let Some(runtime) = selected.runtime {
        details.runtime = Some(runtime);
    }
    if !selected.countries.is_empty() {
        details.countries.clone_from(&selected.countries);
    }
    if !selected.genres.is_empty() {
        details.genres.clone_from(&selected.genres);
    }
    if !selected.studios.is_empty() {
        details.studios.clone_from(&selected.studios);
    }
    if !selected.directors.is_empty() {
        details.directors = selected
            .directors
            .iter()
            .map(|credit| LocalNfoCredit {
                provider_id: credit.provider_id.clone(),
                name: credit.name.clone(),
            })
            .collect();
    }
    if !selected.writers.is_empty() {
        details.writers = selected
            .writers
            .iter()
            .map(|credit| LocalNfoCredit {
                provider_id: credit.provider_id.clone(),
                name: credit.name.clone(),
            })
            .collect();
    }
    if !selected.trailers.is_empty() {
        details.trailers.clone_from(&selected.trailers);
    }
    for (provider, id) in &selected.provider_ids {
        let provider = provider.trim().to_ascii_lowercase();
        let id = id.trim();
        if id.is_empty() || !matches!(provider.as_str(), "tmdb" | "imdb" | "tvdb" | "wikidata") {
            continue;
        }
        details.provider_ids.insert(provider, id.to_owned());
    }
    details
}

fn merge_nfo_detail_text(target: &mut Option<String>, incoming: Option<&str>) {
    if let Some(value) = incoming.map(str::trim).filter(|value| !value.is_empty()) {
        *target = Some(value.to_owned());
    }
}

fn replace_if_present<T>(target: &mut Option<T>, value: Option<T>) {
    if value.is_some() {
        *target = value;
    }
}

fn merge_string_values(existing: &[String], incoming: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for value in existing.iter().chain(incoming) {
        let trimmed = value.trim();
        if trimmed.is_empty()
            || merged
                .iter()
                .any(|stored: &String| stored.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        merged.push(trimmed.to_owned());
    }
    merged
}

fn merge_credit_values(
    existing: &[MovieNfoCredit],
    incoming: &[MovieNfoCredit],
) -> Vec<MovieNfoCredit> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for credit in existing.iter().chain(incoming) {
        if credit.name.trim().is_empty() {
            continue;
        }
        let duplicate = merged.iter().any(|stored: &MovieNfoCredit| {
            if !credit.provider_id.trim().is_empty() && !stored.provider_id.trim().is_empty() {
                credit.provider_id.eq_ignore_ascii_case(&stored.provider_id)
            } else {
                credit.name.trim().eq_ignore_ascii_case(stored.name.trim())
            }
        });
        if !duplicate {
            merged.push(credit.clone());
        }
    }
    merged
}

fn fill_missing_actor_values(
    existing: &[ActorCredit],
    incoming: &[ActorCredit],
) -> Vec<ActorCredit> {
    let mut merged = Vec::with_capacity(existing.len());
    for actor in existing {
        if actor.name.trim().is_empty() {
            continue;
        }
        let mut stored = actor.clone();
        if let Some(index) = find_matching_actor_index(incoming, &stored) {
            merge_missing_actor_fields(&mut stored, &incoming[index]);
        }
        merged.push(stored);
    }
    merged
}

fn merge_actor_values(existing: &[ActorCredit], incoming: &[ActorCredit]) -> Vec<ActorCredit> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    for actor in existing {
        if actor.name.trim().is_empty() {
            continue;
        }
        merged.push(actor.clone());
    }
    for actor in incoming {
        if actor.name.trim().is_empty() {
            continue;
        }
        if let Some(index) = find_matching_actor_index(&merged, actor) {
            merge_missing_actor_fields(&mut merged[index], actor);
        } else {
            merged.push(actor.clone());
        }
    }
    merged
}

fn actor_identity_pairs(actor: &ActorCredit) -> Vec<(&str, &str)> {
    let mut pairs = Vec::with_capacity(actor.identities.len() + 1);
    for identity in &actor.identities {
        let provider = identity.provider.trim();
        let id = identity.id.trim();
        if !provider.is_empty() && !id.is_empty() {
            pairs.push((provider, id));
        }
    }
    if let Some(provider) = actor
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let id = actor.id.trim();
        if !id.is_empty()
            && !pairs
                .iter()
                .any(|(p, i)| p.eq_ignore_ascii_case(provider) && i.eq_ignore_ascii_case(id))
        {
            pairs.push((provider, id));
        }
    }
    pairs
}

fn actors_share_identity(left: &ActorCredit, right: &ActorCredit) -> bool {
    let left_pairs = actor_identity_pairs(left);
    if left_pairs.is_empty() {
        return false;
    }
    let right_pairs = actor_identity_pairs(right);
    left_pairs.iter().any(|(lp, li)| {
        right_pairs
            .iter()
            .any(|(rp, ri)| lp.eq_ignore_ascii_case(rp) && li.eq_ignore_ascii_case(ri))
    })
}

fn actors_have_conflicting_provider_identity(left: &ActorCredit, right: &ActorCredit) -> bool {
    let left_pairs = actor_identity_pairs(left);
    if left_pairs.is_empty() {
        return false;
    }
    let right_pairs = actor_identity_pairs(right);
    left_pairs.iter().any(|(lp, li)| {
        right_pairs
            .iter()
            .any(|(rp, ri)| lp.eq_ignore_ascii_case(rp) && !li.eq_ignore_ascii_case(ri))
    })
}

fn find_matching_actor_index(candidates: &[ActorCredit], needle: &ActorCredit) -> Option<usize> {
    if let Some(index) = candidates
        .iter()
        .position(|candidate| actors_share_identity(candidate, needle))
    {
        return Some(index);
    }

    let needle_name = needle.name.trim();
    if needle_name.is_empty() {
        return None;
    }
    let needle_character = needle
        .character
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(needle_character) = needle_character
        && let Some(index) = candidates.iter().position(|candidate| {
            !actors_have_conflicting_provider_identity(candidate, needle)
                && candidate.name.trim().eq_ignore_ascii_case(needle_name)
                && candidate
                    .character
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|character| character.eq_ignore_ascii_case(needle_character))
        })
    {
        return Some(index);
    }

    let mut name_matches = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            !actors_have_conflicting_provider_identity(candidate, needle)
                && candidate.name.trim().eq_ignore_ascii_case(needle_name)
        })
        .map(|(index, _)| index);
    let first = name_matches.next()?;
    name_matches.next().is_none().then_some(first)
}

fn merge_missing_actor_fields(target: &mut ActorCredit, incoming: &ActorCredit) {
    if target.id.trim().is_empty() && !incoming.id.trim().is_empty() {
        target.id = incoming.id.clone();
        if target.provider.is_none() {
            target.provider = incoming.provider.clone();
        }
    } else if target.provider.is_none() {
        target.provider = incoming.provider.clone();
    }
    fill_missing_string(&mut target.character, &incoming.character);
    if target.order.is_none() {
        target.order = incoming.order;
    }
    fill_missing_string(&mut target.profile_url, &incoming.profile_url);
    for (provider, id) in actor_identity_pairs(incoming) {
        let matches_primary = target
            .provider
            .as_deref()
            .is_some_and(|target_provider| target_provider.eq_ignore_ascii_case(provider))
            && target.id.trim().eq_ignore_ascii_case(id);
        let already_in_identities = target.identities.iter().any(|stored| {
            stored.provider.eq_ignore_ascii_case(provider) && stored.id.eq_ignore_ascii_case(id)
        });
        if !already_in_identities && (!matches_primary || !target.identities.is_empty()) {
            target
                .identities
                .push(crate::application::people::PersonIdentity {
                    provider: provider.to_ascii_lowercase(),
                    id: id.to_owned(),
                });
        }
    }
    match (&mut target.person, &incoming.person) {
        (Some(target), Some(incoming)) => merge_missing_person_fields(target, incoming),
        (None, Some(incoming)) => target.person = Some(incoming.clone()),
        _ => {}
    }
}

fn fill_missing_string(target: &mut Option<String>, incoming: &Option<String>) {
    if target
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && incoming
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        *target = incoming.clone();
    }
}

fn merge_missing_person_fields(
    target: &mut crate::application::people::PersonMetadata,
    incoming: &crate::application::people::PersonMetadata,
) {
    fill_missing_string(&mut target.biography, &incoming.biography);
    fill_missing_string(&mut target.birthday, &incoming.birthday);
    fill_missing_string(&mut target.deathday, &incoming.deathday);
    fill_missing_string(
        &mut target.known_for_department,
        &incoming.known_for_department,
    );
    fill_missing_string(&mut target.place_of_birth, &incoming.place_of_birth);
    if target.production_year.is_none() {
        target.production_year = incoming.production_year;
    }
    fill_missing_string(&mut target.premiere_date, &incoming.premiere_date);
    for (provider, id) in &incoming.provider_ids {
        target
            .provider_ids
            .entry(provider.clone())
            .or_insert_with(|| id.clone());
    }
    target.genres = merge_string_values(&target.genres, &incoming.genres);
    target.tags = merge_string_values(&target.tags, &incoming.tags);
    target.production_locations =
        merge_string_values(&target.production_locations, &incoming.production_locations);
    target.taglines = merge_string_values(&target.taglines, &incoming.taglines);
}

fn preserve_supplemental_scalar_values(
    candidate: &mut CandidatePayload,
    current: &StoredMediaMetadata,
) {
    if current.premiere_date.is_some() {
        candidate.premiere_date = None;
    }
    if current.last_air_date.is_some() {
        candidate.end_date = None;
    }
    if current.status.is_some() {
        candidate.status = None;
    }
    if current.original_language.is_some() {
        candidate.original_language = None;
    }
    if current.rating.is_some() {
        candidate.rating = None;
    }
}

const MOVIE_FILL_MISSING_FIELDS: &[MetadataField] = &[
    MetadataField::Title,
    MetadataField::OriginalTitle,
    MetadataField::Overview,
    MetadataField::ProductionYear,
];
const SERIES_FILL_MISSING_FIELDS: &[MetadataField] = MOVIE_FILL_MISSING_FIELDS;
const CHILD_FILL_MISSING_FIELDS: &[MetadataField] =
    &[MetadataField::Title, MetadataField::Overview];

fn fill_missing_fields(item_type: &str) -> Option<&'static [MetadataField]> {
    match item_type {
        "MOVIE" => Some(MOVIE_FILL_MISSING_FIELDS),
        "SERIES" => Some(SERIES_FILL_MISSING_FIELDS),
        "SEASON" | "EPISODE" => Some(CHILD_FILL_MISSING_FIELDS),
        _ => None,
    }
}

fn metadata_state(current: &StoredMediaMetadata) -> MetadataState {
    MetadataState::from_persisted(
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

fn fill_missing_scalar_values_complete(current: &StoredMediaMetadata) -> bool {
    let has_text = |value: Option<&String>| value.is_some_and(|value| !value.trim().is_empty());
    match current.item_type.as_str() {
        "MOVIE" => {
            has_text(current.premiere_date.as_ref())
                && has_text(current.original_language.as_ref())
                && current.rating.is_some()
        }
        "SERIES" => {
            has_text(current.premiere_date.as_ref())
                && has_text(current.last_air_date.as_ref())
                && has_text(current.status.as_ref())
                && has_text(current.original_language.as_ref())
                && current.rating.is_some()
        }
        "SEASON" | "EPISODE" => has_text(current.premiere_date.as_ref()),
        _ => false,
    }
}

pub(crate) fn has_selected_provider_id(current: &StoredMediaMetadata) -> bool {
    let Some(scraper) = current
        .metadata_scraper_id
        .as_deref()
        .or(current.scraper_id.as_deref())
    else {
        return true;
    };
    let Some(raw) = current.provider_ids_json.as_deref() else {
        return false;
    };
    let Ok(Value::Object(provider_ids)) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let short_scraper = scraper.rsplit(['.', ':', '/']).next().unwrap_or(scraper);
    provider_ids.iter().any(|(provider, id)| {
        id.as_str().is_some_and(|value| !value.trim().is_empty())
            && (provider.eq_ignore_ascii_case(scraper)
                || provider.eq_ignore_ascii_case(short_scraper))
    })
}

#[derive(Debug)]
pub enum MetadataSelectionError {
    ItemNotFound,
    CandidateNotFound,
    CandidateNotPending(String),
    InvalidCandidate(String),
    Nfo(NfoWriteError),
    Image(ImageWriteError),
    People(PeopleError),
    Storage(StorageError),
}

impl fmt::Display for MetadataSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ItemNotFound => formatter.write_str("media item not found"),
            Self::CandidateNotFound => formatter.write_str("metadata candidate not found"),
            Self::CandidateNotPending(status) => {
                write!(formatter, "metadata candidate is not pending: {status}")
            }
            Self::InvalidCandidate(message) => {
                write!(formatter, "invalid metadata candidate: {message}")
            }
            Self::Nfo(error) => error.fmt(formatter),
            Self::Image(error) => error.fmt(formatter),
            Self::People(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for MetadataSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Nfo(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::People(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::ItemNotFound
            | Self::CandidateNotFound
            | Self::CandidateNotPending(_)
            | Self::InvalidCandidate(_) => None,
        }
    }
}

impl From<StorageError> for MetadataSelectionError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<NfoWriteError> for MetadataSelectionError {
    fn from(error: NfoWriteError) -> Self {
        Self::Nfo(error)
    }
}

impl From<ImageWriteError> for MetadataSelectionError {
    fn from(error: ImageWriteError) -> Self {
        Self::Image(error)
    }
}

impl From<PeopleError> for MetadataSelectionError {
    fn from(error: PeopleError) -> Self {
        Self::People(error)
    }
}

struct CandidatePayload {
    metadata: NfoMetadata,
    movie_nfo: MovieNfoMetadata,
    collection_name: Option<String>,
    collection_provider_id: Option<String>,
    premiere_date: Option<String>,
    end_date: Option<String>,
    status: Option<String>,
    original_language: Option<String>,
    rating: Option<f64>,
    images: BTreeMap<String, Vec<String>>,
    typed_images_present: bool,
    poster_url: Option<String>,
    fanart_url: Option<String>,
    actors: Vec<ActorCredit>,
}

pub(crate) const IMAGE_TYPE_KEYS: [&str; 8] = [
    "POSTER",
    "FANART",
    "LOGO",
    "THUMB",
    "BANNER",
    "DISC",
    "ART",
    "WALLPAPER",
];

/// Maps the persisted settings key (camelCase artwork name) to the internal
/// image type stored in `item_images`.
fn image_type_index_from_settings_key(key: &str) -> Option<usize> {
    let image_type = match key {
        "poster" => "POSTER",
        "backdrop" => "FANART",
        "artwork" => "ART",
        "logo" => "LOGO",
        "thumbnail" => "THUMB",
        "banner" => "BANNER",
        "disc" => "DISC",
        "wallpaper" => "WALLPAPER",
        _ => return None,
    };
    image_type_index(image_type)
}

const fn image_type_index(image_type: &str) -> Option<usize> {
    let mut index = 0;
    while index < IMAGE_TYPE_KEYS.len() {
        if const_str_eq(IMAGE_TYPE_KEYS[index], image_type) {
            return Some(index);
        }
        index += 1;
    }
    None
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum ImageLevel {
    Movie,
    Series,
    Season,
    Episode,
}

impl ImageLevel {
    pub(crate) const ALL: [Self; 4] = [Self::Movie, Self::Series, Self::Season, Self::Episode];

    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Movie => 0,
            Self::Series => 1,
            Self::Season => 2,
            Self::Episode => 3,
        }
    }

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
        }
    }

    fn from_key(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.key() == value)
    }

    pub(crate) fn from_item_type(item_type: &str) -> Option<Self> {
        match item_type {
            "MOVIE" => Some(Self::Movie),
            "SERIES" => Some(Self::Series),
            "SEASON" => Some(Self::Season),
            "EPISODE" => Some(Self::Episode),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ArtworkOverwrite {
    /// Follow the metadata refresh mode: fill-missing never replaces, full
    /// refresh replaces (the pre-existing behaviour).
    #[default]
    Inherit,
    /// Never touch an existing image of this type.
    Keep,
    /// Only download when the type is missing, even in a full refresh.
    Fill,
    /// Replace an existing image, but only in a full-refresh job.
    Overwrite,
}

impl ArtworkOverwrite {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "INHERIT" => Some(Self::Inherit),
            "KEEP" => Some(Self::Keep),
            "FILL" => Some(Self::Fill),
            "OVERWRITE" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

/// Which artwork origins may supply a type. Local files always win and are
/// never disabled per type, matching the metadata priority rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ArtworkSources {
    pub(crate) scraper: bool,
    pub(crate) screenshot: bool,
}

impl Default for ArtworkSources {
    fn default() -> Self {
        Self {
            scraper: true,
            screenshot: true,
        }
    }
}

impl ArtworkSources {
    fn from_keys(values: &[String]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sources = Self {
            scraper: false,
            screenshot: false,
        };
        for value in values {
            match value.as_str() {
                "SCRAPER" => sources.scraper = true,
                "SCREENSHOT" => sources.screenshot = true,
                _ => return None,
            }
        }
        Some(sources)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScraperRoles {
    pub(crate) primary: bool,
    pub(crate) backup: bool,
    pub(crate) supplement: bool,
}

impl Default for ScraperRoles {
    fn default() -> Self {
        Self {
            primary: true,
            backup: true,
            supplement: true,
        }
    }
}

impl ScraperRoles {
    /// Whether this cell accepts a library scraper with the given role. The
    /// library may also store `BOTH`, which serves as primary or backup.
    pub(crate) fn allows(self, role: &str) -> bool {
        match role {
            "PRIMARY" => self.primary,
            "BACKUP" => self.backup,
            "SUPPLEMENT" => self.supplement,
            "BOTH" => self.primary || self.backup,
            _ => true,
        }
    }

    fn from_keys(values: &[String]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut roles = Self {
            primary: false,
            backup: false,
            supplement: false,
        };
        for value in values {
            match value.as_str() {
                "PRIMARY" => roles.primary = true,
                "BACKUP" => roles.backup = true,
                "SUPPLEMENT" => roles.supplement = true,
                _ => return None,
            }
        }
        Some(roles)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum EpisodeImagePolicy {
    /// Download the scraper still into FANART.
    #[default]
    ScraperStill,
    /// Keep the locally generated ffmpeg screenshot instead.
    LocalScreenshot,
    /// Neither: leave the episode without an image.
    None,
}

impl EpisodeImagePolicy {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "SCRAPER_STILL" => Some(Self::ScraperStill),
            "LOCAL_SCREENSHOT" => Some(Self::LocalScreenshot),
            "NONE" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ArtworkPolicyOverride {
    enabled: Option<bool>,
    sources: Option<ArtworkSources>,
    scraper_roles: Option<ScraperRoles>,
    overwrite: Option<ArtworkOverwrite>,
    // A small numeric type keeps the copyable policy compact; the validated range is
    // 0..=20 for counts.
    max_count: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct LevelOverrides {
    thumbnail_scraping_mode: Option<ThumbnailScrapingMode>,
    episode_image_policy: Option<EpisodeImagePolicy>,
    artworks: [ArtworkPolicyOverride; IMAGE_TYPE_KEYS.len()],
}

/// Fully resolved policy for one (media level, image type) cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ImageTypePolicy {
    pub(crate) enabled: bool,
    pub(crate) sources: ArtworkSources,
    pub(crate) scraper_roles: ScraperRoles,
    pub(crate) overwrite: ArtworkOverwrite,
    pub(crate) max_count: usize,
}

fn is_multi_image_type(image_type: &str) -> bool {
    matches!(image_type, "FANART" | "ART" | "WALLPAPER")
}

/// Inputs for one image writeback pass.
#[derive(Clone, Copy)]
struct SelectedImageWrite<'a> {
    item_type: &'a str,
    source: &'a str,
    mode: MetadataSelectionMode,
    supplemental: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ImageSelectionPolicy {
    poster: bool,
    backdrop: bool,
    artwork: bool,
    banner: bool,
    logo: bool,
    thumbnail: bool,
    disc: bool,
    wallpaper: bool,
    thumbnail_scraping_mode: ThumbnailScrapingMode,
    max_backdrop_count: i64,
    levels: [LevelOverrides; ImageLevel::ALL.len()],
}

impl ImageSelectionPolicy {
    pub(crate) fn from_json(library: Option<&str>, global: Option<&str>) -> Self {
        library
            .and_then(parse_image_selection_policy)
            .or_else(|| global.and_then(parse_image_selection_policy))
            .unwrap_or_else(default_image_selection_policy)
    }

    /// Legacy flat view: the pre-existing type switches, used by callers that
    /// do not know which media level they are handling yet.
    fn enabled_types(self) -> impl Iterator<Item = &'static str> {
        self.flat_enabled_types()
    }

    fn flat_enabled_types(self) -> impl Iterator<Item = &'static str> {
        IMAGE_TYPE_KEYS
            .into_iter()
            .filter(move |image_type| self.flat_type_enabled(image_type))
    }

    fn flat_type_enabled(self, image_type: &str) -> bool {
        let screenshots_enabled =
            !matches!(self.thumbnail_scraping_mode, ThumbnailScrapingMode::None);
        match image_type {
            "POSTER" => self.poster && screenshots_enabled,
            "FANART" => self.backdrop,
            "ART" => self.artwork,
            "LOGO" => self.logo,
            "THUMB" => self.thumbnail && screenshots_enabled,
            "BANNER" => self.banner,
            "DISC" => self.disc,
            "WALLPAPER" => self.wallpaper,
            _ => false,
        }
    }

    /// Resolved scraping mode for one media level; a level may override the
    /// global thumbnail mode.
    pub(crate) fn thumbnail_scraping_mode_for(self, level: ImageLevel) -> ThumbnailScrapingMode {
        self.levels[level.index()]
            .thumbnail_scraping_mode
            .unwrap_or(self.thumbnail_scraping_mode)
    }

    /// Episode image semantics: scraper still, local screenshot, or nothing.
    pub(crate) fn episode_image_policy(self) -> EpisodeImagePolicy {
        let level = &self.levels[ImageLevel::Episode.index()];
        level.episode_image_policy.unwrap_or_else(|| {
            match self.thumbnail_scraping_mode_for(ImageLevel::Episode) {
                ThumbnailScrapingMode::ScraperFirst => EpisodeImagePolicy::ScraperStill,
                ThumbnailScrapingMode::ScreenshotFirst => EpisodeImagePolicy::LocalScreenshot,
                ThumbnailScrapingMode::None => EpisodeImagePolicy::None,
            }
        })
    }

    /// Cell derived only from the flat switches, used when a media level has no
    /// override for that image type.
    fn flat_type_policy(self, image_type: &str) -> ImageTypePolicy {
        let max_count = if is_multi_image_type(image_type) {
            usize::try_from(self.max_backdrop_count.clamp(0, MAX_IMAGE_VARIANTS as i64))
                .unwrap_or_default()
        } else {
            1
        };
        ImageTypePolicy {
            enabled: self.flat_type_enabled(image_type),
            sources: ArtworkSources::default(),
            scraper_roles: ScraperRoles::default(),
            overwrite: ArtworkOverwrite::default(),
            max_count,
        }
    }

    /// Resolved cell for one (level, image type) pair.
    pub(crate) fn type_policy(
        self,
        level: ImageLevel,
        image_type: &str,
    ) -> Option<ImageTypePolicy> {
        let index = image_type_index(image_type)?;
        let level_overrides = &self.levels[level.index()];
        let overrides = &level_overrides.artworks[index];
        let flat = self.flat_type_policy(image_type);
        Some(ImageTypePolicy {
            enabled: self.resolved_type_enabled(level, image_type),
            sources: overrides.sources.unwrap_or(flat.sources),
            scraper_roles: overrides.scraper_roles.unwrap_or(flat.scraper_roles),
            overwrite: overrides.overwrite.unwrap_or(flat.overwrite),
            max_count: overrides
                .max_count
                .map(usize::from)
                .unwrap_or(flat.max_count),
        })
    }

    /// Resolved cell for an item type that may fall outside the artwork levels
    /// (VIDEO/HOMEVIDEOS and other unscraped types keep the flat switches).
    pub(crate) fn type_policy_for_item_type(
        self,
        item_type: &str,
        image_type: &str,
    ) -> ImageTypePolicy {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self
                .type_policy(level, image_type)
                .unwrap_or_else(|| self.flat_type_policy(image_type)),
            None => self.flat_type_policy(image_type),
        }
    }

    /// True when any image type of this item restricts which scraper roles may
    /// supply artwork, so the writer only pays for one role lookup when needed.
    pub(crate) fn has_scraper_role_restrictions(self, item_type: &str) -> bool {
        IMAGE_TYPE_KEYS.into_iter().any(|image_type| {
            self.type_policy_for_item_type(item_type, image_type)
                .scraper_roles
                != ScraperRoles::default()
        })
    }

    pub(crate) fn enabled_types_for_item_type(self, item_type: &str) -> Vec<&'static str> {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self.enabled_types_for(level).collect(),
            None => self.enabled_types().collect(),
        }
    }

    pub(crate) fn thumbnail_scraping_mode_for_item_type(
        self,
        item_type: &str,
    ) -> ThumbnailScrapingMode {
        match ImageLevel::from_item_type(item_type) {
            Some(level) => self.thumbnail_scraping_mode_for(level),
            None => self.thumbnail_scraping_mode,
        }
    }

    /// Resolved enabled image types for one media level.
    pub(crate) fn enabled_types_for(self, level: ImageLevel) -> impl Iterator<Item = &'static str> {
        IMAGE_TYPE_KEYS
            .into_iter()
            .filter(move |image_type| self.resolved_type_enabled(level, image_type))
    }

    fn resolved_type_enabled(self, level: ImageLevel, image_type: &str) -> bool {
        let overrides = self.levels[level.index()];
        let enabled = overrides.artworks[image_type_index(image_type).unwrap_or(0)]
            .enabled
            .unwrap_or_else(|| self.flat_type_enabled(image_type));
        if matches!(image_type, "POSTER" | "THUMB")
            && matches!(
                self.thumbnail_scraping_mode_for(level),
                ThumbnailScrapingMode::None
            )
        {
            return false;
        }
        enabled
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredImageStrategy {
    #[serde(default = "default_true")]
    poster: bool,
    #[serde(default = "default_true")]
    backdrop: bool,
    #[serde(default)]
    artwork: bool,
    #[serde(default)]
    banner: bool,
    #[serde(default = "default_true")]
    logo: bool,
    #[serde(default = "default_true")]
    thumbnail: bool,
    #[serde(default)]
    disc: bool,
    #[serde(default)]
    wallpaper: bool,
    #[serde(default)]
    thumbnail_scraping_mode: Option<String>,
    #[serde(default)]
    max_backdrop_count: Option<i64>,
    #[serde(default)]
    levels: BTreeMap<String, StoredImageLevel>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredImageLevel {
    #[serde(default)]
    thumbnail_scraping_mode: Option<String>,
    #[serde(default)]
    episode_image_policy: Option<String>,
    #[serde(default)]
    artworks: BTreeMap<String, StoredArtworkPolicy>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredArtworkPolicy {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    sources: Option<Vec<String>>,
    #[serde(default)]
    scraper_roles: Option<Vec<String>>,
    #[serde(default)]
    overwrite: Option<String>,
    #[serde(default)]
    max_count: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMediaStrategy {
    #[serde(default)]
    images: StoredImageStrategy,
}

fn default_true() -> bool {
    true
}

/// Built-in cap for multi-image artwork; matches `MAX_IMAGE_VARIANTS` so the
/// legacy "append several backdrops" behaviour stays the default.
const DEFAULT_BACKDROP_MAX_COUNT: i64 = MAX_IMAGE_VARIANTS as i64;

fn default_image_selection_policy() -> ImageSelectionPolicy {
    ImageSelectionPolicy {
        poster: true,
        backdrop: true,
        logo: true,
        thumbnail: true,
        thumbnail_scraping_mode: ThumbnailScrapingMode::ScraperFirst,
        max_backdrop_count: DEFAULT_BACKDROP_MAX_COUNT,
        ..ImageSelectionPolicy::default()
    }
}

fn parse_image_selection_policy(value: &str) -> Option<ImageSelectionPolicy> {
    let strategy = parse_stored_image_strategy(value)?;
    Some(policy_from_stored_strategy(strategy))
}

fn parse_stored_image_strategy(value: &str) -> Option<StoredImageStrategy> {
    serde_json::from_str::<StoredMediaStrategy>(value)
        .ok()
        .map(|strategy| strategy.images)
}

fn policy_from_stored_strategy(strategy: StoredImageStrategy) -> ImageSelectionPolicy {
    let thumbnail_scraping_mode =
        ThumbnailScrapingMode::parse(strategy.thumbnail_scraping_mode.as_deref());
    let mut levels = [LevelOverrides::default(); ImageLevel::ALL.len()];
    for (level_key, stored) in &strategy.levels {
        let Some(level) = ImageLevel::from_key(level_key) else {
            continue;
        };
        let mut overrides = LevelOverrides {
            thumbnail_scraping_mode: stored
                .thumbnail_scraping_mode
                .as_deref()
                .filter(|value| matches!(*value, "NONE" | "SCREENSHOT_FIRST" | "SCRAPER_FIRST"))
                .map(|value| ThumbnailScrapingMode::parse(Some(value))),
            episode_image_policy: stored
                .episode_image_policy
                .as_deref()
                .and_then(EpisodeImagePolicy::parse),
            ..LevelOverrides::default()
        };
        for (type_key, policy) in &stored.artworks {
            let Some(index) = image_type_index_from_settings_key(type_key) else {
                continue;
            };
            overrides.artworks[index] = ArtworkPolicyOverride {
                enabled: policy.enabled,
                sources: policy
                    .sources
                    .as_deref()
                    .and_then(ArtworkSources::from_keys),
                scraper_roles: policy
                    .scraper_roles
                    .as_deref()
                    .and_then(ScraperRoles::from_keys),
                overwrite: policy
                    .overwrite
                    .as_deref()
                    .and_then(ArtworkOverwrite::parse),
                max_count: policy
                    .max_count
                    .and_then(|count| u8::try_from(count.clamp(0, MAX_IMAGE_VARIANTS as i64)).ok()),
            };
        }
        levels[level.index()] = overrides;
    }
    ImageSelectionPolicy {
        poster: strategy.poster,
        backdrop: strategy.backdrop,
        artwork: strategy.artwork,
        banner: strategy.banner,
        logo: strategy.logo,
        thumbnail: strategy.thumbnail,
        disc: strategy.disc,
        wallpaper: strategy.wallpaper,
        thumbnail_scraping_mode,
        max_backdrop_count: strategy
            .max_backdrop_count
            .unwrap_or(DEFAULT_BACKDROP_MAX_COUNT),
        levels,
    }
}

fn candidate_payload(
    candidate: &StoredMetadataCandidate,
) -> Result<CandidatePayload, MetadataSelectionError> {
    if candidate.provider.trim().is_empty() || candidate.provider_id.trim().is_empty() {
        return Err(MetadataSelectionError::InvalidCandidate(
            "provider and provider ID are required".to_owned(),
        ));
    }
    let value: Value = serde_json::from_str(&candidate.candidate_json)
        .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
    let metadata = NfoMetadata {
        title: candidate_text(&value, &["title"]),
        original_title: candidate_text(&value, &["originalTitle", "original_title"]),
        overview: candidate_text(&value, &["overview", "plot"]),
        production_year: candidate_year(&value)?,
    };
    let tagline = candidate_text(&value, &["tagline", "Tagline"]);
    let website = candidate_text(&value, &["website", "Website", "homepage", "Homepage"]);
    let premiere_date = candidate_text(&value, &["premiereDate", "releaseDate", "release_date"]);
    let end_date = candidate_text(
        &value,
        &["endDate", "end_date", "lastAirDate", "last_air_date"],
    );
    let status = candidate_text(&value, &["status", "Status"]);
    let set_name = candidate_text(&value, &["setName", "set_name", "SetName"]);
    let set_id = candidate_text(&value, &["setId", "set_id", "SetId"]);
    let collection_name = candidate_text(&value, &["collectionName", "collection_name"]);
    let collection_provider_id =
        candidate_text(&value, &["collectionProviderId", "collection_provider_id"]);
    let original_language = candidate_text(&value, &["originalLanguage", "original_language"]);
    let rating = candidate_rating(&value)?;
    let votes = candidate_integer(&value, &["votes", "Votes", "voteCount", "vote_count"])?;
    let runtime = candidate_integer(&value, &["runtime", "Runtime"])?
        .and_then(|value| i32::try_from(value).ok());
    let certification = candidate_text(
        &value,
        &[
            "certification",
            "Certification",
            "officialRating",
            "OfficialRating",
            "mpaa",
        ],
    );
    let countries = candidate_string_array(&value, &["countries", "Countries", "country"]);
    let genres = candidate_string_array(&value, &["genres", "Genres", "genre"]);
    let studios = candidate_string_array(&value, &["studios", "Studios", "studio"]);
    let provider_ids = candidate_provider_ids(&value)?;
    let directors = candidate_credits(&value, "directors")?;
    let writers = candidate_credits(&value, "writers")?;
    let trailers: Vec<String> =
        candidate_string_array(&value, &["trailers", "Trailers", "trailer"])
            .into_iter()
            .filter(|url| is_http_url(url))
            .collect();
    let (images, typed_images_present) = candidate_images(&value);
    let poster_url = candidate_url(&value, &["posterUrl", "poster_url", "poster"]);
    let fanart_url = candidate_url(
        &value,
        &[
            "fanartUrl",
            "fanart_url",
            "backdropUrl",
            "backdrop_url",
            "backdrop",
        ],
    );
    let actors = candidate_actors(&value)?;
    if metadata.title.is_none()
        && metadata.original_title.is_none()
        && metadata.overview.is_none()
        && metadata.production_year.is_none()
        && rating.is_none()
        && tagline.is_none()
        && website.is_none()
        && premiere_date.is_none()
        && end_date.is_none()
        && status.is_none()
        && set_name.is_none()
        && set_id.is_none()
        && original_language.is_none()
        && votes.is_none()
        && runtime.is_none()
        && certification.is_none()
        && images.values().all(Vec::is_empty)
        && poster_url.is_none()
        && fanart_url.is_none()
        && actors.is_empty()
        && directors.is_empty()
        && writers.is_empty()
        && countries.is_empty()
        && genres.is_empty()
        && studios.is_empty()
        && provider_ids.is_empty()
        && trailers.is_empty()
    {
        return Err(MetadataSelectionError::InvalidCandidate(
            "candidate contains no writable metadata or images".to_owned(),
        ));
    }
    let movie_nfo = MovieNfoMetadata {
        base: metadata.clone(),
        rating,
        votes,
        tagline,
        premiered: premiere_date.clone(),
        releasedate: premiere_date.clone(),
        last_air_date: end_date.clone(),
        runtime,
        status: status.clone(),
        original_language: original_language.clone(),
        website,
        set_name,
        set_id,
        poster_url: poster_url.clone(),
        fanart_url: fanart_url.clone(),
        certification,
        countries,
        genres,
        studios,
        provider_ids,
        directors,
        writers,
        actors: actors.clone(),
        trailers,
    };
    Ok(CandidatePayload {
        metadata,
        movie_nfo,
        collection_name,
        collection_provider_id,
        premiere_date,
        end_date,
        status,
        original_language,
        rating,
        images,
        typed_images_present,
        poster_url,
        fanart_url,
        actors,
    })
}

fn candidate_integer(
    value: &Value,
    fields: &[&str],
) -> Result<Option<i64>, MetadataSelectionError> {
    let Some(raw) = fields.iter().find_map(|field| value.get(*field)) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    raw.as_i64().map(Some).ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("integer metadata field is invalid".to_owned())
    })
}

fn candidate_string_array(value: &Value, fields: &[&str]) -> Vec<String> {
    fields
        .iter()
        .find_map(|field| value.get(*field))
        .map(candidate_values)
        .unwrap_or_default()
}

fn candidate_provider_ids(
    value: &Value,
) -> Result<BTreeMap<String, String>, MetadataSelectionError> {
    let Some(raw) = value
        .get("providerIds")
        .or_else(|| value.get("provider_ids"))
    else {
        return Ok(BTreeMap::new());
    };
    let object = raw.as_object().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("providerIds must be an object".to_owned())
    })?;
    Ok(object
        .iter()
        .filter_map(|(provider, value)| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| (provider.to_owned(), value.to_owned()))
        })
        .collect())
}

fn candidate_credits(
    value: &Value,
    field: &str,
) -> Result<Vec<MovieNfoCredit>, MetadataSelectionError> {
    let Some(raw) = value.get(field) else {
        return Ok(Vec::new());
    };
    let credits = raw.as_array().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate(format!("{field} must be an array"))
    })?;
    Ok(credits
        .iter()
        .filter_map(|credit| {
            let object = credit.as_object()?;
            let id = object
                .get("providerId")
                .or_else(|| object.get("provider_id"))
                .or_else(|| object.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)?;
            let name = object.get("name").and_then(Value::as_str)?.trim();
            (valid_person_id(id) && !name.is_empty()).then(|| MovieNfoCredit {
                provider_id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect())
}

fn is_http_url(value: &str) -> bool {
    let value = value.trim();
    (value.starts_with("https://") || value.starts_with("http://")) && value.len() <= 2048
}

fn candidate_rating(value: &Value) -> Result<Option<f64>, MetadataSelectionError> {
    let Some(raw) = ["rating", "Rating", "voteAverage", "vote_average"]
        .iter()
        .find_map(|field| value.get(*field))
    else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let rating = raw.as_f64().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("rating must be a number".to_owned())
    })?;
    if !rating.is_finite() || !(0.0..=10.0).contains(&rating) {
        return Err(MetadataSelectionError::InvalidCandidate(
            "rating must be between 0 and 10".to_owned(),
        ));
    }
    Ok(Some(rating))
}

#[derive(Deserialize)]
struct CandidateActorCredits {
    #[serde(default)]
    actors: Vec<ActorCredit>,
}

fn candidate_actor_credits(
    candidate_json: &str,
) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    let candidate = serde_json::from_str::<CandidateActorCredits>(candidate_json)
        .map_err(|error| MetadataSelectionError::InvalidCandidate(error.to_string()))?;
    validate_candidate_actors(candidate.actors)
}

fn candidate_actors(value: &Value) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    let Some(raw) = value.get("actors") else {
        return Ok(Vec::new());
    };
    let actors = raw.as_array().ok_or_else(|| {
        MetadataSelectionError::InvalidCandidate("actors must be an array".to_owned())
    })?;
    let actors = actors
        .iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .map(|actor| {
            serde_json::from_value::<ActorCredit>(actor.clone()).map_err(|error| {
                MetadataSelectionError::InvalidCandidate(format!("actor is invalid: {error}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate_candidate_actors(actors)
}

fn validate_candidate_actors(
    actors: Vec<ActorCredit>,
) -> Result<Vec<ActorCredit>, MetadataSelectionError> {
    actors
        .into_iter()
        .take(MAX_MOVIE_NFO_ACTORS)
        .map(|actor| {
            let id = actor.id.trim();
            let name = actor.name.trim();
            if (!id.is_empty() && !valid_person_id(id)) || name.is_empty() {
                return Err(MetadataSelectionError::InvalidCandidate(
                    "actor provider ID and name are required".to_owned(),
                ));
            }
            Ok(ActorCredit {
                id: id.to_owned(),
                provider: actor.provider,
                name: name.to_owned(),
                ..actor
            })
        })
        .collect()
}

fn candidate_images(value: &Value) -> (BTreeMap<String, Vec<String>>, bool) {
    let Some(object) = value.get("images").and_then(Value::as_object) else {
        return (BTreeMap::new(), false);
    };
    let mut images = BTreeMap::new();
    for (key, raw) in object {
        let Some(image_type) = candidate_image_type(key) else {
            continue;
        };
        let urls = candidate_values(raw);
        if !urls.is_empty() {
            images.insert(image_type.to_owned(), urls);
        }
    }
    (images, true)
}

fn candidate_image_type(value: &str) -> Option<&'static str> {
    match value.to_ascii_uppercase().as_str() {
        "POSTER" => Some("POSTER"),
        "FANART" => Some("FANART"),
        "LOGO" => Some("LOGO"),
        "THUMB" | "THUMBNAIL" => Some("THUMB"),
        "BANNER" => Some("BANNER"),
        "DISC" | "DISCART" => Some("DISC"),
        "ART" | "ARTWORK" => Some("ART"),
        "WALLPAPER" => Some("WALLPAPER"),
        _ => None,
    }
}

fn candidate_values(value: &Value) -> Vec<String> {
    match value {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::String(value) if !value.trim().is_empty() => vec![value.trim().to_owned()],
        _ => Vec::new(),
    }
}

fn candidate_text(value: &Value, fields: &[&str]) -> Option<String> {
    fields.iter().find_map(|field| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn candidate_year(value: &Value) -> Result<Option<i32>, MetadataSelectionError> {
    let raw = value
        .get("productionYear")
        .or_else(|| value.get("production_year"))
        .or_else(|| value.get("release_date"));
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let year = if let Some(year) = raw.as_i64() {
        i32::try_from(year).ok()
    } else {
        raw.as_str()
            .and_then(|value| value.get(..4))
            .and_then(|value| value.parse::<i32>().ok())
    };
    match year {
        Some(year) if (1800..=2200).contains(&year) => Ok(Some(year)),
        _ => Err(MetadataSelectionError::InvalidCandidate(
            "production year is invalid".to_owned(),
        )),
    }
}

fn candidate_url(value: &Value, fields: &[&str]) -> Option<String> {
    fields
        .iter()
        .find_map(|field| value.get(*field).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| is_http_url(value))
        .map(str::to_owned)
}

fn candidate_view(
    row: StoredMetadataCandidate,
    current: Option<&StoredMediaMetadata>,
) -> Result<MetadataCandidateView, MetadataCandidateError> {
    let candidate: Value = serde_json::from_str(&row.candidate_json)
        .map_err(|error| MetadataCandidateError::InvalidCandidateJson(error.to_string()))?;
    Ok(candidate_view_with_value(row, current, candidate))
}

fn candidate_view_with_value(
    row: StoredMetadataCandidate,
    current: Option<&StoredMediaMetadata>,
    mut candidate: Value,
) -> MetadataCandidateView {
    if let Some(candidate) = candidate.as_object_mut() {
        candidate.remove("metadataDetailsVersion");
    }
    let field_diffs = current
        .map(|current| field_diffs(current, &candidate))
        .unwrap_or_default();
    MetadataCandidateView {
        id: row.id,
        item_id: row.item_id,
        item_title: row.item_title,
        provider: row.provider,
        provider_id: row.provider_id,
        candidate,
        score: row.score,
        status: row.status,
        expires_at: row.expires_at,
        field_diffs,
    }
}

fn field_diffs(current: &StoredMediaMetadata, candidate: &Value) -> Vec<MetadataFieldDiff> {
    let provenance =
        serde_json::from_str::<Value>(current.provenance_json.as_deref().unwrap_or("{}"))
            .unwrap_or_else(|_| json!({}));
    let fields = [
        (
            "title",
            Value::String(current.title.clone()),
            candidate_value(candidate, "title"),
        ),
        (
            "originalTitle",
            optional_string_value(current.original_title.as_deref()),
            candidate_value_alias(candidate, &["originalTitle", "original_title"]),
        ),
        (
            "overview",
            optional_string_value(current.overview.as_deref()),
            candidate_value(candidate, "overview"),
        ),
        (
            "productionYear",
            current
                .production_year
                .map(Value::from)
                .unwrap_or(Value::Null),
            candidate_production_year(candidate),
        ),
    ];
    fields
        .into_iter()
        .filter_map(|(field, current, candidate)| {
            let candidate = candidate?;
            (current != candidate).then(|| MetadataFieldDiff {
                field: field.to_owned(),
                current,
                candidate,
                provenance: provenance
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

fn optional_string_value(value: Option<&str>) -> Value {
    value.map(Value::from).unwrap_or(Value::Null)
}

fn candidate_value(candidate: &Value, field: &str) -> Option<Value> {
    candidate.get(field).and_then(|value| {
        (!value.is_null()).then(|| {
            value
                .as_str()
                .map(|value| Value::String(value.trim().to_owned()))
                .unwrap_or_else(|| value.clone())
        })
    })
}

fn candidate_value_alias(candidate: &Value, fields: &[&str]) -> Option<Value> {
    fields
        .iter()
        .find_map(|field| candidate_value(candidate, field))
}

fn candidate_production_year(candidate: &Value) -> Option<Value> {
    if let Some(value) = candidate_value_alias(candidate, &["productionYear", "production_year"]) {
        return Some(value);
    }
    candidate
        .get("release_date")
        .and_then(Value::as_str)
        .and_then(|value| value.get(..4))
        .and_then(|value| value.parse::<i64>().ok())
        .map(Value::from)
}

#[cfg(test)]
mod tests {
    use super::{
        ACTOR_METADATA_FETCH_CONCURRENCY, ArtworkOverwrite, COMPLETENESS_PLAN_ITEM_CONCURRENCY,
        EpisodeImagePolicy, FillMissingRequestPlan, ImageLevel, ImageSelectionPolicy,
        MAX_ACTOR_DETAIL_FETCHES, MetadataCandidateError, MetadataCandidateService,
        MetadataRequestPlan, MetadataSelectionMode, MetadataSelectionService, SCRAPER_IMAGE_TYPES,
        ScraperRoles, SelectionInputs, candidate_actor_credits, candidate_actors,
        candidate_disc_urls, candidate_images_by_type, candidate_payload, capability_needs_request,
        completeness_capabilities, credits_need_actor_relation_check,
        default_image_selection_policy, enrich_actor_metadata, explicitly_unavailable_image_types,
        generic_candidate_actors, image_attempt_identities, local_metadata_completeness_plan,
        merge_actor_values, merge_supplemental_movie_nfo, metadata_completeness_fingerprint,
        metadata_match_score, metadata_request_plan, metadata_request_plan_has_work,
        parse_image_selection_policy, replace_provider_id_with_candidate,
        run_bounded_completeness_plan_tasks, selected_scraper_provider_id,
    };
    use crate::application::images::ImageWriteService;
    use crate::application::scraper::{
        ScraperActorCredit, ScraperAdapter, ScraperCreditsResponse, ScraperError,
        ScraperExternalIdsResponse, ScraperFuture, ScraperGetRequest, ScraperImage,
        ScraperImageRequest, ScraperImagesResponse, ScraperItemType, ScraperMetadata,
        ScraperMetadataBundle, ScraperProvider, ScraperSearchRequest, ScraperSearchResponse,
        ScraperSearchResult, ScraperTrailersResponse,
    };
    use crate::application::thumbnail_policy::ThumbnailScrapingMode;
    use crate::storage::{Database, StoredMediaMetadata, StoredMetadataCapabilityAttempt};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::{Duration, sleep};

    #[test]
    fn candidate_provider_ids_replace_stale_case_variants() {
        let mut provider_ids = BTreeMap::from([
            ("imdb".to_owned(), "tt0093773".to_owned()),
            ("tmdb".to_owned(), "48193".to_owned()),
            ("douban".to_owned(), "1291543".to_owned()),
        ]);

        replace_provider_id_with_candidate(&mut provider_ids, "Imdb", "tt3829266");
        replace_provider_id_with_candidate(&mut provider_ids, "Tmdb", "346910");

        assert_eq!(
            provider_ids.get("Imdb").map(String::as_str),
            Some("tt3829266")
        );
        assert_eq!(provider_ids.get("Tmdb").map(String::as_str), Some("346910"));
        assert!(!provider_ids.contains_key("imdb"));
        assert!(!provider_ids.contains_key("tmdb"));
        assert_eq!(
            provider_ids.get("douban").map(String::as_str),
            Some("1291543")
        );
    }

    #[test]
    fn candidate_provider_id_ignores_empty_values() {
        let mut provider_ids = BTreeMap::from([("imdb".to_owned(), "tt0093773".to_owned())]);
        replace_provider_id_with_candidate(&mut provider_ids, "imdb", " ");
        replace_provider_id_with_candidate(&mut provider_ids, "", "tt3829266");
        assert_eq!(
            provider_ids.get("imdb").map(String::as_str),
            Some("tt0093773")
        );
    }

    #[test]
    fn confirmed_scraper_candidate_keeps_collection_provider_namespace() {
        let candidate = super::StoredMetadataCandidate {
            id: "candidate".to_owned(),
            item_id: "movie".to_owned(),
            provider: "TMDB".to_owned(),
            provider_id: "movie-599".to_owned(),
            candidate_json: json!({
                "title": "飞驰人生",
                "productionYear": 2019,
                "collectionName": "飞驰人生",
                "collectionProviderId": "1281825",
                "providerIds": {"Tmdb": "movie-599"}
            })
            .to_string(),
            score: 1.0,
            status: "PENDING".to_owned(),
            expires_at: None,
            item_title: "飞驰人生".to_owned(),
        };
        let payload = candidate_payload(&candidate).expect("candidate payload");
        assert!(payload.movie_nfo.set_name.is_none());
        assert!(payload.movie_nfo.set_id.is_none());
        let reference = crate::storage::GlobalMovieCollectionReference::from_scraper(
            &candidate.provider,
            &candidate.provider_id,
            payload
                .collection_provider_id
                .as_deref()
                .or(payload.movie_nfo.set_id.as_deref()),
            payload
                .collection_name
                .as_deref()
                .or(payload.movie_nfo.set_name.as_deref()),
            payload.metadata.production_year.map(i64::from),
        )
        .expect("confirmed candidate collection reference");

        assert_eq!(reference.movie_provider, "tmdb");
        assert_eq!(reference.movie_provider_id, "movie-599");
        assert_eq!(reference.collection_provider, "tmdb");
        assert_eq!(reference.collection_provider_id, "1281825");
        assert_eq!(reference.collection_title, "飞驰人生");
        assert_eq!(reference.sort_order, Some(2019));
    }

    #[tokio::test]
    async fn local_completeness_page_shares_movie_projection_and_relation_caches()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("movies");
        tokio::fs::create_dir_all(&root).await?;
        tokio::fs::write(root.join("First.mkv"), b"one").await?;
        tokio::fs::write(root.join("Second.mkv"), b"two").await?;
        tokio::fs::write(
            root.join("movie.nfo"),
            b"<movie><title>Shared movie</title><director>Director</director><writer>Writer</writer></movie>",
        )
        .await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM media_items WHERE item_type = 'MOVIE' ORDER BY id",
        )
        .fetch_all(database.pool())
        .await?;
        let metadata_by_item = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        let plan_inputs = item_ids
            .iter()
            .filter_map(|item_id| {
                metadata_by_item
                    .get(item_id)
                    .map(|(_, current)| (item_id.as_str(), current))
            })
            .collect::<Vec<_>>();
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );

        let plans = service
            .local_metadata_completeness_plans(&plan_inputs)
            .await?;
        let first_item_id = item_ids.first().ok_or("movie fixture has no items")?;
        let (_, stored_current) = metadata_by_item
            .get(first_item_id)
            .ok_or("movie metadata row missing")?;
        let mut current_with_projection = stored_current.clone();
        current_with_projection.nfo_metadata_json =
            Some(json!({"directors": [], "writers": []}).to_string());
        let mut contexts = database
            .list_media_item_writeback_contexts_by_ids(&item_ids)
            .await?;
        let mut context = contexts
            .remove(first_item_id)
            .ok_or("movie writeback context missing")?;
        context
            .source
            .as_mut()
            .ok_or("movie source path missing")?
            .root_path = root.join("missing-root").to_string_lossy().into_owned();
        let (database_projection_plan, _, _) = service
            .actual_request_plan_for_current(
                first_item_id,
                &current_with_projection,
                super::ImageSelectionPolicy::default(),
                0,
                Some(&context),
                Some(super::LocalCompletenessPlanningCaches::new([
                    first_item_id.clone()
                ])),
            )
            .await?;
        assert!(
            database_projection_plan.needs_credits,
            "a parsed database projection should avoid the invalid sidecar source"
        );

        for item_id in item_ids {
            let plan = plans
                .get(&item_id)
                .and_then(Option::as_ref)
                .ok_or("movie completeness plan missing")?;
            assert!(
                plan.capabilities
                    .iter()
                    .any(|(name, missing)| { name == "CREDITS" && *missing })
            );
        }
        Ok(())
    }

    #[derive(Clone)]
    struct DelayedActorAdapter {
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
    }

    impl ScraperAdapter for DelayedActorAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperSearchResponse::default())))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            let active = Arc::clone(&self.active);
            let maximum = Arc::clone(&self.maximum);
            Box::pin(async move {
                let active_count = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(active_count, Ordering::SeqCst);
                sleep(Duration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(ScraperMetadata {
                    item_type: Some("Person".to_owned()),
                    title: Some(request.provider_id),
                    overview: Some("Biography".to_owned()),
                    ..ScraperMetadata::default()
                })
            })
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Err(
                ScraperError::UnsupportedCapability("metadata.bundle".to_owned()),
            )))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    /// Search results for every resolution step, so the candidate loop runs to completion.
    struct ManyCandidateAdapter {
        candidates: usize,
    }

    impl ScraperAdapter for ManyCandidateAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            let items = (0..self.candidates)
                .map(|index| ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some(format!("Example {index}")),
                    original_title: Some(format!("Example {index}")),
                    provider_ids: BTreeMap::from([("tmdb".to_owned(), format!("movie-{index}"))]),
                    ..ScraperSearchResult::default()
                })
                .collect();
            Box::pin(std::future::ready(Ok(ScraperSearchResponse { items })))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadata {
                title: Some(request.provider_id),
                ..ScraperMetadata::default()
            })))
        }

        fn bundle(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadataBundle {
                metadata: ScraperMetadata {
                    title: Some(format!("Bundle {}", request.provider_id)),
                    ..ScraperMetadata::default()
                },
                // A non-empty image list keeps the search on the normal path; the empty-list
                // `NO_IMAGE` fallback still commits per candidate (out of S1's scope).
                images: ScraperImagesResponse {
                    images: vec![ScraperImage {
                        image_type: "POSTER".to_owned(),
                        url: "https://images.example.test/poster.jpg".to_owned(),
                        ..ScraperImage::default()
                    }],
                    original_language_mode: false,
                },
                ..ScraperMetadataBundle::default()
            })))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    /// Runs one fill-missing selection on a fresh library and reports its statement count and the
    /// title stored afterwards.
    ///
    /// A fresh fixture per run keeps the comparison honest: the first selection writes the NFO
    /// projection, which would change the second selection's statement shape.
    async fn selection_statement_count(
        use_snapshot: bool,
    ) -> Result<(usize, String), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
            storage::NewMetadataCandidate,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"movie").await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        sqlx::query("UPDATE media_items SET title = 'Database Title' WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        let candidate_json =
            json!({"providerIds": {"tmdb": "movie-9"}, "metadataFetched": true, "images": {}})
                .to_string();
        database
            .insert_metadata_candidates(&[NewMetadataCandidate {
                id: "snapshot-candidate",
                item_id: &item_id,
                provider: "tmdb",
                provider_id: "movie-9",
                candidate_json: &candidate_json,
                score: 90.0,
                expires_at: None,
            }])
            .await?;
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir.clone(),
        );
        let snapshot = if use_snapshot {
            let mut snapshot = database
                .find_media_item_metadata(&item_id)
                .await?
                .ok_or("item metadata missing")?;
            snapshot.title = "Snapshot Title".to_owned();
            Some(snapshot)
        } else {
            None
        };

        database.reset_query_count();
        service
            .select_with_scraper_and_policy(
                &item_id,
                "snapshot-candidate",
                MetadataSelectionMode::FillMissing,
                None,
                false,
                SelectionInputs {
                    image_policy: None,
                    current: snapshot.as_ref(),
                },
            )
            .await?;
        let statements = database.query_count();
        let title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
        database.close().await;
        Ok((statements, title))
    }

    #[tokio::test]
    async fn selection_reuses_the_callers_item_snapshot() -> Result<(), Box<dyn std::error::Error>>
    {
        let (with_snapshot, snapshot_title) = selection_statement_count(true).await?;
        let (without_snapshot, database_title) = selection_statement_count(false).await?;

        assert_eq!(
            snapshot_title, "Snapshot Title",
            "the selection must use the caller's snapshot instead of re-reading the row"
        );
        assert_eq!(database_title, "Database Title");
        assert_eq!(
            with_snapshot + 1,
            without_snapshot,
            "a snapshot selection must save exactly the media_items re-read"
        );
        Ok(())
    }

    /// A scanned movie library with one unconfirmed item, plus the config directory.
    async fn candidate_search_fixture()
    -> Result<(Database, String, tempfile::TempDir), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"movie").await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        Ok((database, item_id, directory))
    }

    /// Runs one manual 20-candidate search and reports its statement count and stored scores.
    async fn manual_search_statements(
        use_snapshot: bool,
    ) -> Result<(usize, Vec<(String, f64)>), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let adapter = ManyCandidateAdapter { candidates: 20 };
        let scraper = ScraperProvider::from_adapter(adapter);

        database.reset_metadata_write_transaction_count();
        database.reset_query_count();
        let page = if use_snapshot {
            let current = database
                .find_media_item_metadata(&item_id)
                .await?
                .ok_or("item metadata missing")?;
            database.reset_query_count();
            service
                .search_and_store_for_current(&item_id, "Example", None, &scraper, &current)
                .await?
        } else {
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await?
        };
        let statements = database.query_count();
        assert_eq!(page.items.len(), 20);
        let scores: Vec<(String, f64)> = sqlx::query_as(
            "SELECT provider_id, score FROM metadata_candidates
             WHERE item_id = ? ORDER BY provider_id",
        )
        .bind(&item_id)
        .fetch_all(database.pool())
        .await?;
        database.close().await;
        Ok((statements, scores))
    }

    #[tokio::test]
    async fn manual_candidate_search_commits_capability_rows_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());

        database.reset_metadata_write_transaction_count();
        let page = service
            .search_and_store(
                &item_id,
                "Example",
                None,
                &ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 20 }),
            )
            .await?;

        assert_eq!(page.items.len(), 20);
        // One transaction for the capability rows of all 20 candidates, one for the candidates
        // themselves (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S1).
        assert_eq!(
            database.metadata_write_transaction_count(),
            2,
            "a 20-candidate manual search must not commit once per candidate"
        );
        let capability_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metadata_capability_attempts
             WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(capability_rows, 60);
        database.close().await;
        Ok(())
    }

    /// Soft-deletes every catalog item in the fixture's database.
    async fn soft_delete_fixture_items(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("UPDATE media_items SET removed_at = unixepoch()")
            .execute(database.pool())
            .await?;
        Ok(())
    }

    /// Disables the fixture's library without touching its items.
    async fn disable_fixture_library(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("UPDATE libraries SET is_enabled = 0")
            .execute(database.pool())
            .await?;
        Ok(())
    }

    /// Inserts a plain season row in the fixture's library, enough to reach the child branch.
    async fn insert_season_item(database: &Database) -> Result<String, Box<dyn std::error::Error>> {
        let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items LIMIT 1")
            .fetch_one(database.pool())
            .await?;
        let item_id = "season-for-availability".to_owned();
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, season_number,
                    identification_status, has_available_source
                 ) VALUES (?, ?, 'SEASON', 'Season 1', 'season 1', 1, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        Ok(item_id)
    }

    async fn stored_candidate_count(
        database: &Database,
        item_id: &str,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?,
        )
    }

    // Manual searches used to reject soft-deleted items and items in disabled libraries through
    // the media-strategy lookup that also supplied the (now removed) width policy. Only the
    // availability result of that lookup must survive.

    #[tokio::test]
    async fn manual_movie_search_rejects_a_soft_deleted_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        soft_delete_fixture_items(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &item_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_movie_search_rejects_an_item_in_a_disabled_library()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        disable_fixture_library(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &item_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_search_rejects_a_soft_deleted_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, _movie_id, _directory) = candidate_search_fixture().await?;
        let season_id = insert_season_item(&database).await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        soft_delete_fixture_items(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&season_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &season_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_search_rejects_an_item_in_a_disabled_library()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, _movie_id, _directory) = candidate_search_fixture().await?;
        let season_id = insert_season_item(&database).await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        disable_fixture_library(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&season_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &season_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_search_with_the_callers_snapshot_skips_item_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let (with_snapshot, snapshot_scores) = manual_search_statements(true).await?;
        let (without_snapshot, database_scores) = manual_search_statements(false).await?;

        // The same rows, so the caller's snapshot changed nothing observable.
        assert_eq!(snapshot_scores, database_scores);
        // S3: the public entry point reads the item and then re-reads it for the returned page;
        // the snapshot entry point does neither.
        assert_eq!(
            with_snapshot + 2,
            without_snapshot,
            "passing the caller's snapshot must save the item read and the page re-read"
        );
        Ok(())
    }

    #[tokio::test]
    async fn actor_metadata_fetches_are_bounded_and_parallel() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter {
            active: Arc::clone(&active),
            maximum: Arc::clone(&maximum),
        });
        let mut actors = (0..8)
            .map(|index| super::ActorCredit {
                id: index.to_string(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: format!("Actor {index}"),
                character: None,
                order: Some(index),
                profile_url: None,
                person: None,
            })
            .collect::<Vec<_>>();

        enrich_actor_metadata(&scraper, &mut actors).await;

        assert!(actors.iter().all(|actor| actor.person.is_some()));
        assert!(maximum.load(Ordering::SeqCst) > 1);
        assert!(maximum.load(Ordering::SeqCst) <= ACTOR_METADATA_FETCH_CONCURRENCY);
    }

    #[tokio::test]
    async fn completeness_plan_page_tasks_are_bounded_and_keep_input_order() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let tasks = (0..12)
            .map(|index| {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                (
                    index,
                    Box::pin(async move {
                        let active_count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(active_count, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        index
                    }) as super::CompletenessPlanTask<usize>,
                )
            })
            .collect();

        let results = run_bounded_completeness_plan_tasks(tasks)
            .await
            .expect("bounded completeness planning tasks should join");

        assert_eq!(
            results.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            (0..12).collect::<Vec<_>>()
        );
        assert_eq!(
            results.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
            (0..12).collect::<Vec<_>>()
        );
        assert!(maximum.load(Ordering::SeqCst) > 1);
        assert!(maximum.load(Ordering::SeqCst) <= COMPLETENESS_PLAN_ITEM_CONCURRENCY);

        let error_tasks = (0..3)
            .map(|index| {
                (
                    index,
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(if index == 0 { 20 } else { 1 }))
                            .await;
                        Err::<usize, _>(if index == 0 {
                            "first input error"
                        } else {
                            "later error"
                        })
                    })
                        as super::CompletenessPlanTask<Result<usize, &'static str>>,
                )
            })
            .collect();
        let error_results = run_bounded_completeness_plan_tasks(error_tasks)
            .await
            .expect("bounded error tasks should join");
        let first_error = error_results
            .into_iter()
            .map(|(_, result)| result)
            .collect::<Result<Vec<_>, _>>()
            .expect_err("input-order error should be preserved");
        assert_eq!(first_error, "first input error");
    }

    #[tokio::test]
    async fn actor_metadata_enrichment_keeps_the_cast_limit_separate_from_detail_fetches() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter { active, maximum });
        let mut actors = (0..100)
            .map(|index| super::ActorCredit {
                id: index.to_string(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: format!("Actor {index}"),
                character: None,
                order: Some(index),
                profile_url: None,
                person: None,
            })
            .collect::<Vec<_>>();

        enrich_actor_metadata(&scraper, &mut actors).await;

        assert!(
            actors
                .iter()
                .take(MAX_ACTOR_DETAIL_FETCHES)
                .all(|actor| actor.person.is_some())
        );
        assert!(
            actors
                .iter()
                .skip(MAX_ACTOR_DETAIL_FETCHES)
                .all(|actor| actor.person.is_none())
        );
    }

    #[test]
    fn actor_enrichment_decodes_only_the_candidate_cast() {
        let actors = candidate_actor_credits(
            r#"{"actors":[{"id":"9","name":" Actor ","character":"Role","order":2}],"images":{"FANART":["https://example.test/backdrop.jpg"]},"largeUnusedField":{"value":"ignored"}}"#,
        )
        .expect("decode candidate cast");

        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].id, "9");
        assert_eq!(actors[0].name, "Actor");
        assert_eq!(actors[0].character.as_deref(), Some("Role"));
        assert_eq!(actors[0].order, Some(2));
    }

    #[test]
    fn cached_candidate_value_is_merged_without_reparsing_its_json() {
        let candidate = json!({
            "title": "Example",
            "providerIds": {"tmdb": "7"},
            "unknownField": {"preserved": true},
            "metadataFetched": false
        });
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &candidate
        ));

        let merged = MetadataCandidateService::merge_scraper_metadata_into_candidate(
            candidate,
            &ScraperMetadata {
                overview: Some("Fetched summary".to_owned()),
                provider_ids: BTreeMap::from([("imdb".to_owned(), "tt7".to_owned())]),
                ..ScraperMetadata::default()
            },
        )
        .expect("merge cached candidate value");

        assert_eq!(merged["overview"], "Fetched summary");
        assert_eq!(merged["providerIds"]["tmdb"], "7");
        assert_eq!(merged["providerIds"]["imdb"], "tt7");
        assert_eq!(merged["unknownField"]["preserved"], true);
        assert!(MetadataCandidateService::candidate_metadata_was_fetched(
            &merged
        ));
    }

    #[test]
    fn metadata_refresh_keeps_backdrop_images_as_fanart() {
        let enabled_types = default_image_selection_policy()
            .enabled_types()
            .collect::<Vec<_>>();

        assert!(enabled_types.contains(&"FANART"));
    }

    #[test]
    fn none_thumbnail_mode_removes_only_poster_and_thumb_from_scraper_types() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"NONE","poster":true,"thumbnail":true,"logo":true}}"#,
        )
        .expect("strategy JSON is valid");
        let enabled_types = policy.enabled_types().collect::<Vec<_>>();

        assert!(!enabled_types.contains(&"POSTER"));
        assert!(!enabled_types.contains(&"THUMB"));
        assert!(enabled_types.contains(&"FANART"));
        assert!(enabled_types.contains(&"LOGO"));
    }

    #[test]
    fn thumbnail_retry_uses_actual_missing_images_from_the_request_plan() {
        let mut policy = default_image_selection_policy();
        policy.thumbnail_scraping_mode = ThumbnailScrapingMode::ScraperFirst;
        let request_plan = FillMissingRequestPlan {
            requestable: MetadataRequestPlan {
                image_policy: Some(policy),
                missing_image_mask: 0,
                ..MetadataRequestPlan::default()
            },
            actual_missing_image_mask: 1,
        };
        assert!(MetadataSelectionService::should_schedule_thumbnail_scraper_retry(request_plan));

        assert!(
            !MetadataSelectionService::should_schedule_thumbnail_scraper_retry(
                FillMissingRequestPlan {
                    actual_missing_image_mask: 0,
                    ..request_plan
                }
            )
        );
        assert!(
            !MetadataSelectionService::should_schedule_thumbnail_scraper_retry(
                FillMissingRequestPlan {
                    requestable: MetadataRequestPlan {
                        image_policy: Some(ImageSelectionPolicy {
                            thumbnail_scraping_mode: ThumbnailScrapingMode::ScreenshotFirst,
                            ..policy
                        }),
                        ..request_plan.requestable
                    },
                    ..request_plan
                }
            )
        );
    }

    #[test]
    fn episode_stills_are_not_duplicated_into_other_backdrop_types() {
        let images = candidate_images_by_type(
            &[ScraperImage {
                image_type: "Backdrop".to_owned(),
                url: "https://images.example/episode.jpg".to_owned(),
                ..ScraperImage::default()
            }],
            ScraperItemType::Episode,
        );

        assert_eq!(
            images.get("FANART"),
            Some(&vec!["https://images.example/episode.jpg".to_owned()])
        );
        assert!(!images.contains_key("THUMB"));
        assert!(!images.contains_key("BANNER"));
    }

    #[test]
    fn empty_typed_images_only_settle_types_without_a_fallback_url() {
        // The provider returned nothing at all: every scraper image type stays settled.
        assert_eq!(
            explicitly_unavailable_image_types(None, None),
            SCRAPER_IMAGE_TYPES.to_vec()
        );
        // A poster URL keeps the poster-derived types requestable.
        let with_poster =
            explicitly_unavailable_image_types(Some("https://example.invalid/poster.jpg"), None);
        assert!(!with_poster.contains(&"POSTER"));
        assert!(!with_poster.contains(&"DISC"));
        assert!(with_poster.contains(&"FANART"));
        assert!(with_poster.contains(&"LOGO"));
        // A backdrop URL keeps every backdrop-derived type requestable.
        let with_backdrop =
            explicitly_unavailable_image_types(None, Some("https://example.invalid/backdrop.jpg"));
        for image_type in ["FANART", "THUMB", "BANNER", "ART", "WALLPAPER"] {
            assert!(
                !with_backdrop.contains(&image_type),
                "{image_type} should stay requestable"
            );
        }
        assert!(with_backdrop.contains(&"POSTER"));
        // Blank URLs are not artwork.
        assert_eq!(
            explicitly_unavailable_image_types(Some("  "), Some("")),
            SCRAPER_IMAGE_TYPES.to_vec()
        );
        // Both URLs present: only LOGO has no metadata fallback.
        assert_eq!(
            explicitly_unavailable_image_types(
                Some("https://example.invalid/poster.jpg"),
                Some("https://example.invalid/backdrop.jpg")
            ),
            vec!["LOGO"]
        );
    }

    #[test]
    fn fill_missing_request_plan_only_keeps_missing_capabilities() {
        let mut current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: Some("Example Movie".to_owned()),
            overview: Some("Overview".to_owned()),
            production_year: Some(2020),
            premiere_date: Some("2020-01-01".to_owned()),
            last_air_date: None,
            status: None,
            original_language: Some("en".to_owned()),
            rating: Some(8.0),
            provider_ids_json: Some(json!({"tmdb": "1", "imdb": "tt1"}).to_string()),
            metadata_scraper_id: Some("tmdb".to_owned()),
            identification_status: "ONLINE_CONFIRMED".to_owned(),
            scraper_id: Some("tmdb".to_owned()),
            provenance_json: Some(
                json!({
                    "title": "LOCAL_NFO",
                    "originalTitle": "LOCAL_NFO",
                    "overview": "LOCAL_NFO",
                    "productionYear": "LOCAL_NFO"
                })
                .to_string(),
            ),
            locked_fields_json: Some("[]".to_owned()),
            nfo_metadata_json: Some(
                json!({
                    "rating": 8.0,
                    "releaseDate": "2020-01-01",
                    "originalLanguage": "en",
                    "trailers": ["https://example.invalid/trailer"]
                })
                .to_string(),
            ),
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };

        let details = crate::application::nfo::LocalNfoDetails {
            trailers: vec!["https://example.invalid/trailer".to_owned()],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let plan = metadata_request_plan(&current, true, false, Some(&details));
        assert!(!plan.needs_metadata);
        assert!(plan.needs_images);
        assert!(!plan.needs_credits);
        assert!(!plan.needs_external_ids);
        assert!(!plan.needs_trailers);
        // Existing items are not re-scraped solely because their local NFO lacks
        // optional rich fields. A user-triggered full refresh still uses the full plan.
        let explicit_full_plan = MetadataRequestPlan::full();
        assert!(explicit_full_plan.needs_metadata);
        assert!(explicit_full_plan.needs_external_ids);
        assert!(explicit_full_plan.needs_trailers);

        let complete_provider_ids = current.provider_ids_json.clone();
        current.provider_ids_json = Some(json!({"tmdb": "1"}).to_string());
        let optional_details = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            writers: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "writer-1".to_owned(),
                name: "Writer".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        assert!(optional_details.tagline.is_none());
        assert!(optional_details.website.is_none());
        assert!(optional_details.certification.is_none());
        assert!(optional_details.countries.is_empty());
        assert!(optional_details.genres.is_empty());
        assert!(optional_details.studios.is_empty());
        let optional_details_plan =
            metadata_request_plan(&current, false, false, Some(&optional_details));
        assert!(!optional_details_plan.needs_metadata);
        assert!(optional_details_plan.needs_external_ids);
        assert!(optional_details_plan.needs_trailers);
        assert!(metadata_request_plan_has_work(optional_details_plan));
        let optional_details_completeness = local_metadata_completeness_plan(
            "movie-1",
            &current,
            optional_details_plan,
            optional_details_plan,
        )
        .expect("movie completeness plan is supported");
        assert!(
            !optional_details_completeness.has_requestable_capability,
            "optional trailers and external IDs must not alone enqueue automatic FILL_MISSING"
        );
        assert!(
            optional_details_completeness
                .capabilities
                .contains(&("EXTERNAL_IDS".to_owned(), true))
        );
        assert!(
            optional_details_completeness
                .capabilities
                .contains(&("TRAILERS".to_owned(), true))
        );
        let required_work_completeness = local_metadata_completeness_plan(
            "movie-1",
            &current,
            MetadataRequestPlan {
                needs_credits: true,
                ..optional_details_plan
            },
            MetadataRequestPlan {
                needs_credits: true,
                ..optional_details_plan
            },
        )
        .expect("movie completeness plan is supported");
        assert!(
            required_work_completeness.has_requestable_capability,
            "optional provider extras may accompany required automatic fill work"
        );
        current.provider_ids_json = complete_provider_ids;

        let poster_index = SCRAPER_IMAGE_TYPES
            .iter()
            .position(|image_type| *image_type == "POSTER")
            .expect("poster capability index");
        let fanart_index = SCRAPER_IMAGE_TYPES
            .iter()
            .position(|image_type| *image_type == "FANART")
            .expect("fanart capability index");
        let mut actual_plan = plan;
        actual_plan.image_policy = Some(default_image_selection_policy());
        actual_plan.missing_image_mask = (1_u16 << poster_index) | (1_u16 << fanart_index);
        let mut requestable_plan = actual_plan;
        requestable_plan.missing_image_mask = 1_u16 << poster_index;
        requestable_plan.needs_images = true;

        let completeness =
            local_metadata_completeness_plan("movie-1", &current, actual_plan, requestable_plan)
                .expect("movie completeness plan is supported");
        assert!(completeness.has_requestable_capability);
        assert_eq!(completeness.input_fingerprint.len(), 32);
        assert!(
            completeness
                .capabilities
                .contains(&("POSTER".to_owned(), true))
        );
        assert!(
            completeness
                .capabilities
                .contains(&("FANART".to_owned(), true))
        );
        assert!(
            completeness
                .capabilities
                .contains(&("METADATA".to_owned(), false))
        );
        assert_eq!(
            completeness.input_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,)
        );

        let mut poster_disabled_policy = default_image_selection_policy();
        poster_disabled_policy.poster = false;
        let mut poster_disabled_plan = actual_plan;
        poster_disabled_plan.image_policy = Some(poster_disabled_policy);
        let disabled_capabilities = completeness_capabilities(&current, poster_disabled_plan);
        assert!(
            !disabled_capabilities
                .iter()
                .any(|(capability, _)| capability == "POSTER")
        );
        assert!(disabled_capabilities.contains(&("FANART".to_owned(), true)));
        assert_ne!(
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            metadata_completeness_fingerprint(
                "movie-1",
                &current,
                poster_disabled_plan,
                requestable_plan,
            ),
            "an image policy change updates the input fingerprint"
        );

        let no_requestable_image_plan = local_metadata_completeness_plan(
            "movie-1",
            &current,
            actual_plan,
            MetadataRequestPlan {
                needs_metadata: false,
                needs_images: false,
                missing_image_mask: 0,
                ..actual_plan
            },
        )
        .expect("movie completeness plan is supported");
        assert!(
            no_requestable_image_plan
                .capabilities
                .contains(&("POSTER".to_owned(), true))
        );
        assert!(!no_requestable_image_plan.has_requestable_capability);
        let unavailable_attempts = [StoredMetadataCapabilityAttempt {
            provider: "tmdb".to_owned(),
            provider_id: "1".to_owned(),
            capability: "CREDITS".to_owned(),
            status: "UNAVAILABLE".to_owned(),
            next_retry_at: None,
        }];
        let identity = ("tmdb".to_owned(), "1".to_owned());
        assert!(!capability_needs_request(
            &unavailable_attempts,
            Some(&identity),
            "CREDITS"
        ));
        assert!(capability_needs_request(
            &unavailable_attempts,
            Some(&identity),
            "TRAILERS"
        ));
        assert!(
            capability_needs_request(&unavailable_attempts, None, "CREDITS"),
            "attempt history cannot apply until a provider identity is selected"
        );
        assert!(
            image_attempt_identities(None).is_empty(),
            "image attempt history cannot apply until a provider identity is selected"
        );

        let first_fingerprint = completeness.input_fingerprint;
        current.overview = Some("Updated local overview".to_owned());
        assert_eq!(
            first_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            "unrelated metadata changes must not requeue every missing capability"
        );
        current.provider_ids_json = Some(serde_json::json!({"tmdb": "changed"}).to_string());
        assert_ne!(
            first_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            "provider identity changes must update the input fingerprint"
        );
        current.item_type = "VIDEO".to_owned();
        assert!(
            local_metadata_completeness_plan("movie-1", &current, actual_plan, requestable_plan,)
                .is_none(),
            "unsupported video types do not create online completeness plans"
        );
    }

    #[test]
    fn old_candidate_metadata_cache_is_not_treated_as_complete_details() {
        let missing_version =
            serde_json::from_str::<serde_json::Value>(r#"{"metadataFetched":true}"#)
                .expect("valid candidate JSON");
        let not_fetched = serde_json::from_str::<serde_json::Value>(
            r#"{"metadataFetched":false,"metadataDetailsVersion":2}"#,
        )
        .expect("valid candidate JSON");
        let current_details = serde_json::from_str::<serde_json::Value>(
            r#"{"metadataFetched":true,"metadataDetailsVersion":2}"#,
        )
        .expect("valid candidate JSON");
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &missing_version
        ));
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &not_fetched
        ));
        assert!(MetadataCandidateService::candidate_metadata_was_fetched(
            &current_details
        ));
    }

    #[test]
    fn fill_missing_reuses_provider_id_when_item_scraper_is_not_persisted() {
        let current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: None,
            overview: None,
            production_year: Some(2020),
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            rating: None,
            provider_ids_json: Some(json!({"tmdb": "603"}).to_string()),
            metadata_scraper_id: None,
            identification_status: "LOCAL_CONFIRMED".to_owned(),
            scraper_id: None,
            provenance_json: None,
            locked_fields_json: None,
            nfo_metadata_json: None,
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter {
            active: Arc::new(AtomicUsize::new(0)),
            maximum: Arc::new(AtomicUsize::new(0)),
        });

        assert_eq!(
            selected_scraper_provider_id(&current, &scraper).as_deref(),
            Some("603")
        );
    }

    #[test]
    fn locked_missing_fields_do_not_keep_metadata_requests_pending() {
        let current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: Some("Example Movie".to_owned()),
            overview: None,
            production_year: Some(2020),
            premiere_date: Some("2020-01-01".to_owned()),
            last_air_date: None,
            status: None,
            original_language: Some("en".to_owned()),
            rating: Some(8.0),
            provider_ids_json: Some(json!({"tmdb": "1", "imdb": "tt1"}).to_string()),
            metadata_scraper_id: Some("tmdb".to_owned()),
            identification_status: "ONLINE_CONFIRMED".to_owned(),
            scraper_id: Some("tmdb".to_owned()),
            provenance_json: Some(
                json!({
                    "title": "LOCAL_NFO",
                    "originalTitle": "LOCAL_NFO",
                    "productionYear": "LOCAL_NFO"
                })
                .to_string(),
            ),
            locked_fields_json: Some(json!(["overview"]).to_string()),
            nfo_metadata_json: None,
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };
        let details = crate::application::nfo::LocalNfoDetails {
            trailers: vec!["https://example.invalid/trailer".to_owned()],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let plan = metadata_request_plan(&current, false, false, Some(&details));
        assert!(!plan.needs_metadata);
    }

    #[test]
    fn credits_relation_check_is_needed_only_when_local_crew_details_are_complete() {
        let missing_director = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let complete_crew = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            writers: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "writer-1".to_owned(),
                name: "Writer".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };

        assert!(!credits_need_actor_relation_check(None));
        assert!(!credits_need_actor_relation_check(Some(&missing_director)));
        assert!(credits_need_actor_relation_check(Some(&complete_crew)));
    }

    #[test]
    fn scraper_cast_becomes_ordered_candidate_actor_data() {
        let actors = candidate_actors(&json!({
            "actors": [
                {
                    "id": "person-9",
                    "provider": "douban",
                    "name": " 演员甲 ",
                    "character": "角色甲",
                    "profileUrl": "https://images.example/profile.jpg",
                    "order": 0
                },
                {"id": "person-10", "name": "演员乙", "order": 1}
            ]
        }))
        .expect("scraper cast should parse");

        assert_eq!(actors[0].name, "演员甲");
        assert_eq!(actors[0].character.as_deref(), Some("角色甲"));
        assert_eq!(
            actors[0].profile_url.as_deref(),
            Some("https://images.example/profile.jpg")
        );
        assert_eq!(actors[1].id, "person-10");
    }

    #[test]
    fn movie_candidate_cast_is_bounded_to_100_and_keeps_provider_order() {
        let credits = (0..105)
            .map(|order| ScraperActorCredit {
                provider_id: order.to_string(),
                name: Some(format!("Actor {order}")),
                character: Some(format!("Character {order}")),
                order: Some(order),
                profile_url: None,
            })
            .collect::<Vec<_>>();

        let actors = generic_candidate_actors(&credits);

        assert_eq!(actors.len(), 100);
        assert_eq!(actors[0].name, "Actor 0");
        assert_eq!(actors[99].name, "Actor 99");
        assert_eq!(actors[99].order, Some(99));

        let candidate_values = (0..105)
            .map(|order| {
                json!({
                    "id": format!("person-{order}"),
                    "provider": "tmdb",
                    "name": format!("Actor {order}"),
                    "character": format!("Character {order}"),
                    "order": order
                })
            })
            .collect::<Vec<_>>();
        let parsed = candidate_actors(&json!({ "actors": candidate_values }))
            .expect("bounded candidate cast should parse");
        assert_eq!(parsed.len(), 100);
        assert_eq!(parsed[99].name, "Actor 99");
        assert_eq!(parsed[99].order, Some(99));
    }

    #[test]
    fn candidate_actors_allow_provider_scoped_ids() {
        let result = candidate_actors(&json!({
            "actors": [{"id": "person-9", "name": "演员甲"}]
        }));

        let actors = result.expect("provider-scoped actor ID");
        assert_eq!(actors[0].id, "person-9");
    }

    #[test]
    fn candidate_actors_allow_missing_provider_ids() {
        let result = candidate_actors(&json!({
            "actors": [{"name": "本地演员", "character": "本地角色"}]
        }))
        .expect("actor name is enough for display");

        assert_eq!(result.len(), 1);
        assert!(result[0].id.is_empty());
        assert_eq!(result[0].name, "本地演员");
    }

    #[test]
    fn metadata_match_score_requires_title_agreement_before_year_bonus() {
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Other Movie"),
                None,
                Some(2020),
            ),
            0.0
        );
    }

    #[test]
    fn metadata_match_score_keeps_missing_year_below_auto_match_threshold() {
        assert_eq!(
            metadata_match_score("Example Movie", None, Some("Example Movie"), None, None),
            65.0
        );
    }

    #[test]
    fn metadata_match_score_rewards_same_or_nearby_years() {
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2020),
            ),
            95.0
        );
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2021),
            ),
            85.0
        );
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2015),
            ),
            45.0
        );
    }

    #[test]
    fn supplemental_merge_appends_unique_lists_and_keeps_existing_first() {
        let mut candidate = crate::application::nfo::MovieNfoMetadata {
            genres: vec!["动作".to_owned(), "科幻".to_owned()],
            studios: vec!["主制作公司".to_owned()],
            directors: vec![crate::application::nfo::MovieNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "主导演".to_owned(),
            }],
            actors: vec![super::ActorCredit {
                id: "actor-2".to_owned(),
                provider: Some("supplement".to_owned()),
                identities: Vec::new(),
                name: "补充演员".to_owned(),
                character: None,
                order: Some(1),
                profile_url: None,
                person: None,
            }],
            provider_ids: [
                ("tmdb".to_owned(), "main-1".to_owned()),
                ("imdb".to_owned(), "tt-supplement".to_owned()),
            ]
            .into_iter()
            .collect(),
            trailers: vec!["https://video.example/supplement".to_owned()],
            ..Default::default()
        };
        let existing = crate::application::nfo::LocalNfoProjection {
            details: crate::application::nfo::LocalNfoDetails {
                genres: vec!["动作".to_owned(), "本地类型".to_owned()],
                studios: vec!["主制作公司".to_owned(), "本地制作公司".to_owned()],
                directors: vec![crate::application::nfo::LocalNfoCredit {
                    provider_id: "director-1".to_owned(),
                    name: "主导演".to_owned(),
                }],
                provider_ids: [("tmdb".to_owned(), "local-1".to_owned())]
                    .into_iter()
                    .collect(),
                trailers: vec!["https://video.example/main".to_owned()],
                ..Default::default()
            },
            actors: vec![super::ActorCredit {
                id: "actor-1".to_owned(),
                provider: Some("main".to_owned()),
                identities: Vec::new(),
                name: "主演员".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
            ..Default::default()
        };

        merge_supplemental_movie_nfo(&mut candidate, Some(&existing), true);

        assert_eq!(candidate.genres, ["动作", "本地类型", "科幻"]);
        assert_eq!(candidate.studios, ["主制作公司", "本地制作公司"]);
        assert_eq!(candidate.directors.len(), 1);
        assert_eq!(
            candidate.trailers,
            [
                "https://video.example/main",
                "https://video.example/supplement"
            ]
        );
        assert_eq!(candidate.actors.len(), 2);
        assert_eq!(candidate.provider_ids["tmdb"], "main-1");
        assert_eq!(candidate.provider_ids["imdb"], "tt-supplement");
    }

    #[test]
    fn supplemental_actor_merge_fills_missing_fields_without_duplicate() {
        let existing = [super::ActorCredit {
            id: "actor-1".to_owned(),
            provider: Some("main".to_owned()),
            identities: Vec::new(),
            name: "主演员".to_owned(),
            character: None,
            order: Some(0),
            profile_url: None,
            person: None,
        }];
        let incoming = [super::ActorCredit {
            id: "actor-1".to_owned(),
            provider: Some("main".to_owned()),
            identities: Vec::new(),
            name: "补充来源演员名".to_owned(),
            character: Some("补充角色".to_owned()),
            order: Some(4),
            profile_url: Some("https://images.example/actor-1.jpg".to_owned()),
            person: Some(crate::application::people::PersonMetadata {
                biography: Some("补充人物简介".to_owned()),
                ..Default::default()
            }),
        }];

        let merged = merge_actor_values(&existing, &incoming);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "主演员");
        assert_eq!(merged[0].character.as_deref(), Some("补充角色"));
        assert_eq!(merged[0].order, Some(0));
        assert_eq!(
            merged[0].profile_url.as_deref(),
            Some("https://images.example/actor-1.jpg")
        );
        assert_eq!(
            merged[0]
                .person
                .as_ref()
                .and_then(|person| person.biography.as_deref()),
            Some("补充人物简介")
        );
    }

    #[test]
    fn fill_missing_movie_nfo_fills_actor_profile_urls_and_identities_without_appending_new_actors()
    {
        let mut candidate = crate::application::nfo::MovieNfoMetadata {
            actors: vec![
                super::ActorCredit {
                    id: "6384".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Keanu Reeves".to_owned(),
                    character: Some("Neo".to_owned()),
                    order: Some(0),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/keanu.jpg".to_owned()),
                    person: None,
                },
                super::ActorCredit {
                    id: "2975".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Laurence Fishburne".to_owned(),
                    character: Some("Morpheus".to_owned()),
                    order: Some(1),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/laurence.jpg".to_owned()),
                    person: None,
                },
                super::ActorCredit {
                    id: "530".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Carrie-Anne Moss".to_owned(),
                    character: Some("Trinity".to_owned()),
                    order: Some(2),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/carrie.jpg".to_owned()),
                    person: None,
                },
            ],
            ..Default::default()
        };
        let existing = crate::application::nfo::LocalNfoProjection {
            actors: vec![
                super::ActorCredit {
                    id: "6384".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: vec![crate::application::people::PersonIdentity {
                        provider: "tmdb".to_owned(),
                        id: "6384".to_owned(),
                    }],
                    name: "基努·里维斯".to_owned(),
                    character: Some("尼奥".to_owned()),
                    order: Some(0),
                    profile_url: None,
                    person: None,
                },
                super::ActorCredit {
                    id: String::new(),
                    provider: None,
                    identities: Vec::new(),
                    name: "Laurence Fishburne".to_owned(),
                    character: Some("墨菲斯".to_owned()),
                    order: Some(1),
                    profile_url: None,
                    person: None,
                },
            ],
            ..Default::default()
        };

        merge_supplemental_movie_nfo(&mut candidate, Some(&existing), false);

        assert_eq!(
            candidate.actors.len(),
            2,
            "fill-missing must keep the existing NFO actor list without appending extra online actors"
        );
        assert_eq!(candidate.actors[0].name, "基努·里维斯");
        assert_eq!(candidate.actors[0].character.as_deref(), Some("尼奥"));
        assert_eq!(
            candidate.actors[0].profile_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/keanu.jpg")
        );
        assert_eq!(candidate.actors[1].name, "Laurence Fishburne");
        assert_eq!(candidate.actors[1].character.as_deref(), Some("墨菲斯"));
        assert_eq!(candidate.actors[1].id, "2975");
        assert_eq!(candidate.actors[1].provider.as_deref(), Some("tmdb"));
        assert!(
            candidate.actors[1].profile_url.as_deref()
                == Some("https://image.tmdb.org/t/p/w500/laurence.jpg")
        );
    }

    #[test]
    fn requestable_metadata_plan_controls_actor_profile_retries_by_credits_and_backoff() {
        let identity = ("tmdb".to_owned(), "603".to_owned());
        let actual_plan = MetadataRequestPlan {
            needs_actor_profiles: true,
            ..MetadataRequestPlan::default()
        };
        let available_credits = (
            vec![crate::storage::StoredMetadataCapabilityAttempt {
                provider: "tmdb".to_owned(),
                provider_id: "603".to_owned(),
                capability: "CREDITS".to_owned(),
                status: "AVAILABLE".to_owned(),
                next_retry_at: None,
            }],
            Vec::new(),
        );
        let plan_with_available = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            None,
        );
        assert!(
            plan_with_available.needs_actor_profiles,
            "an existing AVAILABLE credits attempt must still allow syncing missing actor profiles"
        );

        let unavailable_credits = (
            vec![crate::storage::StoredMetadataCapabilityAttempt {
                provider: "tmdb".to_owned(),
                provider_id: "603".to_owned(),
                capability: "CREDITS".to_owned(),
                status: "UNAVAILABLE".to_owned(),
                next_retry_at: None,
            }],
            Vec::new(),
        );
        let plan_with_unavailable = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&unavailable_credits),
            None,
        );
        assert!(
            !plan_with_unavailable.needs_actor_profiles,
            "an explicit UNAVAILABLE credits attempt must suppress actor profile fetches"
        );

        let plan_in_backoff = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            Some(i64::MAX),
        );
        assert!(
            !plan_in_backoff.needs_actor_profiles,
            "an unexpired profile sync backoff must suppress actor profile retries"
        );

        let plan_after_backoff = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            Some(0),
        );
        assert!(
            plan_after_backoff.needs_actor_profiles,
            "an expired profile sync backoff must allow retrying actor profile downloads"
        );
    }

    #[test]
    fn level_policies_match_the_flat_switches_when_no_levels_are_stored() {
        let strategies = [
            default_image_selection_policy(),
            parse_image_selection_policy(
                r#"{"images":{"poster":true,"thumbnailScrapingMode":"NONE","thumbnail":true,"logo":true}}"#,
            )
            .expect("strategy JSON is valid"),
            parse_image_selection_policy(
                r#"{"images":{"poster":false,"backdrop":false,"artwork":true,"banner":true,"logo":false,"thumbnail":false,"disc":true,"wallpaper":true,"thumbnailScrapingMode":"SCREENSHOT_FIRST"}}"#,
            )
            .expect("strategy JSON is valid"),
        ];
        for policy in strategies {
            let flat = policy.enabled_types().collect::<Vec<_>>();
            for level in ImageLevel::ALL {
                assert_eq!(
                    policy.enabled_types_for(level).collect::<Vec<_>>(),
                    flat,
                    "level {level:?} must inherit the flat switches"
                );
            }
        }
    }

    #[test]
    fn level_overrides_do_not_leak_into_other_levels() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"poster":true,"logo":true,"thumbnail":true,"levels":{"season":{"artworks":{"poster":{"enabled":false},"logo":{"enabled":true}}}}}}"#,
        )
        .expect("strategy JSON is valid");

        assert!(
            !policy
                .enabled_types_for(ImageLevel::Season)
                .any(|image_type| image_type == "POSTER")
        );
        assert!(
            policy
                .enabled_types_for(ImageLevel::Season)
                .any(|image_type| image_type == "LOGO")
        );
        for level in [ImageLevel::Movie, ImageLevel::Series, ImageLevel::Episode] {
            assert!(
                policy
                    .enabled_types_for(level)
                    .any(|image_type| image_type == "POSTER"),
                "level {level:?} must keep the inherited poster switch"
            );
        }
        assert!(
            policy
                .enabled_types()
                .any(|image_type| image_type == "POSTER")
        );
    }

    #[test]
    fn backdrop_switch_controls_fanart_for_every_level() {
        let policy =
            parse_image_selection_policy(r#"{"images":{"backdrop":false}}"#).expect("valid JSON");

        assert!(
            !policy
                .enabled_types()
                .any(|image_type| image_type == "FANART")
        );
        for level in ImageLevel::ALL {
            assert!(
                !policy
                    .enabled_types_for(level)
                    .any(|image_type| image_type == "FANART")
            );
            let cell = policy.type_policy(level, "FANART").expect("fanart cell");
            assert!(!cell.enabled);
        }
    }

    #[test]
    fn type_policy_defaults_come_from_the_flat_limits_and_level_values_win() {
        // Strategies saved by older versions still carry `minDownloadWidth` / `minWidth`;
        // they are accepted and ignored, so only the remaining flat and cell limits apply.
        let policy = parse_image_selection_policy(
            r#"{"images":{"poster":true,"artwork":true,"maxBackdropCount":3,"minDownloadWidth":1920,
                 "levels":{"series":{"artworks":{"artwork":{"maxCount":1,"minWidth":720,"overwrite":"KEEP","sources":["SCRAPER"],"scraperRoles":["PRIMARY"]}}}}}}"#,
        )
        .expect("strategy JSON is valid");

        let movie_art = policy
            .type_policy(ImageLevel::Movie, "ART")
            .expect("art cell");
        assert_eq!(movie_art.max_count, 3);
        assert_eq!(movie_art.overwrite, ArtworkOverwrite::Inherit);
        assert!(movie_art.sources.scraper && movie_art.sources.screenshot);

        let series_art = policy
            .type_policy(ImageLevel::Series, "ART")
            .expect("art cell");
        assert_eq!(series_art.max_count, 1);
        assert_eq!(series_art.overwrite, ArtworkOverwrite::Keep);
        assert!(series_art.sources.scraper);
        assert!(!series_art.sources.screenshot);
        assert!(series_art.scraper_roles.primary);
        assert!(!series_art.scraper_roles.backup);

        let poster = policy
            .type_policy(ImageLevel::Movie, "POSTER")
            .expect("poster cell");
        assert_eq!(poster.max_count, 1);
    }

    #[test]
    fn episode_image_policy_defaults_from_the_thumbnail_mode_and_respects_overrides() {
        let scraper_first =
            parse_image_selection_policy(r#"{"images":{"thumbnailScrapingMode":"SCRAPER_FIRST"}}"#)
                .expect("valid JSON");
        assert_eq!(
            scraper_first.episode_image_policy(),
            EpisodeImagePolicy::ScraperStill
        );

        let screenshots = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"SCREENSHOT_FIRST"}}"#,
        )
        .expect("valid JSON");
        assert_eq!(
            screenshots.episode_image_policy(),
            EpisodeImagePolicy::LocalScreenshot
        );

        let disabled =
            parse_image_selection_policy(r#"{"images":{"thumbnailScrapingMode":"NONE"}}"#)
                .expect("valid JSON");
        assert_eq!(disabled.episode_image_policy(), EpisodeImagePolicy::None);

        let overridden = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"SCRAPER_FIRST","levels":{"episode":{"episodeImagePolicy":"LOCAL_SCREENSHOT"}}}}"#,
        )
        .expect("valid JSON");
        assert_eq!(
            overridden.episode_image_policy(),
            EpisodeImagePolicy::LocalScreenshot
        );
    }

    #[test]
    fn unknown_level_and_type_keys_are_ignored_at_parse_time() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"levels":{"collection":{"artworks":{"poster":{"enabled":false}}},"movie":{"artworks":{"scene":{"enabled":false}}}}}}"#,
        )
        .expect("valid JSON");

        assert!(
            policy
                .enabled_types_for(ImageLevel::Movie)
                .any(|image_type| image_type == "POSTER")
        );
    }

    #[test]
    fn image_selection_policy_stays_small_enough_to_copy() {
        let size = std::mem::size_of::<ImageSelectionPolicy>();
        assert!(size <= 512, "image selection policy grew to {size} bytes");
    }

    #[test]
    fn candidate_images_keep_low_width_urls_for_every_level() {
        let images = vec![
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-small".to_owned(),
                width: Some(640),
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-large".to_owned(),
                width: Some(2000),
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-unknown".to_owned(),
                width: None,
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Backdrop".to_owned(),
                url: "https://images.example/backdrop".to_owned(),
                width: Some(1280),
                ..ScraperImage::default()
            },
        ];

        let movie = candidate_images_by_type(&images, ScraperItemType::Movie);
        assert_eq!(
            movie.get("POSTER"),
            Some(&vec![
                "https://images.example/poster-small".to_owned(),
                "https://images.example/poster-large".to_owned(),
                "https://images.example/poster-unknown".to_owned()
            ]),
            "a 640px poster must no longer be dropped before it is stored"
        );
        assert_eq!(
            movie.get("FANART"),
            Some(&vec!["https://images.example/backdrop".to_owned()])
        );
        let movie_disc = candidate_disc_urls(&movie);
        assert!(
            movie_disc.explicit.is_empty(),
            "a poster typed image must not become explicit disc artwork"
        );
        assert_eq!(
            movie_disc.poster_fallback,
            movie.get("POSTER").cloned().unwrap_or_default(),
            "poster typed images only reach DISC as a fallback"
        );

        let episode = candidate_images_by_type(&images, ScraperItemType::Episode);
        assert_eq!(
            episode.get("FANART"),
            Some(&vec!["https://images.example/backdrop".to_owned()])
        );
        assert!(
            !episode.contains_key("THUMB"),
            "episode stills are not duplicated into other backdrop types"
        );
    }

    #[test]
    fn explicit_disc_candidates_keep_the_poster_fallback_for_a_later_attempt() {
        let poster = "https://images.example/poster".to_owned();
        let disc = "https://images.example/disc".to_owned();
        let mut combined = BTreeMap::new();
        combined.insert("POSTER".to_owned(), vec![poster.clone()]);
        combined.insert("DISC".to_owned(), vec![poster.clone(), disc.clone()]);
        let urls = candidate_disc_urls(&combined);
        assert_eq!(urls.explicit, vec![disc.clone()]);
        assert_eq!(
            urls.poster_fallback,
            vec![poster.clone()],
            "the poster URLs must stay available when every explicit Disc URL fails"
        );

        let mut explicit_only = BTreeMap::new();
        explicit_only.insert("DISC".to_owned(), vec![disc.clone()]);
        let urls = candidate_disc_urls(&explicit_only);
        assert_eq!(urls.explicit, vec![disc]);
        assert!(urls.poster_fallback.is_empty());

        let mut poster_only = BTreeMap::new();
        poster_only.insert("POSTER".to_owned(), vec![poster.clone()]);
        poster_only.insert("DISC".to_owned(), vec![poster.clone()]);
        let urls = candidate_disc_urls(&poster_only);
        assert!(urls.explicit.is_empty());
        assert_eq!(urls.poster_fallback, vec![poster]);

        let urls = candidate_disc_urls(&BTreeMap::new());
        assert!(urls.explicit.is_empty());
        assert!(urls.poster_fallback.is_empty());
    }

    #[test]
    fn scraper_role_policy_accepts_the_configured_roles() {
        let primary_only = ScraperRoles {
            primary: true,
            backup: false,
            supplement: false,
        };
        assert!(primary_only.allows("PRIMARY"));
        assert!(primary_only.allows("BOTH"));
        assert!(!primary_only.allows("BACKUP"));
        assert!(!primary_only.allows("SUPPLEMENT"));
        assert!(primary_only.allows("UNKNOWN-ROLE"));

        let supplement_only = ScraperRoles {
            primary: false,
            backup: false,
            supplement: true,
        };
        assert!(!supplement_only.allows("PRIMARY"));
        assert!(!supplement_only.allows("BOTH"));
        assert!(supplement_only.allows("SUPPLEMENT"));
    }

    #[tokio::test]
    async fn local_metadata_completeness_plans_succeed_for_hyphen_season_and_flat_series_strm()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("Shows");
        let hyphen_season = root
            .join("2019")
            .join("优雅的母女 (2019) {tmdb-94952}")
            .join("Season 1 - CMCTV");
        let flat_series = root.join("Flat Show (2025)");
        tokio::fs::create_dir_all(&hyphen_season).await?;
        tokio::fs::create_dir_all(&flat_series).await?;
        tokio::fs::write(
            hyphen_season.join("优雅的母女-S01E01-1080p-H.265.25fps-AAC 2.0-CMCTV.strm"),
            "http://example.invalid/1\n",
        )
        .await?;
        tokio::fs::write(
            flat_series.join("Flat.Show.S01E01.strm"),
            "http://example.invalid/2\n",
        )
        .await?;
        tokio::fs::write(root.join("Stray.S01E01.strm"), "http://example.invalid/3\n").await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;

        let item_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM media_items WHERE library_id = ? ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert!(!item_ids.is_empty());
        let metadata_by_item = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        let plan_inputs = item_ids
            .iter()
            .filter_map(|item_id| {
                metadata_by_item
                    .get(item_id)
                    .map(|(_, current)| (item_id.as_str(), current))
            })
            .collect::<Vec<_>>();
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );

        let plans = service
            .local_metadata_completeness_plans(&plan_inputs)
            .await?;
        assert_eq!(plans.len(), item_ids.len());
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_plan_and_selection_succeed_for_root_series_and_missing_source()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let shows_root = directory.path().join("Shows");
        let movies_root = directory.path().join("Movies");
        let movie_dir = movies_root.join("Missing Source (2020)");
        tokio::fs::create_dir_all(&shows_root).await?;
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            shows_root.join("Stray.S01E01.strm"),
            "http://example.invalid/1\n",
        )
        .await?;
        tokio::fs::write(movie_dir.join("Missing.Source.2020.mkv"), b"movie").await?;

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let shows_lib = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(
                shows_lib.id,
                shows_root.to_str().ok_or("non-utf8 media root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(shows_lib.id)
            .await?;
        let series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'SERIES' LIMIT 1",
        )
        .bind(shows_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;

        let movies_lib = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                movies_lib.id,
                movies_root.to_str().ok_or("non-utf8 media root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(movies_lib.id)
            .await?;
        let movie_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(movies_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE filesystem_entries
             SET is_missing = 1
             WHERE id IN (SELECT filesystem_entry_id FROM media_sources WHERE item_id = ?)",
        )
        .bind(&movie_id)
        .execute(database.pool())
        .await?;

        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );
        let series_current = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("root series metadata missing")?;
        let movie_current = database
            .find_media_item_metadata(&movie_id)
            .await?
            .ok_or("missing-source movie metadata missing")?;

        let series_plan = service
            .fill_missing_request_plan_for_current(&series_id, &series_current, None)
            .await?;
        assert!(series_plan.requestable.needs_metadata);
        let movie_plan = service
            .fill_missing_request_plan_for_current(&movie_id, &movie_current, None)
            .await?;
        assert!(movie_plan.requestable.needs_metadata);

        let candidate_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'tmdb', '999', ?, 100.0, 'PENDING')",
        )
        .bind(&candidate_id)
        .bind(&series_id)
        .bind(
            json!({
                "title": "Stray",
                "overview": "Root-level series overview",
                "productionYear": 2025,
                "posterUrl": "https://example.invalid/poster.jpg",
                "genres": ["Drama"]
            })
            .to_string(),
        )
        .execute(database.pool())
        .await?;

        let report = service
            .select(
                &series_id,
                &candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await?;
        assert_eq!(report.status, "ONLINE_CONFIRMED");
        assert!(report.image_types.is_empty());

        let updated = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("updated root series metadata missing")?;
        assert_eq!(updated.identification_status, "ONLINE_CONFIRMED");
        assert_eq!(
            updated.overview.as_deref(),
            Some("Root-level series overview")
        );
        assert!(updated.nfo_metadata_json.is_some());
        let item_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert!(item_nfo_fingerprint.is_none());
        let cache_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert!(cache_nfo_fingerprint.is_none());

        // Updating only the fingerprint on an identical cached NFO JSON snapshot must refresh
        // `media_item_nfo_cache.fingerprint` instead of leaving NULL/stale bytes behind.
        let new_cache_fingerprint = vec![9_u8; 32];
        database
            .update_media_item_nfo_metadata(
                &series_id,
                updated.nfo_metadata_json.as_deref(),
                Some(&new_cache_fingerprint),
            )
            .await?;
        let updated_cache_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            updated_cache_fingerprint.as_deref(),
            Some(new_cache_fingerprint.as_slice())
        );

        // Selecting metadata when the local media source is missing (`nfo_report == None`)
        // preserves an existing non-null `media_items.nfo_metadata_fingerprint` via `COALESCE`.
        let preserved_fingerprint = vec![7_u8; 32];
        sqlx::query("UPDATE media_items SET nfo_metadata_fingerprint = ? WHERE id = ?")
            .bind(&preserved_fingerprint)
            .bind(&movie_id)
            .execute(database.pool())
            .await?;
        let movie_candidate_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'tmdb', '998', ?, 100.0, 'PENDING')",
        )
        .bind(&movie_candidate_id)
        .bind(&movie_id)
        .bind(
            json!({
                "title": "Missing Source",
                "overview": "Missing-source movie overview",
                "productionYear": 2020,
                "genres": ["Action"]
            })
            .to_string(),
        )
        .execute(database.pool())
        .await?;
        let movie_report = service
            .select(
                &movie_id,
                &movie_candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await?;
        assert_eq!(movie_report.status, "ONLINE_CONFIRMED");
        let movie_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?")
                .bind(&movie_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            movie_nfo_fingerprint.as_deref(),
            Some(preserved_fingerprint.as_slice())
        );
        let movie_cache_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&movie_id)
                .fetch_one(database.pool())
                .await?;
        assert!(movie_cache_fingerprint.is_none());
        database.close().await;
        Ok(())
    }
}
