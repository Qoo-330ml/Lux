use super::super::*;

#[derive(Debug)]
pub(crate) struct StoredPersonMatchCandidate {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) candidate_person_ids_json: String,
    pub(crate) status: String,
    pub(crate) score: Option<f64>,
    pub(crate) evidence_json: String,
    pub(crate) target_person_id: Option<String>,
    pub(crate) previous_person_id: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) struct PersonMatchCandidateRestore<'a> {
    pub(crate) candidate_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) candidate_person_ids_json: &'a str,
    pub(crate) status: &'a str,
    pub(crate) score: Option<f64>,
    pub(crate) evidence_json: &'a str,
    pub(crate) target_person_id: Option<&'a str>,
    pub(crate) previous_person_id: Option<&'a str>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

/// Row of the person-match candidate projections that decode into
/// [`StoredPersonMatchCandidate`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredPersonMatchCandidateRow {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) candidate_person_ids_json: String,
    pub(crate) status: String,
    pub(crate) score: Option<f64>,
    pub(crate) evidence_json: String,
    pub(crate) target_person_id: Option<String>,
    pub(crate) previous_person_id: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_person_match_candidate(
    row: sqlx::any::AnyRow,
) -> Result<StoredPersonMatchCandidate, sqlx::Error> {
    let row = StoredPersonMatchCandidateRow::from_row(&row)?;
    Ok(StoredPersonMatchCandidate {
        id: row.id,
        item_id: row.item_id,
        provider: row.provider,
        provider_id: row.provider_id,
        candidate_person_ids_json: row.candidate_person_ids_json,
        status: row.status,
        score: row.score,
        evidence_json: row.evidence_json,
        target_person_id: row.target_person_id,
        previous_person_id: row.previous_person_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

#[derive(Debug)]
pub(crate) struct StoredPersonIdentityMove {
    pub(crate) previous_person_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct StoredPersonCredit {
    pub(crate) item_id: String,
    pub(crate) person_id: String,
    pub(crate) lux_person_id: Option<String>,
    pub(crate) provider: String,
    pub(crate) person_name: String,
    pub(crate) role: String,
    pub(crate) date_created: i64,
    pub(crate) biography: Option<String>,
    pub(crate) birthday: Option<String>,
    pub(crate) deathday: Option<String>,
    pub(crate) known_for_department: Option<String>,
    pub(crate) place_of_birth: Option<String>,
    pub(crate) provider_ids: BTreeMap<String, String>,
    pub(crate) genres: Vec<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) production_locations: Vec<String>,
    pub(crate) premiere_date: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) taglines: Vec<String>,
}

/// Decodes a person-credit JSON column, reporting corruption instead of silently emptying it.
pub(crate) fn person_credit_json<T: serde::de::DeserializeOwned + Default>(
    value: &str,
    column: &'static str,
) -> T {
    serde_json::from_str(value).unwrap_or_else(|error| {
        tracing::warn!(%error, column, "person credit column holds invalid JSON");
        T::default()
    })
}

/// Row of the person-credit projections that decode into [`StoredPersonCredit`].
///
/// `lux_person_id` keeps `#[sqlx(default)]` because the former decoder used
/// `try_get(..).ok()`: a projection that omits the column still decodes to `None` instead of
/// failing the whole row. The JSON columns are decoded by [`person_credit_json`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredPersonCreditRow {
    pub(crate) item_id: String,
    pub(crate) person_id: String,
    #[sqlx(default)]
    pub(crate) lux_person_id: Option<String>,
    pub(crate) provider: String,
    pub(crate) person_name: String,
    pub(crate) role: String,
    pub(crate) date_created: i64,
    pub(crate) biography: Option<String>,
    pub(crate) birthday: Option<String>,
    pub(crate) deathday: Option<String>,
    pub(crate) known_for_department: Option<String>,
    pub(crate) place_of_birth: Option<String>,
    pub(crate) provider_ids_json: String,
    pub(crate) genres_json: String,
    pub(crate) tags_json: String,
    pub(crate) production_locations_json: String,
    pub(crate) premiere_date: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) taglines_json: String,
}

pub(crate) fn stored_person_credit(
    row: sqlx::any::AnyRow,
) -> Result<StoredPersonCredit, sqlx::Error> {
    let row = StoredPersonCreditRow::from_row(&row)?;
    Ok(StoredPersonCredit {
        item_id: row.item_id,
        person_id: row.person_id,
        lux_person_id: row.lux_person_id,
        provider: row.provider,
        person_name: row.person_name,
        role: row.role,
        date_created: row.date_created,
        biography: row.biography,
        birthday: row.birthday,
        deathday: row.deathday,
        known_for_department: row.known_for_department,
        place_of_birth: row.place_of_birth,
        provider_ids: person_credit_json(&row.provider_ids_json, "provider_ids_json"),
        genres: person_credit_json(&row.genres_json, "genres_json"),
        tags: person_credit_json(&row.tags_json, "tags_json"),
        production_locations: person_credit_json(
            &row.production_locations_json,
            "production_locations_json",
        ),
        premiere_date: row.premiere_date,
        production_year: row.production_year,
        taglines: person_credit_json(&row.taglines_json, "taglines_json"),
    })
}

#[derive(Debug)]
pub(crate) struct StoredPersonIndexRebuildJob {
    pub(crate) library_id: String,
    pub(crate) status: String,
    pub(crate) cursor_id: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: bool,
}

/// Row of the person-index rebuild job projections that decode into
/// [`StoredPersonIndexRebuildJob`].
///
/// `cancel_requested` stays `i64` because both backends store it as `BIGINT` 0/1.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredPersonIndexRebuildJobRow {
    pub(crate) library_id: String,
    pub(crate) status: String,
    pub(crate) cursor_id: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: i64,
}

pub(crate) fn stored_person_index_rebuild_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredPersonIndexRebuildJob, sqlx::Error> {
    let row = StoredPersonIndexRebuildJobRow::from_row(&row)?;
    Ok(StoredPersonIndexRebuildJob {
        library_id: row.library_id,
        status: row.status,
        cursor_id: row.cursor_id,
        processed_count: row.processed_count,
        total_count: row.total_count,
        cancel_requested: row.cancel_requested != 0,
    })
}

#[derive(Debug)]
pub(crate) struct StoredCollectionRefresh {
    pub(crate) collection_item_id: String,
    pub(crate) member_count: usize,
}

pub(crate) const GLOBAL_COLLECTION_LIBRARY_ID: &str = "00000000-0000-7000-8000-000000000538";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredGlobalCollection {
    pub(crate) item_id: String,
    pub(crate) title: String,
    pub(crate) member_count: i64,
    pub(crate) poster_item_id: Option<String>,
    pub(crate) poster_image_tag: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredGlobalCollectionSource {
    pub(crate) work_item_id: String,
    pub(crate) source_item_id: String,
    pub(crate) library_id: String,
    pub(crate) library_name: String,
    pub(crate) title: String,
    pub(crate) media_source_id: Option<String>,
    pub(crate) edition_name: Option<String>,
    pub(crate) quality_label: Option<String>,
    pub(crate) container: Option<String>,
    pub(crate) preferred_source_item_id: Option<String>,
    pub(crate) preferred_media_source_id: Option<String>,
    pub(crate) poster_image_tag: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyCollection {
    pub(crate) collection_item_id: String,
    pub(crate) library_id: String,
    pub(crate) title: String,
}

pub(crate) struct NewCollection<'a> {
    pub(crate) library_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) title: &'a str,
    pub(crate) overview: Option<&'a str>,
    pub(crate) poster_path: Option<&'a str>,
    pub(crate) backdrop_path: Option<&'a str>,
    pub(crate) member_provider_ids: &'a [(String, String, i64)],
}

#[derive(Clone, Debug)]
pub(crate) struct StoredMediaMetadata {
    pub(crate) library_id: String,
    pub(crate) item_type: String,
    pub(crate) title: String,
    pub(crate) original_title: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) premiere_date: Option<String>,
    pub(crate) last_air_date: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) original_language: Option<String>,
    pub(crate) rating: Option<f64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) metadata_scraper_id: Option<String>,
    pub(crate) identification_status: String,
    pub(crate) scraper_id: Option<String>,
    pub(crate) provenance_json: Option<String>,
    pub(crate) locked_fields_json: Option<String>,
    pub(crate) nfo_metadata_json: Option<String>,
    pub(crate) metadata_fingerprint: Option<Vec<u8>>,
    pub(crate) nfo_collection_reference_key: Option<String>,
    pub(crate) collection_reference_identity_key: Option<String>,
    pub(crate) series_item_id: Option<String>,
    pub(crate) series_title: Option<String>,
    pub(crate) series_production_year: Option<i64>,
    pub(crate) series_provider_name: Option<String>,
    pub(crate) series_provider_id: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredMetadataCandidate {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) candidate_json: String,
    pub(crate) score: f64,
    pub(crate) status: String,
    pub(crate) expires_at: Option<i64>,
    pub(crate) item_title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredMetadataCapabilityAttempt {
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) capability: String,
    pub(crate) status: String,
    pub(crate) next_retry_at: Option<i64>,
}

#[allow(dead_code)] // Storage tests cover the legacy completeness read projection.
#[derive(Debug)]
pub(crate) struct StoredItemMetadataCompleteness {
    pub(crate) item_id: String,
    pub(crate) capability: String,
    pub(crate) local_state: String,
    pub(crate) is_missing: Option<bool>,
    pub(crate) input_fingerprint: Option<Vec<u8>>,
    pub(crate) checked_at: Option<i64>,
    pub(crate) retry_after: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: i64,
}

pub(crate) struct MetadataCapabilityResult<'a> {
    pub(crate) capability: &'a str,
    pub(crate) has_data: bool,
}

/// One provider identity's capability writes, collected by the candidate search loop.
///
/// The search loop resolves up to 20 candidates; each used to commit its own transaction. The
/// application layer now collects one entry per candidate and writes them together
/// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S1).
pub(crate) struct MetadataCapabilityWrite<'a> {
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) results: Vec<MetadataCapabilityResult<'a>>,
    pub(crate) transient_failures: Vec<&'a str>,
    pub(crate) now: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredMetadataImageAttempt {
    pub(crate) image_type: String,
    pub(crate) candidate_key: String,
    pub(crate) status: String,
}

#[derive(Debug)]
pub(crate) struct StoredThumbnailScraperRetry {
    pub(crate) item_id: String,
    pub(crate) status: String,
    pub(crate) attempt_count: u32,
    pub(crate) first_attempt_at: i64,
    pub(crate) next_retry_at: Option<i64>,
}

#[derive(Clone, Copy)]
pub(crate) struct NewMetadataCandidate<'a> {
    pub(crate) id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) candidate_json: &'a str,
    pub(crate) score: f64,
    pub(crate) expires_at: Option<i64>,
}

/// One local-NFO snapshot in a batched metadata write.
pub(crate) struct MediaItemNfoMetadataUpdate<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) json: Option<&'a str>,
    pub(crate) source_fingerprint: Option<&'a [u8]>,
}

pub(crate) struct MetadataImageUnavailable<'a> {
    pub(crate) image_type: &'a str,
    pub(crate) candidate_key: &'a str,
}

#[derive(Debug)]
pub(crate) struct StoredMetadataReidentifyJob {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
    pub(crate) mode: String,
    pub(crate) cancel_requested: bool,
    pub(crate) library_id: Option<String>,
    pub(crate) job_scope: String,
    /// `None` when the caller did not ask for the pending aggregation.
    pub(crate) pending_count: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredMetadataReidentifyItem {
    pub(crate) job_id: String,
    pub(crate) item_id: String,
    pub(crate) status: String,
    pub(crate) candidate_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredJobActivityItem {
    pub(crate) item_type: String,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) title: String,
    pub(crate) series_title: Option<String>,
}

/// Row of every [`StoredMetadataReidentifyJob`] projection.
///
/// `cancel_requested` stays `i64` because both backends store the flag as `BIGINT` 0/1 and the
/// conversion to `bool` happens in [`stored_metadata_reidentify_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredMetadataReidentifyJobRow {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
    pub(crate) mode: String,
    pub(crate) cancel_requested: i64,
    pub(crate) library_id: Option<String>,
    pub(crate) job_scope: String,
    pub(crate) pending_count: Option<i64>,
}

pub(crate) fn stored_metadata_reidentify_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredMetadataReidentifyJob, sqlx::Error> {
    let row = StoredMetadataReidentifyJobRow::from_row(&row)?;
    Ok(StoredMetadataReidentifyJob {
        id: row.id,
        status: row.status,
        processed_count: row.processed_count,
        total_count: row.total_count,
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
        mode: row.mode,
        cancel_requested: row.cancel_requested != 0,
        library_id: row.library_id,
        job_scope: row.job_scope,
        pending_count: row.pending_count,
    })
}

/// Row of every [`StoredMetadataReidentifyItem`] projection.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredMetadataReidentifyItemRow {
    pub(crate) job_id: String,
    pub(crate) item_id: String,
    pub(crate) status: String,
    pub(crate) candidate_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_metadata_reidentify_item(
    row: sqlx::any::AnyRow,
) -> Result<StoredMetadataReidentifyItem, sqlx::Error> {
    let row = StoredMetadataReidentifyItemRow::from_row(&row)?;
    Ok(StoredMetadataReidentifyItem {
        job_id: row.job_id,
        item_id: row.item_id,
        status: row.status,
        candidate_count: row.candidate_count,
        error: row.error,
        updated_at: row.updated_at,
    })
}

/// Row of every [`StoredMetadataCandidate`] projection; `item_title` comes from the joined
/// `media_items.title`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredMetadataCandidateRow {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) provider: String,
    pub(crate) provider_id: String,
    pub(crate) candidate_json: String,
    pub(crate) score: f64,
    pub(crate) status: String,
    pub(crate) expires_at: Option<i64>,
    pub(crate) item_title: String,
}

pub(crate) fn stored_metadata_candidate(
    row: sqlx::any::AnyRow,
) -> Result<StoredMetadataCandidate, sqlx::Error> {
    let row = StoredMetadataCandidateRow::from_row(&row)?;
    Ok(StoredMetadataCandidate {
        id: row.id,
        item_id: row.item_id,
        provider: row.provider,
        provider_id: row.provider_id,
        candidate_json: row.candidate_json,
        score: row.score,
        status: row.status,
        expires_at: row.expires_at,
        item_title: row.item_title,
    })
}

/// Row of every [`StoredItemMetadataCompleteness`] projection.
///
/// `is_missing` stays `Option<i64>` because a non-`READY` row stores `NULL` and the conversion to
/// `Option<bool>` happens in [`stored_item_metadata_completeness`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredItemMetadataCompletenessRow {
    pub(crate) item_id: String,
    pub(crate) capability: String,
    pub(crate) local_state: String,
    pub(crate) is_missing: Option<i64>,
    pub(crate) input_fingerprint: Option<Vec<u8>>,
    pub(crate) checked_at: Option<i64>,
    pub(crate) retry_after: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_item_metadata_completeness(
    row: sqlx::any::AnyRow,
) -> Result<StoredItemMetadataCompleteness, sqlx::Error> {
    let row = StoredItemMetadataCompletenessRow::from_row(&row)?;
    Ok(StoredItemMetadataCompleteness {
        item_id: row.item_id,
        capability: row.capability,
        local_state: row.local_state,
        is_missing: row.is_missing.map(|value| value != 0),
        input_fingerprint: row.input_fingerprint,
        checked_at: row.checked_at,
        retry_after: row.retry_after,
        error: row.error,
        updated_at: row.updated_at,
    })
}

/// Row of every [`StoredMediaItem`] projection.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredMediaItemRow {
    pub(crate) id: String,
}

pub(crate) fn stored_media_item(row: sqlx::any::AnyRow) -> Result<StoredMediaItem, sqlx::Error> {
    let row = StoredMediaItemRow::from_row(&row)?;
    Ok(StoredMediaItem { id: row.id })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredCatalogRow {
    pub(crate) item_id: String,
    pub(crate) library_id: String,
    pub(crate) item_type: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) series_id: Option<String>,
    pub(crate) series_name: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) title: String,
    pub(crate) sort_title: String,
    pub(crate) original_title: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) rating: Option<f64>,
    pub(crate) rating_source: Option<String>,
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) added_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) poster_image_tag: Option<String>,
    pub(crate) fanart_image_tag: Option<String>,
    pub(crate) thumb_image_tag: Option<String>,
    pub(crate) logo_image_tag: Option<String>,
    pub(crate) source_id: Option<String>,
    pub(crate) source_relative_path: Option<String>,
    pub(crate) source_kind: Option<String>,
    pub(crate) container: Option<String>,
    pub(crate) size: Option<i64>,
    pub(crate) external_url: Option<String>,
    pub(crate) edition_name: Option<String>,
    pub(crate) quality_label: Option<String>,
    pub(crate) bitrate: Option<i64>,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) is_default: Option<bool>,
    pub(crate) probe_status: Option<String>,
    pub(crate) stream_id: Option<String>,
    pub(crate) stream_index: Option<i64>,
    pub(crate) stream_type: Option<String>,
    pub(crate) codec: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) stream_title: Option<String>,
    pub(crate) stream_details_json: Option<String>,
    pub(crate) stream_is_external: Option<bool>,
    pub(crate) stream_is_default: Option<bool>,
    pub(crate) stream_is_forced: Option<bool>,
    pub(crate) has_recent_playback: bool,
    pub(crate) recent_arrival_rank: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredCatalogDetail {
    pub(crate) series_name: Option<String>,
    pub(crate) premiere_date: Option<String>,
    pub(crate) last_air_date: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) original_language: Option<String>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) season_count: i64,
    pub(crate) episode_count: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredMediaChapter {
    pub(crate) source_id: String,
    pub(crate) start_position_ticks: i64,
    pub(crate) name: Option<String>,
    pub(crate) marker_type: String,
    pub(crate) chapter_index: i64,
}
