use super::*;

const LUX_SEARCH_ITEM_TYPES: [&str; 3] = ["MOVIE", "SERIES", "VIDEO"];
const MAX_HOME_LATEST_LIBRARY_IDS: usize = 100;
const HOME_LATEST_ITEMS_PER_LIBRARY: i64 = 12;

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
) -> JsonResult {
    let raw_query = query.q.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let search_query = normalize_search_query(raw_query).ok_or(StatusCode::BAD_REQUEST)?;
    let like_query = normalize_search_like_query(raw_query).ok_or(StatusCode::BAD_REQUEST)?;
    let (offset, limit) =
        page_params(query.page, query.page_size).map_err(|_| StatusCode::BAD_REQUEST)?;
    let catalog = state.catalog();
    let page = catalog
        .search_items_with_types_and_total(
            AccessPrincipal::new(user.id, user.is_admin),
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
    let body = lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(body))
}

fn lux_catalog_item_value_with_projection_state(
    item: &CatalogItem,
    projection: crate::application::catalog::CatalogItemProjection,
    user_state: Option<&crate::storage::StoredUserItemState>,
    metadata_pending: bool,
    local_metadata_pending: bool,
) -> Value {
    let mut value = match projection {
        crate::application::catalog::CatalogItemProjection::Full => {
            lux_catalog_item_json_with_user_state(item, user_state)
        }
        crate::application::catalog::CatalogItemProjection::Card => {
            lux_catalog_card_json_with_user_state(item, user_state)
        }
    };
    if let Value::Object(object) = &mut value {
        object.insert("metadataPending".to_owned(), Value::Bool(metadata_pending));
        object.insert(
            "localMetadataPending".to_owned(),
            Value::Bool(local_metadata_pending),
        );
    }
    value
}

async fn lux_catalog_item_values_by_id_from_refs(
    catalog: &CatalogService,
    user_id: &str,
    items: &[&CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<HashMap<String, Value>, StorageError> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let mut item_ids = Vec::with_capacity(items.len());
    let mut latest_by_id = HashMap::with_capacity(items.len());
    for &item in items {
        if latest_by_id.insert(item.id.as_str(), item).is_none() {
            item_ids.push(item.id.clone());
        }
    }
    let (states, pending_item_ids, local_metadata_pending_item_ids) = catalog
        .load_user_item_projection_state(user_id, &item_ids)
        .await?;
    Ok(latest_by_id
        .into_values()
        .map(|item| {
            (
                item.id.clone(),
                lux_catalog_item_value_with_projection_state(
                    item,
                    projection,
                    states.get(&item.id),
                    pending_item_ids.contains(&item.id),
                    local_metadata_pending_item_ids.contains(&item.id),
                ),
            )
        })
        .collect())
}

async fn lux_catalog_items_json_for_user_refs(
    catalog: &CatalogService,
    user_id: &str,
    items: &[&CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Vec<Value>, StorageError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut item_ids = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for &item in items {
        if seen.insert(item.id.as_str()) {
            item_ids.push(item.id.clone());
        }
    }
    let (states, pending_item_ids, local_metadata_pending_item_ids) = catalog
        .load_user_item_projection_state(user_id, &item_ids)
        .await?;
    Ok(items
        .iter()
        .map(|item| {
            lux_catalog_item_value_with_projection_state(
                item,
                projection,
                states.get(&item.id),
                pending_item_ids.contains(&item.id),
                local_metadata_pending_item_ids.contains(&item.id),
            )
        })
        .collect())
}

pub(in super::super) async fn lux_home(
    WebUser(user): WebUser,
    State(state): State<ReadyAppState>,
) -> JsonResult {
    let home = state.home();
    let catalog = state.catalog();
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let accessible_library_ids = access
        .accessible_library_ids(principal)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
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
    let user_values = lux_catalog_item_values_by_id_from_refs(
        catalog,
        &user_id,
        &all_item_refs,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let continue_watching_items =
        lux_catalog_items_from_values(&snapshot.continue_watching.items, &user_values);
    let recently_added_items =
        lux_catalog_items_from_values(&snapshot.recently_added.items, &user_values);
    let recommended_items = lux_catalog_items_from_values(&snapshot.recommended, &user_values);
    let mut latest_by_library = BTreeMap::<&str, Vec<Value>>::new();
    for item in latest_item_refs {
        if let Some(value) = user_values.get(&item.id) {
            latest_by_library
                .entry(item.library_id.as_str())
                .or_default()
                .push(value.clone());
        }
    }
    let mut visible = Vec::new();
    for view in &snapshot.views {
        let library_id = view.library.id.to_string();
        if !accessible_library_ids.contains(&library_id) {
            continue;
        }
        visible.push(json!({
            "id": view.library.id,
            "name": view.library.name,
            "kind": view.library.kind.as_str(),
            "coverImageUrl": library_cover_url(&view.library),
            "latest": latest_by_library
                .remove(library_id.as_str())
                .unwrap_or_default(),
        }));
    }
    Ok(Json(json!({
        "continueWatching": continue_watching_items,
        "continueWatchingTotal": snapshot.continue_watching.total,
        "recentlyAdded": recently_added_items,
        "recentlyAddedTotal": snapshot.recently_added.total,
        "recommended": recommended_items,
        "libraries": visible,
    })))
}

pub(in super::super) async fn lux_home_carousel(
    WebUser(user): WebUser,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
        return Ok(Json(json!({ "recommended": [] })));
    }
    let item_ids = recommended
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let (values_result, nfo_result) = tokio::join!(
        lux_catalog_item_values_by_id(catalog, &user_id, &recommended),
        state.local_nfo().read_items(&item_ids),
    );
    let mut values_by_id = values_result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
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
    let mut items = Vec::with_capacity(recommended.len());
    for item in &recommended {
        let Some(mut value) = values_by_id.remove(&item.id) else {
            continue;
        };
        if let Value::Object(object) = &mut value {
            let genres = nfo_by_id
                .get(&item.id)
                .map(|details| details.genres.as_slice())
                .unwrap_or(&[]);
            object.insert("genres".to_owned(), json!(genres));
        }
        items.push(value);
    }
    Ok(Json(json!({ "recommended": items })))
}

pub(in super::super) async fn lux_list_home_library_latest(
    WebUser(user): WebUser,
    headers: HeaderMap,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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

    let mut latest_items = Vec::new();
    latest_items.extend(regular_groups.into_iter().flat_map(|(library_id, items)| {
        items
            .into_iter()
            .map(move |item| (library_id.clone(), item))
    }));

    let mut collection_card_fields = HashMap::new();
    if let Some(collection_page) = collection_page {
        if collection_page.total == 0 {
            return Err(StatusCode::FORBIDDEN.into());
        }
        for card in collection_page.cards {
            collection_card_fields.insert(
                card.item.id.clone(),
                (card.member_count, card.poster_item_id.clone()),
            );
            latest_items.push((
                crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned(),
                card.item,
            ));
        }
    }

    let catalog_item_refs = latest_items
        .iter()
        .map(|(_, item)| item)
        .collect::<Vec<_>>();
    let item_values = lux_catalog_items_json_for_user_refs(
        catalog,
        &user.id.to_string(),
        &catalog_item_refs,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut values_by_library = HashMap::<String, Vec<Value>>::new();
    for ((library_id, item), mut value) in latest_items.into_iter().zip(item_values) {
        if library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID
            && let Some((member_count, poster_item_id)) = collection_card_fields.get(&item.id)
        {
            add_global_collection_card_fields(&mut value, *member_count, poster_item_id.as_deref());
        }
        values_by_library.entry(library_id).or_default().push(value);
    }
    let libraries = library_ids
        .into_iter()
        .map(|library_id| {
            json!({
                "libraryId": library_id,
                "items": values_by_library.remove(&library_id).unwrap_or_default(),
            })
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "libraries": libraries })))
}

pub(in super::super) async fn lux_list_continue_watching(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
    let body = lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(body))
}

pub(in super::super) async fn lux_list_watch_history(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
    let body = lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(body))
}

pub(in super::super) async fn lux_list_library_latest(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
    let items = if items.is_empty() {
        Vec::new()
    } else {
        lux_catalog_items_json_for_user(catalog, &user.id.to_string(), &items)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    };
    let total = items.len() as i64;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "page": 1,
        "pageSize": HOME_LATEST_ITEMS_PER_LIBRARY,
        "hasNext": false,
    })))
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
    let hints = page
        .items
        .iter()
        .map(|item| {
            json!({
                "Id": emby_public_id(&item.id),
                "Name": item.title,
                "Type": emby_item_type(&item.item_type),
                "MediaType": "Video",
                "ProductionYear": item.production_year,
                "RunTimeTicks": item.runtime_ticks,
            })
        })
        .collect::<Vec<_>>();
    Json(json!({
        "SearchHints": hints,
        "TotalRecordCount": page.total,
    }))
    .into_response()
}

pub(in super::super) async fn lux_list_libraries(
    WebUser(user): WebUser,
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
    let (views, order) = tokio::try_join!(
        async {
            libraries
                .list_libraries_for_user(&user_id, user.is_admin, &accessible_library_ids)
                .await
                .api_err(&headers)
        },
        async {
            libraries
                .saved_library_order_for_user(&user_id, user.is_admin, &order_scope)
                .await
                .map_err(|_| ApiError::from(StatusCode::SERVICE_UNAVAILABLE))
        },
    )?;
    let mut visible = Vec::with_capacity(views.len() + usize::from(collection_count > 0));
    for view in views {
        visible.push(json!({
            "id": view.library.id.to_string(),
            "name": view.library.name,
            "kind": view.library.kind.as_str(),
            "coverImageUrl": library_cover_url(&view.library),
        }));
    }
    if collection_count > 0 {
        visible.push(json!({
            "id": crate::storage::GLOBAL_COLLECTION_LIBRARY_ID,
            "name": "合集",
            "kind": "MIXED",
            "coverImageUrl": null,
        }));
    }
    let order_index = order
        .into_iter()
        .enumerate()
        .map(|(index, library_id)| (library_id, index))
        .collect::<HashMap<_, _>>();
    visible.sort_by_key(|library| {
        library["id"]
            .as_str()
            .and_then(|library_id| order_index.get(library_id))
            .copied()
            .unwrap_or(usize::MAX)
    });
    Ok(Json(json!({
        "libraries": visible,
        "showMetadataPending": show_metadata_pending,
    })))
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
) -> JsonResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let catalog = state.catalog();
    let filter = CatalogFilter {
        is_favorite: Some(true),
        sort_by: CatalogSort::DateCreated,
        descending: true,
        ..CatalogFilter::default()
    };
    let page = catalog
        .list_all_items_filtered(
            AccessPrincipal::new(user.id, user.is_admin),
            &filter,
            offset,
            limit,
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        })?;
    let body = lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(body))
}

pub(in super::super) async fn lux_list_library_items(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(library_id): Path<String>,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> JsonResult {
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
            return Ok(Json(json!({
                "items": [],
                "total": 0,
                "page": offset / limit + 1,
                "pageSize": limit,
            })));
        }
        let page = catalog
            .list_global_collection_cards(principal, offset, limit)
            .await
            .map_err(|error| match error {
                CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                CatalogError::AccessDenied | CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
            })?;
        let item_refs = page.cards.iter().map(|card| &card.item).collect::<Vec<_>>();
        let mut values = lux_catalog_items_json_for_user_refs(
            catalog,
            &user.id.to_string(),
            &item_refs,
            projection,
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        for (value, card) in values.iter_mut().zip(&page.cards) {
            add_global_collection_card_fields(
                value,
                card.member_count,
                card.poster_item_id.as_deref(),
            );
        }
        return Ok(Json(json!({
            "items": values,
            "total": page.total,
            "page": offset / limit + 1,
            "pageSize": limit,
        })));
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
    let body = lux_catalog_page_json_for_user_with_projection(
        catalog,
        &user.id.to_string(),
        &page,
        projection,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(body))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        lux_catalog_item_values_by_id, lux_catalog_item_values_by_id_from_refs,
        lux_catalog_items_json_for_user_refs, lux_catalog_items_json_for_user_with_projection,
    };
    use crate::{
        application::{
            access::MediaAccessService,
            catalog::{CatalogItem, CatalogItemProjection, CatalogService},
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
}
