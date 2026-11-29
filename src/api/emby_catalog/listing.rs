use super::*;

pub(in super::super) async fn emby_user_resume(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let (offset, limit) = match emby_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let page = match catalog
        .list_continue_watching(principal, &user_id, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::FORBIDDEN.into_response();
        }
    };
    emby_catalog_page_for_user_with_fields(
        &state,
        &user_id,
        &page,
        query.fields.as_deref(),
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
    )
    .await
}

pub(in super::super) async fn emby_user_latest(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(mut query): Query<EmbyItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let group_items = query.group_items.unwrap_or(true);
    let parent_is_library = match query.parent_id.as_deref() {
        Some(parent_id) => emby_parent_is_library(&state, parent_id).await,
        None => false,
    };
    if group_items
        && query.include_item_types.is_none()
        && (query.parent_id.is_none() || parent_is_library)
    {
        query.include_item_types = Some("Movie,Series".to_owned());
    }
    query.sort_by = Some("DateCreated".to_owned());
    query.sort_order = Some("Descending".to_owned());
    let page = match emby_catalog_page_from_query(&state, principal, &query).await {
        Ok(page) => page,
        Err(status) => return status.into_response(),
    };
    if group_items && emby_latest_groups_children(&query) {
        let (grouped_page, group_counts) =
            match emby_group_latest_page(&state, principal, std::sync::Arc::unwrap_or_clone(page))
                .await
            {
                Ok(result) => result,
                Err(status) => return status.into_response(),
            };
        let mut items = match emby_catalog_items_for_user(
            &state,
            &user_id,
            &grouped_page,
            query.fields.as_deref(),
            auth_principal.can_download(),
            auth_principal.can_manage_server(),
        )
        .await
        {
            Ok(items) => items,
            Err(status) => return status.into_response(),
        };
        for item in &mut items {
            let Some(item_id) = item.get("Id").and_then(Value::as_str) else {
                continue;
            };
            let internal_item_id = emby_internal_id(item_id);
            let Some(child_count) = group_counts.get(&internal_item_id) else {
                continue;
            };
            if let Value::Object(object) = item {
                object.insert("ChildCount".to_owned(), json!(child_count));
                object.insert("RecursiveItemCount".to_owned(), json!(child_count));
            }
        }
        return Json(items).into_response();
    }
    match emby_catalog_items_for_user(
        &state,
        &user_id,
        &page,
        query.fields.as_deref(),
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
    )
    .await
    {
        Ok(items) => Json(items).into_response(),
        Err(status) => status.into_response(),
    }
}

pub(in super::super) async fn emby_user_favorites(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(mut query): Query<EmbyItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    query.is_favorite = Some(true);
    emby_list_items(
        &headers,
        &state,
        principal,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        &query,
    )
    .await
}

pub(in super::super) async fn emby_parent_is_library(
    state: &ReadyAppState,
    parent_id: &str,
) -> bool {
    emby_parent_library_kind(state, parent_id).await.is_some()
}

async fn emby_parent_library_kind(state: &ReadyAppState, parent_id: &str) -> Option<LibraryKind> {
    let internal_id = emby_internal_id(parent_id);
    let Ok(library_id) = internal_id.parse::<crate::domain::ids::LibraryId>() else {
        return None;
    };
    let libraries = state.libraries();
    match libraries.get_library(library_id).await {
        Ok(library) if library.is_enabled => Some(library.kind),
        _ => None,
    }
}

pub(in super::super) fn emby_latest_groups_children(query: &EmbyItemsQuery) -> bool {
    query.include_item_types.as_deref().is_some_and(|types| {
        types.split(',').any(|item_type| {
            matches!(
                item_type.trim().to_ascii_lowercase().as_str(),
                "episode" | "season"
            )
        })
    })
}

pub(in super::super) async fn emby_group_latest_page(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    page: CatalogPage,
) -> Result<(CatalogPage, HashMap<String, i64>), StatusCode> {
    enum LatestGroup {
        Series(String),
        Item(Box<CatalogItem>),
    }

    let mut groups = Vec::new();
    let mut group_counts = HashMap::new();
    let mut series_ids = Vec::new();
    for item in page.items {
        let Some(series_id) = item
            .series_id
            .as_deref()
            .filter(|_| matches!(item.item_type.as_str(), "EPISODE" | "SEASON"))
        else {
            groups.push(LatestGroup::Item(Box::new(item)));
            continue;
        };
        if !group_counts.contains_key(series_id) {
            series_ids.push(series_id.to_owned());
            groups.push(LatestGroup::Series(series_id.to_owned()));
        }
        *group_counts.entry(series_id.to_owned()).or_insert(0) += 1;
    }

    let catalog = state.catalog();
    let mut series_by_id = HashMap::new();
    if !series_ids.is_empty() {
        let filter = CatalogFilter {
            item_types: vec!["SERIES".to_owned()],
            excluded_item_types: Vec::new(),
            item_ids: Some(series_ids.clone()),
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: Vec::new(),
            genre_keys: Vec::new(),
            studio_keys: Vec::new(),
            is_played: None,
            is_favorite: None,
            is_resumable: false,
            min_date_last_saved: None,
            metadata_pending: false,
            sort_by: CatalogSort::Name,
            descending: false,
            include_total: true,
        };
        let series_page = catalog
            .list_all_items_filtered(principal, &filter, 0, series_ids.len() as i64)
            .await
            .map_err(emby_catalog_error_status)?;
        series_by_id.extend(
            series_page
                .items
                .into_iter()
                .map(|item| (item.id.clone(), item)),
        );
    }

    let mut items = Vec::with_capacity(groups.len());
    let mut resolved_group_counts = HashMap::new();
    for group in groups {
        match group {
            LatestGroup::Series(series_id) => {
                if let Some(item) = series_by_id.remove(&series_id) {
                    if let Some(count) = group_counts.get(&series_id) {
                        resolved_group_counts.insert(series_id, *count);
                    }
                    items.push(item);
                }
            }
            LatestGroup::Item(item) => items.push(*item),
        }
    }
    let total = i64::try_from(items.len()).unwrap_or(i64::MAX);
    Ok((
        CatalogPage::new(items, total, page.offset, page.limit),
        resolved_group_counts,
    ))
}

pub(in super::super) async fn emby_user_next_up(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    emby_next_up_response(
        &state,
        principal,
        &user_id,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        &query,
    )
    .await
}

pub(in super::super) async fn emby_shows_next_up(
    headers: HeaderMap,
    Query(query): Query<EmbyItemsQuery>,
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
    let user_id = principal.user_id_string();
    emby_next_up_response(
        &state,
        principal,
        &user_id,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        &query,
    )
    .await
}

pub(in super::super) async fn emby_next_up_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    user_id: &str,
    can_download: bool,
    can_delete: bool,
    query: &EmbyItemsQuery,
) -> Response {
    let (offset, limit) = match emby_page_params(query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let series_id = query.series_id.as_deref().map(emby_internal_id);
    match catalog
        .list_next_up(principal, user_id, series_id.as_deref(), offset, limit)
        .await
    {
        Ok(page) => {
            emby_catalog_page_for_user_with_preferred_source_and_options(
                state,
                user_id,
                &page,
                query.fields.as_deref(),
                can_download,
                EmbyCatalogPageOptions {
                    can_delete,
                    preferred_source_id: None,
                    include_start_index: query.enable_total_record_count != Some(false),
                },
            )
            .await
        }
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::FORBIDDEN.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_show_seasons(
    headers: HeaderMap,
    Path(series_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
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
    let (offset, limit) = match emby_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let series_id = emby_internal_id(&series_id);
    match catalog
        .list_children(principal, &series_id, "SEASON", offset, limit)
        .await
    {
        Ok(page) => {
            emby_catalog_page_for_user_with_fields(
                &state,
                &principal.user_id_string(),
                &page,
                query.fields.as_deref(),
                auth_principal.can_download(),
                auth_principal.can_manage_server(),
            )
            .await
        }
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_show_episodes(
    headers: HeaderMap,
    Path(series_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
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
    let (offset, limit) = match emby_show_episode_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let series_id = emby_internal_id(&series_id);
    // Emby clients commonly serialize an unset season selector as `SeasonId=`.
    // Treat it the same as an omitted selector instead of looking up an empty ID.
    let season_id = query.season_id.as_deref().and_then(|value| {
        let value = value.trim();
        (!value.is_empty()
            && !value.eq_ignore_ascii_case("null")
            && !value.eq_ignore_ascii_case("undefined"))
        .then_some(emby_internal_id(value))
    });
    let episodes = catalog
        .list_series_episodes(principal, &series_id, season_id.as_deref(), offset, limit)
        .await;
    match episodes {
        Ok(page) => {
            emby_catalog_page_for_user_with_preferred_source_and_options(
                &state,
                &principal.user_id_string(),
                &page,
                query.fields.as_deref(),
                auth_principal.can_download(),
                EmbyCatalogPageOptions {
                    can_delete: auth_principal.can_manage_server(),
                    preferred_source_id: None,
                    include_start_index: true,
                },
            )
            .await
        }
        // VidHub can retain a stale season identifier after a library refresh.
        // Emby still serves the show's episode list in that case; retry without
        // the optional season filter so one stale selector cannot blank the page.
        Err(CatalogError::LibraryNotFound) if season_id.is_some() => match catalog
            .list_series_episodes(principal, &series_id, None, offset, limit)
            .await
        {
            Ok(page) => {
                emby_catalog_page_for_user_with_preferred_source_and_options(
                    &state,
                    &principal.user_id_string(),
                    &page,
                    query.fields.as_deref(),
                    auth_principal.can_download(),
                    EmbyCatalogPageOptions {
                        can_delete: auth_principal.can_manage_server(),
                        preferred_source_id: None,
                        include_start_index: true,
                    },
                )
                .await
            }
            Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
                StatusCode::NOT_FOUND.into_response()
            }
            Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_collection_children(
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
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
    let (offset, limit) = match emby_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let collection_id = emby_internal_id(&collection_id);
    match catalog
        .list_collection_items(principal, &collection_id, offset, limit)
        .await
    {
        Ok(page) => {
            emby_catalog_page_for_user_with_fields(
                &state,
                &principal.user_id_string(),
                &page,
                query.fields.as_deref(),
                auth_principal.can_download(),
                auth_principal.can_manage_server(),
            )
            .await
        }
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_catalog_page_for_user_with_fields(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
) -> Response {
    emby_catalog_page_for_user_with_preferred_source_and_options(
        state,
        user_id,
        page,
        fields,
        can_download,
        EmbyCatalogPageOptions {
            can_delete,
            preferred_source_id: None,
            include_start_index: true,
        },
    )
    .await
}

pub(in super::super) struct EmbyCatalogPageOptions<'a> {
    pub(in super::super) can_delete: bool,
    pub(in super::super) preferred_source_id: Option<&'a str>,
    pub(in super::super) include_start_index: bool,
}

pub(in super::super) async fn emby_catalog_page_for_user_with_preferred_source_and_options(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    options: EmbyCatalogPageOptions<'_>,
) -> Response {
    match emby_catalog_items_for_user_with_preferred_source(
        state,
        user_id,
        page,
        fields,
        can_download,
        options.can_delete,
        options.preferred_source_id,
    )
    .await
    {
        Ok(items) => {
            let mut body = json!({
                "Items": items,
                "TotalRecordCount": page.total,
            });
            if options.include_start_index
                && let Value::Object(object) = &mut body
            {
                object.insert("StartIndex".to_owned(), json!(page.offset));
            }
            Json(body).into_response()
        }
        Err(status) => status.into_response(),
    }
}

pub(in super::super) async fn emby_catalog_items_for_user(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
) -> Result<Vec<Value>, StatusCode> {
    emby_catalog_items_for_user_with_preferred_source(
        state,
        user_id,
        page,
        fields,
        can_download,
        can_delete,
        None,
    )
    .await
}

pub(in super::super) async fn emby_catalog_items_for_user_with_preferred_source(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
    preferred_source_id: Option<&str>,
) -> Result<Vec<Value>, StatusCode> {
    let database = state.database();
    let item_ids = page
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let user_states = match database.list_user_item_states(user_id, &item_ids).await {
        Ok(states) => states,
        Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    };
    let catalog = state.catalog();
    let mut catalog_items = page.items.clone();
    if catalog
        .populate_image_tags(&mut catalog_items)
        .await
        .is_err()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let unplayed_item_counts =
        match emby_unplayed_episode_counts(catalog, user_id, &catalog_items).await {
            Ok(counts) => counts,
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        };
    let field_set = EmbyFieldSet::parse(fields);
    if field_set.includes(EmbyField::Chapters)
        && catalog.populate_chapters(&mut catalog_items).await.is_err()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let include_nfo = field_set.nfo_fields_requested();
    let include_people = field_set.explicitly_includes(EmbyField::People);
    let include_top_level_media_streams = field_set.explicitly_includes(EmbyField::MediaStreams);
    let extras = load_emby_item_extras(
        Some(state.local_nfo().clone()),
        Some(state.people().clone()),
        &catalog_items,
        include_nfo,
        include_people,
    )
    .await;
    let mut items = Vec::with_capacity(catalog_items.len());
    for (item, (nfo, actors)) in catalog_items.iter().zip(extras) {
        let mut value = emby_catalog_item_json_with_state_and_aspect_ratio(
            item,
            &state.server_id,
            user_states.get(&item.id),
            EmbyItemJsonOptions {
                nfo: nfo.as_ref(),
                can_download,
                can_delete,
                fields,
                primary_image_aspect_ratio: None,
                // List responses project the top-level MediaStreams only when the caller names it
                // explicitly: an absent Fields parameter keeps the compact default response. The
                // data already rides along with the media sources, so this adds no query.
                include_top_level_media_streams,
                unplayed_item_count: unplayed_item_counts.get(&item.id).copied(),
            },
        );
        if let Some(source_id) = preferred_source_id
            && let Some(Value::Array(sources)) = value.get_mut("MediaSources")
            && let Some(index) = sources
                .iter()
                .position(|source| source.get("Id").and_then(Value::as_str) == Some(source_id))
        {
            let source = sources.remove(index);
            sources.insert(0, source);
        }
        if include_people && let Value::Object(object) = &mut value {
            let mut people = actors
                .into_iter()
                .map(|actor| emby_credit_person_json(actor, &state.server_id))
                .collect::<Vec<_>>();
            if let Some(nfo) = nfo.as_ref() {
                people.extend(emby_nfo_crew_json(nfo));
            }
            object.insert("People".to_owned(), Value::Array(people));
        }
        items.push(value);
    }
    emby_apply_strm_item_paths(catalog, &catalog_items, &mut items).await?;
    Ok(items)
}

pub(super) async fn emby_apply_strm_item_paths(
    catalog: &CatalogService,
    items: &[CatalogItem],
    values: &mut [Value],
) -> Result<(), StatusCode> {
    if !values.iter().any(|value| value.get("Path").is_some()) {
        return Ok(());
    }
    let filesystem_paths = catalog
        .strm_item_filesystem_paths(items)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    for (item, value) in items.iter().zip(values) {
        if let Some(path) = filesystem_paths.get(&item.id)
            && let Value::Object(object) = value
        {
            object.insert("Path".to_owned(), json!(path));
        }
    }
    Ok(())
}

async fn emby_unplayed_episode_counts(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<HashMap<String, i64>, CatalogError> {
    let item_ids = items
        .iter()
        .filter(|item| matches!(item.item_type.as_str(), "SERIES" | "SEASON"))
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    catalog
        .list_unplayed_episode_counts(user_id, &item_ids)
        .await
}

pub(super) async fn emby_unplayed_episode_count(
    catalog: &CatalogService,
    user_id: &str,
    item: &CatalogItem,
) -> Result<Option<i64>, CatalogError> {
    if !matches!(item.item_type.as_str(), "SERIES" | "SEASON") {
        return Ok(None);
    }
    let counts = catalog
        .list_unplayed_episode_counts(user_id, std::slice::from_ref(&item.id))
        .await?;
    Ok(Some(counts.get(&item.id).copied().unwrap_or_default()))
}

async fn load_emby_item_extras(
    local_nfo: Option<LocalNfoMetadataStore>,
    people: Option<PeopleService>,
    items: &[CatalogItem],
    include_nfo: bool,
    include_people: bool,
) -> Vec<(
    Option<LocalNfoDetails>,
    Vec<crate::application::people::ActorView>,
)> {
    let mut extras = vec![(None, Vec::new()); items.len()];
    if items.is_empty() || (!include_nfo && !include_people) {
        return extras;
    }

    // One query for the whole page instead of one per item.
    if include_nfo && let Some(store) = local_nfo.as_ref() {
        let item_ids = items.iter().map(|item| item.id.clone()).collect::<Vec<_>>();
        match store.read_items(&item_ids).await {
            Ok(details) => {
                for (index, item) in items.iter().enumerate() {
                    extras[index].0 = details.get(&item.id).cloned();
                }
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "derived local NFO cache is unavailable for Emby list response"
                );
            }
        }
    }

    if !include_people {
        return extras;
    }
    let Some(people) = people else {
        return extras;
    };
    // Actor relations are file-backed, so they stay per item but remain concurrency-bounded.
    let semaphore = Arc::new(Semaphore::new(EMBY_ITEM_EXTRA_CONCURRENCY));
    let mut tasks = JoinSet::new();
    for (index, item) in items.iter().enumerate() {
        let permit = match Arc::clone(&semaphore).acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => break,
        };
        let item_id = item.id.clone();
        let people = people.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let actors = match people.list_item_actors(&item_id).await {
                Ok(actors) => actors,
                Err(error) => {
                    tracing::warn!(
                        item_id = %item_id,
                        %error,
                        "derived actor relation is unavailable for Emby list response"
                    );
                    Vec::new()
                }
            };
            (index, actors)
        });
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((index, actors)) if index < extras.len() => {
                extras[index].1 = actors;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, "Emby item extras task failed");
            }
        }
    }
    extras
}

pub(in super::super) async fn emby_user_items(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let mut query = query;
    query.user_id = Some(user_id);
    emby_list_items(
        &headers,
        &state,
        principal,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        &query,
    )
    .await
}

pub(in super::super) async fn emby_items(
    headers: HeaderMap,
    Query(query): Query<EmbyItemsQuery>,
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
    emby_list_items(
        &headers,
        &state,
        principal,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        &query,
    )
    .await
}

pub(in super::super) async fn emby_items_counts(
    headers: HeaderMap,
    Query(query): Query<EmbyItemCountsQuery>,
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
    let target_user_id = principal.user_id_string();
    let catalog = state.catalog();
    let counts = match catalog
        .count_item_types(principal, &target_user_id, query.is_favorite)
        .await
    {
        Ok(counts) => counts,
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            return StatusCode::FORBIDDEN.into_response();
        }
    };

    Json(json!({
        "MovieCount": counts.movie_count,
        "SeriesCount": counts.series_count,
        "EpisodeCount": counts.episode_count,
        "GameCount": 0,
        "ArtistCount": 0,
        "ProgramCount": 0,
        "GameSystemCount": 0,
        "TrailerCount": 0,
        "SongCount": 0,
        "AlbumCount": 0,
        "MusicVideoCount": 0,
        "BoxSetCount": counts.box_set_count,
        "BookCount": 0,
        "ItemCount": counts.item_count,
    }))
    .into_response()
}

pub(in super::super) async fn emby_list_items(
    _headers: &HeaderMap,
    state: &ReadyAppState,
    principal: AccessPrincipal,
    can_download: bool,
    can_delete: bool,
    query: &EmbyItemsQuery,
) -> Response {
    let root_id = principal.user_id_string();
    if emby_query_targets_user_root_views(query, &root_id) {
        return match emby_visible_library_items(state, principal).await {
            Ok(items) => Json(json!({
                "Items": items,
                "TotalRecordCount": items.len(),
                "StartIndex": 0,
            }))
            .into_response(),
            Err(status) => status.into_response(),
        };
    }
    if query
        .parent_id
        .as_deref()
        .is_some_and(|parent_id| emby_internal_id(parent_id) == GLOBAL_COLLECTION_LIBRARY_ID)
    {
        return emby_global_collection_root_items_response(
            state,
            principal,
            &principal.user_id_string(),
            can_download,
            can_delete,
            query,
        )
        .await;
    }
    if let Some(response) =
        emby_single_id_lookup_response(state, principal, can_download, can_delete, query).await
    {
        return response;
    }
    match emby_catalog_page_from_query(state, principal, query).await {
        Ok(page) => {
            let preferred_source_id = emby_compat_media_source_id(query.ids.as_deref(), &page);
            emby_catalog_page_for_user_with_preferred_source_and_options(
                state,
                &principal.user_id_string(),
                &page,
                query.fields.as_deref(),
                can_download,
                EmbyCatalogPageOptions {
                    can_delete,
                    preferred_source_id,
                    include_start_index: emby_query_requests_series_children(
                        state, principal, query,
                    )
                    .await,
                },
            )
            .await
        }
        Err(status) => status.into_response(),
    }
}

async fn emby_global_collection_root_items_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    user_id: &str,
    can_download: bool,
    can_delete: bool,
    query: &EmbyItemsQuery,
) -> Response {
    let (offset, limit) = match emby_catalog_items_page_params(query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let catalog = state.catalog();
    let page = match catalog
        .list_global_collection_cards(principal, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let catalog_page = CatalogPage::new(
        page.cards.iter().map(|card| card.item.clone()).collect(),
        page.total,
        offset,
        limit,
    );
    let mut items = match emby_catalog_items_for_user(
        state,
        user_id,
        &catalog_page,
        query.fields.as_deref(),
        can_download,
        can_delete,
    )
    .await
    {
        Ok(items) => items,
        Err(status) => return status.into_response(),
    };
    for (item, card) in items.iter_mut().zip(&page.cards) {
        if let Value::Object(object) = item {
            object.insert("ChildCount".to_owned(), json!(card.member_count));
            object.insert("RecursiveItemCount".to_owned(), json!(card.member_count));
            object.insert("IsFolder".to_owned(), Value::Bool(true));
        }
    }
    Json(json!({
        "Items": items,
        "TotalRecordCount": page.total,
        "StartIndex": offset,
    }))
    .into_response()
}

pub(in super::super) fn emby_single_id_lookup(query: &EmbyItemsQuery) -> Option<&str> {
    if query.start_index.unwrap_or(0) != 0
        || query.limit.is_some_and(|limit| !(1..=100).contains(&limit))
        || query.user_id.is_some()
        || query.series_id.is_some()
        || query.parent_id.is_some()
        || query.include_item_types.is_some()
        || query.exclude_item_types.is_some()
        || query.season_id.is_some()
        || query.search_term.is_some()
        || query.is_played.is_some()
        || query.is_favorite.is_some()
        || query.years.is_some()
        || query.genres.is_some()
        || query.studios.is_some()
        || query.sort_by.is_some()
        || query.sort_order.is_some()
        || query.group_items.is_some()
        || query.recursive.is_some()
    {
        return None;
    }
    let mut ids = query
        .ids
        .as_deref()?
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let id = ids.next()?;
    ids.next().is_none().then_some(id)
}

pub(in super::super) async fn emby_single_id_lookup_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    can_download: bool,
    can_delete: bool,
    query: &EmbyItemsQuery,
) -> Option<Response> {
    let requested_id = emby_single_id_lookup(query)?;
    let internal_item_id = emby_internal_id(requested_id);
    // `Ids` may name the media source instead of the item; the stored identifier is what the
    // catalog and the preferred-source ordering compare against.
    let requested_source_id = emby_internal_source_id(requested_id);
    let catalog = state.catalog();
    let (item, preferred_source_id) = match catalog.find_item(principal, &internal_item_id).await {
        Ok(Some(item)) => (Some(item), None),
        Ok(None) => match catalog
            .find_item_by_media_source_id(principal, &requested_source_id)
            .await
        {
            Ok(item) => (item, Some(requested_source_id.clone())),
            Err(CatalogError::Storage(_)) => {
                return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => (None, None),
        },
        Err(CatalogError::Storage(_)) => {
            return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => (None, None),
    };
    let mut item = item?;
    let field_set = EmbyFieldSet::parse(query.fields.as_deref());
    if preferred_source_id.is_some()
        && field_set.includes(EmbyField::Chapters)
        && catalog
            .populate_chapters(std::slice::from_mut(&mut item))
            .await
            .is_err()
    {
        return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let work_plan = emby_item_detail_work_plan(query.fields.as_deref());
    if work_plan.populate_image_tags
        && catalog
            .populate_image_tags(std::slice::from_mut(&mut item))
            .await
            .is_err()
    {
        return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let database = Some(state.database())?;
    let nfo = if field_set.nfo_fields_requested() {
        read_local_nfo_details(state, &item.id).await
    } else {
        None
    };
    let user_state = match database
        .find_user_item_state(&principal.user_id_string(), &item.id)
        .await
    {
        Ok(state) => state,
        Err(_) => return Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
    };
    let unplayed_item_count =
        match emby_unplayed_episode_count(catalog, &principal.user_id_string(), &item).await {
            Ok(count) => count,
            Err(_) => return Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
        };
    let mut item_json = emby_catalog_item_json_with_state_and_aspect_ratio(
        &item,
        &state.server_id,
        user_state.as_ref(),
        EmbyItemJsonOptions {
            nfo: nfo.as_ref(),
            can_download,
            can_delete,
            fields: query.fields.as_deref(),
            primary_image_aspect_ratio: None,
            include_top_level_media_streams: field_set.explicitly_includes(EmbyField::MediaStreams),
            unplayed_item_count,
        },
    );
    if let Some(source_id) = preferred_source_id
        && let Some(Value::Array(sources)) = item_json.get_mut("MediaSources")
        && let Some(index) = sources.iter().position(|source| {
            // The DTO may carry the 32 hex public id for STRM sources while the request named the
            // stored UUID (or the other way around), so compare on the stored identifier.
            source
                .get("Id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == source_id || emby_internal_source_id(id) == source_id)
        })
    {
        let source = sources.remove(index);
        sources.insert(0, source);
    }
    if emby_apply_strm_item_paths(
        catalog,
        std::slice::from_ref(&item),
        std::slice::from_mut(&mut item_json),
    )
    .await
    .is_err()
    {
        return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    if field_set.includes(EmbyField::People) {
        let actors = {
            let people = state.people();
            match people.list_item_actors(&item.id).await {
                Ok(actors) => actors,
                Err(error) => {
                    tracing::warn!(
                        item_id = %item.id,
                        %error,
                        "derived actor relation is unavailable for Emby ID lookup"
                    );
                    Vec::new()
                }
            }
        };
        if let Value::Object(object) = &mut item_json {
            let mut people = actors
                .into_iter()
                .map(|actor| emby_credit_person_json(actor, &state.server_id))
                .collect::<Vec<_>>();
            if let Some(nfo) = nfo.as_ref() {
                people.extend(emby_nfo_crew_json(nfo));
            }
            object.insert("People".to_owned(), Value::Array(people));
        }
    }
    Some(
        Json(json!({
            "Items": [item_json],
            "TotalRecordCount": 1,
        }))
        .into_response(),
    )
}

pub(in super::super) async fn emby_query_requests_series_children(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    query: &EmbyItemsQuery,
) -> bool {
    if query.include_item_types.as_deref().is_some_and(|types| {
        types.split(',').any(|item_type| {
            matches!(
                item_type.trim().to_ascii_lowercase().as_str(),
                "season" | "episode"
            )
        })
    }) {
        return true;
    }
    // Emby infers the child type from ParentId when IncludeItemTypes is omitted.
    // VidHub uses this compact form on the series detail screen.
    let Some(parent_id) = query.parent_id.as_deref() else {
        return false;
    };
    let catalog = state.catalog();
    let parent_id = emby_internal_id(parent_id);
    matches!(
        catalog.find_item(principal, &parent_id).await,
        Ok(Some(item))
            if matches!(item.item_type.as_str(), "SERIES" | "SEASON")
                || (item.item_type == "BOX_SET"
                    && item.library_id == GLOBAL_COLLECTION_LIBRARY_ID)
    )
}

pub(in super::super) fn emby_query_targets_user_root_views(
    query: &EmbyItemsQuery,
    root_id: &str,
) -> bool {
    if query
        .search_term
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty())
    {
        return false;
    }
    let parent_is_root = query.parent_id.as_deref() == Some(root_id);
    let requests_folder_views = query.include_item_types.as_deref().is_some_and(|types| {
        types.split(',').all(|item_type| {
            matches!(
                item_type.trim().to_ascii_lowercase().as_str(),
                "folder" | "collectionfolder"
            )
        })
    });
    let requests_filmly_home_views = query.parent_id.is_none()
        && query.include_item_types.is_none()
        && query.recursive != Some(true)
        && query.exclude_item_types.is_some();
    (parent_is_root && (query.include_item_types.is_none() || requests_folder_views))
        || (query.parent_id.is_none() && requests_folder_views)
        || requests_filmly_home_views
}

async fn default_emby_scoped_search_item_types(
    state: &ReadyAppState,
    parent_item: &CatalogItem,
) -> Vec<String> {
    match parent_item.item_type.as_str() {
        "SERIES" => vec!["SEASON".to_owned(), "EPISODE".to_owned()],
        "SEASON" => vec!["EPISODE".to_owned()],
        "FOLDER" => {
            let is_home_videos = parent_item
                .library_id
                .parse::<crate::domain::ids::LibraryId>()
                .ok()
                .map(|library_id| {
                    let libraries = state.libraries();
                    async move {
                        libraries
                            .get_library(library_id)
                            .await
                            .is_ok_and(|library| library.kind == LibraryKind::HomeVideos)
                    }
                });
            if let Some(check) = is_home_videos
                && check.await
            {
                vec!["FOLDER".to_owned(), "VIDEO".to_owned()]
            } else {
                vec![
                    "FOLDER".to_owned(),
                    "VIDEO".to_owned(),
                    "MOVIE".to_owned(),
                    "SERIES".to_owned(),
                ]
            }
        }
        "BOX_SET" => vec!["MOVIE".to_owned(), "SERIES".to_owned(), "VIDEO".to_owned()],
        _ => Vec::new(),
    }
}

/// Executes an Emby catalog search (`SearchTerm`) while respecting an optional `ParentId` scope
/// (either a media library or a parent container item subtree such as a `Series`, `Season`,
/// `Folder`, or `BoxSet`). Shared by `/Items`, `/Users/{user_id}/Items`, and `/Search/Hints`.
#[allow(clippy::too_many_arguments)]
pub(in super::super) async fn emby_scoped_search_page(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    parent_id: Option<&str>,
    include_item_types: Option<&str>,
    search_query: &str,
    like_query: &str,
    offset: i64,
    limit: i64,
    include_total: bool,
) -> Result<CatalogPage, StatusCode> {
    let catalog = state.catalog();
    let normalized_parent_id = parent_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(emby_internal_id);
    let explicit_item_types = include_item_types
        .filter(|values| values.split(',').any(|value| !value.trim().is_empty()))
        .map(|values| {
            values
                .split(',')
                .filter_map(normalize_emby_item_type)
                .collect::<Vec<_>>()
        });
    let user_root_id = principal.user_id_string();
    let (scope, default_item_types) = match normalized_parent_id.as_deref() {
        None => (
            CatalogSearchScope::AllAccessible,
            vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        ),
        Some(id) if id == user_root_id => (
            CatalogSearchScope::AllAccessible,
            vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        ),
        Some(id) => {
            if let Some(library_kind) = emby_parent_library_kind(state, id).await {
                let default_types = match library_kind {
                    LibraryKind::HomeVideos => vec!["VIDEO".to_owned()],
                    _ => vec!["MOVIE".to_owned(), "SERIES".to_owned()],
                };
                (CatalogSearchScope::Library(id.to_owned()), default_types)
            } else {
                let Some(parent_item) = catalog
                    .find_item(principal, id)
                    .await
                    .map_err(emby_catalog_error_status)?
                else {
                    return Err(StatusCode::NOT_FOUND);
                };
                let default_types =
                    default_emby_scoped_search_item_types(state, &parent_item).await;
                (
                    CatalogSearchScope::ParentItem(parent_item.id),
                    default_types,
                )
            }
        }
    };
    let item_types = explicit_item_types.unwrap_or(default_item_types);
    catalog
        .search_items_scoped(
            principal,
            scope,
            search_query,
            like_query,
            item_types,
            offset,
            limit,
            include_total,
        )
        .await
        .map_err(emby_catalog_error_status)
}

pub(in super::super) async fn emby_catalog_page_from_query(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    query: &EmbyItemsQuery,
) -> Result<std::sync::Arc<CatalogPage>, StatusCode> {
    let (offset, limit) = match emby_catalog_items_page_params(query) {
        Ok(params) => params,
        Err(status) => return Err(status),
    };
    let catalog = state.catalog();
    let parent_id = query
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(emby_internal_id);
    if let Some(raw_query) = query.search_term.as_deref().map(str::trim)
        && !raw_query.is_empty()
    {
        let (Some(search_query), Some(like_query)) = (
            normalize_search_query(raw_query),
            normalize_search_like_query(raw_query),
        ) else {
            return Ok(std::sync::Arc::new(CatalogPage::new(
                Vec::new(),
                0,
                offset,
                limit,
            )));
        };
        return emby_scoped_search_page(
            state,
            principal,
            query.parent_id.as_deref(),
            query.include_item_types.as_deref(),
            &search_query,
            &like_query,
            offset,
            limit,
            query.enable_total_record_count.unwrap_or(true),
        )
        .await
        .map(std::sync::Arc::new);
    }
    let parent_library_kind = match parent_id.as_deref() {
        Some(parent_id) => emby_parent_library_kind(state, parent_id).await,
        None => None,
    };
    let mut filter = catalog_filter_from_emby(query);
    let root_scope = parent_id.is_none() || parent_library_kind.is_some();
    if root_scope && !query.recursive.unwrap_or(false) && query.include_item_types.is_none() {
        filter.item_types = match parent_library_kind {
            Some(LibraryKind::HomeVideos) => vec!["FOLDER".to_owned(), "VIDEO".to_owned()],
            _ => vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        };
    }
    let page = match parent_id.as_deref() {
        Some(parent_id) => {
            if let Ok(library_id) = parent_id.parse::<crate::domain::ids::LibraryId>() {
                match catalog
                    .list_library_items_filtered_shared(
                        principal,
                        &library_id.to_string(),
                        &filter,
                        offset,
                        limit,
                    )
                    .await
                {
                    Ok(page) => Ok(page),
                    Err(CatalogError::LibraryNotFound) => emby_catalog_page_for_item_parent(
                        state, catalog, principal, parent_id, query, offset, limit,
                    )
                    .await
                    .map(std::sync::Arc::new),
                    Err(error) => Err(error),
                }
            } else {
                emby_catalog_page_for_item_parent(
                    state, catalog, principal, parent_id, query, offset, limit,
                )
                .await
                .map(std::sync::Arc::new)
            }
        }
        None => catalog
            .list_all_items_filtered(principal, &filter, offset, limit)
            .await
            .map(std::sync::Arc::new),
    };
    match page {
        Ok(page) => Ok(page),
        Err(error) => Err(emby_catalog_error_status(error)),
    }
}

pub(in super::super) async fn emby_catalog_page_for_item_parent(
    state: &ReadyAppState,
    catalog: &CatalogService,
    principal: AccessPrincipal,
    parent_id: &str,
    query: &EmbyItemsQuery,
    offset: i64,
    limit: i64,
) -> Result<CatalogPage, CatalogError> {
    let Some(parent) = catalog.find_item(principal, parent_id).await? else {
        return Err(CatalogError::LibraryNotFound);
    };
    let season_id = query.season_id.as_deref().map(emby_internal_id);
    let requested_types = catalog_filter_from_emby(query).item_types;
    let requested_type = requested_types.first().map(String::as_str);
    if parent.item_type == "SERIES"
        && requested_type == Some("EPISODE")
        && (query.recursive.unwrap_or(false) || query.group_items == Some(false))
    {
        return catalog
            .list_series_episodes(principal, parent_id, season_id.as_deref(), offset, limit)
            .await;
    }
    if parent.item_type == "BOX_SET" {
        return catalog
            .list_collection_items(principal, parent_id, offset, limit)
            .await;
    }
    let child_types = if !requested_types.is_empty() {
        requested_types.join(",")
    } else if parent.item_type == "FOLDER" {
        let is_home_videos = {
            let libraries = state.libraries();
            libraries
                .get_library(
                    parent
                        .library_id
                        .parse::<crate::domain::ids::LibraryId>()
                        .map_err(|_| CatalogError::LibraryNotFound)?,
                )
                .await
                .is_ok_and(|library| library.kind == LibraryKind::HomeVideos)
        };
        if is_home_videos {
            "FOLDER,VIDEO".to_owned()
        } else {
            return Ok(CatalogPage::new(Vec::new(), 0, offset, limit));
        }
    } else {
        let child_type = match parent.item_type.as_str() {
            "SERIES" => "SEASON",
            "SEASON" => "EPISODE",
            _ => {
                return Ok(CatalogPage::new(Vec::new(), 0, offset, limit));
            }
        };
        child_type.to_owned()
    };
    if parent.item_type == "FOLDER" && query.sort_by.is_some() {
        let filter = catalog_filter_from_emby(query);
        return catalog
            .list_children_with_sort(
                principal,
                parent_id,
                &child_types,
                (filter.sort_by, filter.descending),
                offset,
                limit,
            )
            .await;
    }
    catalog
        .list_children(principal, parent_id, &child_types, offset, limit)
        .await
}

pub(in super::super) fn emby_catalog_error_status(error: CatalogError) -> StatusCode {
    match error {
        CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
        CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}
