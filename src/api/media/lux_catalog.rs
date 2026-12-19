use super::*;

const LUX_SEARCH_ITEM_TYPES: [&str; 3] = ["MOVIE", "SERIES", "VIDEO"];
const MAX_HOME_LATEST_LIBRARY_IDS: usize = 100;
const HOME_LATEST_ITEMS_PER_LIBRARY: i64 = 12;

#[derive(Deserialize, Default)]
pub(in super::super) struct LuxImageQuery {
    // Accepted and ignored: the Web client appends the stored image tag as a
    // cache-busting query parameter, and the route always serves the current image.
    #[allow(dead_code)]
    #[serde(default)]
    tag: Option<String>,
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
    headers: HeaderMap,
    Query(query): Query<LuxSearchQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Some(raw_query) = query.q.as_deref() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(search_query) = normalize_search_query(raw_query) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(like_query) = normalize_search_like_query(raw_query) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (offset, limit) = match page_params(query.page, query.page_size) {
        Ok(params) => params,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let catalog = state.catalog();
    match catalog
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
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

pub(in super::super) async fn lux_home(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let home = state.home();
    let catalog = state.catalog();
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let snapshot = match home
        .snapshot(principal, accessible_library_ids.clone())
        .await
    {
        Ok(value) => value,
        Err(HomeError::Catalog(_) | HomeError::Libraries(_)) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let accessible_library_ids = accessible_library_ids.into_iter().collect::<HashSet<_>>();
    let latest_groups = snapshot
        .latest_groups
        .iter()
        .filter(|(library_id, _)| accessible_library_ids.contains(library_id))
        .cloned()
        .collect::<Vec<_>>();
    let latest_items = latest_groups
        .iter()
        .flat_map(|(_, items)| items.iter().cloned())
        .collect::<Vec<_>>();
    let all_items = snapshot
        .continue_watching
        .items
        .iter()
        .chain(snapshot.recently_added.items.iter())
        .chain(snapshot.recommended.iter())
        .chain(latest_items.iter())
        .cloned()
        .collect::<Vec<_>>();
    let user_values = match lux_catalog_item_values_by_id(catalog, &user_id, &all_items).await {
        Ok(values) => values,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let continue_watching_items =
        lux_catalog_items_from_values(&snapshot.continue_watching.items, &user_values);
    let recently_added_items =
        lux_catalog_items_from_values(&snapshot.recently_added.items, &user_values);
    let recommended_items = lux_catalog_items_from_values(&snapshot.recommended, &user_values);
    let latest_values = lux_catalog_items_from_values(&latest_items, &user_values);
    let mut latest_by_library = BTreeMap::<String, Vec<Value>>::new();
    for (item, value) in latest_items.iter().zip(latest_values) {
        latest_by_library
            .entry(item.library_id.clone())
            .or_default()
            .push(value);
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
                .get(&library_id)
                .cloned()
                .unwrap_or_default(),
        }));
    }
    Json(json!({
        "continueWatching": continue_watching_items,
        "continueWatchingTotal": snapshot.continue_watching.total,
        "recentlyAdded": recently_added_items,
        "recentlyAddedTotal": snapshot.recently_added.total,
        "recommended": recommended_items,
        "libraries": visible,
    }))
    .into_response()
}

pub(in super::super) async fn lux_home_carousel(
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let home = state.home();
    let catalog = state.catalog();
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    let library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let recommended = match home.carousel(principal, library_ids).await {
        Ok(items) => items,
        Err(HomeError::Catalog(_) | HomeError::Libraries(_)) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let item_ids = recommended
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let (items_result, nfo_result) = tokio::join!(
        lux_catalog_items_json_for_user(catalog, &user_id, &recommended),
        state.local_nfo().read_items(&item_ids),
    );
    let mut items = match items_result {
        Ok(items) => items,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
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
    for value in &mut items {
        if let Value::Object(object) = value {
            let genres = object
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| nfo_by_id.get(id))
                .map(|details| details.genres.as_slice())
                .unwrap_or(&[]);
            object.insert("genres".to_owned(), json!(genres));
        }
    }
    Json(json!({ "recommended": items })).into_response()
}

pub(in super::super) async fn lux_list_home_library_latest(
    headers: HeaderMap,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let mut requested_library_ids = Vec::new();
    if let Some(query) = raw_query.0 {
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if name == "libraryId" {
                if requested_library_ids.len() == MAX_HOME_LATEST_LIBRARY_IDS {
                    return api_error(
                        &headers,
                        StatusCode::BAD_REQUEST,
                        lux::ApiErrorCode::InvalidRequest,
                        "媒体库 ID 数量必须为 1 到 100",
                    )
                    .into_response();
                }
                requested_library_ids.push(value.into_owned());
            }
        }
    }
    if requested_library_ids.is_empty() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体库 ID 数量必须为 1 到 100",
        )
        .into_response();
    }

    let mut library_ids = Vec::with_capacity(requested_library_ids.len());
    let mut unique_library_ids = HashSet::with_capacity(requested_library_ids.len());
    for raw_id in requested_library_ids {
        let library_id = match raw_id.parse::<crate::domain::ids::LibraryId>() {
            Ok(id) => id.to_string(),
            Err(_) => {
                return api_error(
                    &headers,
                    StatusCode::BAD_REQUEST,
                    lux::ApiErrorCode::InvalidRequest,
                    "媒体库 ID 无效",
                )
                .into_response();
            }
        };
        if unique_library_ids.insert(library_id.clone()) {
            library_ids.push(library_id);
        }
    }

    let access = state.access();
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids.into_iter().collect::<HashSet<_>>(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let regular_library_ids = library_ids
        .iter()
        .filter(|library_id| *library_id != crate::storage::GLOBAL_COLLECTION_LIBRARY_ID)
        .cloned()
        .collect::<Vec<_>>();
    if regular_library_ids
        .iter()
        .any(|library_id| !accessible_library_ids.contains(library_id))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let content_restrictions = match catalog.content_restrictions_for_principal(principal).await {
        Ok(restrictions) => restrictions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let mut latest_items = Vec::new();
    if !regular_library_ids.is_empty() {
        let latest_groups = match catalog
            .list_recently_added_by_library_ids(
                &regular_library_ids,
                content_restrictions.as_ref(),
                HOME_LATEST_ITEMS_PER_LIBRARY,
            )
            .await
        {
            Ok(groups) => groups,
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::FORBIDDEN.into_response();
            }
        };
        latest_items.extend(latest_groups.into_iter().flat_map(|(library_id, items)| {
            items
                .into_iter()
                .map(move |item| (library_id.clone(), item))
        }));
    }

    let mut collection_card_fields = HashMap::new();
    if library_ids
        .iter()
        .any(|library_id| library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID)
    {
        let collection_page = match catalog
            .list_recent_global_collection_cards(principal, 0, HOME_LATEST_ITEMS_PER_LIBRARY)
            .await
        {
            Ok(page) => page,
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::FORBIDDEN.into_response();
            }
        };
        if collection_page.total == 0 {
            return StatusCode::FORBIDDEN.into_response();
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

    let catalog_items = latest_items
        .iter()
        .map(|(_, item)| item.clone())
        .collect::<Vec<_>>();
    let item_values = match lux_catalog_items_json_for_user(
        catalog,
        &user.id.to_string(),
        &catalog_items,
    )
    .await
    {
        Ok(values) => values,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut values_by_library = HashMap::<String, Vec<Value>>::new();
    for ((library_id, item), mut value) in latest_items.into_iter().zip(item_values) {
        if library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID {
            if let Some((member_count, poster_item_id)) = collection_card_fields.get(&item.id) {
                add_global_collection_card_fields(
                    &mut value,
                    *member_count,
                    poster_item_id.as_deref(),
                );
            }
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
    Json(json!({ "libraries": libraries })).into_response()
}

pub(in super::super) async fn lux_list_continue_watching(
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let (offset, limit) = match page_params(
        Some(query.page.unwrap_or(1)),
        Some(query.page_size.unwrap_or(10)),
    ) {
        Ok(params) => params,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let catalog = state.catalog();
    match catalog
        .list_home_continue_watching(
            AccessPrincipal::new(user.id, user.is_admin),
            &user.id.to_string(),
            offset,
            limit,
        )
        .await
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

pub(in super::super) async fn lux_list_watch_history(
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let (offset, limit) = match page_params(
        Some(query.page.unwrap_or(1)),
        Some(query.page_size.unwrap_or(24)),
    ) {
        Ok(params) => params,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let catalog = state.catalog();
    match catalog
        .list_watch_history(
            AccessPrincipal::new(user.id, user.is_admin),
            &user.id.to_string(),
            offset,
            limit,
        )
        .await
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

pub(in super::super) async fn lux_list_library_latest(
    headers: HeaderMap,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let library_id = match library_id.parse::<crate::domain::ids::LibraryId>() {
        Ok(id) => id.to_string(),
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "媒体库 ID 无效",
            )
            .into_response();
        }
    };
    let access = state.access();
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !accessible_library_ids.iter().any(|id| id == &library_id) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let content_restrictions = match catalog.content_restrictions_for_principal(principal).await {
        Ok(restrictions) => restrictions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match catalog
        .list_recently_added_by_library_ids(
            std::slice::from_ref(&library_id),
            content_restrictions.as_ref(),
            12,
        )
        .await
    {
        Ok(groups) => {
            let items = groups
                .into_iter()
                .flat_map(|(_, items)| items)
                .collect::<Vec<_>>();
            match lux_catalog_items_json_for_user(catalog, &user.id.to_string(), &items).await {
                Ok(items) => {
                    let total = items.len() as i64;
                    Json(json!({
                        "items": items,
                        "total": total,
                        "page": 1,
                        "pageSize": HOME_LATEST_ITEMS_PER_LIBRARY,
                        "hasNext": false,
                    }))
                    .into_response()
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::FORBIDDEN.into_response()
        }
    }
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
    headers: HeaderMap,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let libraries = state.libraries();
    let access = state.access();
    let catalog = state.catalog();
    let show_metadata_pending = match catalog.read_media_strategy_settings().await {
        Ok(settings) => settings.show_metadata_pending,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match libraries
        .list_libraries_for_user(&user.id.to_string(), user.is_admin, &accessible_library_ids)
        .await
    {
        Ok(views) => {
            let mut visible = Vec::new();
            for view in views {
                visible.push(json!({
                    "id": view.library.id.to_string(),
                    "name": view.library.name,
                    "kind": view.library.kind.as_str(),
                    "coverImageUrl": library_cover_url(&view.library),
                }));
            }
            let collections = match catalog.list_global_collection_cards(principal, 0, 1).await {
                Ok(collections) => collections,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let mut order_scope = accessible_library_ids;
            if collections.total > 0 {
                order_scope.push(crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
                visible.push(json!({
                    "id": crate::storage::GLOBAL_COLLECTION_LIBRARY_ID,
                    "name": "合集",
                    "kind": "MIXED",
                    "coverImageUrl": null,
                }));
            }
            let order = match libraries
                .saved_library_order_for_user(&user.id.to_string(), user.is_admin, &order_scope)
                .await
            {
                Ok(order) => order,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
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
            Json(json!({
                "libraries": visible,
                "showMetadataPending": show_metadata_pending,
            }))
            .into_response()
        }
        Err(error) => library_error(&headers, error),
    }
}

pub(in super::super) async fn lux_library_cover(
    headers: HeaderMap,
    method: Method,
    Path(library_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let library_id = match library_id.parse::<crate::domain::ids::LibraryId>() {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let access = state.access();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    match access
        .can_view_library(principal, &library_id.to_string())
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let covers = state.library_covers();
    let cover = match covers.resolve(library_id).await {
        Ok(Some(cover)) => cover,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(LibraryCoverError::LibraryNotFound | LibraryCoverError::InvalidPath) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(LibraryCoverError::Storage(_)) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(
            LibraryCoverError::Io { .. }
            | LibraryCoverError::ImageWrite(_)
            | LibraryCoverError::FontNotFound
            | LibraryCoverError::Render(_)
            | LibraryCoverError::RenderPanicked
            | LibraryCoverError::GeneratedCoverRace
            | LibraryCoverError::GenerationUnavailable
            | LibraryCoverError::TaskNotRegistered
            | LibraryCoverError::JobNotFound
            | LibraryCoverError::AlreadyActive,
        ) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(
            LibraryCoverError::UnsupportedContentType(_)
            | LibraryCoverError::InvalidContent { .. }
            | LibraryCoverError::TooLarge { .. },
        ) => return StatusCode::NOT_FOUND.into_response(),
    };
    if if_none_match_matches(&headers, &cover.etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("ETag", &cover.etag)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(file) = tokio::fs::File::open(&cover.path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        crate::api::buffered_reader_body(
            file,
            cover.content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", &cover.content_type)
        .header("Content-Length", cover.content_length)
        .header("ETag", &cover.etag)
        .header("Cache-Control", "private, max-age=3600")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(in super::super) async fn lux_list_favorites(
    headers: HeaderMap,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let (offset, limit) = match lux_page_params(&query) {
        Ok(params) => params,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let catalog = state.catalog();
    let filter = CatalogFilter {
        is_favorite: Some(true),
        sort_by: CatalogSort::DateCreated,
        descending: true,
        ..CatalogFilter::default()
    };
    match catalog
        .list_all_items_filtered(
            AccessPrincipal::new(user.id, user.is_admin),
            &filter,
            offset,
            limit,
        )
        .await
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user(catalog, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::FORBIDDEN.into_response()
        }
    }
}

pub(in super::super) async fn lux_list_library_items(
    headers: HeaderMap,
    Path(library_id): Path<String>,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let library_id = match library_id.parse::<crate::domain::ids::LibraryId>() {
        Ok(id) => id.to_string(),
        Err(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "媒体库 ID 无效",
            )
            .into_response();
        }
    };
    let (offset, limit) = match lux_page_params(&query) {
        Ok(params) => params,
        Err(message) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                message,
            )
            .into_response();
        }
    };
    let projection = match query.fields.as_deref() {
        None => crate::application::catalog::CatalogItemProjection::Full,
        Some(value) if value.eq_ignore_ascii_case("card") => {
            crate::application::catalog::CatalogItemProjection::Card
        }
        Some(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "fields 参数无效",
            )
            .into_response();
        }
    };
    let catalog = state.catalog();
    let metadata_pending = match query.metadata_status.as_deref() {
        None => false,
        Some(value) if value.eq_ignore_ascii_case("PENDING") => true,
        Some(_) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "元数据状态无效",
            )
            .into_response();
        }
    };
    if library_id == crate::storage::GLOBAL_COLLECTION_LIBRARY_ID {
        let item_type_matches = query.item_type.as_deref().is_none_or(|item_types| {
            item_types
                .split(',')
                .any(|item_type| item_type.trim().eq_ignore_ascii_case("BOX_SET"))
        });
        if query.parent_id.is_some() || !item_type_matches {
            return Json(json!({
                "items": [],
                "total": 0,
                "page": offset / limit + 1,
                "pageSize": limit,
            }))
            .into_response();
        }
        return match catalog
            .list_global_collection_cards(principal, offset, limit)
            .await
        {
            Ok(page) => {
                let items = page
                    .cards
                    .iter()
                    .map(|card| card.item.clone())
                    .collect::<Vec<_>>();
                let mut values = match lux_catalog_items_json_for_user_with_projection(
                    catalog,
                    &user.id.to_string(),
                    &items,
                    projection,
                )
                .await
                {
                    Ok(values) => values,
                    Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                };
                for (value, card) in values.iter_mut().zip(&page.cards) {
                    add_global_collection_card_fields(
                        value,
                        card.member_count,
                        card.poster_item_id.as_deref(),
                    );
                }
                Json(json!({
                    "items": values,
                    "total": page.total,
                    "page": offset / limit + 1,
                    "pageSize": limit,
                }))
                .into_response()
            }
            Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
                StatusCode::NOT_FOUND.into_response()
            }
        };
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
    match catalog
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
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user_with_projection(
                catalog,
                &user.id.to_string(),
                &page,
                projection,
            )
            .await
            {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::LibraryNotFound) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体库不存在",
        )
        .into_response(),
        Err(CatalogError::AccessDenied) => api_error(
            &headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "没有媒体库访问权限",
        )
        .into_response(),
        Err(CatalogError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
    }
}
