use serde::ser::SerializeSeq;

use super::*;

const LUX_SEARCH_ITEM_TYPES: [&str; 3] = ["MOVIE", "SERIES", "VIDEO"];
const MAX_HOME_LATEST_LIBRARY_IDS: usize = 100;
const HOME_LATEST_ITEMS_PER_LIBRARY: i64 = 12;
const MAX_HOME_ETAG_CACHE_ENTRIES: usize = 256;

struct CachedHomeEtagEntry {
    snapshot: std::sync::Weak<crate::application::home::HomeSnapshot>,
    accessible_libraries_hash: u128,
    projection_hash: u128,
    etag: String,
}

#[derive(Default)]
struct HomeEtagCache {
    entries: std::sync::RwLock<HashMap<(String, String), CachedHomeEtagEntry>>,
}

impl HomeEtagCache {
    fn lookup(
        &self,
        server_id: &str,
        user_id: &str,
        snapshot: &Arc<crate::application::home::HomeSnapshot>,
        accessible_libraries_hash: u128,
        projection_hash: u128,
    ) -> Option<String> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.get(&(server_id.to_owned(), user_id.to_owned()))?;
        let cached_snapshot = entry.snapshot.upgrade()?;
        if Arc::ptr_eq(&cached_snapshot, snapshot)
            && entry.accessible_libraries_hash == accessible_libraries_hash
            && entry.projection_hash == projection_hash
        {
            Some(entry.etag.clone())
        } else {
            None
        }
    }

    fn store(
        &self,
        server_id: &str,
        user_id: &str,
        snapshot: &Arc<crate::application::home::HomeSnapshot>,
        accessible_libraries_hash: u128,
        projection_hash: u128,
        etag: String,
    ) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_HOME_ETAG_CACHE_ENTRIES {
            entries.retain(|_, entry| entry.snapshot.strong_count() > 0);
            if entries.len() >= MAX_HOME_ETAG_CACHE_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            (server_id.to_owned(), user_id.to_owned()),
            CachedHomeEtagEntry {
                snapshot: Arc::downgrade(snapshot),
                accessible_libraries_hash,
                projection_hash,
                etag,
            },
        );
    }
}

static HOME_ETAG_CACHE: std::sync::OnceLock<HomeEtagCache> = std::sync::OnceLock::new();

fn home_etag_cache() -> &'static HomeEtagCache {
    HOME_ETAG_CACHE.get_or_init(HomeEtagCache::default)
}

/// Computes the exact strong ETag format emitted by `json_response_etag` in `src/api/routes.rs`.
fn home_json_etag(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = xxhash_rust::xxh3::xxh3_128(bytes).to_be_bytes();
    let mut out = String::with_capacity(34);
    out.push('"');
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out.push('"');
    out
}

fn home_accessible_libraries_hash(accessible_library_ids: &[String]) -> u128 {
    let mut sorted = accessible_library_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    hasher.update(&(sorted.len() as u64).to_le_bytes());
    for id in sorted {
        hasher.update(&(id.len() as u64).to_le_bytes());
        hasher.update(id.as_bytes());
    }
    hasher.digest128()
}

fn home_projection_state_hash(state: &LuxCatalogProjectionState) -> u128 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();

    let mut user_states = state.user_states.iter().collect::<Vec<_>>();
    user_states.sort_unstable_by_key(|(left, _)| *left);
    hasher.update(&(user_states.len() as u64).to_le_bytes());
    for (item_id, user_state) in user_states {
        hasher.update(&(item_id.len() as u64).to_le_bytes());
        hasher.update(item_id.as_bytes());
        hasher.update(&[
            u8::from(user_state.is_favorite),
            u8::from(user_state.is_played),
            u8::from(user_state.hide_from_resume),
        ]);
        hasher.update(&user_state.play_count.to_le_bytes());
        hasher.update(&user_state.position_ticks.to_le_bytes());
        hasher.update(&user_state.version.to_le_bytes());
        match user_state.last_played_at {
            Some(ts) => {
                hasher.update(&[1]);
                hasher.update(&ts.to_le_bytes());
            }
            None => hasher.update(&[0]),
        }
    }

    let mut pending = state
        .pending_item_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    pending.sort_unstable();
    hasher.update(&(pending.len() as u64).to_le_bytes());
    for item_id in pending {
        hasher.update(&(item_id.len() as u64).to_le_bytes());
        hasher.update(item_id.as_bytes());
    }

    let mut local_pending = state
        .local_metadata_pending_item_ids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    local_pending.sort_unstable();
    hasher.update(&(local_pending.len() as u64).to_le_bytes());
    for item_id in local_pending {
        hasher.update(&(item_id.len() as u64).to_le_bytes());
        hasher.update(item_id.as_bytes());
    }

    hasher.digest128()
}

fn home_not_modified_response(etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(axum::http::header::ETAG, etag)
        .header(CACHE_CONTROL, "private, no-cache")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// Unknown query parameters (such as the Web client's cache-busting `tag`) are intentionally
// accepted and ignored because `deny_unknown_fields` is not set.
#[derive(Deserialize, Default)]
pub(in super::super) struct LuxImageQuery {
    #[serde(default)]
    pub(super) w: Option<String>,
}

#[derive(Deserialize, Default)]
pub(in super::super) struct LuxPageQuery {
    #[serde(default)]
    pub(super) page: Option<i64>,
    #[serde(rename = "pageSize", default)]
    pub(super) page_size: Option<i64>,
    #[serde(rename = "itemType", default)]
    item_type: Option<String>,
    #[serde(rename = "parentId", default)]
    parent_id: Option<String>,
    #[serde(default)]
    year: Option<i64>,
    #[serde(default)]
    is_played: Option<bool>,
    #[serde(default)]
    is_favorite: Option<bool>,
    #[serde(rename = "sort_by", alias = "sortBy", default)]
    sort_by: Option<String>,
    #[serde(rename = "sort_order", alias = "sortOrder", default)]
    sort_order: Option<String>,
    #[serde(rename = "metadataStatus", default)]
    metadata_status: Option<String>,
    #[serde(default)]
    fields: Option<String>,
    #[serde(default)]
    count: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxSearchQuery {
    #[serde(alias = "query")]
    q: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
    /// Same contract as the list endpoints: `count=false` skips the total, which then reports 0.
    count: Option<bool>,
}

pub(in super::super) async fn lux_search(
    WebUser(user): WebUser,
    Query(query): Query<LuxSearchQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let raw_query = query.q.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let search_query = normalize_search_query(raw_query).ok_or(StatusCode::BAD_REQUEST)?;
    let like_query = normalize_search_like_query(raw_query).ok_or(StatusCode::BAD_REQUEST)?;
    let (offset, limit) =
        page_params(query.page, query.page_size).map_err(|_| StatusCode::BAD_REQUEST)?;
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let page = catalog
        .search_items_with_types_and_total(
            principal,
            &search_query,
            &like_query,
            LUX_SEARCH_ITEM_TYPES
                .iter()
                .map(|item_type| (*item_type).to_owned())
                .collect(),
            offset,
            limit,
            query.count.unwrap_or(true),
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let extra_virtual_items = if offset == 0 {
        let mut existing_tmdb_keys = std::collections::HashSet::new();
        for item in &page.items {
            let kind = match item.item_type.as_str() {
                "MOVIE" => "movie",
                "SERIES" => "tv",
                _ => continue,
            };
            if let Some(tmdb_id) = item
                .provider_ids
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("tmdb"))
                .and_then(|(_, v)| v.trim().parse::<i64>().ok())
            {
                existing_tmdb_keys.insert((kind.to_owned(), tmdb_id));
            }
        }
        state
            .virtual_catalog()
            .search_lux_items(
                principal,
                raw_query,
                &existing_tmdb_keys,
                limit.clamp(1, 20) as usize,
            )
            .await
    } else {
        Vec::new()
    };
    let user_id = user.id.to_string();
    let response = lux_catalog_page_with_virtual_items_response_for_user(
        catalog,
        &user_id,
        &page,
        &extra_virtual_items,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxHomeLibraryView<'a> {
    cover_image_url: Option<String>,
    id: crate::domain::ids::LibraryId,
    kind: &'static str,
    latest: LuxCatalogItemRefsListView<'a>,
    name: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxHomeResponseView<'a> {
    continue_watching: LuxCatalogItemsListView<'a>,
    continue_watching_total: i64,
    libraries: Vec<LuxHomeLibraryView<'a>>,
    recently_added: LuxCatalogItemsListView<'a>,
    recently_added_total: i64,
    recommended: LuxCatalogItemsListView<'a>,
}

#[derive(Serialize)]
struct LuxHomeCarouselItemView<'a> {
    #[serde(flatten)]
    item: LuxCatalogItemView<'a>,
    genres: &'a [String],
}

struct LuxHomeCarouselItemsView<'a> {
    items: &'a [CatalogItem],
    projection_state: &'a LuxCatalogProjectionState,
    nfo_by_id: &'a HashMap<String, LocalNfoDetails>,
}

impl Serialize for LuxHomeCarouselItemsView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for item in self.items {
            let genres = self
                .nfo_by_id
                .get(&item.id)
                .map(|details| details.genres.as_slice())
                .unwrap_or(&[]);
            let view = LuxHomeCarouselItemView {
                item: LuxCatalogItemView::for_list(item, self.projection_state),
                genres,
            };
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct LuxHomeCarouselResponseView<'a> {
    recommended: LuxHomeCarouselItemsView<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum LuxHomeLibraryLatestItemsView<'a> {
    Regular(LuxCatalogItemRefsListView<'a>),
    GlobalCollections(LuxGlobalCollectionCardsListView<'a>),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxHomeLibraryLatestGroupView<'a> {
    items: LuxHomeLibraryLatestItemsView<'a>,
    library_id: &'a str,
}

#[derive(Serialize)]
struct LuxHomeLibraryLatestResponseView<'a> {
    libraries: Vec<LuxHomeLibraryLatestGroupView<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxLibraryLatestResponseView<'a> {
    has_next: bool,
    items: LuxCatalogItemsListView<'a>,
    page: i64,
    page_size: i64,
    total: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxLibrarySummaryView {
    cover_image_url: Option<String>,
    id: String,
    kind: &'static str,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxLibrariesResponseView {
    libraries: Vec<LuxLibrarySummaryView>,
    show_metadata_pending: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxGlobalCollectionPageView<'a> {
    items: LuxGlobalCollectionCardsListView<'a>,
    page: i64,
    page_size: i64,
    total: i64,
}

#[cfg(test)]
async fn lux_catalog_item_values_by_id_from_refs(
    catalog: &CatalogService,
    user_id: &str,
    items: &[&CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<HashMap<String, Value>, StorageError> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let mut latest_by_id = HashMap::with_capacity(items.len());
    for &item in items {
        latest_by_id.insert(item.id.as_str(), item);
    }
    let projection_state =
        load_lux_catalog_projection_state_for_refs(catalog, user_id, items).await?;
    Ok(latest_by_id
        .into_values()
        .map(|item| {
            let view = LuxCatalogProjectedItemView::for_list(item, &projection_state, projection);
            (
                item.id.clone(),
                serde_json::to_value(view).unwrap_or(Value::Null),
            )
        })
        .collect())
}

#[cfg(test)]
async fn lux_catalog_items_json_for_user_refs(
    catalog: &CatalogService,
    user_id: &str,
    items: &[&CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Vec<Value>, StorageError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let projection_state =
        load_lux_catalog_projection_state_for_refs(catalog, user_id, items).await?;
    Ok(items
        .iter()
        .map(|item| {
            let view = LuxCatalogProjectedItemView::for_list(item, &projection_state, projection);
            serde_json::to_value(view).unwrap_or(Value::Null)
        })
        .collect())
}

pub(in super::super) async fn lux_home(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let home = state.home();
    let catalog = state.catalog();
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let accessible_library_ids = access
        .accessible_library_ids(principal)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let accessible_libraries_hash = home_accessible_libraries_hash(&accessible_library_ids);
    let snapshot = home
        .snapshot(principal, accessible_library_ids.clone())
        .await
        .map_err(|error| match error {
            HomeError::Catalog(_) | HomeError::Libraries(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    let accessible_library_ids = accessible_library_ids.into_iter().collect::<HashSet<_>>();
    let latest_item_refs = snapshot
        .latest_groups
        .iter()
        .filter(|(library_id, _)| accessible_library_ids.contains(library_id))
        .flat_map(|(_, items)| items.iter())
        .collect::<Vec<_>>();
    let all_item_refs = snapshot
        .continue_watching
        .items
        .iter()
        .chain(snapshot.recently_added.items.iter())
        .chain(snapshot.recommended.iter())
        .chain(latest_item_refs.iter().copied())
        .collect::<Vec<_>>();
    let projection_state =
        load_lux_catalog_projection_state_for_refs(catalog, &user_id, &all_item_refs)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let projection_hash = home_projection_state_hash(&projection_state);
    if let Some(cached_etag) = home_etag_cache().lookup(
        &state.server_id,
        &user_id,
        &snapshot,
        accessible_libraries_hash,
        projection_hash,
    ) && if_none_match_matches(&headers, &cached_etag)
    {
        return Ok(home_not_modified_response(&cached_etag));
    }
    let mut latest_by_library = HashMap::<&str, Vec<&CatalogItem>>::new();
    for item in latest_item_refs {
        latest_by_library
            .entry(item.library_id.as_str())
            .or_default()
            .push(item);
    }
    let full = crate::application::catalog::CatalogItemProjection::Full;
    let mut visible = Vec::with_capacity(snapshot.views.len());
    for view in &snapshot.views {
        let library_id = view.library.id.to_string();
        if !accessible_library_ids.contains(&library_id) {
            continue;
        }
        let latest = latest_by_library
            .get(library_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        visible.push(LuxHomeLibraryView {
            cover_image_url: library_cover_url(&view.library),
            id: view.library.id,
            kind: view.library.kind.as_str(),
            latest: LuxCatalogItemRefsListView::new(latest, &projection_state, full),
            name: &view.library.name,
        });
    }
    let response = LuxHomeResponseView {
        continue_watching: LuxCatalogItemsListView::new(
            &snapshot.continue_watching.items,
            &projection_state,
            full,
        ),
        continue_watching_total: snapshot.continue_watching.total,
        libraries: visible,
        recently_added: LuxCatalogItemsListView::new(
            &snapshot.recently_added.items,
            &projection_state,
            full,
        ),
        recently_added_total: snapshot.recently_added.total,
        recommended: LuxCatalogItemsListView::new(&snapshot.recommended, &projection_state, full),
    };
    let bytes = serde_json::to_vec(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let etag = home_json_etag(&bytes);
    home_etag_cache().store(
        &state.server_id,
        &user_id,
        &snapshot,
        accessible_libraries_hash,
        projection_hash,
        etag.clone(),
    );
    if if_none_match_matches(&headers, &etag) {
        return Ok(home_not_modified_response(&etag));
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header(axum::http::header::ETAG, etag)
        .header(CACHE_CONTROL, "private, no-cache")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub(in super::super) async fn lux_home_carousel(
    WebUser(user): WebUser,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let home = state.home();
    let catalog = state.catalog();
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let library_ids = access
        .accessible_library_ids(principal)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let recommended = home
        .carousel(principal, library_ids)
        .await
        .map_err(|error| match error {
            HomeError::Catalog(_) | HomeError::Libraries(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    if recommended.is_empty() {
        let empty_state = LuxCatalogProjectionState::default();
        let empty_nfo = HashMap::new();
        let response = LuxHomeCarouselResponseView {
            recommended: LuxHomeCarouselItemsView {
                items: &[],
                projection_state: &empty_state,
                nfo_by_id: &empty_nfo,
            },
        };
        return Ok(Json(response).into_response());
    }
    let item_ids = recommended
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let (projection_result, nfo_result) = tokio::join!(
        load_lux_catalog_projection_state(catalog, &user_id, &recommended),
        state.local_nfo().read_items(&item_ids),
    );
    let projection_state = projection_result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let nfo_by_id = match nfo_result {
        Ok(nfo_by_id) => nfo_by_id,
        Err(error) => {
            tracing::warn!(
                %error,
                "derived local NFO cache is unavailable for home carousel"
            );
            HashMap::new()
        }
    };
    let response = LuxHomeCarouselResponseView {
        recommended: LuxHomeCarouselItemsView {
            items: &recommended,
            projection_state: &projection_state,
            nfo_by_id: &nfo_by_id,
        },
    };
    Ok(Json(response).into_response())
}

pub(in super::super) async fn lux_list_home_library_latest(
    WebUser(user): WebUser,
    headers: HeaderMap,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let mut requested_library_ids = Vec::new();
    if let Some(query) = raw_query.0 {
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if name == "libraryId" {
                if requested_library_ids.len() == MAX_HOME_LATEST_LIBRARY_IDS {
                    return Err(ApiError::bad_request(
                        &headers,
                        "媒体库 ID 数量必须为 1 到 100",
                    ));
                }
                requested_library_ids.push(value.into_owned());
            }
        }
    }
    if requested_library_ids.is_empty() {
        return Err(ApiError::bad_request(
            &headers,
            "媒体库 ID 数量必须为 1 到 100",
        ));
    }

    let mut library_ids = Vec::with_capacity(requested_library_ids.len());
    let mut unique_library_ids = HashSet::with_capacity(requested_library_ids.len());
    for raw_id in requested_library_ids {
        let library_id = raw_id
            .parse::<crate::domain::ids::LibraryId>()
            .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?
            .to_string();
        if unique_library_ids.insert(library_id.clone()) {
            library_ids.push(library_id);
        }
    }

    let access = state.access();
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (accessible_library_ids, content_restrictions) = tokio::try_join!(
        async {
            access
                .accessible_library_ids(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .content_restrictions_for_principal(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let accessible_library_ids = accessible_library_ids.into_iter().collect::<HashSet<_>>();
    let regular_library_ids = library_ids
        .iter()
        .filter(|library_id| *library_id != crate::storage::GLOBAL_COLLECTION_LIBRARY_ID)
        .cloned()
        .collect::<Vec<_>>();
    if regular_library_ids
        .iter()
        .any(|library_id| !accessible_library_ids.contains(library_id))
    {
        return Err(StatusCode::FORBIDDEN.into());
    }

    let include_global_collections = library_ids
        .iter()
        .any(|library_id| library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID);
    let (regular_groups, collection_page) = tokio::try_join!(
        async {
            if regular_library_ids.is_empty() {
                Ok(Vec::new())
            } else {
                catalog
                    .list_recently_added_by_library_ids(
                        &regular_library_ids,
                        content_restrictions.as_ref(),
                        HOME_LATEST_ITEMS_PER_LIBRARY,
                    )
                    .await
                    .map_err(|error| match error {
                        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                        CatalogError::LibraryNotFound | CatalogError::AccessDenied => {
                            StatusCode::FORBIDDEN
                        }
                    })
            }
        },
        async {
            if include_global_collections {
                catalog
                    .list_recent_global_collection_cards(
                        principal,
                        0,
                        HOME_LATEST_ITEMS_PER_LIBRARY,
                    )
                    .await
                    .map(Some)
                    .map_err(|error| match error {
                        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                        CatalogError::LibraryNotFound | CatalogError::AccessDenied => {
                            StatusCode::FORBIDDEN
                        }
                    })
            } else {
                Ok(None)
            }
        },
    )?;

    if let Some(collection_page) = collection_page.as_ref() {
        if collection_page.total == 0 {
            return Err(StatusCode::FORBIDDEN.into());
        }
    }

    let collection_cards = collection_page
        .as_ref()
        .map(|page| page.cards.as_slice())
        .unwrap_or(&[]);
    let catalog_item_refs = regular_groups
        .iter()
        .flat_map(|(_, items)| items.iter())
        .chain(collection_cards.iter().map(|card| &card.item))
        .collect::<Vec<_>>();
    let projection_state = load_lux_catalog_projection_state_for_refs(
        catalog,
        &user.id.to_string(),
        &catalog_item_refs,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut regular_by_library = HashMap::<&str, Vec<&CatalogItem>>::new();
    for (library_id, items) in &regular_groups {
        regular_by_library
            .entry(library_id.as_str())
            .or_default()
            .extend(items.iter());
    }
    let full = crate::application::catalog::CatalogItemProjection::Full;
    let libraries = library_ids
        .iter()
        .map(|library_id| {
            let items = if library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID {
                LuxHomeLibraryLatestItemsView::GlobalCollections(
                    LuxGlobalCollectionCardsListView::new(
                        collection_cards,
                        &projection_state,
                        full,
                    ),
                )
            } else {
                let items = regular_by_library
                    .get(library_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                LuxHomeLibraryLatestItemsView::Regular(LuxCatalogItemRefsListView::new(
                    items,
                    &projection_state,
                    full,
                ))
            };
            LuxHomeLibraryLatestGroupView {
                items,
                library_id: library_id.as_str(),
            }
        })
        .collect::<Vec<_>>();
    let response = LuxHomeLibraryLatestResponseView { libraries };
    Ok(Json(response).into_response())
}

pub(in super::super) async fn lux_list_continue_watching(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let (offset, limit) = page_params(
        Some(query.page.unwrap_or(1)),
        Some(query.page_size.unwrap_or(10)),
    )
    .api_err(&headers)?;
    let catalog = state.catalog();
    let page = catalog
        .list_home_continue_watching(
            AccessPrincipal::new(user.id, user.is_admin),
            &user.id.to_string(),
            offset,
            limit,
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let response = lux_catalog_page_response_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

pub(in super::super) async fn lux_list_watch_history(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let (offset, limit) = page_params(
        Some(query.page.unwrap_or(1)),
        Some(query.page_size.unwrap_or(24)),
    )
    .api_err(&headers)?;
    let catalog = state.catalog();
    let page = catalog
        .list_watch_history(
            AccessPrincipal::new(user.id, user.is_admin),
            &user.id.to_string(),
            offset,
            limit,
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let response = lux_catalog_page_response_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

pub(in super::super) async fn lux_list_library_latest(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?
        .to_string();
    let access = state.access();
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (accessible_library_ids, content_restrictions) = tokio::try_join!(
        async {
            access
                .accessible_library_ids(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .content_restrictions_for_principal(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    if !accessible_library_ids.iter().any(|id| id == &library_id) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let groups = catalog
        .list_recently_added_by_library_ids(
            std::slice::from_ref(&library_id),
            content_restrictions.as_ref(),
            12,
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let items = groups
        .into_iter()
        .flat_map(|(_, items)| items)
        .collect::<Vec<_>>();
    let projection_state = load_lux_catalog_projection_state(catalog, &user.id.to_string(), &items)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let response = LuxLibraryLatestResponseView {
        has_next: false,
        items: LuxCatalogItemsListView::new(
            &items,
            &projection_state,
            crate::application::catalog::CatalogItemProjection::Full,
        ),
        page: 1,
        page_size: HOME_LATEST_ITEMS_PER_LIBRARY,
        total: items.len() as i64,
    };
    Ok(Json(response).into_response())
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbySearchQuery {
    #[serde(
        rename = "api_key",
        alias = "apiKey",
        alias = "ApiKey",
        alias = "X-Emby-Token",
        alias = "x-emby-token",
        alias = "X-MediaBrowser-Token",
        alias = "x-media-browser-token"
    )]
    api_key: Option<String>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    user_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    parent_id: Option<String>,
    #[serde(rename = "IncludeItemTypes", alias = "includeItemTypes", default)]
    include_item_types: Option<String>,
    #[serde(rename = "SearchTerm", alias = "searchTerm")]
    search_term: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    limit: Option<i64>,
}

pub(in super::super) async fn emby_search_hints(
    headers: HeaderMap,
    Query(query): Query<EmbySearchQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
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
    let Some(raw_query) = query.search_term.as_deref() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(search_query) = normalize_search_query(raw_query) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(like_query) = normalize_search_like_query(raw_query) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let page_query = EmbyItemsQuery {
        start_index: query.start_index,
        limit: query.limit,
        ..EmbyItemsQuery::default()
    };
    let (offset, limit) = match emby_page_params(&page_query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let page = match emby_scoped_search_page(
        &state,
        principal,
        query.parent_id.as_deref(),
        query.include_item_types.as_deref(),
        &search_query,
        &like_query,
        offset,
        limit,
        true,
    )
    .await
    {
        Ok(page) => page,
        Err(status) => return status.into_response(),
    };
    let mut virtual_hints = Vec::new();
    let mut total_record_count = page.total;
    if offset == 0 {
        let user_root_id = principal.user_id_string();
        let parent_library_kind = match query
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => None,
            Some(pid) if emby_internal_id(pid) == user_root_id => None,
            Some(pid) => {
                let internal_pid = emby_internal_id(pid);
                if let Ok(lib_id) = internal_pid.parse::<crate::domain::ids::LibraryId>() {
                    state
                        .libraries()
                        .get_library(lib_id)
                        .await
                        .ok()
                        .filter(|lib| lib.is_enabled)
                        .map(|lib| lib.kind)
                } else {
                    None
                }
            }
        };
        if let Some(scope) = virtual_search_scope_for_emby_query(
            parent_library_kind,
            query.include_item_types.as_deref(),
        ) {
            let empty_keys = std::collections::HashSet::new();
            virtual_hints = state
                .virtual_catalog()
                .search_emby_hints(
                    principal,
                    raw_query,
                    scope,
                    &empty_keys,
                    limit.clamp(1, 20) as usize,
                )
                .await;
            total_record_count += virtual_hints.len() as i64;
        }
    }

    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct EmbySearchHintView<'a> {
        id: String,
        name: &'a str,
        #[serde(rename = "Type")]
        item_type: &'static str,
        media_type: &'static str,
        production_year: Option<i64>,
        run_time_ticks: Option<i64>,
    }

    struct EmbySearchHintsListView<'a> {
        items: &'a [CatalogItem],
        virtual_hints: &'a [Value],
    }

    impl Serialize for EmbySearchHintsListView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq =
                serializer.serialize_seq(Some(self.items.len() + self.virtual_hints.len()))?;
            for item in self.items {
                let view = EmbySearchHintView {
                    id: emby_public_id(&item.id),
                    name: &item.title,
                    item_type: emby_item_type(&item.item_type),
                    media_type: "Video",
                    production_year: item.production_year,
                    run_time_ticks: item.runtime_ticks,
                };
                seq.serialize_element(&view)?;
            }
            for virtual_hint in self.virtual_hints {
                seq.serialize_element(virtual_hint)?;
            }
            seq.end()
        }
    }

    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct EmbySearchHintsResponseView<'a> {
        search_hints: EmbySearchHintsListView<'a>,
        total_record_count: i64,
    }

    Json(EmbySearchHintsResponseView {
        search_hints: EmbySearchHintsListView {
            items: &page.items,
            virtual_hints: &virtual_hints,
        },
        total_record_count,
    })
    .into_response()
}

pub(in super::super) async fn lux_list_libraries(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let libraries = state.libraries();
    let access = state.access();
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let (media_strategy, accessible_library_ids, collection_count) = tokio::try_join!(
        async {
            catalog
                .read_media_strategy_settings()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            access
                .accessible_library_ids(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .count_global_collection_cards(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let show_metadata_pending = media_strategy.show_metadata_pending;
    let mut order_scope = Vec::with_capacity(accessible_library_ids.len() + 1);
    order_scope.extend(accessible_library_ids.iter().cloned());
    if collection_count > 0 {
        order_scope.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    let (views, order) = libraries
        .list_libraries_and_order_for_user(&user_id, user.is_admin, &order_scope)
        .await
        .api_err(&headers)?;
    let mut visible = Vec::with_capacity(views.len() + usize::from(collection_count > 0));
    for view in views {
        visible.push(LuxLibrarySummaryView {
            cover_image_url: library_cover_url(&view.library),
            id: view.library.id.to_string(),
            kind: view.library.kind.as_str(),
            name: view.library.name,
        });
    }
    if collection_count > 0 {
        visible.push(LuxLibrarySummaryView {
            cover_image_url: None,
            id: crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned(),
            kind: "MIXED",
            name: "合集".to_owned(),
        });
    }
    let order_index = order
        .into_iter()
        .enumerate()
        .map(|(index, library_id)| (library_id, index))
        .collect::<HashMap<_, _>>();
    visible.sort_by_key(|library| order_index.get(&library.id).copied().unwrap_or(usize::MAX));
    let response = LuxLibrariesResponseView {
        libraries: visible,
        show_metadata_pending,
    };
    Ok(Json(response).into_response())
}

pub(in super::super) async fn lux_library_cover(
    WebUser(user): WebUser,
    headers: HeaderMap,
    method: Method,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if !state
        .access()
        .can_view_library(principal, &library_id.to_string())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let cover = state
        .library_covers()
        .resolve(library_id)
        .await
        .map_err(|error| match error {
            LibraryCoverError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::NOT_FOUND,
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    if if_none_match_matches(&headers, &cover.etag) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("ETag", &cover.etag)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let file = tokio::fs::File::open(&cover.path)
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?;
        crate::api::buffered_reader_body(
            file,
            cover.content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", &cover.content_type)
        .header("Content-Length", cover.content_length)
        .header("ETag", &cover.etag)
        .header("Cache-Control", "private, max-age=3600")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub(in super::super) async fn lux_list_favorites(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let catalog = state.catalog();
    let filter = CatalogFilter {
        is_favorite: Some(true),
        sort_by: CatalogSort::DateCreated,
        descending: true,
        ..CatalogFilter::default()
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let page = catalog
        .list_all_items_filtered(principal, &filter, offset, limit)
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let extra_virtual_items = if offset == 0 {
        state
            .virtual_catalog()
            .list_user_favorite_lux_virtual_items(principal)
            .await
    } else {
        Vec::new()
    };
    let user_id = user.id.to_string();
    let response = lux_catalog_page_with_virtual_items_response_for_user(
        catalog,
        &user_id,
        &page,
        &extra_virtual_items,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

pub(in super::super) async fn lux_list_library_items(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let library_id = library_id
        .parse::<crate::domain::ids::LibraryId>()
        .map_err(|_| ApiError::bad_request(&headers, "媒体库 ID 无效"))?
        .to_string();
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let projection = match query.fields.as_deref() {
        None => crate::application::catalog::CatalogItemProjection::Full,
        Some(value) if value.eq_ignore_ascii_case("card") => {
            crate::application::catalog::CatalogItemProjection::Card
        }
        Some(_) => return Err(ApiError::bad_request(&headers, "fields 参数无效")),
    };
    let catalog = state.catalog();
    let metadata_pending = match query.metadata_status.as_deref() {
        None => false,
        Some(value) if value.eq_ignore_ascii_case("PENDING") => true,
        Some(_) => return Err(ApiError::bad_request(&headers, "元数据状态无效")),
    };
    if library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID {
        let item_type_matches = query.item_type.as_deref().is_none_or(|item_types| {
            item_types
                .split(',')
                .any(|item_type| item_type.trim().eq_ignore_ascii_case("BOX_SET"))
        });
        if query.parent_id.is_some() || !item_type_matches {
            let empty_state = LuxCatalogProjectionState::default();
            let response = LuxGlobalCollectionPageView {
                items: LuxGlobalCollectionCardsListView::new(&[], &empty_state, projection),
                page: offset / limit + 1,
                page_size: limit,
                total: 0,
            };
            return Ok(Json(response).into_response());
        }
        let page = catalog
            .list_global_collection_cards(principal, offset, limit)
            .await
            .map_err(|error| match error {
                CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                CatalogError::AccessDenied | CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
            })?;
        let item_refs = page.cards.iter().map(|card| &card.item).collect::<Vec<_>>();
        let projection_state =
            load_lux_catalog_projection_state_for_refs(catalog, &user.id.to_string(), &item_refs)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let response = LuxGlobalCollectionPageView {
            items: LuxGlobalCollectionCardsListView::new(
                &page.cards,
                &projection_state,
                projection,
            ),
            page: offset / limit + 1,
            page_size: limit,
            total: page.total,
        };
        return Ok(Json(response).into_response());
    }
    let mut filter = catalog_filter_from_values(
        query.item_type.as_deref(),
        query.year.map(|year| year.to_string()).as_deref(),
        query.is_played,
        query.is_favorite,
        query.sort_by.as_deref(),
        query.sort_order.as_deref(),
        metadata_pending,
    );
    let parent_scope = match query.parent_id.as_deref() {
        None => None,
        Some(parent_id) if parent_id.eq_ignore_ascii_case("root") => {
            Some(crate::application::catalog::CatalogParentScope::Root)
        }
        Some(parent_id) => Some(crate::application::catalog::CatalogParentScope::Item(
            parent_id.to_owned(),
        )),
    };
    if query.count == Some(false) {
        filter.include_total = false;
    }
    if parent_scope.is_some() {
        if filter.item_types.is_empty() {
            filter.item_types = vec!["FOLDER".to_owned(), "VIDEO".to_owned()];
        } else {
            filter
                .item_types
                .retain(|item_type| matches!(item_type.as_str(), "FOLDER" | "VIDEO"));
            if filter.item_types.is_empty() {
                filter.item_types.push("__NO_MATCH__".to_owned());
            }
        }
    }
    if query.item_type.as_deref().is_some_and(|item_types| {
        item_types
            .split(',')
            .any(|item_type| item_type.trim().eq_ignore_ascii_case("VIDEO"))
    }) {
        filter
            .item_types
            .retain(|item_type| item_type != "__NO_MATCH__");
        if !filter
            .item_types
            .iter()
            .any(|item_type| item_type == "VIDEO")
        {
            filter.item_types.push("VIDEO".to_owned());
        }
    }
    let page = catalog
        .list_library_items_in_scope_with_projection_shared(
            principal,
            &library_id,
            &filter,
            parent_scope,
            offset,
            limit,
            projection,
        )
        .await
        .map_err(|error| match error {
            CatalogError::LibraryNotFound => ApiError::not_found(&headers, "媒体库不存在"),
            CatalogError::AccessDenied => ApiError::new(
                &headers,
                StatusCode::FORBIDDEN,
                lux::ApiErrorCode::PermissionDenied,
                "没有媒体库访问权限",
            ),
            CatalogError::Storage(_) => ApiError::service_unavailable(&headers, "数据库暂时不可用"),
        })?;
    let response = lux_catalog_page_response_for_user_with_projection(
        catalog,
        &user.id.to_string(),
        &page,
        projection,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use axum::http::{HeaderMap, StatusCode, header::CACHE_CONTROL};

    use super::{
        HomeEtagCache, LuxCatalogProjectionState, home_accessible_libraries_hash, home_json_etag,
        home_not_modified_response, home_projection_state_hash, if_none_match_matches,
        lux_catalog_item_values_by_id, lux_catalog_item_values_by_id_from_refs,
        lux_catalog_items_json_for_user_refs, lux_catalog_items_json_for_user_with_projection,
    };
    use crate::{
        application::{
            access::MediaAccessService,
            catalog::{CatalogItem, CatalogItemProjection, CatalogPage, CatalogService},
            libraries::LibraryService,
        },
        auth::users::UserStore,
        library::LibraryKind,
        storage::test_database,
    };

    fn sample_catalog_item(id: &str, library_id: &str, title: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: library_id.to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            title: title.to_owned(),
            sort_title: title.to_owned(),
            original_title: None,
            overview: Some(format!("Overview for {title}")),
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: None,
            episode_count: None,
            production_year: Some(2024),
            rating: Some(7.8),
            rating_source: None,
            runtime_ticks: Some(72_000_000_000),
            added_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            poster_image_tag: Some("poster-1".to_owned()),
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: None,
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources: Vec::new(),
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[tokio::test]
    async fn lux_catalog_item_refs_helpers_skip_queries_on_empty_slice()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let catalog =
            CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));

        database.reset_query_count();
        let map = lux_catalog_item_values_by_id_from_refs(
            &catalog,
            "user-1",
            &[],
            CatalogItemProjection::Full,
        )
        .await?;
        let list = lux_catalog_items_json_for_user_refs(
            &catalog,
            "user-1",
            &[],
            CatalogItemProjection::Card,
        )
        .await?;

        assert!(map.is_empty());
        assert!(list.is_empty());
        assert_eq!(
            database.query_count(),
            0,
            "empty Lux catalog item slices must execute zero enrichment queries"
        );
        Ok(())
    }

    #[tokio::test]
    async fn lux_catalog_item_refs_helpers_match_slice_dto_output_and_last_wins_dedup()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let users = UserStore::new(database.clone())?;
        let user = users
            .create_user("catalog-test", "Catalog Test", "password-for-tests", true)
            .await?;
        let user_id = user.id.to_string();
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let item_a_id = uuid::Uuid::now_v7().to_string();
        let item_b_id = uuid::Uuid::now_v7().to_string();
        for (id, title) in [(&item_a_id, "Alpha"), (&item_b_id, "Beta")] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(&library_id)
            .bind(title)
            .bind(title)
            .execute(database.pool())
            .await?;
        }
        database
            .set_user_item_favorite(&user_id, &item_a_id, true)
            .await?;

        let catalog =
            CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
        let item_a = sample_catalog_item(&item_a_id, &library_id, "Alpha");
        let item_a_later = sample_catalog_item(&item_a_id, &library_id, "Alpha Updated");
        let item_b = sample_catalog_item(&item_b_id, &library_id, "Beta");

        let owned = vec![item_a.clone(), item_b.clone(), item_a_later.clone()];
        let refs = vec![&item_a, &item_b, &item_a_later];

        let expected_map = lux_catalog_item_values_by_id(&catalog, &user_id, &owned).await?;
        let actual_map = lux_catalog_item_values_by_id_from_refs(
            &catalog,
            &user_id,
            &refs,
            CatalogItemProjection::Full,
        )
        .await?;
        assert_eq!(actual_map, expected_map);
        assert_eq!(actual_map[&item_a_id]["title"], "Alpha Updated");
        assert_eq!(actual_map[&item_a_id]["userData"]["isFavorite"], true);

        let unique_owned = vec![item_a.clone(), item_b.clone()];
        let unique_refs = vec![&item_a, &item_b];
        for projection in [CatalogItemProjection::Full, CatalogItemProjection::Card] {
            let expected_list = lux_catalog_items_json_for_user_with_projection(
                &catalog,
                &user_id,
                &unique_owned,
                projection,
            )
            .await?;
            let actual_list =
                lux_catalog_items_json_for_user_refs(&catalog, &user_id, &unique_refs, projection)
                    .await?;
            assert_eq!(actual_list, expected_list);
        }
        Ok(())
    }

    #[tokio::test]
    async fn lux_catalog_item_refs_helpers_propagate_storage_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let catalog =
            CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
        let item = sample_catalog_item("item-1", "lib-1", "Broken");
        database.pool().close().await;

        assert!(
            lux_catalog_items_json_for_user_refs(
                &catalog,
                "user-1",
                &[&item],
                CatalogItemProjection::Full,
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn borrowed_catalog_and_home_views_match_value_helpers_across_rails_and_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::HashMap;

        use serde_json::{Value, json};

        use super::{
            LuxCatalogItemRefsListView, LuxCatalogItemsListView, LuxGlobalCollectionCardsListView,
            LuxGlobalCollectionPageView, LuxHomeCarouselItemsView, LuxHomeCarouselResponseView,
            LuxHomeLibraryView, LuxHomeResponseView, add_global_collection_card_fields,
            load_lux_catalog_projection_state_for_refs, lux_catalog_items_from_values,
            lux_catalog_page_json_for_user_with_projection,
            lux_catalog_page_response_for_user_with_projection,
        };
        use crate::application::{
            catalog::{CatalogPage, GlobalCollectionCard},
            nfo::LocalNfoDetails,
        };

        let (_temp_dir, database) = test_database().await?;
        let users = UserStore::new(database.clone())?;
        let user = users
            .create_user("views-test", "Views Test", "password-for-tests", true)
            .await?;
        let user_id = user.id.to_string();
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let item_shared_id = uuid::Uuid::now_v7().to_string();
        let item_other_id = uuid::Uuid::now_v7().to_string();
        for (id, title) in [(&item_shared_id, "Shared"), (&item_other_id, "Other")] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(id)
            .bind(&library_id)
            .bind(title)
            .bind(title)
            .execute(database.pool())
            .await?;
        }
        database
            .set_user_item_favorite(&user_id, &item_shared_id, true)
            .await?;
        database
            .set_user_item_played(&user_id, &item_shared_id, true)
            .await?;

        let catalog =
            CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
        let item_shared = sample_catalog_item(&item_shared_id, &library_id, "Shared");
        let item_other = sample_catalog_item(&item_other_id, &library_id, "Other");

        // Verify page response matches legacy Value helper across Full and Card projections,
        // both with and without user_state (item_shared has state, item_other does not).
        let page = CatalogPage::new(vec![item_shared.clone(), item_other.clone()], 2, 0, 50);
        for projection in [CatalogItemProjection::Full, CatalogItemProjection::Card] {
            let expected = lux_catalog_page_json_for_user_with_projection(
                &catalog, &user_id, &page, projection,
            )
            .await?;
            let response = lux_catalog_page_response_for_user_with_projection(
                &catalog, &user_id, &page, projection,
            )
            .await?;
            let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let actual: Value = serde_json::from_slice(&body_bytes)?;
            assert_eq!(actual, expected);
        }

        // Verify LuxHomeResponseView matches legacy HashMap<String, Value> assembly when multiple
        // rails share the exact same item ID.
        let continue_items = vec![item_shared.clone()];
        let recently_added = vec![item_shared.clone(), item_other.clone()];
        let recommended = vec![item_other.clone(), item_shared.clone()];
        let latest_refs = vec![&item_shared, &item_other];
        let all_refs = continue_items
            .iter()
            .chain(recently_added.iter())
            .chain(recommended.iter())
            .chain(latest_refs.iter().copied())
            .collect::<Vec<_>>();
        let legacy_values = lux_catalog_item_values_by_id_from_refs(
            &catalog,
            &user_id,
            &all_refs,
            CatalogItemProjection::Full,
        )
        .await?;
        let expected_home = json!({
            "continueWatching": lux_catalog_items_from_values(&continue_items, &legacy_values),
            "continueWatchingTotal": 1,
            "recentlyAdded": lux_catalog_items_from_values(&recently_added, &legacy_values),
            "recentlyAddedTotal": 2,
            "recommended": lux_catalog_items_from_values(&recommended, &legacy_values),
            "libraries": [{
                "id": library.id,
                "name": library.name,
                "kind": library.kind.as_str(),
                "coverImageUrl": Value::Null,
                "latest": [
                    &legacy_values[&item_shared.id],
                    &legacy_values[&item_other.id],
                ],
            }],
        });

        let projection_state =
            load_lux_catalog_projection_state_for_refs(&catalog, &user_id, &all_refs).await?;
        let home_view = LuxHomeResponseView {
            continue_watching: LuxCatalogItemsListView::new(
                &continue_items,
                &projection_state,
                CatalogItemProjection::Full,
            ),
            continue_watching_total: 1,
            libraries: vec![LuxHomeLibraryView {
                cover_image_url: None,
                id: library.id,
                kind: library.kind.as_str(),
                latest: LuxCatalogItemRefsListView::new(
                    &latest_refs,
                    &projection_state,
                    CatalogItemProjection::Full,
                ),
                name: &library.name,
            }],
            recently_added: LuxCatalogItemsListView::new(
                &recently_added,
                &projection_state,
                CatalogItemProjection::Full,
            ),
            recently_added_total: 2,
            recommended: LuxCatalogItemsListView::new(
                &recommended,
                &projection_state,
                CatalogItemProjection::Full,
            ),
        };
        let actual_home: Value = serde_json::from_str(&serde_json::to_string(&home_view)?)?;
        assert_eq!(actual_home, expected_home);

        // Verify LuxHomeCarouselResponseView matches Value helper with and without NFO genres.
        let nfo_by_id = HashMap::from([(
            item_shared.id.clone(),
            LocalNfoDetails {
                genres: vec!["Sci-Fi".to_owned(), "Drama".to_owned()],
                ..LocalNfoDetails::default()
            },
        )]);
        let carousel_view = LuxHomeCarouselResponseView {
            recommended: LuxHomeCarouselItemsView {
                items: &recently_added,
                projection_state: &projection_state,
                nfo_by_id: &nfo_by_id,
            },
        };
        let actual_carousel: Value = serde_json::from_str(&serde_json::to_string(&carousel_view)?)?;
        let mut expected_carousel_items =
            lux_catalog_items_from_values(&recently_added, &legacy_values);
        expected_carousel_items[0]["genres"] = json!(["Sci-Fi", "Drama"]);
        expected_carousel_items[1]["genres"] = json!([]);
        assert_eq!(
            actual_carousel,
            json!({ "recommended": expected_carousel_items })
        );

        // Verify LuxGlobalCollectionPageView matches Value helper for Full and Card projections.
        let cards = vec![GlobalCollectionCard {
            item: item_shared.clone(),
            member_count: 4,
            poster_item_id: Some("poster-item".to_owned()),
        }];
        for projection in [CatalogItemProjection::Full, CatalogItemProjection::Card] {
            let mut expected_items = lux_catalog_items_json_for_user_refs(
                &catalog,
                &user_id,
                &[&item_shared],
                projection,
            )
            .await?;
            add_global_collection_card_fields(&mut expected_items[0], 4, Some("poster-item"));
            let expected_collection_page = json!({
                "items": expected_items,
                "total": 1,
                "page": 1,
                "pageSize": 50,
            });
            let collection_page_view = LuxGlobalCollectionPageView {
                items: LuxGlobalCollectionCardsListView::new(&cards, &projection_state, projection),
                page: 1,
                page_size: 50,
                total: 1,
            };
            let actual_collection_page: Value =
                serde_json::from_str(&serde_json::to_string(&collection_page_view)?)?;
            assert_eq!(actual_collection_page, expected_collection_page);
        }

        Ok(())
    }

    #[test]
    fn home_etag_cache_hits_on_matching_snapshot_and_misses_on_changes() {
        let cache = HomeEtagCache::default();
        let snapshot_v1 = Arc::new(crate::application::home::HomeSnapshot {
            continue_watching: CatalogPage::new(Vec::new(), 0, 0, 10),
            recently_added: CatalogPage::new(Vec::new(), 0, 0, 12),
            recommended: Vec::new(),
            latest_groups: Vec::new(),
            views: Vec::new(),
        });
        let snapshot_v2 = Arc::new(crate::application::home::HomeSnapshot {
            continue_watching: CatalogPage::new(Vec::new(), 0, 0, 10),
            recently_added: CatalogPage::new(Vec::new(), 0, 0, 12),
            recommended: Vec::new(),
            latest_groups: Vec::new(),
            views: Vec::new(),
        });
        let libs_a = home_accessible_libraries_hash(&["lib-b".to_owned(), "lib-a".to_owned()]);
        let libs_a_reordered =
            home_accessible_libraries_hash(&["lib-a".to_owned(), "lib-b".to_owned()]);
        assert_eq!(libs_a, libs_a_reordered);

        let mut projection = LuxCatalogProjectionState::default();
        let proj_hash_1 = home_projection_state_hash(&projection);
        let etag = home_json_etag(br#"{"libraries":[]}"#);
        assert_eq!(etag.len(), 34);
        assert!(etag.starts_with('"') && etag.ends_with('"'));

        cache.store(
            "srv-1",
            "user-1",
            &snapshot_v1,
            libs_a,
            proj_hash_1,
            etag.clone(),
        );
        assert_eq!(
            cache.lookup(
                "srv-1",
                "user-1",
                &snapshot_v1,
                libs_a_reordered,
                proj_hash_1
            ),
            Some(etag.clone())
        );

        // New HomeSnapshot allocation misses immediately.
        assert_eq!(
            cache.lookup("srv-1", "user-1", &snapshot_v2, libs_a, proj_hash_1),
            None
        );

        // Changing user item state (e.g. favorite) alters projection hash and misses immediately.
        projection.user_states.insert(
            "item-1".to_owned(),
            crate::storage::StoredUserItemState {
                position_ticks: 0,
                is_played: false,
                is_favorite: true,
                hide_from_resume: false,
                play_count: 0,
                last_played_at: None,
                version: 1,
            },
        );
        let proj_hash_2 = home_projection_state_hash(&projection);
        assert_ne!(proj_hash_1, proj_hash_2);
        assert_eq!(
            cache.lookup("srv-1", "user-1", &snapshot_v1, libs_a, proj_hash_2),
            None
        );

        // Early 304 response carries matching ETag and private, no-cache policy.
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_str(&etag).expect("valid etag header"),
        );
        assert!(if_none_match_matches(&headers, &etag));
        let response = home_not_modified_response(&etag);
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some(etag.as_str())
        );
        assert_eq!(
            response
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
    }
}
