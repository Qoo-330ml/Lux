//! Emby filter-panel metadata: `GET /OfficialRatings` and `GET /Tags`.
//!
//! Hills requests both endpoints when it opens a library filter panel, with the same query shape
//! as `/Genres` (`UserId`, `ParentId`, `Recursive`, `IncludeItemTypes`, `StartIndex`, `Limit`) and
//! the same `{"Items": [...], "TotalRecordCount": n}` envelope.
//!
//! `OfficialRatings` lists the subset of rating codes the content-restriction index recognized
//! (normalized MPA/TVPG/BBFC codes). The index is filled from NFO metadata in the background, so a
//! request never parses NFO JSON. These values are **not** the raw NFO certification the Emby
//! `OfficialRating` field renders: an unrecognized rating does not appear at all, and a recognized
//! one may be spelled differently (an NFO `Rated R` is listed as `R`).
//!
//! `Tags` reads the `TAG` projection of `media_item_facets` through `CatalogService::list_tags`,
//! the same service that answers the native `GET /api/v1/tags` route, so both endpoints name the
//! same tags for one library and one user. The projection is written by the same background
//! worker, so a request never parses NFO JSON; tags are de-duplicated on their case-insensitive
//! name key (`Star Wars` and `star wars` are one entry) and ordered by it. The library ACL, the
//! content restrictions and the page bounds follow `/OfficialRatings` exactly. Items projected
//! before migration 0249 carry no tag rows until that backfill has run, so an older library keeps
//! answering an empty list until then.

use serde::ser::SerializeSeq;

use super::*;

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyFilterNameIdServerView<'a> {
    name: &'a str,
    id: &'a str,
    server_id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyFilterMetadataPageView<I: Serialize> {
    items: I,
    total_record_count: i64,
    start_index: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyLegacyFiltersView<'a> {
    genres: Vec<&'a str>,
    tags: Vec<&'a str>,
    official_ratings: Vec<&'a str>,
    years: &'a [i32],
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyNameGuidPairView<'a> {
    name: &'a str,
    id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyFilters2View<'a> {
    genres: Vec<EmbyNameGuidPairView<'a>>,
    tags: Vec<&'a str>,
    official_ratings: Vec<&'a str>,
    years: &'a [i32],
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyPrefixItemView<'a> {
    name: &'a str,
}

/// Query of the Emby filter-panel metadata endpoints.
///
/// `StartIndex=`/`Limit=` reuse the shared `deserialize_optional_i64`, so an empty or
/// whitespace-only value counts as absent (Hills sends `Limit=` on filter-panel requests) while a
/// malformed non-empty value still answers `400`.
#[derive(Deserialize, Default)]
pub(super) struct EmbyFilterMetadataQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(super) user_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    pub(super) parent_id: Option<String>,
    #[serde(rename = "IncludeItemTypes", alias = "includeItemTypes", default)]
    pub(super) include_item_types: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) limit: Option<i64>,
}

/// The page window both endpoints share; `EMBY_MAX_PAGE_LIMIT` is the server-side upper bound.
fn emby_filter_metadata_page(query: &EmbyFilterMetadataQuery) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    let limit = match query.limit {
        Some(value) if value > 0 => value,
        _ => 50,
    };
    if offset < 0 || !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

/// `ParentId=` (Hills sends an empty value on some filter-panel requests) means "no library
/// filter", not "the empty id".
fn emby_filter_metadata_parent_id(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(emby_internal_id)
}

pub(super) async fn emby_official_ratings(
    headers: HeaderMap,
    Query(query): Query<EmbyFilterMetadataQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, query.user_id.as_deref())
            .await
        {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let (offset, limit) = match emby_filter_metadata_page(&query) {
        Ok(page) => page,
        Err(status) => return status.into_response(),
    };
    // Reuses the `/Items` rule: an entirely unrecognized list matches nothing instead of
    // silently dropping the restriction.
    let item_types = emby_item_types_from_value(query.include_item_types.as_deref());
    let parent_id = emby_filter_metadata_parent_id(query.parent_id.as_deref());
    let result = state
        .catalog()
        .list_official_ratings(principal, parent_id.as_deref(), &item_types, offset, limit)
        .await;
    let (ratings, total) = match result {
        Ok(result) => result,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    struct RatingsSliceView<'a> {
        ratings: &'a [crate::storage::StoredMediaCertification],
        server_id: &'a str,
    }
    impl Serialize for RatingsSliceView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.ratings.len()))?;
            for rating in self.ratings {
                let view = EmbyFilterNameIdServerView {
                    name: &rating.certification_code,
                    id: &rating.certification_code,
                    server_id: self.server_id,
                };
                seq.serialize_element(&view)?;
            }
            seq.end()
        }
    }
    Json(EmbyFilterMetadataPageView {
        items: RatingsSliceView {
            ratings: &ratings,
            server_id: &state.server_id,
        },
        total_record_count: total,
        start_index: offset,
    })
    .into_response()
}

pub(super) async fn emby_tags(
    headers: HeaderMap,
    Query(query): Query<EmbyFilterMetadataQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, query.user_id.as_deref())
            .await
        {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let (offset, limit) = match emby_filter_metadata_page(&query) {
        Ok(page) => page,
        Err(status) => return status.into_response(),
    };
    // Same rules as `/OfficialRatings`: an entirely unrecognized type list matches nothing, and a
    // non-empty `ParentId` naming an unknown or inaccessible library answers 404 (the service
    // enforces the ACL, exactly like the rating list).
    let item_types = emby_item_types_from_value(query.include_item_types.as_deref());
    let parent_id = emby_filter_metadata_parent_id(query.parent_id.as_deref());
    let result = state
        .catalog()
        .list_tags(principal, parent_id.as_deref(), &item_types, offset, limit)
        .await;
    let (tags, total) = match result {
        Ok(result) => result,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    struct TagsSliceView<'a> {
        tags: &'a [crate::storage::StoredMediaFacet],
        server_id: &'a str,
    }
    impl Serialize for TagsSliceView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.tags.len()))?;
            for tag in self.tags {
                let view = EmbyFilterNameIdServerView {
                    name: &tag.name,
                    id: &tag.name,
                    server_id: self.server_id,
                };
                seq.serialize_element(&view)?;
            }
            seq.end()
        }
    }
    Json(EmbyFilterMetadataPageView {
        items: TagsSliceView {
            tags: &tags,
            server_id: &state.server_id,
        },
        total_record_count: total,
        start_index: offset,
    })
    .into_response()
}

struct EmbyAggregateFilters {
    genres: Vec<crate::storage::StoredMediaFacet>,
    tags: Vec<crate::storage::StoredMediaFacet>,
    official_ratings: Vec<crate::storage::StoredMediaCertification>,
    years: Vec<i32>,
}

async fn load_emby_aggregate_filters(
    headers: &HeaderMap,
    query: &EmbyFilterMetadataQuery,
    state: &ReadyAppState,
) -> Result<EmbyAggregateFilters, StatusCode> {
    let auth_principal = require_emby_principal_with_query(headers, state, &query.auth).await?;
    let principal =
        emby_access_principal_for_target(state, &auth_principal, query.user_id.as_deref()).await?;
    let item_types = emby_item_types_from_value(query.include_item_types.as_deref());
    let parent_id = emby_filter_metadata_parent_id(query.parent_id.as_deref());
    let catalog = state.catalog();
    let limit = EMBY_MAX_PAGE_LIMIT;
    let map_err = |err: CatalogError| match err {
        CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::NOT_FOUND,
        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    let ((genres, _), (tags, _), (official_ratings, _), (year_facets, _)) = tokio::try_join!(
        async {
            catalog
                .list_facets(
                    principal,
                    parent_id.as_deref(),
                    Some(crate::storage::MediaFacetKind::Genre),
                    &item_types,
                    0,
                    limit,
                )
                .await
                .map_err(map_err)
        },
        async {
            catalog
                .list_tags(principal, parent_id.as_deref(), &item_types, 0, limit)
                .await
                .map_err(map_err)
        },
        async {
            catalog
                .list_official_ratings(principal, parent_id.as_deref(), &item_types, 0, limit)
                .await
                .map_err(map_err)
        },
        async {
            catalog
                .list_facets(principal, parent_id.as_deref(), None, &item_types, 0, limit)
                .await
                .map_err(map_err)
        },
    )?;
    let years = year_facets
        .into_iter()
        .filter_map(|facet| facet.name.trim().parse::<i32>().ok())
        .collect::<Vec<_>>();
    Ok(EmbyAggregateFilters {
        genres,
        tags,
        official_ratings,
        years,
    })
}

/// `GET /Items/Filters` (legacy Emby `QueryFiltersLegacy`: string arrays for genres/tags/ratings
/// and integer array for years).
pub(super) async fn emby_items_filters(
    headers: HeaderMap,
    Query(query): Query<EmbyFilterMetadataQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let filters = match load_emby_aggregate_filters(&headers, &query, &state).await {
        Ok(filters) => filters,
        Err(status) => return status.into_response(),
    };
    Json(EmbyLegacyFiltersView {
        genres: filters
            .genres
            .iter()
            .map(|genre| genre.name.as_str())
            .collect(),
        tags: filters.tags.iter().map(|tag| tag.name.as_str()).collect(),
        official_ratings: filters
            .official_ratings
            .iter()
            .map(|rating| rating.certification_code.as_str())
            .collect(),
        years: &filters.years,
    })
    .into_response()
}

/// `GET /Items/Filters2` (Emby `QueryFilters`: `NameGuidPair[]` genres plus tags/ratings/years).
pub(super) async fn emby_items_filters2(
    headers: HeaderMap,
    Query(query): Query<EmbyFilterMetadataQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let filters = match load_emby_aggregate_filters(&headers, &query, &state).await {
        Ok(filters) => filters,
        Err(status) => return status.into_response(),
    };
    Json(EmbyFilters2View {
        genres: filters
            .genres
            .iter()
            .map(|genre| EmbyNameGuidPairView {
                name: &genre.name,
                id: emby_facet_id(Some(crate::storage::MediaFacetKind::Genre), &genre.name_key),
            })
            .collect(),
        tags: filters.tags.iter().map(|tag| tag.name.as_str()).collect(),
        official_ratings: filters
            .official_ratings
            .iter()
            .map(|rating| rating.certification_code.as_str())
            .collect(),
        years: &filters.years,
    })
    .into_response()
}

/// `GET /Items/Prefixes`: alphabetical jump bar (`[{"Name": "#"}, {"Name": "A"}, ...]`).
pub(super) async fn emby_items_prefixes(
    headers: HeaderMap,
    Query(query): Query<EmbyFilterMetadataQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, query.user_id.as_deref())
            .await
        {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let item_types = emby_item_types_from_value(query.include_item_types.as_deref());
    let parent_id = emby_filter_metadata_parent_id(query.parent_id.as_deref());
    let prefixes = match state
        .catalog()
        .list_prefixes(principal, parent_id.as_deref(), &item_types)
        .await
    {
        Ok(prefixes) => prefixes,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let view: Vec<EmbyPrefixItemView<'_>> = prefixes
        .iter()
        .map(|prefix| EmbyPrefixItemView { name: prefix })
        .collect();
    Json(view).into_response()
}
