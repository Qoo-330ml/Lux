use serde::ser::{SerializeMap, SerializeSeq};

use super::*;

struct EmbyEmptyObjectView;

impl Serialize for EmbyEmptyObjectView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_map(Some(0))?.end()
    }
}

struct EmbyPersonsSliceView<'a> {
    actors: &'a [crate::application::people::ActorView],
    server_id: &'a str,
    field_set: EmbyFieldSet,
}

impl Serialize for EmbyPersonsSliceView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.actors.len()))?;
        for actor in self.actors {
            let view = EmbyPersonView::person(actor, self.server_id, self.field_set);
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyPersonsResponseView<'a> {
    items: EmbyPersonsSliceView<'a>,
    total_record_count: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyFacetItemView<'a> {
    name: &'a str,
    id: String,
    server_id: &'a str,
    #[serde(rename = "Type")]
    item_type: &'static str,
    is_folder: bool,
    child_count: i64,
    image_tags: EmbyEmptyObjectView,
    backdrop_image_tags: &'static [&'static str],
}

struct EmbyFacetsSliceView<'a> {
    facets: &'a [crate::storage::StoredMediaFacet],
    kind: Option<MediaFacetKind>,
    server_id: &'a str,
    type_name: &'static str,
}

impl Serialize for EmbyFacetsSliceView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const EMPTY_BACKDROPS: &[&str] = &[];
        let mut seq = serializer.serialize_seq(Some(self.facets.len()))?;
        for facet in self.facets {
            let view = EmbyFacetItemView {
                name: &facet.name,
                id: emby_facet_id(self.kind, &facet.name_key),
                server_id: self.server_id,
                item_type: self.type_name,
                is_folder: true,
                child_count: facet.item_count,
                image_tags: EmbyEmptyObjectView,
                backdrop_image_tags: EMPTY_BACKDROPS,
            };
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct EmbyFacetsResponseView<'a> {
    items: EmbyFacetsSliceView<'a>,
    total_record_count: i64,
    start_index: i64,
}

pub(in super::super) async fn emby_user_views(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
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
    match emby_visible_library_items(&state, principal).await {
        Ok(items) => {
            let total = items.len();
            Json(json!({
                "Items": items,
                "TotalRecordCount": total,
                "StartIndex": 0,
            }))
            .into_response()
        }
        Err(status) => status.into_response(),
    }
}

pub(in super::super) async fn emby_user_grouping_options(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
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
    let accessible_library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let (mut views, order) = match state
        .libraries()
        .list_libraries_and_order_for_user(
            &principal.user_id_string(),
            principal.is_admin,
            &accessible_library_ids,
        )
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let order_index = order
        .into_iter()
        .enumerate()
        .map(|(index, library_id)| (library_id, index))
        .collect::<HashMap<_, _>>();
    views.sort_by_key(|view| {
        order_index
            .get(&view.library.id.to_string())
            .copied()
            .unwrap_or(usize::MAX)
    });
    let options = views
        .into_iter()
        .map(|view| {
            json!({
                "Name": view.library.name,
                "Id": emby_public_id(&view.library.id.to_string()),
            })
        })
        .collect::<Vec<_>>();
    Json(options).into_response()
}

pub(in super::super) async fn emby_library_virtual_folders(
    headers: HeaderMap,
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
    let libraries = state.libraries();
    let database = state.database();
    let access = state.access();
    let catalog = state.catalog();
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let (media_strategy, (resume_played_percent, resume_min_ticks), accessible_library_ids) = match tokio::try_join!(
        async {
            read_media_strategy_settings(database)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            database
                .resume_settings()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            access
                .accessible_library_ids(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    ) {
        Ok(values) => values,
        Err(status) => return status.into_response(),
    };
    let (views, root_counts) = match tokio::try_join!(
        emby_libraries_for_principal(libraries, &auth_principal, &accessible_library_ids),
        async {
            catalog
                .count_library_root_items(&accessible_library_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    ) {
        Ok(values) => values,
        Err(status) => return status.into_response(),
    };
    {
        Json(
            views
                .iter()
                .map(|view| {
                    let library_id = view.library.id.to_string();
                    let item_count =
                        library_root_count(root_counts.get(&library_id), view.library.kind);
                    emby_virtual_folder_json(
                        view,
                        &media_strategy,
                        resume_played_percent,
                        resume_min_ticks,
                        item_count,
                    )
                })
                .collect::<Vec<_>>(),
        )
        .into_response()
    }
}

async fn emby_libraries_for_principal(
    libraries: &LibraryService,
    principal: &crate::auth::users::AuthenticationPrincipal,
    accessible_library_ids: &[String],
) -> Result<Vec<crate::application::libraries::LibraryView>, StatusCode> {
    if let Some(user) = principal.user() {
        return libraries
            .list_libraries_for_user(&user.id.to_string(), user.is_admin, accessible_library_ids)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut views = libraries
        .list_libraries()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    views.retain(|view| {
        view.library.is_enabled
            && accessible_library_ids
                .iter()
                .any(|library_id| library_id == &view.library.id.to_string())
    });
    Ok(views)
}

pub(in super::super) async fn emby_library_selectable_media_folders(
    headers: HeaderMap,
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
    let libraries = state.libraries();
    let access = state.access();
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match emby_libraries_for_principal(libraries, &auth_principal, &accessible_library_ids).await {
        Ok(views) => Json(
            views
                .iter()
                .map(emby_selectable_media_folder_json)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_library_media_folders(
    headers: HeaderMap,
    Query(query): Query<EmbyMediaFoldersQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let database = state.database();
    let access = state.access();
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let (offset, limit) = match emby_media_folder_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let library_ids = match query.library_id.as_deref().or(query.parent_id.as_deref()) {
        Some(public_id) => {
            let library_id = emby_internal_id(public_id);
            if !accessible_library_ids.iter().any(|id| id == &library_id) {
                return StatusCode::NOT_FOUND.into_response();
            }
            vec![library_id]
        }
        None => accessible_library_ids,
    };
    let (root_paths, (folders, total)) = match tokio::try_join!(
        async {
            emby_library_root_paths(database, &library_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            database
                .list_folder_scan_paths_page(&library_ids, offset, limit)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    ) {
        Ok(values) => values,
        Err(status) => return status.into_response(),
    };
    let items = folders
        .into_iter()
        .filter_map(|folder| {
            let root_path = root_paths.get(&folder.library_root_id)?;
            let path = PathBuf::from(root_path).join(&folder.relative_path);
            Some(json!({
                "Name": folder.title,
                "Id": emby_public_id(&folder.id),
                "ParentId": emby_public_id(folder.parent_id.as_deref().unwrap_or(&folder.library_id)),
                "Path": path.to_string_lossy(),
                "Type": "Folder",
                "IsFolder": true,
                "MediaType": "Video",
                "LibraryId": emby_public_id(&folder.library_id),
            }))
        })
        .collect::<Vec<_>>();
    Json(json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": offset,
    }))
    .into_response()
}

/// Loads `root_id -> display_path` for every library the caller may see, in one batched query
/// (the storage call groups library ids in chunks of 500, so very large scopes take one statement
/// per chunk).
///
/// `MediaFolders` resolves each scanned folder through the root that owns it, so the whole
/// visible set of roots is needed at once. `list_library_roots_by_library_ids` returns them
/// grouped per library; flattening that grouping reproduces the map the per-library loop built,
/// because a root belongs to exactly one library and only its display path is kept. Libraries
/// without roots contribute no row, and asking for no library at all skips the query.
pub(super) async fn emby_library_root_paths(
    database: &Database,
    library_ids: &[String],
) -> Result<HashMap<String, String>, StorageError> {
    let roots = database
        .list_library_roots_by_library_ids(library_ids)
        .await?;
    Ok(roots
        .into_values()
        .flatten()
        .map(|root| (root.id, root.display_path))
        .collect())
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyMediaFoldersQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "LibraryId", alias = "libraryId", default)]
    pub(in super::super) library_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    pub(in super::super) parent_id: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) limit: Option<i64>,
}

fn emby_media_folder_page_params(query: &EmbyMediaFoldersQuery) -> Result<(i64, i64), StatusCode> {
    let offset = query.start_index.unwrap_or(0);
    let limit = query.limit.unwrap_or(100);
    if offset < 0 || !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

pub(in super::super) async fn emby_persons(
    headers: HeaderMap,
    Query(query): Query<EmbyPersonsQuery>,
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
    let access = state.access();
    let accessible_library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let parent_id = query.parent_id.as_deref().map(emby_internal_id);
    let library_ids = match parent_id.as_deref() {
        Some(parent_id) if accessible_library_ids.iter().any(|id| id == parent_id) => {
            vec![parent_id.to_owned()]
        }
        Some(_) => return StatusCode::NOT_FOUND.into_response(),
        None => accessible_library_ids,
    };
    let (offset, limit) = match emby_person_page_params(&query) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    // Keep the historical Lux behavior for clients that omit Recursive. An
    // explicit false still requests only direct children.
    let recursive = query.recursive.unwrap_or(true);
    let sort_by = match emby_person_sort(query.sort_by.as_deref()) {
        Ok(sort_by) => sort_by,
        Err(status) => return status.into_response(),
    };
    let descending = match emby_person_sort_order(query.sort_order.as_deref()) {
        Ok(descending) => descending,
        Err(status) => return status.into_response(),
    };
    let options = PersonListOptions {
        recursive,
        sort_by,
        descending,
        offset,
        limit,
    };
    let person_type = match emby_person_type_filter(query.person_types.as_deref()) {
        Some(person_type) => person_type,
        None => {
            return Json(json!({
                "Items": [],
                "TotalRecordCount": 0,
            }))
            .into_response();
        }
    };
    let people = state.people();
    let result = match parent_id.as_deref() {
        Some(parent_id) => {
            people
                .list_library_actors(parent_id, person_type, options)
                .await
        }
        None => {
            people
                .list_libraries_actors(&library_ids, person_type, options)
                .await
        }
    };
    let (actors, total) = match result {
        Ok(result) => result,
        Err(PeopleError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let field_set = EmbyFieldSet::parse(query.auth.fields.as_deref());
    Json(EmbyPersonsResponseView {
        items: EmbyPersonsSliceView {
            actors: &actors,
            server_id: &state.server_id,
            field_set,
        },
        total_record_count: total,
    })
    .into_response()
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyFacetsQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
    #[serde(rename = "ParentId", alias = "parentId", default)]
    pub(in super::super) parent_id: Option<String>,
    #[serde(rename = "IncludeItemTypes", alias = "includeItemTypes", default)]
    pub(in super::super) include_item_types: Option<String>,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(in super::super) limit: Option<i64>,
}

pub(in super::super) fn emby_facet_id(kind: Option<MediaFacetKind>, name_key: &str) -> String {
    let prefix = match kind {
        Some(MediaFacetKind::Genre) => "genre",
        Some(MediaFacetKind::Studio) => "studio",
        // Emby `/Tags` reads the `TAG` projection directly, so no facet route is registered with
        // this kind; the arm keeps the match exhaustive.
        Some(MediaFacetKind::Tag) => "tag",
        None => "year",
    };
    encode_lower_hex_with_prefix(prefix, name_key.as_bytes())
}

/// Inverse of [`emby_facet_id`]: decodes `genre-<hex>` / `studio-<hex>` / `tag-<hex>` / `year-<hex>`
/// back into the lower-cased facet `name_key`.
pub(in super::super) fn decode_emby_facet_id(
    expected_kind: Option<MediaFacetKind>,
    encoded: &str,
) -> Option<String> {
    let prefix = match expected_kind {
        Some(MediaFacetKind::Genre) => "genre",
        Some(MediaFacetKind::Studio) => "studio",
        Some(MediaFacetKind::Tag) => "tag",
        None => "year",
    };
    let trimmed = encoded.trim();
    let after_prefix = trimmed.strip_prefix(prefix).or_else(|| {
        trimmed
            .len()
            .checked_sub(prefix.len())
            .filter(|_| {
                trimmed
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            })
            .and_then(|_| trimmed.get(prefix.len()..))
    })?;
    let hex_part = after_prefix.strip_prefix('-')?;
    if hex_part.is_empty() || !hex_part.len().is_multiple_of(2) {
        return None;
    }
    let (chunks, remainder) = hex_part.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(chunks.len());
    for &[hi_byte, lo_byte] in chunks {
        let hi = (hi_byte as char).to_digit(16)?;
        let lo = (lo_byte as char).to_digit(16)?;
        bytes.push(((hi << 4) | lo) as u8);
    }
    String::from_utf8(bytes)
        .ok()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
}

async fn emby_facets(
    headers: HeaderMap,
    query: EmbyFacetsQuery,
    state: ReadyAppState,
    kind: Option<MediaFacetKind>,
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
    let offset = query.start_index.unwrap_or(0);
    let limit = match query.limit {
        Some(value) if value > 0 => value,
        _ => 50,
    };
    if offset < 0 || !(1..=EMBY_MAX_PAGE_LIMIT).contains(&limit) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let item_types = query
        .include_item_types
        .as_deref()
        .map(|values| {
            values
                .split(',')
                .filter_map(|value| normalize_emby_item_type(value.trim()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let parent_id = query.parent_id.as_deref().map(emby_internal_id);
    let result = state
        .catalog()
        .list_facets(
            principal,
            parent_id.as_deref(),
            kind,
            &item_types,
            offset,
            limit,
        )
        .await;
    let (facets, total) = match result {
        Ok(result) => result,
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let type_name = match kind {
        Some(MediaFacetKind::Genre) => "Genre",
        Some(MediaFacetKind::Studio) => "Studio",
        // Emby `/Tags` reads the `TAG` projection directly, so no facet route passes this kind;
        // the arm keeps the match exhaustive.
        Some(MediaFacetKind::Tag) => "Tag",
        None => "Year",
    };
    Json(EmbyFacetsResponseView {
        items: EmbyFacetsSliceView {
            facets: &facets,
            kind,
            server_id: &state.server_id,
            type_name,
        },
        total_record_count: total,
        start_index: offset,
    })
    .into_response()
}

pub(in super::super) async fn emby_genres(
    headers: HeaderMap,
    Query(query): Query<EmbyFacetsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_facets(headers, query, state, Some(MediaFacetKind::Genre)).await
}

pub(in super::super) async fn emby_studios(
    headers: HeaderMap,
    Query(query): Query<EmbyFacetsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_facets(headers, query, state, Some(MediaFacetKind::Studio)).await
}

pub(in super::super) async fn emby_years(
    headers: HeaderMap,
    Query(query): Query<EmbyFacetsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_facets(headers, query, state, None).await
}

pub(in super::super) async fn emby_person(
    headers: HeaderMap,
    Path(person_id_or_name): Path<String>,
    Query(query): Query<EmbyPersonQuery>,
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
    let access = state.access();
    let library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let people = state.people();
    match people
        .find_person(&library_ids, "Actor", &person_id_or_name)
        .await
    {
        Ok(Some(person)) => {
            let field_set = EmbyFieldSet::parse(query.auth.fields.as_deref());
            Json(EmbyPersonView::person(&person, &state.server_id, field_set)).into_response()
        }
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(PeopleError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_user_root(
    headers: HeaderMap,
    Path(user_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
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
    emby_user_root_response(&state, principal).await
}

pub(in super::super) async fn emby_items_root(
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
    emby_user_root_response(&state, principal).await
}

pub(in super::super) async fn emby_user_root_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Response {
    let items = match emby_visible_library_items(state, principal).await {
        Ok(items) => items,
        Err(status) => return status.into_response(),
    };
    Json(json!({
        "Name": "Media Folders",
        "SortName": "Media Folders",
        "Id": principal.user_id_string(),
        "ServerId": state.server_id,
        "Type": "Folder",
        "IsFolder": true,
        "MediaType": "Video",
        "ChildCount": items.len(),
        "RecursiveItemCount": items.len(),
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
        },
    }))
    .into_response()
}

pub(in super::super) async fn emby_visible_library_items(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Result<Vec<Value>, StatusCode> {
    let libraries = state.libraries();
    let catalog = state.catalog();
    let ((mut order_scope, collection_count), playlist_count) =
        tokio::try_join!(emby_library_order_scope(state, principal), async {
            state
                .playlists()
                .count_visible_playlists(principal)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },)?;
    if playlist_count > 0 {
        order_scope.push(GLOBAL_PLAYLIST_LIBRARY_ID.to_owned());
    }
    let accessible_library_ids = order_scope
        .iter()
        .filter(|library_id| {
            library_id.as_str() != GLOBAL_COLLECTION_LIBRARY_ID
                && library_id.as_str() != GLOBAL_PLAYLIST_LIBRARY_ID
        })
        .cloned()
        .collect::<Vec<_>>();
    let user_id = principal.user_id_string();
    let ((views, order), child_counts) = tokio::try_join!(
        async {
            libraries
                .list_libraries_and_order_for_user(&user_id, principal.is_admin, &order_scope)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .count_library_root_items(&accessible_library_ids)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let home_video_library_ids = views
        .iter()
        .filter(|view| view.library.kind == LibraryKind::HomeVideos)
        .map(|view| view.library.id.to_string())
        .collect::<Vec<_>>();
    let mut home_video_counts = HashMap::with_capacity(home_video_library_ids.len());
    if home_video_library_ids.len() == 1 {
        let library_id = &home_video_library_ids[0];
        let count =
            emby_library_root_count(state, principal, library_id, LibraryKind::HomeVideos).await?;
        home_video_counts.insert(library_id.clone(), count);
    } else if home_video_library_ids.len() > 1 {
        let semaphore = Arc::new(Semaphore::new(EMBY_ITEM_EXTRA_CONCURRENCY));
        let mut tasks = JoinSet::new();
        for library_id in home_video_library_ids {
            let permit = Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let state = state.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let count = emby_library_root_count(
                    &state,
                    principal,
                    &library_id,
                    LibraryKind::HomeVideos,
                )
                .await?;
                Ok::<_, StatusCode>((library_id, count))
            });
        }
        while let Some(result) = tasks.join_next().await {
            let (library_id, count) = result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
            home_video_counts.insert(library_id, count);
        }
    }
    let mut items = Vec::with_capacity(
        views.len() + usize::from(collection_count > 0) + usize::from(playlist_count > 0),
    );
    for view in views {
        let library_id = view.library.id.to_string();
        let child_count = if view.library.kind == LibraryKind::HomeVideos {
            home_video_counts.get(&library_id).copied().unwrap_or(0)
        } else {
            library_root_count(child_counts.get(&library_id), view.library.kind)
        };
        items.push(emby_library_view_json(
            &view.library,
            &state.server_id,
            child_count,
        ));
    }
    if collection_count > 0 {
        items.push(emby_global_collection_library_json(
            &state.server_id,
            collection_count,
        ));
    }
    if playlist_count > 0 {
        items.push(emby_global_playlist_library_json(
            &state.server_id,
            playlist_count,
        ));
    }
    let order_index = order
        .into_iter()
        .enumerate()
        .map(|(index, library_id)| (library_id, index))
        .collect::<HashMap<_, _>>();
    items.sort_by_key(|item| {
        item["Id"]
            .as_str()
            .map(emby_internal_id)
            .and_then(|library_id| order_index.get(&library_id))
            .copied()
            .unwrap_or(usize::MAX)
    });
    Ok(items)
}

pub(in super::super) async fn emby_library_order_scope(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Result<(Vec<String>, i64), StatusCode> {
    let access = state.access();
    let catalog = state.catalog();
    let (mut library_ids, collection_count) = tokio::try_join!(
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
    if collection_count > 0 {
        library_ids.push(GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    Ok((library_ids, collection_count))
}

/// Resolves the Emby library scope when the caller already batched the accessible libraries and
/// the content restrictions of the page.
pub(in super::super) async fn emby_library_order_scope_with_access(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    accessible_library_ids: Vec<String>,
    content_restrictions: Option<&crate::storage::UserContentRestrictions>,
) -> Result<(Vec<String>, i64), StatusCode> {
    let catalog = state.catalog();
    // Only the total decides whether the collection library is part of the scope; building a
    // card for it would assemble catalog rows nobody reads.
    let collection_count = catalog
        .count_global_collection_cards_with_restrictions(principal, content_restrictions)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut library_ids = accessible_library_ids;
    if collection_count > 0 {
        library_ids.push(GLOBAL_COLLECTION_LIBRARY_ID.to_owned());
    }
    Ok((library_ids, collection_count))
}

pub(in super::super) fn emby_global_collection_library_json(
    server_id: &str,
    child_count: i64,
) -> Value {
    let id = emby_public_id(GLOBAL_COLLECTION_LIBRARY_ID);
    json!({
        "Name": "合集",
        "SortName": "合集",
        "Id": id,
        "ServerId": server_id,
        "Type": "CollectionFolder",
        "IsFolder": true,
        "MediaType": "Video",
        "CollectionType": "boxsets",
        "ChildCount": child_count,
        "RecursiveItemCount": child_count,
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": {
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
        },
    })
}

pub(super) async fn emby_global_collection_library_detail(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Response {
    let catalog = state.catalog();
    match catalog.list_global_collection_cards(principal, 0, 1).await {
        Ok(page) if page.total > 0 => Json(emby_global_collection_library_json(
            &state.server_id,
            page.total,
        ))
        .into_response(),
        Ok(_) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn emby_library_root_count(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    library_id: &str,
    kind: LibraryKind,
) -> Result<i64, StatusCode> {
    let catalog = state.catalog();
    let item_types = match kind {
        LibraryKind::Movie => vec!["MOVIE".to_owned()],
        LibraryKind::Series => vec!["SERIES".to_owned()],
        LibraryKind::Mixed => vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        LibraryKind::HomeVideos => vec!["VIDEO".to_owned()],
    };
    catalog
        .list_library_items_filtered_shared(
            principal,
            library_id,
            &CatalogFilter {
                item_types,
                ..CatalogFilter::default()
            },
            0,
            1,
        )
        .await
        .map(|page| page.total)
        .map_err(|error| match error {
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => StatusCode::NOT_FOUND,
        })
}

pub(in super::super) fn library_root_count(
    counts: Option<&CatalogItemCounts>,
    kind: LibraryKind,
) -> i64 {
    let Some(counts) = counts else {
        return 0;
    };
    match kind {
        LibraryKind::Movie => counts.movie_count,
        LibraryKind::Series => counts.series_count,
        LibraryKind::Mixed => counts.movie_count + counts.series_count,
        LibraryKind::HomeVideos => counts.video_count,
    }
}
