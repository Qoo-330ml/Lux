//! Emby P2 media & catalog compatibility handlers:
//! - Slice 2: `POST /Videos/MergeVersions`, `DELETE /Videos/{item_id}/AlternateSources`
//!   (and `POST /Videos/{item_id}/AlternateSources/Delete`)
//! - Slice 3: `GET /Items/{item_id}/ExternalIdInfos`, `GET /Genres/{name}`, `GET /Studios/{name}`,
//!   `GET /Tags/{name}`, `GET /Years/{year}`

use super::*;
use crate::application::virtual_catalog::{VirtualItemId, VirtualItemKind};
use crate::storage::MediaFacetKind;

const MAX_MERGE_VERSION_IDS: usize = 32;

#[derive(Deserialize, Default)]
pub(super) struct EmbyMergeVersionsQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "Ids", alias = "ids", default)]
    pub(super) ids: Option<String>,
}

fn parse_merge_version_raw_ids(
    query_ids: Option<&str>,
    body: &[u8],
) -> Result<Vec<String>, StatusCode> {
    let mut raw_ids = Vec::new();
    if let Some(ids) = query_ids {
        for part in ids.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                raw_ids.push(trimmed.to_owned());
            }
        }
    }
    if raw_ids.is_empty() && !body.is_empty() {
        let value = serde_json::from_slice::<Value>(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        let field = value.get("Ids").or_else(|| value.get("ids"));
        match field {
            Some(Value::String(text)) => {
                for part in text.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        raw_ids.push(trimmed.to_owned());
                    }
                }
            }
            Some(Value::Array(items)) => {
                for entry in items {
                    let Some(text) = entry.as_str() else {
                        return Err(StatusCode::BAD_REQUEST);
                    };
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        raw_ids.push(trimmed.to_owned());
                    }
                }
            }
            _ => return Err(StatusCode::BAD_REQUEST),
        }
    }
    let mut unique = Vec::with_capacity(raw_ids.len());
    let mut seen = HashSet::with_capacity(raw_ids.len());
    for raw in raw_ids {
        if seen.insert(raw.clone()) {
            unique.push(raw);
        }
    }
    if unique.len() < 2 || unique.len() > MAX_MERGE_VERSION_IDS {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(unique)
}

/// `POST /Videos/MergeVersions?Ids=a,b` (admin-only): merges multiple versions of the same media
/// item into the first item ID via `ItemMergeService`.
pub(super) async fn emby_merge_versions(
    headers: HeaderMap,
    Query(query): Query<EmbyMergeVersionsQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let raw_ids = match parse_merge_version_raw_ids(query.ids.as_deref(), &body) {
        Ok(ids) => ids,
        Err(status) => return status.into_response(),
    };
    if raw_ids
        .iter()
        .any(|raw| VirtualItemId::parse_emby_id(raw).is_some())
    {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let mut internal_ids = Vec::with_capacity(raw_ids.len());
    let mut seen_internal = HashSet::with_capacity(raw_ids.len());
    for raw in &raw_ids {
        let internal = emby_internal_id(raw);
        if internal.parse::<crate::domain::ids::ItemId>().is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if seen_internal.insert(internal.clone()) {
            internal_ids.push(internal);
        }
    }
    if internal_ids.len() < 2 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Verify all requested items exist so missing IDs return 404 rather than 409.
    let found_items = match state.catalog().find_items(principal, &internal_ids).await {
        Ok(items) => items,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if found_items.len() < internal_ids.len() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let primary_item_id = internal_ids[0].clone();
    let result = match crate::application::admin_media_mutations::merge_media_items(
        state.item_merge(),
        Some(state.home()),
        Some(state.catalog()),
        &primary_item_id,
        &internal_ids,
    )
    .await
    {
        Ok(result) => result,
        Err(StorageError::Conflict(_)) => return StatusCode::CONFLICT.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    record_audit_event(
        &state,
        &headers,
        "MEDIA_ITEMS_MERGED",
        Some("media_items"),
        Some(&result.primary_item_id),
        &json!({
            "source": "emby_merge_versions",
            "libraryId": result.library_id,
            "itemType": result.item_type,
            "mergedItemIds": result.merged_item_ids,
        })
        .to_string(),
    )
    .await;
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /Videos/{item_id}/AlternateSources` (and `POST .../AlternateSources/Delete`, admin-only):
/// unmerges all active merged versions attached to `item_id`. Idempotent when no alternate sources
/// are merged.
pub(super) async fn emby_split_alternate_sources(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let primary_id = emby_internal_id(&item_id);
    if primary_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.catalog().find_item(principal, &primary_id).await {
        Ok(Some(_)) => {}
        Ok(None) | Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let records = match crate::application::admin_media_mutations::list_media_merge_records(
        state.item_merge(),
        &primary_id,
        0,
        200,
    )
    .await
    {
        Ok(records) => records,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let active_records: Vec<_> = records
        .into_iter()
        .filter(|record| record.undone_at.is_none())
        .collect();
    for record in active_records {
        match crate::application::admin_media_mutations::unmerge_media_items(
            state.item_merge(),
            Some(state.home()),
            Some(state.catalog()),
            &primary_id,
            &record.merged_item_id,
        )
        .await
        {
            Ok(result) => {
                record_audit_event(
                    &state,
                    &headers,
                    "MEDIA_ITEM_UNMERGED",
                    Some("media_items"),
                    Some(&result.primary_item_id),
                    &json!({
                        "source": "emby_split_alternate_sources",
                        "libraryId": result.library_id,
                        "itemType": result.item_type,
                        "mergedItemId": result.merged_item_id,
                        "restoredItemCount": result.restored_item_ids.len(),
                        "restoredSourceCount": result.restored_source_count,
                    })
                    .to_string(),
                )
                .await;
            }
            Err(StorageError::Conflict(_)) => return StatusCode::CONFLICT.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

fn external_id_infos_for_item_type(item_type: &str) -> Vec<Value> {
    match item_type {
        "MOVIE" => vec![
            json!({
                "Name": "IMDb",
                "Key": "Imdb",
                "UrlFormatString": "https://www.imdb.com/title/{0}",
            }),
            json!({
                "Name": "TheMovieDb",
                "Key": "Tmdb",
                "UrlFormatString": "https://www.themoviedb.org/movie/{0}",
            }),
            json!({
                "Name": "TheTVDB",
                "Key": "Tvdb",
                "UrlFormatString": "https://thetvdb.com/dereferrer/movies/{0}",
            }),
        ],
        "SERIES" | "SEASON" | "EPISODE" => vec![
            json!({
                "Name": "IMDb",
                "Key": "Imdb",
                "UrlFormatString": "https://www.imdb.com/title/{0}",
            }),
            json!({
                "Name": "TheMovieDb",
                "Key": "Tmdb",
                "UrlFormatString": "https://www.themoviedb.org/tv/{0}",
            }),
            json!({
                "Name": "TheTVDB",
                "Key": "Tvdb",
                "UrlFormatString": "https://thetvdb.com/dereferrer/series/{0}",
            }),
        ],
        _ => Vec::new(),
    }
}

/// `GET /Items/{item_id}/ExternalIdInfos`: returns external metadata provider link templates for
/// the requested item, respecting user library ACL and content restrictions.
pub(super) async fn emby_item_external_id_infos(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if let Some(virtual_id) = VirtualItemId::parse_emby_id(&item_id) {
        let item_type = match virtual_id.kind {
            VirtualItemKind::Movie => "MOVIE",
            VirtualItemKind::Series => "SERIES",
            VirtualItemKind::Season => "SEASON",
            VirtualItemKind::Episode => "EPISODE",
        };
        return Json(external_id_infos_for_item_type(item_type)).into_response();
    }
    let internal_id = emby_internal_id(&item_id);
    match state.catalog().find_item(principal, &internal_id).await {
        Ok(Some(item)) => Json(external_id_infos_for_item_type(&item.item_type)).into_response(),
        Ok(None) | Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyFacetDetailQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(super) user_id: Option<String>,
}

async fn emby_named_facet_detail(
    headers: HeaderMap,
    raw_name: String,
    query: EmbyFacetDetailQuery,
    state: ReadyAppState,
    kind: MediaFacetKind,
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
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let decoded_key = decode_emby_facet_id(Some(kind), trimmed);
    let name_key = decoded_key
        .clone()
        .unwrap_or_else(|| trimmed.to_lowercase());
    let mut filter = CatalogFilter::default();
    match kind {
        MediaFacetKind::Genre => filter.genre_keys = vec![name_key.clone()],
        MediaFacetKind::Studio => filter.studio_keys = vec![name_key.clone()],
        MediaFacetKind::Tag => filter.tag_keys = vec![name_key.clone()],
    }
    let page = match state
        .catalog()
        .list_all_items_filtered(principal, &filter, 0, 1)
        .await
    {
        Ok(page) => page,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if page.total <= 0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    let display_name = decoded_key.unwrap_or_else(|| trimmed.to_owned());
    let (id, type_name) = match kind {
        MediaFacetKind::Genre => (
            emby_facet_id(Some(MediaFacetKind::Genre), &name_key),
            "Genre",
        ),
        MediaFacetKind::Studio => (
            emby_facet_id(Some(MediaFacetKind::Studio), &name_key),
            "Studio",
        ),
        // Match `GET /Tags`, which exposes the tag name itself as `Id`.
        MediaFacetKind::Tag => (display_name.clone(), "Tag"),
    };
    Json(json!({
        "Name": display_name,
        "Id": id,
        "ServerId": state.server_id,
        "Type": type_name,
        "IsFolder": true,
        "ChildCount": page.total,
        "ImageTags": {},
        "BackdropImageTags": [],
    }))
    .into_response()
}

pub(super) async fn emby_genre_detail(
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<EmbyFacetDetailQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_named_facet_detail(headers, name, query, state, MediaFacetKind::Genre).await
}

pub(super) async fn emby_studio_detail(
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<EmbyFacetDetailQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_named_facet_detail(headers, name, query, state, MediaFacetKind::Studio).await
}

pub(super) async fn emby_tag_detail(
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<EmbyFacetDetailQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_named_facet_detail(headers, name, query, state, MediaFacetKind::Tag).await
}

pub(super) async fn emby_year_detail(
    headers: HeaderMap,
    Path(raw_year): Path<String>,
    Query(query): Query<EmbyFacetDetailQuery>,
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
    let trimmed = raw_year.trim();
    let year_str = decode_emby_facet_id(None, trimmed).unwrap_or_else(|| trimmed.to_owned());
    let Ok(year) = year_str.parse::<i32>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !(1800..=2200).contains(&year) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let filter = CatalogFilter {
        years: vec![i64::from(year)],
        ..CatalogFilter::default()
    };
    let page = match state
        .catalog()
        .list_all_items_filtered(principal, &filter, 0, 1)
        .await
    {
        Ok(page) => page,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if page.total <= 0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    let year_label = year.to_string();
    Json(json!({
        "Name": year_label,
        "Id": emby_facet_id(None, &year_label),
        "ServerId": state.server_id,
        "Type": "Year",
        "IsFolder": true,
        "ChildCount": page.total,
        "ImageTags": {},
        "BackdropImageTags": [],
    }))
    .into_response()
}
