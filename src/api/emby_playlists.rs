//! Emby-compatible Playlists endpoints and BaseItemDto projections (P1 Slice 4).
//!
//! Handlers stay thin protocol adapters over [`PlaylistService`], enforcing Emby authentication,
//! cross-user target checks, `VirtualItemId` rejection (ADR-058), and `PlaylistItemId` projection.

use super::*;
use crate::{
    application::playlists::{
        CreatePlaylistInput, PlaylistError, PlaylistItemsPage, PlaylistSummary, UpdatePlaylistInput,
    },
    storage::GLOBAL_PLAYLIST_LIBRARY_ID,
};

const EMBY_PLAYLIST_DEFAULT_LIMIT: i64 = 100;
const EMBY_PLAYLIST_MAX_LIMIT: i64 = 500;

#[derive(Deserialize, Default)]
pub(super) struct EmbyCreatePlaylistQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "Name", alias = "name", default)]
    pub(super) name: Option<String>,
    #[serde(rename = "Ids", alias = "ids", default)]
    pub(super) ids: Option<String>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(super) user_id: Option<String>,
    #[serde(rename = "MediaType", alias = "mediaType", default)]
    pub(super) media_type: Option<String>,
    #[serde(rename = "Overview", alias = "overview", default)]
    pub(super) overview: Option<String>,
    #[serde(
        rename = "IsPublic",
        alias = "isPublic",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(super) is_public: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EmbyIdsField {
    CommaSeparated(String),
    List(Vec<String>),
}

#[derive(Deserialize, Default)]
struct EmbyCreatePlaylistBody {
    #[serde(rename = "Name", alias = "name", default)]
    name: Option<String>,
    #[serde(rename = "Ids", alias = "ids", default)]
    ids: Option<EmbyIdsField>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    user_id: Option<String>,
    #[serde(rename = "MediaType", alias = "mediaType", default)]
    media_type: Option<String>,
    #[serde(rename = "Overview", alias = "overview", default)]
    overview: Option<String>,
    #[serde(rename = "IsPublic", alias = "isPublic", default)]
    is_public: Option<bool>,
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyPlaylistItemsQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(super) user_id: Option<String>,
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
    #[serde(rename = "Fields", alias = "fields", default)]
    pub(super) fields: Option<String>,
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyPlaylistAddItemsQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "Ids", alias = "ids", default)]
    pub(super) ids: Option<String>,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(super) user_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyPlaylistRemoveItemsQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "EntryIds", alias = "entryIds", alias = "entryids", default)]
    pub(super) entry_ids: Option<String>,
}

fn playlist_error_status(error: PlaylistError) -> StatusCode {
    match error {
        PlaylistError::InvalidName
        | PlaylistError::InvalidOverview
        | PlaylistError::InvalidMediaType
        | PlaylistError::InvalidIndex
        | PlaylistError::InvalidItemIds
        | PlaylistError::LimitExceeded => StatusCode::BAD_REQUEST,
        PlaylistError::Forbidden => StatusCode::FORBIDDEN,
        PlaylistError::NotFound => StatusCode::NOT_FOUND,
        PlaylistError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn parse_comma_ids_rejecting_virtual(raw: &str) -> Result<Vec<String>, StatusCode> {
    let mut ids = Vec::new();
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(token).is_some() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        ids.push(emby_internal_id(token));
    }
    Ok(ids)
}

fn parse_ids_field_rejecting_virtual(field: EmbyIdsField) -> Result<Vec<String>, StatusCode> {
    match field {
        EmbyIdsField::CommaSeparated(raw) => parse_comma_ids_rejecting_virtual(&raw),
        EmbyIdsField::List(items) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                for token in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(token)
                        .is_some()
                    {
                        return Err(StatusCode::UNPROCESSABLE_ENTITY);
                    }
                    ids.push(emby_internal_id(token));
                }
            }
            Ok(ids)
        }
    }
}

fn parse_entry_ids(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(emby_internal_id)
        .collect()
}

fn playlist_page_params(
    start_index: Option<i64>,
    limit: Option<i64>,
) -> Result<(i64, i64), StatusCode> {
    let offset = start_index.unwrap_or(0);
    let limit = limit.unwrap_or(EMBY_PLAYLIST_DEFAULT_LIMIT);
    if offset < 0 || !(1..=EMBY_PLAYLIST_MAX_LIMIT).contains(&limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((offset, limit))
}

fn parse_update_playlist_body(body: &Value) -> Result<UpdatePlaylistInput, StatusCode> {
    let Some(object) = body.as_object() else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let name = match object.get("Name").or_else(|| object.get("name")) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let overview = match object.get("Overview").or_else(|| object.get("overview")) {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(value)) => Some(Some(value.clone())),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let is_public = match object.get("IsPublic").or_else(|| object.get("isPublic")) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    Ok(UpdatePlaylistInput {
        name,
        overview,
        is_public,
    })
}

/// `POST /Playlists` (and `/emby/Playlists`).
pub(super) async fn emby_create_playlist(
    headers: HeaderMap,
    Query(query): Query<EmbyCreatePlaylistQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let parsed_body = if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        EmbyCreatePlaylistBody::default()
    } else {
        match serde_json::from_slice::<EmbyCreatePlaylistBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    };
    let target_user_id = parsed_body
        .user_id
        .as_deref()
        .or(query.user_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, target_user_id).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let Some(name) = parsed_body.name.or(query.name) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_ids = match parsed_body.ids {
        Some(field) => match parse_ids_field_rejecting_virtual(field) {
            Ok(ids) => ids,
            Err(status) => return status.into_response(),
        },
        None => match query.ids.as_deref() {
            Some(raw) => match parse_comma_ids_rejecting_virtual(raw) {
                Ok(ids) => ids,
                Err(status) => return status.into_response(),
            },
            None => Vec::new(),
        },
    };
    let input = CreatePlaylistInput {
        name,
        overview: parsed_body.overview.or(query.overview),
        media_type: parsed_body.media_type.or(query.media_type),
        is_public: parsed_body.is_public.or(query.is_public).unwrap_or(false),
        item_ids,
    };
    match state.playlists().create_playlist(principal, input).await {
        Ok(playlist) => Json(json!({
            "Id": emby_public_id(&playlist.id),
            "Name": playlist.name,
        }))
        .into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

/// `POST /Playlists/{playlist_id}` (and `/emby/Playlists/{playlist_id}`).
pub(super) async fn emby_update_playlist(
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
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
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&playlist_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let body_value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) => value,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    emby_update_playlist_from_item_body(
        &state,
        principal,
        &emby_internal_id(&playlist_id),
        &body_value,
    )
    .await
}

pub(super) async fn emby_update_playlist_from_item_body(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    internal_playlist_id: &str,
    body: &Value,
) -> Response {
    let input = match parse_update_playlist_body(body) {
        Ok(input) => input,
        Err(status) => return status.into_response(),
    };
    match state
        .playlists()
        .update_playlist(principal, internal_playlist_id, input)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

/// `GET /Playlists/{playlist_id}/Items` (and `/emby/Playlists/{playlist_id}/Items`).
pub(super) async fn emby_playlist_items(
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Query(query): Query<EmbyPlaylistItemsQuery>,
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
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&playlist_id).is_some() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (offset, limit) = match playlist_page_params(query.start_index, query.limit) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let internal_id = emby_internal_id(&playlist_id);
    let page = match state
        .playlists()
        .list_playlist_items(principal, &internal_id, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(error) => return playlist_error_status(error).into_response(),
    };
    match render_playlist_entries_json(
        &state,
        &principal.user_id_string(),
        &page,
        query.fields.as_deref(),
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
    )
    .await
    {
        Ok(items) => Json(json!({
            "Items": items,
            "TotalRecordCount": page.total,
            "StartIndex": offset,
        }))
        .into_response(),
        Err(status) => status.into_response(),
    }
}

/// `POST /Playlists/{playlist_id}/Items` (and `/emby/Playlists/{playlist_id}/Items`).
pub(super) async fn emby_add_playlist_items(
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Query(query): Query<EmbyPlaylistAddItemsQuery>,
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
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&playlist_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let Some(raw_ids) = query.ids.as_deref() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let item_ids = match parse_comma_ids_rejecting_virtual(raw_ids) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => return StatusCode::BAD_REQUEST.into_response(),
        Err(status) => return status.into_response(),
    };
    match state
        .playlists()
        .add_items(principal, &emby_internal_id(&playlist_id), &item_ids)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

/// `DELETE /Playlists/{playlist_id}/Items` and `POST|DELETE /Playlists/{playlist_id}/Items/Delete`.
pub(super) async fn emby_remove_playlist_items(
    headers: HeaderMap,
    Path(playlist_id): Path<String>,
    Query(query): Query<EmbyPlaylistRemoveItemsQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&playlist_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let Some(raw_entry_ids) = query.entry_ids.as_deref() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let entry_ids = parse_entry_ids(raw_entry_ids);
    if entry_ids.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match state
        .playlists()
        .remove_items(principal, &emby_internal_id(&playlist_id), &entry_ids)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

/// `POST /Playlists/{playlist_id}/Items/{item_id}/Move/{new_index}`.
pub(super) async fn emby_move_playlist_item(
    headers: HeaderMap,
    Path((playlist_id, item_id, new_index_raw)): Path<(String, String, String)>,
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
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&playlist_id).is_some()
        || crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some()
    {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let Ok(new_index) = new_index_raw.trim().parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state
        .playlists()
        .move_item(
            principal,
            &emby_internal_id(&playlist_id),
            &emby_internal_id(&item_id),
            new_index,
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

async fn render_playlist_entries_json(
    state: &ReadyAppState,
    user_id: &str,
    page: &PlaylistItemsPage,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
) -> Result<Vec<Value>, StatusCode> {
    if page.entries.is_empty() {
        return Ok(Vec::new());
    }
    let catalog_items = page
        .entries
        .iter()
        .map(|entry| entry.item.clone())
        .collect::<Vec<_>>();
    let count = catalog_items.len() as i64;
    let catalog_page = CatalogPage::new(catalog_items, count, 0, count);
    let mut rendered = emby_catalog_items_for_user(
        state,
        user_id,
        &catalog_page,
        fields,
        can_download,
        can_delete,
    )
    .await?;
    for (dto, entry) in rendered.iter_mut().zip(page.entries.iter()) {
        if let Some(obj) = dto.as_object_mut() {
            obj.insert(
                "PlaylistItemId".to_owned(),
                Value::String(emby_public_id(&entry.entry_id)),
            );
        }
    }
    Ok(rendered)
}

pub(super) fn emby_global_playlist_library_json(server_id: &str, child_count: i64) -> Value {
    let id = emby_public_id(GLOBAL_PLAYLIST_LIBRARY_ID);
    json!({
        "Name": "播放列表",
        "SortName": "播放列表",
        "Id": id,
        "ServerId": server_id,
        "Type": "CollectionFolder",
        "IsFolder": true,
        "MediaType": "Video",
        "CollectionType": "playlists",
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

pub(super) async fn emby_global_playlist_library_detail(
    state: &ReadyAppState,
    principal: AccessPrincipal,
) -> Response {
    match state.playlists().count_visible_playlists(principal).await {
        Ok(count) if count > 0 => {
            Json(emby_global_playlist_library_json(&state.server_id, count)).into_response()
        }
        Ok(_) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => playlist_error_status(error).into_response(),
    }
}

pub(super) fn emby_playlist_summary_json(server_id: &str, summary: &PlaylistSummary) -> Value {
    let playlist = &summary.playlist;
    let mut obj = serde_json::Map::new();
    obj.insert("Name".to_owned(), Value::String(playlist.name.clone()));
    obj.insert(
        "SortName".to_owned(),
        Value::String(playlist.sort_name.clone()),
    );
    obj.insert("Id".to_owned(), Value::String(emby_public_id(&playlist.id)));
    obj.insert(
        "ParentId".to_owned(),
        Value::String(emby_public_id(GLOBAL_PLAYLIST_LIBRARY_ID)),
    );
    obj.insert("ServerId".to_owned(), Value::String(server_id.to_owned()));
    obj.insert("Type".to_owned(), Value::String("Playlist".to_owned()));
    obj.insert("IsFolder".to_owned(), Value::Bool(true));
    obj.insert(
        "MediaType".to_owned(),
        Value::String(playlist.media_type.clone()),
    );
    obj.insert(
        "ChildCount".to_owned(),
        Value::Number(summary.visible_item_count.into()),
    );
    obj.insert(
        "RecursiveItemCount".to_owned(),
        Value::Number(summary.visible_item_count.into()),
    );
    obj.insert(
        "RunTimeTicks".to_owned(),
        Value::Number(summary.cumulative_runtime_ticks.into()),
    );
    obj.insert(
        "CumulativeRunTimeTicks".to_owned(),
        Value::Number(summary.cumulative_runtime_ticks.into()),
    );
    obj.insert("CanDelete".to_owned(), Value::Bool(summary.can_write));
    obj.insert("CanDownload".to_owned(), Value::Bool(false));
    if let Some(overview) = playlist.overview.as_deref() {
        obj.insert("Overview".to_owned(), Value::String(overview.to_owned()));
    }
    if let Some(created) = emby_timestamp(playlist.created_at) {
        obj.insert("DateCreated".to_owned(), Value::String(created));
    }
    if let Some(updated) = emby_timestamp(playlist.updated_at) {
        obj.insert("DateLastSaved".to_owned(), Value::String(updated.clone()));
        obj.insert("DateModified".to_owned(), Value::String(updated));
    }
    let mut image_tags = serde_json::Map::new();
    if let (Some(cover_item_id), Some(poster_tag)) = (
        summary.first_visible_item_id.as_deref(),
        summary.first_visible_poster_tag.as_deref(),
    ) {
        image_tags.insert("Primary".to_owned(), Value::String(poster_tag.to_owned()));
        obj.insert(
            "PrimaryImageItemId".to_owned(),
            Value::String(emby_public_id(cover_item_id)),
        );
    }
    obj.insert("ImageTags".to_owned(), Value::Object(image_tags));
    obj.insert("BackdropImageTags".to_owned(), Value::Array(Vec::new()));
    obj.insert(
        "UserData".to_owned(),
        json!({
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": false,
        }),
    );
    Value::Object(obj)
}

pub(super) fn emby_query_requests_only_playlists(query: &EmbyItemsQuery) -> bool {
    let Some(raw) = query.include_item_types.as_deref() else {
        return false;
    };
    let mut saw_any = false;
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        saw_any = true;
        if !token.eq_ignore_ascii_case("playlist") {
            return false;
        }
    }
    saw_any
}

pub(super) async fn emby_playlist_root_items_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    query: &EmbyItemsQuery,
) -> Response {
    let (offset, limit) = match playlist_page_params(query.start_index, query.limit) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let search_term = query
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    if let Some(needle) = search_term {
        let page = match state
            .playlists()
            .list_visible_playlists(principal, 0, EMBY_PLAYLIST_MAX_LIMIT)
            .await
        {
            Ok(page) => page,
            Err(error) => return playlist_error_status(error).into_response(),
        };
        let filtered = page
            .items
            .into_iter()
            .filter(|summary| summary.playlist.name.to_lowercase().contains(&needle))
            .collect::<Vec<_>>();
        let total = filtered.len() as i64;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let take = usize::try_from(limit).unwrap_or(0);
        let items = filtered
            .into_iter()
            .skip(start)
            .take(take)
            .map(|summary| emby_playlist_summary_json(&state.server_id, &summary))
            .collect::<Vec<_>>();
        return Json(json!({
            "Items": items,
            "TotalRecordCount": total,
            "StartIndex": offset,
        }))
        .into_response();
    }
    let page = match state
        .playlists()
        .list_visible_playlists(principal, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(error) => return playlist_error_status(error).into_response(),
    };
    let items = page
        .items
        .iter()
        .map(|summary| emby_playlist_summary_json(&state.server_id, summary))
        .collect::<Vec<_>>();
    Json(json!({
        "Items": items,
        "TotalRecordCount": page.total,
        "StartIndex": offset,
    }))
    .into_response()
}

pub(super) async fn emby_playlist_children_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    internal_playlist_id: &str,
    can_download: bool,
    can_delete: bool,
    query: &EmbyItemsQuery,
) -> Response {
    let (offset, limit) = match playlist_page_params(query.start_index, query.limit) {
        Ok(params) => params,
        Err(status) => return status.into_response(),
    };
    let page = match state
        .playlists()
        .list_playlist_items(principal, internal_playlist_id, offset, limit)
        .await
    {
        Ok(page) => page,
        Err(error) => return playlist_error_status(error).into_response(),
    };
    match render_playlist_entries_json(
        state,
        &principal.user_id_string(),
        &page,
        query.fields.as_deref(),
        can_download,
        can_delete,
    )
    .await
    {
        Ok(items) => Json(json!({
            "Items": items,
            "TotalRecordCount": page.total,
            "StartIndex": offset,
        }))
        .into_response(),
        Err(status) => status.into_response(),
    }
}
