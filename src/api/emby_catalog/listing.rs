use serde::ser::{SerializeMap, SerializeSeq};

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
    emby_latest_for_principal(&state, &auth_principal, principal, query).await
}

pub(in super::super) async fn emby_items_latest(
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
    emby_latest_for_principal(&state, &auth_principal, principal, query).await
}

async fn emby_latest_for_principal(
    state: &ReadyAppState,
    auth_principal: &crate::auth::users::AuthenticationPrincipal,
    principal: AccessPrincipal,
    mut query: EmbyItemsQuery,
) -> Response {
    let user_id = principal.user_id_string();
    let group_items = query.group_items.unwrap_or(true);
    let parent_is_library = match query.parent_id.as_deref() {
        Some(parent_id) => emby_parent_is_library(state, parent_id).await,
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
    let (page, _) = match emby_catalog_page_from_query(state, principal, &query).await {
        Ok(result) => result,
        Err(status) => return status.into_response(),
    };
    if group_items && emby_latest_groups_children(&query) {
        let (grouped_page, group_counts) =
            match emby_group_latest_page(state, principal, std::sync::Arc::unwrap_or_clone(page))
                .await
            {
                Ok(result) => result,
                Err(status) => return status.into_response(),
            };
        let ctx = match load_emby_catalog_batch_context(
            state,
            &user_id,
            &grouped_page.items,
            query.fields.as_deref(),
        )
        .await
        {
            Ok(ctx) => ctx,
            Err(status) => return status.into_response(),
        };
        return Json(EmbyCatalogItemsSliceView {
            items: &grouped_page.items,
            ctx: &ctx,
            render: EmbyCatalogBatchRenderOptions {
                server_id: &state.server_id,
                can_download: auth_principal.can_download(),
                can_delete: auth_principal.can_manage_server(),
                preferred_source_id: None,
                group_counts: Some(&group_counts),
                member_counts: None,
                force_is_folder: false,
            },
        })
        .into_response();
    }
    let ctx = match load_emby_catalog_batch_context(
        state,
        &user_id,
        &page.items,
        query.fields.as_deref(),
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(status) => return status.into_response(),
    };
    Json(EmbyCatalogItemsSliceView {
        items: &page.items,
        ctx: &ctx,
        render: EmbyCatalogBatchRenderOptions {
            server_id: &state.server_id,
            can_download: auth_principal.can_download(),
            can_delete: auth_principal.can_manage_server(),
            preferred_source_id: None,
            group_counts: None,
            member_counts: None,
            force_is_folder: false,
        },
    })
    .into_response()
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

async fn emby_parent_library(
    state: &ReadyAppState,
    parent_id: &str,
) -> Option<(crate::domain::ids::LibraryId, LibraryKind)> {
    let internal_id = emby_internal_id(parent_id);
    let Ok(library_id) = internal_id.parse::<crate::domain::ids::LibraryId>() else {
        return None;
    };
    let libraries = state.libraries();
    match libraries.get_library(library_id).await {
        Ok(library) if library.is_enabled => Some((library_id, library.kind)),
        _ => None,
    }
}

async fn emby_parent_library_kind(state: &ReadyAppState, parent_id: &str) -> Option<LibraryKind> {
    emby_parent_library(state, parent_id)
        .await
        .map(|(_, kind)| kind)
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
        let series_count = series_ids.len() as i64;
        let filter = CatalogFilter {
            item_types: vec!["SERIES".to_owned()],
            item_ids: Some(series_ids),
            sort_by: CatalogSort::Name,
            descending: false,
            include_total: true,
            ..CatalogFilter::default()
        };
        let series_page = catalog
            .list_all_items_filtered(principal, &filter, 0, series_count)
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
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&series_id)
    {
        return match state
            .virtual_catalog()
            .list_emby_seasons(
                principal,
                &state.server_id,
                virtual_id,
                offset.max(0) as usize,
                limit.max(0) as usize,
            )
            .await
        {
            Some((items, total)) => Json(json!({
                "Items": items,
                "TotalRecordCount": total,
                "StartIndex": offset,
            }))
            .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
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
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&series_id)
    {
        let season_filter = query
            .season_id
            .as_deref()
            .and_then(crate::application::virtual_catalog::VirtualItemId::parse_emby_id);
        return match state
            .virtual_catalog()
            .list_emby_episodes(
                principal,
                &state.server_id,
                virtual_id,
                season_filter,
                offset.max(0) as usize,
                limit.max(0) as usize,
            )
            .await
        {
            Some((items, total)) => Json(json!({
                "Items": items,
                "TotalRecordCount": total,
                "StartIndex": offset,
            }))
            .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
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

struct EmbyItemsResponseView<T> {
    items: T,
    total_record_count: i64,
    start_index: Option<i64>,
}

impl<T: Serialize> Serialize for EmbyItemsResponseView<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map =
            serializer.serialize_map(Some(2 + usize::from(self.start_index.is_some())))?;
        map.serialize_entry("Items", &self.items)?;
        map.serialize_entry("TotalRecordCount", &self.total_record_count)?;
        if let Some(start_index) = self.start_index {
            map.serialize_entry("StartIndex", &start_index)?;
        }
        map.end()
    }
}

pub(in super::super) struct EmbyCatalogBatchContext {
    field_set: EmbyFieldSet,
    include_people: bool,
    include_top_level_media_streams: bool,
    user_states: HashMap<String, crate::storage::StoredUserItemState>,
    stored_image_tags: HashMap<String, Vec<crate::storage::StoredCatalogImageTag>>,
    unplayed_item_counts: HashMap<String, i64>,
    chapters_by_source: Option<HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
    strm_paths: HashMap<String, String>,
    extras: Vec<(
        Option<LocalNfoDetails>,
        Vec<crate::application::people::ActorView>,
    )>,
}

pub(super) struct EmbyCatalogBatchRenderOptions<'a> {
    pub(super) server_id: &'a str,
    pub(super) can_download: bool,
    pub(super) can_delete: bool,
    pub(super) preferred_source_id: Option<&'a str>,
    pub(super) group_counts: Option<&'a HashMap<String, i64>>,
    pub(super) member_counts: Option<&'a [i64]>,
    pub(super) force_is_folder: bool,
}

impl EmbyCatalogBatchContext {
    pub(super) fn item_view<'a>(
        &'a self,
        item: &'a CatalogItem,
        index: usize,
        options: &EmbyCatalogBatchRenderOptions<'a>,
    ) -> EmbyCatalogItemView<'a> {
        const EMPTY_ACTORS: &[crate::application::people::ActorView] = &[];
        let (nfo, actors) = match self.extras.get(index) {
            Some((nfo, actors)) => (nfo.as_ref(), actors.as_slice()),
            None => (None, EMPTY_ACTORS),
        };
        let count_override = options
            .member_counts
            .and_then(|counts| counts.get(index).copied())
            .or_else(|| {
                options
                    .group_counts
                    .and_then(|counts| counts.get(&item.id).copied())
            });
        EmbyCatalogItemView::new(
            item,
            options.server_id,
            self.user_states.get(&item.id),
            EmbyItemJsonOptions {
                nfo,
                can_download: options.can_download,
                can_delete: options.can_delete,
                field_set: self.field_set,
                primary_image_aspect_ratio: None,
                // List responses project the top-level MediaStreams only when the caller names it
                // explicitly: an absent Fields parameter keeps the compact default response. The
                // data already rides along with the media sources, so this adds no query.
                include_top_level_media_streams: self.include_top_level_media_streams,
                unplayed_item_count: self.unplayed_item_counts.get(&item.id).copied(),
                image_tags: Some(EmbyItemImageTags::from_item_and_stored(
                    item,
                    &self.stored_image_tags,
                )),
                chapters_by_source: self.chapters_by_source.as_ref(),
            },
        )
        .with_preferred_source_id(options.preferred_source_id)
        .with_people(self.include_people.then_some(actors))
        .with_strm_path(self.strm_paths.get(&item.id).map(String::as_str))
        .with_count_overrides(count_override, count_override)
        .with_is_folder_override(options.force_is_folder.then_some(true))
    }
}

struct EmbyCatalogItemsSliceView<'a> {
    items: &'a [CatalogItem],
    ctx: &'a EmbyCatalogBatchContext,
    render: EmbyCatalogBatchRenderOptions<'a>,
}

impl Serialize for EmbyCatalogItemsSliceView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for (index, item) in self.items.iter().enumerate() {
            let view = self.ctx.item_view(item, index, &self.render);
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

struct EmbyCatalogItemsWithVirtualSliceView<'a> {
    items: &'a [CatalogItem],
    ctx: &'a EmbyCatalogBatchContext,
    render: EmbyCatalogBatchRenderOptions<'a>,
    virtual_items: &'a [Value],
}

impl Serialize for EmbyCatalogItemsWithVirtualSliceView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq =
            serializer.serialize_seq(Some(self.items.len() + self.virtual_items.len()))?;
        for (index, item) in self.items.iter().enumerate() {
            let view = self.ctx.item_view(item, index, &self.render);
            seq.serialize_element(&view)?;
        }
        for virtual_item in self.virtual_items {
            seq.serialize_element(virtual_item)?;
        }
        seq.end()
    }
}

pub(in super::super) fn virtual_search_scope_for_emby_query(
    parent_library_kind: Option<LibraryKind>,
    include_item_types: Option<&str>,
) -> Option<crate::application::virtual_catalog::VirtualSearchScope> {
    use crate::application::virtual_catalog::VirtualSearchScope;

    let (mut allow_movie, mut allow_series) = match parent_library_kind {
        Some(LibraryKind::HomeVideos) => return None,
        Some(LibraryKind::Movie) => (true, false),
        Some(LibraryKind::Series) => (false, true),
        Some(LibraryKind::Mixed) | None => (true, true),
    };
    if let Some(raw_types) = include_item_types {
        let tokens: Vec<String> = raw_types
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if !tokens.is_empty() {
            let wants_movie = tokens.iter().any(|t| t == "movie");
            let wants_series = tokens.iter().any(|t| t == "series");
            allow_movie &= wants_movie;
            allow_series &= wants_series;
        }
    }
    match (allow_movie, allow_series) {
        (true, true) => Some(VirtualSearchScope::All),
        (true, false) => Some(VirtualSearchScope::MoviesOnly),
        (false, true) => Some(VirtualSearchScope::SeriesOnly),
        (false, false) => None,
    }
}

async fn emby_virtual_parent_items_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    parent_vid: crate::application::virtual_catalog::VirtualItemId,
    query: &EmbyItemsQuery,
) -> Response {
    use crate::application::virtual_catalog::{VirtualItemId, VirtualItemKind};

    let (offset, limit) = match emby_catalog_items_page_params(query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let wants_episodes = query.include_item_types.as_deref().is_some_and(|raw| {
        raw.split(',')
            .any(|t| t.trim().eq_ignore_ascii_case("episode"))
    });
    let result = match parent_vid.kind {
        VirtualItemKind::Series if wants_episodes => {
            let season_filter = query
                .season_id
                .as_deref()
                .and_then(VirtualItemId::parse_emby_id);
            state
                .virtual_catalog()
                .list_emby_episodes(
                    principal,
                    &state.server_id,
                    parent_vid,
                    season_filter,
                    offset.max(0) as usize,
                    limit.max(0) as usize,
                )
                .await
        }
        VirtualItemKind::Series => {
            state
                .virtual_catalog()
                .list_emby_seasons(
                    principal,
                    &state.server_id,
                    parent_vid,
                    offset.max(0) as usize,
                    limit.max(0) as usize,
                )
                .await
        }
        VirtualItemKind::Season => {
            let series_vid = VirtualItemId {
                kind: VirtualItemKind::Series,
                provider: parent_vid.provider,
                provider_id: parent_vid.provider_id,
                season: 0,
                episode: 0,
            };
            state
                .virtual_catalog()
                .list_emby_episodes(
                    principal,
                    &state.server_id,
                    series_vid,
                    Some(parent_vid),
                    offset.max(0) as usize,
                    limit.max(0) as usize,
                )
                .await
        }
        _ => Some((Vec::new(), 0)),
    };
    match result {
        Some((items, total)) => Json(json!({
            "Items": items,
            "TotalRecordCount": total,
            "StartIndex": offset,
        }))
        .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(in super::super) async fn emby_catalog_page_for_user_with_preferred_source_and_options(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    options: EmbyCatalogPageOptions<'_>,
) -> Response {
    match load_emby_catalog_batch_context(state, user_id, &page.items, fields).await {
        Ok(ctx) => Json(EmbyItemsResponseView {
            items: EmbyCatalogItemsSliceView {
                items: &page.items,
                ctx: &ctx,
                render: EmbyCatalogBatchRenderOptions {
                    server_id: &state.server_id,
                    can_download,
                    can_delete: options.can_delete,
                    preferred_source_id: options.preferred_source_id,
                    group_counts: None,
                    member_counts: None,
                    force_is_folder: false,
                },
            },
            total_record_count: page.total,
            start_index: options.include_start_index.then_some(page.offset),
        })
        .into_response(),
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
    let ctx = load_emby_catalog_batch_context(state, user_id, &page.items, fields).await?;
    let render = EmbyCatalogBatchRenderOptions {
        server_id: &state.server_id,
        can_download,
        can_delete,
        preferred_source_id,
        group_counts: None,
        member_counts: None,
        force_is_folder: false,
    };
    let mut items = Vec::with_capacity(page.items.len());
    for (index, item) in page.items.iter().enumerate() {
        let view = ctx.item_view(item, index, &render);
        items.push(serde_json::to_value(view).unwrap_or(Value::Null));
    }
    Ok(items)
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) async fn emby_catalog_similar_page_response(
    state: &ReadyAppState,
    user_id: &str,
    page: &CatalogPage,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
    include_user_data: bool,
    image_type_limit: Option<i64>,
    enabled_image_types: Option<&[String]>,
) -> Response {
    struct EmbySimilarItemsSliceView<'a> {
        items: &'a [CatalogItem],
        ctx: &'a EmbyCatalogBatchContext,
        render: EmbyCatalogBatchRenderOptions<'a>,
        include_user_data: bool,
        image_type_limit: Option<i64>,
        enabled_image_types: Option<&'a [String]>,
    }

    impl Serialize for EmbySimilarItemsSliceView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
            for (index, item) in self.items.iter().enumerate() {
                let view = self
                    .ctx
                    .item_view(item, index, &self.render)
                    .with_include_user_data(self.include_user_data)
                    .with_image_type_limit(self.image_type_limit)
                    .with_enabled_image_types(self.enabled_image_types);
                seq.serialize_element(&view)?;
            }
            seq.end()
        }
    }

    match load_emby_catalog_batch_context(state, user_id, &page.items, fields).await {
        Ok(ctx) => Json(EmbyItemsResponseView {
            items: EmbySimilarItemsSliceView {
                items: &page.items,
                ctx: &ctx,
                render: EmbyCatalogBatchRenderOptions {
                    server_id: &state.server_id,
                    can_download,
                    can_delete,
                    preferred_source_id: None,
                    group_counts: None,
                    member_counts: None,
                    force_is_folder: false,
                },
                include_user_data,
                image_type_limit,
                enabled_image_types,
            },
            total_record_count: page.total,
            start_index: None,
        })
        .into_response(),
        Err(status) => status.into_response(),
    }
}

pub(in super::super) fn emby_catalog_ancestors_response(
    ancestor_items: &[CatalogItem],
    ctx: Option<&EmbyCatalogBatchContext>,
    server_id: &str,
    can_download: bool,
    can_delete: bool,
    library_node: Option<&Value>,
) -> Response {
    struct EmbyAncestorsSliceView<'a> {
        items: &'a [CatalogItem],
        ctx: Option<&'a EmbyCatalogBatchContext>,
        render: EmbyCatalogBatchRenderOptions<'a>,
        library_node: Option<&'a Value>,
    }

    impl Serialize for EmbyAncestorsSliceView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let total = self.items.len() + usize::from(self.library_node.is_some());
            let mut seq = serializer.serialize_seq(Some(total))?;
            if let Some(ctx) = self.ctx {
                for (index, item) in self.items.iter().enumerate() {
                    let view = ctx.item_view(item, index, &self.render);
                    seq.serialize_element(&view)?;
                }
            }
            if let Some(node) = self.library_node {
                seq.serialize_element(node)?;
            }
            seq.end()
        }
    }

    Json(EmbyAncestorsSliceView {
        items: ancestor_items,
        ctx,
        render: EmbyCatalogBatchRenderOptions {
            server_id,
            can_download,
            can_delete,
            preferred_source_id: None,
            group_counts: None,
            member_counts: None,
            force_is_folder: false,
        },
        library_node,
    })
    .into_response()
}

pub(in super::super) async fn load_emby_catalog_batch_context(
    state: &ReadyAppState,
    user_id: &str,
    catalog_items: &[CatalogItem],
    fields: Option<&str>,
) -> Result<EmbyCatalogBatchContext, StatusCode> {
    let field_set = EmbyFieldSet::parse(fields);
    let include_people = field_set.explicitly_includes(EmbyField::People);
    let include_top_level_media_streams = field_set.explicitly_includes(EmbyField::MediaStreams);
    if catalog_items.is_empty() {
        return Ok(EmbyCatalogBatchContext {
            field_set,
            include_people,
            include_top_level_media_streams,
            user_states: HashMap::new(),
            stored_image_tags: HashMap::new(),
            unplayed_item_counts: HashMap::new(),
            chapters_by_source: None,
            strm_paths: HashMap::new(),
            extras: Vec::new(),
        });
    }
    let database = state.database();
    let catalog = state.catalog();
    let include_chapters = field_set.includes(EmbyField::Chapters);
    let include_path = field_set.includes(EmbyField::Path);
    let include_nfo = field_set.nfo_fields_requested();
    let item_ids = catalog_items
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();

    let (
        user_states,
        stored_image_tags,
        unplayed_item_counts,
        chapters_by_source,
        strm_paths,
        extras,
    ) = tokio::try_join!(
        async {
            database
                .list_user_item_states(user_id, &item_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        load_emby_item_image_tags(database, catalog_items),
        async {
            emby_unplayed_episode_counts(catalog, user_id, catalog_items)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            if include_chapters {
                load_emby_source_chapters(database, catalog_items)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        },
        load_emby_strm_item_paths(catalog, catalog_items, include_path),
        async {
            Ok::<_, StatusCode>(
                load_emby_item_extras(
                    include_nfo.then(|| state.local_nfo()),
                    include_people.then(|| state.people()),
                    catalog_items,
                    &item_ids,
                    include_nfo,
                    include_people,
                )
                .await,
            )
        },
    )?;

    Ok(EmbyCatalogBatchContext {
        field_set,
        include_people,
        include_top_level_media_streams,
        user_states,
        stored_image_tags,
        unplayed_item_counts,
        chapters_by_source,
        strm_paths,
        extras,
    })
}

pub(in super::super) async fn load_emby_item_image_tags(
    database: &Database,
    items: &[CatalogItem],
) -> Result<HashMap<String, Vec<crate::storage::StoredCatalogImageTag>>, StatusCode> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let mut seen = HashSet::with_capacity(items.len());
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id.as_str()) {
            ids.push(item.id.clone());
        }
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE")
            && let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
            && seen.insert(series_id)
        {
            ids.push(series_id.to_owned());
        }
    }
    database
        .list_catalog_image_tags_by_ids(&ids)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn load_emby_source_chapters(
    database: &Database,
    items: &[CatalogItem],
) -> Result<HashMap<String, Vec<crate::storage::StoredMediaChapter>>, StatusCode> {
    let mut seen = HashSet::new();
    let mut source_ids = Vec::new();
    for item in items {
        for source in &item.media_sources {
            if seen.insert(source.id.as_str()) {
                source_ids.push(source.id.clone());
            }
        }
    }
    if source_ids.is_empty() {
        return Ok(HashMap::new());
    }
    database
        .list_media_chapters_by_source_ids(&source_ids)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

pub(in super::super) async fn load_emby_strm_item_paths(
    catalog: &CatalogService,
    items: &[CatalogItem],
    include_path: bool,
) -> Result<HashMap<String, String>, StatusCode> {
    if !include_path || items.is_empty() {
        return Ok(HashMap::new());
    }
    catalog
        .strm_item_filesystem_paths(items)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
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
    if item_ids.is_empty() {
        return Ok(HashMap::new());
    }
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
    local_nfo: Option<&LocalNfoMetadataStore>,
    people: Option<&PeopleService>,
    items: &[CatalogItem],
    item_ids: &[String],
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

    let (nfo_details, actors_by_item) = tokio::join!(
        async {
            if !include_nfo {
                return None;
            }
            let store = local_nfo?;
            // One query for the whole page instead of one per item.
            match store.read_items(item_ids).await {
                Ok(details) => Some(details),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "derived local NFO cache is unavailable for Emby list response"
                    );
                    None
                }
            }
        },
        async {
            if !include_people {
                return None;
            }
            let people = people?;
            // Read all `people.json` files for the page in one blocking pass and resolve the
            // deduplicated actor profile images in one batch.
            match people.list_items_actors(item_ids).await {
                Ok(actors) => Some(actors),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "derived actor relations are unavailable for Emby list response"
                    );
                    None
                }
            }
        },
    );

    if let Some(mut details) = nfo_details {
        for (index, item) in items.iter().enumerate() {
            extras[index].0 = details.remove(&item.id);
        }
    }
    if let Some(mut actors_by_item) = actors_by_item {
        for (index, item) in items.iter().enumerate() {
            if let Some(actors) = actors_by_item.remove(&item.id) {
                extras[index].1 = actors;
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
    if query
        .parent_id
        .as_deref()
        .is_some_and(|parent_id| emby_internal_id(parent_id) == GLOBAL_PLAYLIST_LIBRARY_ID)
    {
        return emby_playlist_root_items_response(state, principal, query).await;
    }
    if emby_query_requests_only_playlists(query)
        && query.parent_id.as_deref().is_none_or(|parent_id| {
            let internal = emby_internal_id(parent_id);
            internal == root_id || internal == GLOBAL_PLAYLIST_LIBRARY_ID
        })
    {
        return emby_playlist_root_items_response(state, principal, query).await;
    }
    if let Some(parent_vid) = query
        .parent_id
        .as_deref()
        .and_then(crate::application::virtual_catalog::VirtualItemId::parse_emby_id)
    {
        return emby_virtual_parent_items_response(state, principal, parent_vid, query).await;
    }
    if let Some(response) =
        emby_single_id_lookup_response(state, principal, can_download, can_delete, query).await
    {
        return response;
    }
    match emby_catalog_page_from_query(state, principal, query).await {
        Ok((page, parent_is_series_or_collection)) => {
            let preferred_source_id = emby_compat_media_source_id(query.ids.as_deref(), &page);
            let user_id = principal.user_id_string();
            let include_start_index = emby_query_include_types_requests_series_children(query)
                || parent_is_series_or_collection;

            let mut extra_virtual_items: Vec<Value> = Vec::new();
            let is_first_page = query.start_index.unwrap_or(0) == 0;
            if is_first_page
                && !parent_is_series_or_collection
                && let Some(raw_query) = query
                    .search_term
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                let parent_kind = match query
                    .parent_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    None => None,
                    Some(pid) if emby_internal_id(pid) == root_id => None,
                    Some(pid) => emby_parent_library_kind(state, pid).await,
                };
                if let Some(scope) = virtual_search_scope_for_emby_query(
                    parent_kind,
                    query.include_item_types.as_deref(),
                ) {
                    let max_virtual = query.limit.unwrap_or(20).clamp(1, 50) as usize;
                    let empty_keys = std::collections::HashSet::new();
                    extra_virtual_items = state
                        .virtual_catalog()
                        .search_emby_items(
                            principal,
                            &state.server_id,
                            raw_query,
                            scope,
                            &empty_keys,
                            max_virtual,
                        )
                        .await;
                }
            } else if is_first_page
                && query.is_favorite == Some(true)
                && query
                    .search_term
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                && query.parent_id.is_none()
                && let Some(scope) =
                    virtual_search_scope_for_emby_query(None, query.include_item_types.as_deref())
            {
                use crate::application::virtual_catalog::VirtualSearchScope;
                let favs = state
                    .virtual_catalog()
                    .list_user_favorite_virtual_items(principal, &state.server_id)
                    .await;
                extra_virtual_items = favs
                    .into_iter()
                    .filter(|item| {
                        let ty = item.get("Type").and_then(Value::as_str).unwrap_or("");
                        match scope {
                            VirtualSearchScope::All => true,
                            VirtualSearchScope::MoviesOnly => ty == "Movie",
                            VirtualSearchScope::SeriesOnly => ty == "Series",
                        }
                    })
                    .collect();
            }

            if extra_virtual_items.is_empty() {
                emby_catalog_page_for_user_with_preferred_source_and_options(
                    state,
                    &user_id,
                    &page,
                    query.fields.as_deref(),
                    can_download,
                    EmbyCatalogPageOptions {
                        can_delete,
                        preferred_source_id,
                        include_start_index,
                    },
                )
                .await
            } else {
                match load_emby_catalog_batch_context(
                    state,
                    &user_id,
                    &page.items,
                    query.fields.as_deref(),
                )
                .await
                {
                    Ok(ctx) => Json(EmbyItemsResponseView {
                        items: EmbyCatalogItemsWithVirtualSliceView {
                            items: &page.items,
                            ctx: &ctx,
                            render: EmbyCatalogBatchRenderOptions {
                                server_id: &state.server_id,
                                can_download,
                                can_delete,
                                preferred_source_id,
                                group_counts: None,
                                member_counts: None,
                                force_is_folder: false,
                            },
                            virtual_items: &extra_virtual_items,
                        },
                        total_record_count: page.total + extra_virtual_items.len() as i64,
                        start_index: include_start_index.then_some(page.offset),
                    })
                    .into_response(),
                    Err(status) => status.into_response(),
                }
            }
        }
        Err(StatusCode::NOT_FOUND)
            if query
                .parent_id
                .as_deref()
                .is_some_and(|parent_id| !parent_id.trim().is_empty()) =>
        {
            let internal_parent_id =
                emby_internal_id(query.parent_id.as_deref().unwrap_or_default());
            match state
                .playlists()
                .get_playlist_summary(principal, &internal_parent_id)
                .await
            {
                Ok(Some(_)) => {
                    emby_playlist_children_response(
                        state,
                        principal,
                        &internal_parent_id,
                        can_download,
                        can_delete,
                        query,
                    )
                    .await
                }
                Ok(None) => StatusCode::NOT_FOUND.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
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
    let total = page.total;
    let mut member_counts = Vec::with_capacity(page.cards.len());
    let mut card_items = Vec::with_capacity(page.cards.len());
    for card in page.cards {
        member_counts.push(card.member_count);
        card_items.push(card.item);
    }
    let ctx =
        match load_emby_catalog_batch_context(state, user_id, &card_items, query.fields.as_deref())
            .await
        {
            Ok(ctx) => ctx,
            Err(status) => return status.into_response(),
        };
    Json(EmbyItemsResponseView {
        items: EmbyCatalogItemsSliceView {
            items: &card_items,
            ctx: &ctx,
            render: EmbyCatalogBatchRenderOptions {
                server_id: &state.server_id,
                can_download,
                can_delete,
                preferred_source_id: None,
                group_counts: None,
                member_counts: Some(&member_counts),
                force_is_folder: true,
            },
        },
        total_record_count: total,
        start_index: Some(offset),
    })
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
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(requested_id)
    {
        let items: Vec<Value> = state
            .virtual_catalog()
            .get_emby_item_detail(principal, &state.server_id, virtual_id)
            .await
            .into_iter()
            .collect();
        let total = items.len();
        return Some(
            Json(json!({
                "Items": items,
                "TotalRecordCount": total,
            }))
            .into_response(),
        );
    }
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
    let Some(mut item) = item else {
        if let Ok(Some(summary)) = state
            .playlists()
            .get_playlist_summary(principal, &internal_item_id)
            .await
        {
            return Some(
                Json(json!({
                    "Items": [emby_playlist_summary_json(&state.server_id, &summary)],
                    "TotalRecordCount": 1,
                }))
                .into_response(),
            );
        }
        return None;
    };
    if let Some(hexgate) = state.hexgate() {
        crate::application::hexgate_bridges::enrich_item_cloud_subtitles(hexgate, &mut item).await;
    }
    let field_set = EmbyFieldSet::parse(query.fields.as_deref());
    let work_plan = emby_item_detail_work_plan(query.fields.as_deref());
    let database = state.database();
    let user_id = principal.user_id_string();
    let need_chapters = preferred_source_id.is_some() && field_set.includes(EmbyField::Chapters);
    let need_nfo = field_set.nfo_fields_requested();
    let need_path = field_set.includes(EmbyField::Path);
    let need_people = field_set.includes(EmbyField::People);
    let item_slice = std::slice::from_ref(&item);

    let (
        chapters_by_source,
        stored_image_tags,
        nfo,
        user_state,
        unplayed_item_count,
        strm_paths,
        actors,
    ) = match tokio::try_join!(
        async {
            if need_chapters {
                let mut chapters = load_emby_source_chapters(database, item_slice).await?;
                if chapters.is_empty()
                    && item.item_type.eq_ignore_ascii_case("EPISODE")
                    && let Some(hexgate) = state.hexgate()
                {
                    let bridge = crate::application::hexgate_bridges::LuxSegmentsBridge::new(
                        database.clone(),
                        Some(hexgate.clone()),
                    );
                    if let Ok(segs) = bridge.resolve_emby_media_segments(&item.id).await
                        && !segs.is_empty()
                        && let Ok(refreshed) = load_emby_source_chapters(database, item_slice).await
                    {
                        chapters = refreshed;
                    }
                }
                Ok(Some(chapters))
            } else {
                Ok(None)
            }
        },
        async {
            if work_plan.populate_image_tags {
                load_emby_item_image_tags(database, item_slice)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        },
        async {
            Ok::<_, StatusCode>(if need_nfo {
                read_local_nfo_details(state, &item.id).await
            } else {
                None
            })
        },
        async {
            database
                .find_user_item_state(&user_id, &item.id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            emby_unplayed_episode_count(catalog, &user_id, &item)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        load_emby_strm_item_paths(catalog, item_slice, need_path),
        async {
            Ok::<_, StatusCode>(if need_people {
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
            } else {
                Vec::new()
            })
        },
    ) {
        Ok(result) => result,
        Err(status) => return Some(status.into_response()),
    };

    let item_view = EmbyCatalogItemView::new(
        &item,
        &state.server_id,
        user_state.as_ref(),
        EmbyItemJsonOptions {
            nfo: nfo.as_ref(),
            can_download,
            can_delete,
            field_set,
            primary_image_aspect_ratio: None,
            include_top_level_media_streams: field_set.explicitly_includes(EmbyField::MediaStreams),
            unplayed_item_count,
            image_tags: stored_image_tags
                .as_ref()
                .map(|tags| EmbyItemImageTags::from_item_and_stored(&item, tags)),
            chapters_by_source: chapters_by_source.as_ref(),
        },
    )
    .with_preferred_source_id(preferred_source_id.as_deref())
    .with_strm_path(strm_paths.get(&item.id).map(String::as_str))
    .with_people(need_people.then_some(actors.as_slice()));
    Some(
        Json(EmbyItemsResponseView {
            items: std::slice::from_ref(&item_view),
            total_record_count: 1,
            start_index: None,
        })
        .into_response(),
    )
}

fn emby_query_include_types_requests_series_children(query: &EmbyItemsQuery) -> bool {
    query.include_item_types.as_deref().is_some_and(|types| {
        types.split(',').any(|item_type| {
            let item_type = item_type.trim();
            item_type.eq_ignore_ascii_case("season") || item_type.eq_ignore_ascii_case("episode")
        })
    })
}

fn is_series_or_global_collection_parent(item: &CatalogItem) -> bool {
    matches!(item.item_type.as_str(), "SERIES" | "SEASON")
        || (item.item_type == "BOX_SET" && item.library_id == GLOBAL_COLLECTION_LIBRARY_ID)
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
    emby_scoped_search_page_with_parent_kind(
        state,
        principal,
        parent_id,
        include_item_types,
        search_query,
        like_query,
        offset,
        limit,
        include_total,
    )
    .await
    .map(|(page, _)| page)
}

#[allow(clippy::too_many_arguments)]
async fn emby_scoped_search_page_with_parent_kind(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    parent_id: Option<&str>,
    include_item_types: Option<&str>,
    search_query: &str,
    like_query: &str,
    offset: i64,
    limit: i64,
    include_total: bool,
) -> Result<(CatalogPage, bool), StatusCode> {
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
    let (scope, default_item_types, parent_is_series_or_collection) =
        match normalized_parent_id.as_deref() {
            None => (
                CatalogSearchScope::AllAccessible,
                vec!["MOVIE".to_owned(), "SERIES".to_owned()],
                false,
            ),
            Some(id) if id == user_root_id => (
                CatalogSearchScope::AllAccessible,
                vec!["MOVIE".to_owned(), "SERIES".to_owned()],
                false,
            ),
            Some(id) => {
                if let Some(library_kind) = emby_parent_library_kind(state, id).await {
                    let default_types = match library_kind {
                        LibraryKind::HomeVideos => vec!["VIDEO".to_owned()],
                        _ => vec!["MOVIE".to_owned(), "SERIES".to_owned()],
                    };
                    (
                        CatalogSearchScope::Library(id.to_owned()),
                        default_types,
                        false,
                    )
                } else {
                    let Some(parent_item) = catalog
                        .find_item(principal, id)
                        .await
                        .map_err(emby_catalog_error_status)?
                    else {
                        return Err(StatusCode::NOT_FOUND);
                    };
                    let parent_is_series_or_collection =
                        is_series_or_global_collection_parent(&parent_item);
                    let default_types =
                        default_emby_scoped_search_item_types(state, &parent_item).await;
                    (
                        CatalogSearchScope::ParentItem(parent_item.id),
                        default_types,
                        parent_is_series_or_collection,
                    )
                }
            }
        };
    let item_types = explicit_item_types.unwrap_or(default_item_types);
    let page = catalog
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
        .map_err(emby_catalog_error_status)?;
    Ok((page, parent_is_series_or_collection))
}

pub(in super::super) async fn emby_catalog_page_from_query(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    query: &EmbyItemsQuery,
) -> Result<(std::sync::Arc<CatalogPage>, bool), StatusCode> {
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
            let parent_is_series_or_collection = match parent_id.as_deref() {
                Some(parent_id) if emby_parent_library(state, parent_id).await.is_none() => {
                    matches!(
                        catalog.find_item(principal, parent_id).await,
                        Ok(Some(item)) if is_series_or_global_collection_parent(&item)
                    )
                }
                _ => false,
            };
            return Ok((
                std::sync::Arc::new(CatalogPage::new(Vec::new(), 0, offset, limit)),
                parent_is_series_or_collection,
            ));
        };
        let (page, parent_is_series_or_collection) = emby_scoped_search_page_with_parent_kind(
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
        .await?;
        return Ok((std::sync::Arc::new(page), parent_is_series_or_collection));
    }
    let parent_library = match parent_id.as_deref() {
        Some(parent_id) => emby_parent_library(state, parent_id).await,
        None => None,
    };
    let parent_library_kind = parent_library.map(|(_, kind)| kind);
    let mut filter = catalog_filter_from_emby(query);
    let root_scope = parent_id.is_none() || parent_library_kind.is_some();
    if root_scope && !query.recursive.unwrap_or(false) && query.include_item_types.is_none() {
        filter.item_types = match parent_library_kind {
            Some(LibraryKind::HomeVideos) => vec!["FOLDER".to_owned(), "VIDEO".to_owned()],
            _ => vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        };
    }
    let page = match (parent_id.as_deref(), parent_library) {
        (Some(_), Some((library_id, _))) => catalog
            .list_library_items_filtered_shared(
                principal,
                &library_id.to_string(),
                &filter,
                offset,
                limit,
            )
            .await
            .map(|page| (page, false)),
        (Some(parent_id), None) => emby_catalog_page_for_item_parent(
            state, catalog, principal, parent_id, query, offset, limit,
        )
        .await
        .map(|(page, parent_is_series_or_collection)| {
            (std::sync::Arc::new(page), parent_is_series_or_collection)
        }),
        (None, _) => catalog
            .list_all_items_filtered(principal, &filter, offset, limit)
            .await
            .map(|page| (std::sync::Arc::new(page), false)),
    };
    page.map_err(emby_catalog_error_status)
}

pub(in super::super) async fn emby_catalog_page_for_item_parent(
    state: &ReadyAppState,
    catalog: &CatalogService,
    principal: AccessPrincipal,
    parent_id: &str,
    query: &EmbyItemsQuery,
    offset: i64,
    limit: i64,
) -> Result<(CatalogPage, bool), CatalogError> {
    let Some(parent) = catalog.find_item(principal, parent_id).await? else {
        return Err(CatalogError::LibraryNotFound);
    };
    let parent_is_series_or_collection = is_series_or_global_collection_parent(&parent);
    let season_id = query.season_id.as_deref().map(emby_internal_id);
    let requested_types = catalog_filter_from_emby(query).item_types;
    let requested_type = requested_types.first().map(String::as_str);
    let page = if parent.item_type == "SERIES"
        && requested_type == Some("EPISODE")
        && (query.recursive.unwrap_or(false) || query.group_items == Some(false))
    {
        catalog
            .list_series_episodes(principal, parent_id, season_id.as_deref(), offset, limit)
            .await?
    } else if parent.item_type == "BOX_SET" {
        catalog
            .list_collection_items(principal, parent_id, offset, limit)
            .await?
    } else {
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
                return Ok((
                    CatalogPage::new(Vec::new(), 0, offset, limit),
                    parent_is_series_or_collection,
                ));
            }
        } else {
            let child_type = match parent.item_type.as_str() {
                "SERIES" => "SEASON",
                "SEASON" => "EPISODE",
                _ => {
                    return Ok((
                        CatalogPage::new(Vec::new(), 0, offset, limit),
                        parent_is_series_or_collection,
                    ));
                }
            };
            child_type.to_owned()
        };
        if parent.item_type == "FOLDER" && query.sort_by.is_some() {
            let filter = catalog_filter_from_emby(query);
            catalog
                .list_children_with_sort(
                    principal,
                    parent_id,
                    &child_types,
                    (filter.sort_by, filter.descending),
                    offset,
                    limit,
                )
                .await?
        } else {
            catalog
                .list_children(principal, parent_id, &child_types, offset, limit)
                .await?
        }
    };
    Ok((page, parent_is_series_or_collection))
}

pub(in super::super) fn emby_catalog_error_status(error: CatalogError) -> StatusCode {
    match error {
        CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
        CatalogError::AccessDenied => StatusCode::FORBIDDEN,
        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbySuggestionsQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "MediaType", alias = "mediaType", default)]
    media_type: Option<String>,
    #[serde(rename = "Type", alias = "type", default)]
    item_type: Option<String>,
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
    #[serde(rename = "Fields", alias = "fields", default)]
    fields: Option<String>,
}

fn emby_suggestions_accept_video(media_type: Option<&str>) -> bool {
    let Some(raw) = media_type.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    raw.split(',')
        .map(str::trim)
        .any(|value| value.eq_ignore_ascii_case("video"))
}

fn emby_suggestion_item_types(item_type: Option<&str>) -> Vec<String> {
    let Some(raw) = item_type.map(str::trim).filter(|value| !value.is_empty()) else {
        return vec!["MOVIE".to_owned(), "SERIES".to_owned()];
    };
    let mut out = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        let mapped = match token.to_ascii_lowercase().as_str() {
            "movie" => Some("MOVIE"),
            "series" => Some("SERIES"),
            "episode" => Some("EPISODE"),
            "video" => Some("VIDEO"),
            _ => None,
        };
        if let Some(kind) = mapped
            && !out.iter().any(|existing| existing == kind)
        {
            out.push(kind.to_owned());
        }
    }
    out
}

/// `GET /Users/{user_id}/Suggestions`: personalized suggestions backed by Lux's cached daily
/// recommendation carousel with a bounded rating/recency catalog fallback.
pub(in super::super) async fn emby_user_suggestions(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbySuggestionsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let start_index = match query.start_index {
        None => 0,
        Some(value) if value >= 0 => value,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let limit = match query.limit {
        None | Some(0) => 20,
        Some(value) if (1..=EMBY_MAX_PAGE_LIMIT).contains(&value) => value.min(100),
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if !emby_suggestions_accept_video(query.media_type.as_deref()) {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": start_index,
        }))
        .into_response();
    }
    let allowed_types = emby_suggestion_item_types(query.item_type.as_deref());
    if allowed_types.is_empty() {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": start_index,
        }))
        .into_response();
    }
    let library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if library_ids.is_empty() {
        return Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": start_index,
        }))
        .into_response();
    }
    let mut candidates = match state.home().carousel(principal, library_ids).await {
        Ok(items) => items
            .into_iter()
            .filter(|item| allowed_types.iter().any(|kind| kind == &item.item_type))
            .collect::<Vec<_>>(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let needed = (start_index as usize).saturating_add(limit as usize);
    if candidates.len() < needed {
        let mut seen = candidates
            .iter()
            .map(|item| item.id.clone())
            .collect::<HashSet<_>>();
        let filter = CatalogFilter {
            item_types: allowed_types,
            sort_by: CatalogSort::Rating,
            descending: true,
            ..CatalogFilter::default()
        };
        match state
            .catalog()
            .list_all_items_filtered(principal, &filter, 0, (needed.min(100) as i64).max(limit))
            .await
        {
            Ok(fallback_page) => {
                for item in fallback_page.items {
                    if seen.insert(item.id.clone()) {
                        candidates.push(item);
                    }
                }
            }
            Err(error) => return emby_catalog_error_status(error).into_response(),
        }
    }
    let total = candidates.len() as i64;
    let slice = candidates
        .into_iter()
        .skip(start_index as usize)
        .take(limit as usize)
        .collect::<Vec<_>>();
    let page = CatalogPage::new(slice, total, start_index, limit);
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

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyMovieRecommendationsQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    user_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    parent_id: Option<String>,
    #[serde(
        rename = "CategoryLimit",
        alias = "categoryLimit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    category_limit: Option<i64>,
    #[serde(
        rename = "ItemLimit",
        alias = "itemLimit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    item_limit: Option<i64>,
    #[serde(rename = "Fields", alias = "fields", default)]
    fields: Option<String>,
}

/// `GET /Movies/Recommendations`: returns bounded Emby `RecommendationDto[]` groups seeded from
/// the user's liked or recently played movies and expanded via Lux's genre-similarity query.
pub(in super::super) async fn emby_movies_recommendations(
    headers: HeaderMap,
    Query(query): Query<EmbyMovieRecommendationsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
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
    let category_limit = match query.category_limit {
        None | Some(0) => 5,
        Some(value) if value < 0 => return StatusCode::BAD_REQUEST.into_response(),
        Some(value) => value.min(8),
    };
    let item_limit = match query.item_limit {
        None | Some(0) => 8,
        Some(value) if value < 0 => return StatusCode::BAD_REQUEST.into_response(),
        Some(value) => value.min(20),
    };
    let library_id = query
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(emby_internal_id);
    let favorite_filter = CatalogFilter {
        item_types: vec!["MOVIE".to_owned()],
        is_favorite: Some(true),
        sort_by: CatalogSort::DateCreated,
        descending: true,
        ..CatalogFilter::default()
    };
    let favorite_page = match match library_id.as_deref() {
        Some(library_id) => {
            state
                .catalog()
                .list_library_items_filtered(
                    principal,
                    library_id,
                    &favorite_filter,
                    0,
                    category_limit,
                )
                .await
        }
        None => {
            state
                .catalog()
                .list_all_items_filtered(principal, &favorite_filter, 0, category_limit)
                .await
        }
    } {
        Ok(page) => page,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut seeds: Vec<(CatalogItem, &'static str)> = favorite_page
        .items
        .into_iter()
        .map(|item| (item, "SimilarToLikedItem"))
        .collect();
    if (seeds.len() as i64) < category_limit {
        let played_filter = CatalogFilter {
            item_types: vec!["MOVIE".to_owned()],
            is_played: Some(true),
            sort_by: CatalogSort::DateCreated,
            descending: true,
            ..CatalogFilter::default()
        };
        let played_page = match match library_id.as_deref() {
            Some(library_id) => {
                state
                    .catalog()
                    .list_library_items_filtered(
                        principal,
                        library_id,
                        &played_filter,
                        0,
                        category_limit,
                    )
                    .await
            }
            None => {
                state
                    .catalog()
                    .list_all_items_filtered(principal, &played_filter, 0, category_limit)
                    .await
            }
        } {
            Ok(page) => page,
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
                return StatusCode::NOT_FOUND.into_response();
            }
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        let mut seen_ids = seeds
            .iter()
            .map(|(item, _)| item.id.clone())
            .collect::<HashSet<_>>();
        for item in played_page.items {
            if (seeds.len() as i64) >= category_limit {
                break;
            }
            if seen_ids.insert(item.id.clone()) {
                seeds.push((item, "SimilarToRecentlyPlayed"));
            }
        }
    }
    let user_id_string = principal.user_id_string();
    // Run similar_items_page concurrently across bounded seeds (at most 8) while preserving
    // deterministic category order.
    let mut join_set = tokio::task::JoinSet::new();
    for (idx, (seed, recommendation_type)) in seeds.into_iter().enumerate() {
        let state = state.clone();
        join_set.spawn(async move {
            let outcome = match similar_items_page(&state, principal, &seed.id, 0, item_limit).await
            {
                Ok(Some(page)) => Ok(Some((seed, recommendation_type, page.items))),
                Ok(None) | Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
                    Ok(None)
                }
                Err(CatalogError::Storage(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
            };
            (idx, outcome)
        });
    }
    let mut indexed_results = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((idx, Ok(item))) => indexed_results.push((idx, item)),
            Ok((_, Err(status))) => return status.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    indexed_results.sort_by_key(|(idx, _)| *idx);
    let seed_results = indexed_results
        .into_iter()
        .map(|(_, item)| item)
        .collect::<Vec<_>>();

    // Deduplicate all unique items across categories so `load_emby_catalog_batch_context` runs
    // once for the entire response instead of once per seed category.
    struct PendingRecommendationCategory {
        recommendation_type: &'static str,
        baseline_item_name: String,
        category_id: String,
        item_indices: Vec<usize>,
    }

    let mut unique_items: Vec<CatalogItem> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    let mut pending_categories: Vec<PendingRecommendationCategory> = Vec::new();
    for (seed, recommendation_type, items) in seed_results.into_iter().flatten() {
        if items.is_empty() {
            continue;
        }
        let mut item_indices = Vec::with_capacity(items.len());
        for item in items {
            let idx = if let Some(&existing) = index_by_id.get(&item.id) {
                existing
            } else {
                let next_idx = unique_items.len();
                index_by_id.insert(item.id.clone(), next_idx);
                unique_items.push(item);
                next_idx
            };
            item_indices.push(idx);
        }
        pending_categories.push(PendingRecommendationCategory {
            recommendation_type,
            baseline_item_name: seed.title,
            category_id: emby_public_id(&seed.id),
            item_indices,
        });
    }

    let ctx = match load_emby_catalog_batch_context(
        &state,
        &user_id_string,
        &unique_items,
        query.fields.as_deref(),
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(status) => return status.into_response(),
    };

    struct EmbyRecommendationItemsView<'a> {
        unique_items: &'a [CatalogItem],
        item_indices: &'a [usize],
        ctx: &'a EmbyCatalogBatchContext,
        render: EmbyCatalogBatchRenderOptions<'a>,
    }

    impl Serialize for EmbyRecommendationItemsView<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(Some(self.item_indices.len()))?;
            for &index in self.item_indices {
                if let Some(item) = self.unique_items.get(index) {
                    let view = self.ctx.item_view(item, index, &self.render);
                    seq.serialize_element(&view)?;
                }
            }
            seq.end()
        }
    }

    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct EmbyRecommendationCategoryView<'a> {
        items: EmbyRecommendationItemsView<'a>,
        recommendation_type: &'static str,
        baseline_item_name: &'a str,
        category_id: &'a str,
    }

    let can_download = auth_principal.can_download();
    let can_delete = auth_principal.can_manage_server();
    let categories: Vec<EmbyRecommendationCategoryView<'_>> = pending_categories
        .iter()
        .map(|category| EmbyRecommendationCategoryView {
            items: EmbyRecommendationItemsView {
                unique_items: &unique_items,
                item_indices: &category.item_indices,
                ctx: &ctx,
                render: EmbyCatalogBatchRenderOptions {
                    server_id: &state.server_id,
                    can_download,
                    can_delete,
                    preferred_source_id: None,
                    group_counts: None,
                    member_counts: None,
                    force_is_folder: false,
                },
            },
            recommendation_type: category.recommendation_type,
            baseline_item_name: &category.baseline_item_name,
            category_id: &category.category_id,
        })
        .collect();
    Json(categories).into_response()
}

/// `GET /Shows/Upcoming`: lists visible unplayed episodes whose ISO `premiere_date` lies after
/// today (UTC), scoped by optional `ParentId` and user ACL.
pub(in super::super) async fn emby_shows_upcoming(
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
    let start_index = match query.start_index {
        None => 0,
        Some(value) if value >= 0 => value,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let limit = match query.limit {
        None | Some(0) => 50,
        Some(value) if (1..=EMBY_MAX_PAGE_LIMIT).contains(&value) => value,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let library_id = query
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(emby_internal_id);
    let page = match state
        .catalog()
        .list_upcoming_episodes(principal, library_id.as_deref(), start_index, limit)
        .await
    {
        Ok(page) => page,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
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
