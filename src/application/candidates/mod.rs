use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;

use crate::{
    application::{
        home::HomeService,
        images::{ImageWriteError, ImageWriteService, MAX_IMAGE_VARIANTS, image_no_candidate_key},
        job_runner::{BoundedTaskPool, run_bounded_stream},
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
#[cfg(test)]
const SCRAPER_IMAGE_TYPES: [&str; 8] = IMAGE_TYPE_KEYS;
const CAPABILITY_CREDITS: &str = "CREDITS";
const CAPABILITY_EXTERNAL_IDS: &str = "EXTERNAL_IDS";
const CAPABILITY_TRAILERS: &str = "TRAILERS";
const CANDIDATE_METADATA_DETAILS_VERSION: u64 = 2;
const COMPLETENESS_INPUT_VERSION: u64 = 1;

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

fn image_type_bit(image_type: &str) -> Option<u16> {
    image_type_index(image_type).map(|index| 1_u16 << index)
}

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
    let mut results = run_bounded_stream(
        tasks,
        COMPLETENESS_PLAN_ITEM_CONCURRENCY,
        None,
        |(index, task)| async move { (index, task.await) },
    )
    .await?;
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

    pub(crate) const fn has_work(self) -> bool {
        self.needs_metadata
            || self.needs_images
            || self.needs_credits
            || self.needs_actor_profiles
            || self.needs_external_ids
            || self.needs_trailers
    }

    pub(crate) const fn is_complete(self) -> bool {
        !self.has_work()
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
            let missing =
                image_type_bit(image_type).is_some_and(|bit| plan.missing_image_mask & bit != 0);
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
    plan.has_work()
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
        image_type_bit(image_type).map_or(mask, |bit| mask | bit)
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
        let Some(image_mask) = image_type_bit(image_type) else {
            continue;
        };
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

mod candidate_service;
mod image_policy;
mod selection_service;
pub use candidate_service::*;
#[allow(unused_imports)]
pub(crate) use candidate_service::*;
#[allow(unused_imports)]
pub(crate) use image_policy::*;
pub use selection_service::*;
#[allow(unused_imports)]
pub(crate) use selection_service::*;
#[cfg(test)]
mod candidates_tests;
