use serde::ser::SerializeMap;

use super::*;

pub(in super::super) async fn emby_item(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    // On the playback allow-list: a 302 proxy resolves the original STRM path through this route.
    let auth_principal =
        match require_playback_route_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let fields = emby_detail_fields(query.fields.as_deref());
    emby_item_response(
        &state,
        principal,
        &item_id,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        fields.as_deref(),
    )
    .await
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyDeleteItemQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(
        rename = "MediaSourceId",
        alias = "mediaSourceId",
        alias = "SourceId",
        alias = "sourceId",
        default
    )]
    pub(in super::super) source_id: Option<String>,
}

pub(in super::super) async fn emby_delete_item(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyDeleteItemQuery>,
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
    let is_virtual =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some();
    let internal_id = emby_internal_id(&item_id);
    if !is_virtual && query.source_id.is_none() {
        match state
            .playlists()
            .delete_playlist(principal, &internal_id)
            .await
        {
            Ok(true) => return StatusCode::NO_CONTENT.into_response(),
            Ok(false) => {}
            Err(crate::application::playlists::PlaylistError::Forbidden) => {
                return StatusCode::FORBIDDEN.into_response();
            }
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if is_virtual {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    // Emby clients send the public item id (a decimal u128) and the public source id (32 hex for
    // STRM sources); the deletion service needs the stored identifiers.
    let source_id = query.source_id.as_deref().map(emby_internal_source_id);
    delete_media_item(&headers, &state, &internal_id, source_id.as_deref()).await
}

#[derive(Deserialize)]
pub(in super::super) struct EmbyPersonUpdateRequest {
    #[serde(rename = "Name")]
    pub(in super::super) name: String,
    #[serde(rename = "Id")]
    pub(in super::super) id: String,
    #[serde(rename = "Type")]
    pub(in super::super) item_type: Option<String>,
    #[serde(rename = "Overview")]
    pub(in super::super) overview: Option<String>,
    #[serde(rename = "BirthDate")]
    pub(in super::super) birth_date: Option<String>,
    #[serde(rename = "DeathDate")]
    pub(in super::super) death_date: Option<String>,
    #[serde(rename = "KnownForDepartment")]
    pub(in super::super) known_for_department: Option<String>,
    #[serde(rename = "PlaceOfBirth")]
    pub(in super::super) place_of_birth: Option<String>,
    #[serde(rename = "ProviderIds", default)]
    pub(in super::super) provider_ids: BTreeMap<String, String>,
    #[serde(rename = "Genres", default)]
    pub(in super::super) genres: Vec<String>,
    #[serde(rename = "Tags", default)]
    pub(in super::super) tags: Vec<String>,
    #[serde(rename = "ProductionLocations", default)]
    pub(in super::super) production_locations: Vec<String>,
    #[serde(rename = "PremiereDate")]
    pub(in super::super) premiere_date: Option<String>,
    #[serde(rename = "ProductionYear")]
    pub(in super::super) production_year: Option<i32>,
    #[serde(rename = "Taglines", default)]
    pub(in super::super) taglines: Vec<String>,
}

/// `POST /Items/{Id}` serves two different Emby editors.
///
/// A `Person` item (or any id Lux only knows as a people-catalogue key rather than a media item
/// uuid) keeps the existing person metadata update. Everything else is a `BaseItemDto` edit of a
/// `Movie`/`Series`/`Season`/`Episode`; that body is much wider than the person one (it echoes
/// `Genres`, `Studios`, `ProviderIds`, `People`, `LockData`, ...), so the body is parsed as raw
/// JSON and only the editable fields are read.
pub(in super::super) async fn emby_update_item(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    Json(body): Json<Value>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let internal_id = emby_internal_id(&item_id);
    if emby_body_field(&body, "Type", "type")
        .and_then(Value::as_str)
        .is_some_and(|item_type| item_type.trim().eq_ignore_ascii_case("Playlist"))
    {
        let principal = match emby_access_principal(&auth_principal, None) {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
        return emby_update_playlist_from_item_body(&state, principal, &internal_id, &body).await;
    }
    match emby_item_update_target(&state, &item_id, &internal_id, &body).await {
        Ok(EmbyItemUpdateTarget::Person) => {}
        Ok(EmbyItemUpdateTarget::Media(current)) => {
            return emby_update_media_item(
                &auth_principal,
                &headers,
                &state,
                &internal_id,
                &body,
                current.map(|current| *current),
            )
            .await;
        }
        Err(status) => return status.into_response(),
    }
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    // Same rejection the `Json<EmbyPersonUpdateRequest>` extractor produced before the body type
    // widened, so a malformed person edit keeps answering 422.
    let request = match serde_json::from_value::<EmbyPersonUpdateRequest>(body) {
        Ok(request) => request,
        Err(_) => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    };
    if request.id != item_id {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if request
        .item_type
        .as_deref()
        .is_some_and(|item_type| !item_type.eq_ignore_ascii_case("Person"))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !emby_person_update_is_bounded(&request) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let access = state.access();
    let library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let people = state.people();
    let update = PersonMetadataUpdate {
        name: request.name.trim().to_owned(),
        biography: request.overview,
        birthday: request.birth_date,
        deathday: request.death_date,
        known_for_department: request.known_for_department,
        place_of_birth: request.place_of_birth,
        provider_ids: request.provider_ids,
        genres: request.genres,
        tags: request.tags,
        production_locations: request.production_locations,
        premiere_date: request.premiere_date,
        production_year: request.production_year,
        taglines: request.taglines,
    };
    match people
        .update_person_metadata(&library_ids, &item_id, update)
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(PeopleError::InvalidComponent(_)) => return StatusCode::BAD_REQUEST.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    record_audit_event(
        &state,
        &headers,
        "PERSON_METADATA_EDITED",
        Some("person"),
        Some(&item_id),
        r#"{"source":"emby_item_update"}"#,
    )
    .await;
    match people.find_person(&library_ids, "Actor", &item_id).await {
        Ok(Some(person)) => {
            let fields = emby_detail_fields(query.fields.as_deref());
            Json(EmbyPersonView::person(
                &person,
                &state.server_id,
                EmbyFieldSet::parse(fields.as_deref()),
            ))
            .into_response()
        }
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// Enforces the same field-size bounds as `lux_people::person_update_is_bounded`.
fn emby_person_update_is_bounded(request: &EmbyPersonUpdateRequest) -> bool {
    const MAX_PERSON_TEXT_BYTES: usize = 64 * 1024;
    const MAX_PERSON_LIST_ITEMS: usize = 256;
    const MAX_PERSON_LIST_VALUE_BYTES: usize = 2048;
    let text_is_bounded =
        |value: Option<&String>| value.is_none_or(|value| value.len() <= MAX_PERSON_TEXT_BYTES);
    let values_are_bounded = |values: &[String]| {
        values.len() <= MAX_PERSON_LIST_ITEMS
            && values
                .iter()
                .all(|value| value.len() <= MAX_PERSON_LIST_VALUE_BYTES)
    };
    request.name.len() <= 128
        && text_is_bounded(request.overview.as_ref())
        && text_is_bounded(request.birth_date.as_ref())
        && text_is_bounded(request.death_date.as_ref())
        && text_is_bounded(request.known_for_department.as_ref())
        && text_is_bounded(request.place_of_birth.as_ref())
        && text_is_bounded(request.premiere_date.as_ref())
        && request.provider_ids.len() <= MAX_PERSON_LIST_ITEMS
        && request
            .provider_ids
            .iter()
            .all(|(provider, id)| provider.len() <= 128 && id.len() <= MAX_PERSON_LIST_VALUE_BYTES)
        && values_are_bounded(&request.genres)
        && values_are_bounded(&request.tags)
        && values_are_bounded(&request.production_locations)
        && values_are_bounded(&request.taglines)
}

/// Whether the request body explicitly edits a `Person` item.
///
/// Emby clients echo the whole `BaseItemDto` back, so only an exact `Type: "Person"` (either
/// spelling) routes to the person editor.
fn emby_body_declares_person(body: &Value) -> bool {
    emby_body_field(body, "Type", "type")
        .and_then(Value::as_str)
        .is_some_and(|item_type| item_type.trim().eq_ignore_ascii_case("Person"))
}

/// Whether the request body names a media item type (`Movie`, `Series`, `Season`, `Episode`, ...).
fn emby_body_declares_media_type(body: &Value) -> bool {
    emby_body_field(body, "Type", "type")
        .and_then(Value::as_str)
        .is_some_and(|item_type| normalize_emby_item_type(item_type).is_some())
}

/// Whether a path id can only be a media item identifier.
///
/// Lux exposes an item uuid as a decimal u128, and `Uuid::v7` values convert to integers far above
/// `u64::MAX`, so a decimal wider than that is always a 128-bit public media id. A hyphenated uuid
/// is the internal id. Small decimals are the legacy people-catalogue ids (`104`) that
/// `emby_internal_id` maps onto uuid-shaped strings, and slugs are local person keys.
fn emby_id_looks_like_media_item(item_id: &str) -> bool {
    let item_id = item_id.trim();
    if Uuid::parse_str(item_id).is_ok() {
        return true;
    }
    match item_id.parse::<u128>() {
        Ok(value) => value > u128::from(u64::MAX),
        Err(_) => false,
    }
}

/// Which Emby editor a `POST /Items/{Id}` request addresses.
enum EmbyItemUpdateTarget {
    Person,
    /// A media item metadata edit. The payload is `None` when the id does not name a stored media
    /// item: the media editor still runs its permission and body-`Id` checks before answering 404.
    /// The row is boxed because it is much larger than the `Person` variant.
    Media(Option<Box<crate::storage::StoredMediaMetadata>>),
}

/// Splits the single Emby `POST /Items/{Id}` endpoint between the person editor and the media item
/// editor.
///
/// An explicit `Type` decides on its own. Without one the stored media item wins, and only when
/// the id is not a media item at all does its shape decide: `emby_internal_id` also turns the
/// people-catalogue id `104` into a valid uuid, and older clients post person bodies without a
/// `Type`, so a uuid-shaped internal id alone cannot mean "media item". A hyphenated uuid or a
/// decimal wider than `u64::MAX` can only be a media item, so those still reach the media editor
/// (and its 403/404 answers), while a small decimal or a slug stays on the person editor.
async fn emby_item_update_target(
    state: &ReadyAppState,
    item_id: &str,
    internal_id: &str,
    body: &Value,
) -> Result<EmbyItemUpdateTarget, StatusCode> {
    if emby_body_declares_person(body) {
        return Ok(EmbyItemUpdateTarget::Person);
    }
    // Resolved once for both branches: the media editor reuses it instead of querying again.
    let current = state
        .database()
        .find_media_item_metadata(internal_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if current.is_some()
        || emby_body_declares_media_type(body)
        || emby_id_looks_like_media_item(item_id)
    {
        return Ok(EmbyItemUpdateTarget::Media(current.map(Box::new)));
    }
    Ok(EmbyItemUpdateTarget::Person)
}

/// Reads a field by its PascalCase name with the camelCase spelling as fallback.
fn emby_body_field<'a>(body: &'a Value, pascal_case: &str, camel_case: &str) -> Option<&'a Value> {
    body.get(pascal_case).or_else(|| body.get(camel_case))
}

/// Reads one editable Emby text field with partial-update semantics.
///
/// `Ok(None)` means the key was absent (keep the stored value), `Ok(Some(None))` is an explicit
/// `null` (clear the field) and `Ok(Some(Some(value)))` carries the new text. A JSON value that is
/// neither a string nor `null` cannot be a `BaseItemDto` text field, so it is a bad request.
fn emby_optional_text_field(
    body: &Value,
    pascal_case: &str,
    camel_case: &str,
) -> Result<Option<Option<String>>, StatusCode> {
    match emby_body_field(body, pascal_case, camel_case) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(StatusCode::BAD_REQUEST),
    }
}

/// Reads `ProductionYear` with the same presence rules as [`emby_optional_text_field`].
fn emby_optional_year_field(
    body: &Value,
    pascal_case: &str,
    camel_case: &str,
) -> Result<Option<Option<i32>>, StatusCode> {
    match emby_body_field(body, pascal_case, camel_case) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => match value.as_i64().and_then(|year| i32::try_from(year).ok()) {
            Some(year) => Ok(Some(Some(year))),
            None => Err(StatusCode::BAD_REQUEST),
        },
    }
}

/// Resolves the lock request of an Emby `BaseItemDto` on top of the locks already stored on the
/// item.
///
/// Emby's own item DTO always serializes `LockData: false` with `LockedFields: []`, and it never
/// reports the locks an administrator set in Lux, so an echoed DTO must not be able to unlock
/// them. Field locks are therefore only ever additive from this endpoint:
///
/// - `LockData: true` is Emby's "lock everything" and wins over `LockedFields`, so all four
///   editable fields are locked whatever field list the client sent.
/// - Otherwise a `LockedFields` list is unioned with the stored locks: a client that cannot see an
///   existing `overview` lock must not silently drop it when it saves a `Name`/`ProductionYear`
///   edit, and the same list never removes a lock either.
/// - A missing, empty or entirely unmodelled list keeps the stored locks unchanged.
///
/// Emby's `MetadataFields` enum is longer than the set Lux tracks (`Genres`, `Tags`, `Studios`,
/// `Cast`, `OfficialRating`, ...). Those members are accepted and dropped: Lux never overwrites
/// them automatically, so refusing the whole edit over an unmodelled lock would only break stock
/// clients.
fn emby_locked_metadata_fields(
    body: &Value,
    stored: &BTreeSet<MetadataField>,
) -> Result<BTreeSet<MetadataField>, StatusCode> {
    let lock_data = match emby_body_field(body, "LockData", "lockData") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(lock_data)) => Some(*lock_data),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let requested = match emby_body_field(body, "LockedFields", "lockedFields") {
        None => BTreeSet::new(),
        Some(Value::Array(entries)) => entries
            .iter()
            .filter_map(Value::as_str)
            .filter_map(emby_locked_metadata_field)
            .collect::<BTreeSet<_>>(),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    if lock_data == Some(true) {
        return Ok([
            MetadataField::Title,
            MetadataField::OriginalTitle,
            MetadataField::Overview,
            MetadataField::ProductionYear,
        ]
        .into_iter()
        .collect());
    }
    if requested.is_empty() {
        return Ok(stored.clone());
    }
    Ok(stored.union(&requested).copied().collect())
}

fn emby_locked_metadata_field(name: &str) -> Option<MetadataField> {
    let name = name.trim();
    if name.eq_ignore_ascii_case("Name") || name.eq_ignore_ascii_case("Title") {
        Some(MetadataField::Title)
    } else if name.eq_ignore_ascii_case("OriginalTitle") {
        Some(MetadataField::OriginalTitle)
    } else if name.eq_ignore_ascii_case("Overview") {
        Some(MetadataField::Overview)
    } else if name.eq_ignore_ascii_case("ProductionYear") || name.eq_ignore_ascii_case("Year") {
        Some(MetadataField::ProductionYear)
    } else {
        None
    }
}

/// The locks already stored on the item, the base an Emby edit can only extend.
fn stored_locked_metadata_fields(raw: Option<&str>) -> BTreeSet<MetadataField> {
    raw.and_then(|raw| serde_json::from_str::<BTreeSet<MetadataField>>(raw).ok())
        .unwrap_or_default()
}

/// Maps a metadata write failure to the bare status code Emby clients expect.
///
/// Emby answers these edits with a status only, so the Lux JSON error body (and its message) is
/// not reused here. The mapping matches `/api/v1/items/{id}/metadata`: a missing item is 404,
/// invalid metadata is 400, a path outside the library root is 403, an oversized NFO is 413 and an
/// NFO Lux refuses to parse or rewrite is 422. Only storage, I/O and concurrent-modification
/// failures stay retryable 503s.
fn emby_metadata_write_status(error: NfoWriteError) -> StatusCode {
    match error {
        NfoWriteError::ItemNotFound => StatusCode::NOT_FOUND,
        NfoWriteError::InvalidMetadata(_) => StatusCode::BAD_REQUEST,
        NfoWriteError::PathOutsideRoot(_) | NfoWriteError::SymlinkTarget(_) => {
            StatusCode::FORBIDDEN
        }
        NfoWriteError::Nfo(NfoError::TooLarge) | NfoWriteError::TooLarge(_) => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        NfoWriteError::Nfo(
            NfoError::TooManyEvents
            | NfoError::FieldTooLarge
            | NfoError::DocTypeNotAllowed
            | NfoError::Unbalanced
            | NfoError::Xml(_),
        )
        | NfoWriteError::InvalidXml(_) => StatusCode::UNPROCESSABLE_ENTITY,
        NfoWriteError::Nfo(NfoError::Io(_))
        | NfoWriteError::Io { .. }
        | NfoWriteError::Storage(_)
        | NfoWriteError::ConcurrentModification(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// `POST /Items/{Id}` for a media item (`Movie`, `Series`, `Season`, `Episode`, ...).
///
/// The Emby `BaseItemDto` body is a partial update: a missing key keeps the stored value, while an
/// explicit `null` clears the optional fields. Unknown keys are ignored, because clients echo
/// fields Lux does not model. `current` is the row the caller already resolved for the routing
/// decision (and is `None` when the id does not name a media item).
async fn emby_update_media_item(
    auth_principal: &crate::auth::users::AuthenticationPrincipal,
    headers: &HeaderMap,
    state: &ReadyAppState,
    internal_id: &str,
    body: &Value,
    current: Option<crate::storage::StoredMediaMetadata>,
) -> Response {
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !body.is_object() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // The body echo of `Id` is optional, but when a client sends one it has to name this item.
    if let Some(requested_id) = emby_body_field(body, "Id", "id").and_then(Value::as_str)
        && emby_internal_id(requested_id) != internal_id
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(current) = current else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let title = match emby_body_field(body, "Name", "name") {
        None => current.title.clone(),
        Some(Value::String(name)) => name.clone(),
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let original_title = match emby_optional_text_field(body, "OriginalTitle", "originalTitle") {
        Ok(None) => current.original_title.clone(),
        Ok(Some(value)) => value,
        Err(status) => return status.into_response(),
    };
    let overview = match emby_optional_text_field(body, "Overview", "overview") {
        Ok(None) => current.overview.clone(),
        Ok(Some(value)) => value,
        Err(status) => return status.into_response(),
    };
    let production_year = match emby_optional_year_field(body, "ProductionYear", "productionYear") {
        Ok(None) => current
            .production_year
            .and_then(|year| i32::try_from(year).ok()),
        Ok(Some(value)) => value,
        Err(status) => return status.into_response(),
    };
    let locked_fields = match emby_locked_metadata_fields(
        body,
        &stored_locked_metadata_fields(current.locked_fields_json.as_deref()),
    ) {
        Ok(fields) => fields,
        Err(status) => return status.into_response(),
    };
    let writes = state.metadata_writes();
    match writes
        .write_partial_item_metadata(
            internal_id,
            MetadataWriteRequest {
                title,
                original_title,
                overview,
                production_year,
                locked_fields,
            },
        )
        .await
    {
        Ok(_) => {
            // Same audit event the Lux metadata endpoint records, tagged with the Emby origin.
            record_audit_event(
                state,
                headers,
                "METADATA_EDITED",
                Some("item"),
                Some(internal_id),
                r#"{"source":"emby_item_update"}"#,
            )
            .await;
            // Emby answers a successful media item edit with 204 No Content.
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => emby_metadata_write_status(error).into_response(),
    }
}

pub(in super::super) async fn emby_user_item(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    // On the playback allow-list, like `/Items/{id}`.
    let auth_principal =
        match require_playback_route_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let principal =
        match emby_access_principal_for_target(&state, &auth_principal, Some(&user_id)).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let fields = emby_detail_fields(query.fields.as_deref());
    emby_item_response(
        &state,
        principal,
        &item_id,
        auth_principal.can_download(),
        auth_principal.can_manage_server(),
        fields.as_deref(),
    )
    .await
}

pub(in super::super) async fn emby_item_response(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
    can_download: bool,
    can_delete: bool,
    fields: Option<&str>,
) -> Response {
    if item_id == principal.user_id_string() {
        return emby_user_root_response(state, principal).await;
    }
    if let Some(virtual_id) =
        crate::application::virtual_catalog::VirtualItemId::parse_emby_id(item_id)
    {
        return match state
            .virtual_catalog()
            .get_emby_item_detail(principal, &state.server_id, virtual_id)
            .await
        {
            Some(dto) => Json(dto).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    let internal_item_id = emby_internal_id(item_id);
    if internal_item_id == GLOBAL_COLLECTION_LIBRARY_ID {
        return emby_global_collection_library_detail(state, principal).await;
    }
    if internal_item_id == GLOBAL_PLAYLIST_LIBRARY_ID {
        return emby_global_playlist_library_detail(state, principal).await;
    }
    let response_fields = emby_item_detail_response_fields(fields);
    if let Ok(library_id) = internal_item_id.parse::<crate::domain::ids::LibraryId>() {
        let libraries = state.libraries();
        match libraries.get_library(library_id).await {
            Ok(library) => {
                if !library.is_enabled {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let access = state.access();
                match access.can_view_library(principal, &internal_item_id).await {
                    Ok(true) => {}
                    Ok(false) => return StatusCode::NOT_FOUND.into_response(),
                    Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                }
                let child_count = match emby_library_root_count(
                    state,
                    principal,
                    &internal_item_id,
                    library.kind,
                )
                .await
                {
                    Ok(count) => count,
                    Err(status) => return status.into_response(),
                };
                return Json(emby_library_view_json(
                    &library,
                    &state.server_id,
                    child_count,
                ))
                .into_response();
            }
            Err(LibraryServiceError::LibraryNotFound) => {}
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    let catalog = state.catalog();
    let (catalog_item, resolved_from_media_source_id) =
        match catalog.find_item(principal, &internal_item_id).await {
            Ok(Some(item)) => (Some(item), false),
            Ok(None) => match catalog
                .find_item_by_media_source_id(principal, &emby_internal_source_id(item_id))
                .await
            {
                Ok(item) => (item, true),
                Err(CatalogError::Storage(_)) => {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => (None, true),
            },
            Err(CatalogError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => (None, false),
        };
    match catalog_item {
        Some(item)
            if item.item_type == "BOX_SET" && item.library_id == GLOBAL_COLLECTION_LIBRARY_ID =>
        {
            emby_global_collection_item_detail(
                state,
                principal,
                &item.id,
                fields,
                can_download,
                can_delete,
            )
            .await
        }
        Some(mut item) if resolved_from_media_source_id => {
            if let Some(hexgate) = state.hexgate() {
                crate::application::hexgate_bridges::enrich_item_cloud_subtitles(
                    hexgate, &mut item,
                )
                .await;
            }
            let field_set = EmbyFieldSet::parse(response_fields.as_deref());
            let user_id = principal.user_id_string();
            let item_slice = std::slice::from_ref(&item);
            let (unplayed_item_count, strm_paths) = match tokio::try_join!(
                async {
                    emby_unplayed_episode_count(catalog, &user_id, &item)
                        .await
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                },
                load_emby_strm_item_paths(catalog, item_slice, field_set.includes(EmbyField::Path)),
            ) {
                Ok(result) => result,
                Err(status) => return status.into_response(),
            };
            let item_view = EmbyCatalogItemView::new(
                &item,
                &state.server_id,
                None,
                EmbyItemJsonOptions {
                    nfo: None,
                    can_download,
                    can_delete,
                    field_set,
                    primary_image_aspect_ratio: None,
                    include_top_level_media_streams: true,
                    unplayed_item_count,
                    image_tags: None,
                    chapters_by_source: None,
                },
            )
            .with_strm_path(strm_paths.get(&item.id).map(String::as_str));
            Json(item_view).into_response()
        }
        Some(item) => {
            let database = state.database();
            let work_plan = emby_item_detail_work_plan(fields);
            let field_set = EmbyFieldSet::parse(response_fields.as_deref());
            let user_id = principal.user_id_string();
            let item_slice = std::slice::from_ref(&item);
            let (
                stored_image_tags,
                nfo,
                user_state,
                aspect_ratio,
                actors,
                unplayed_item_count,
                strm_paths,
            ) = match tokio::try_join!(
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
                    Ok::<_, StatusCode>(if work_plan.read_nfo {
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
                    Ok::<_, StatusCode>(if work_plan.read_primary_image_aspect_ratio {
                        emby_primary_image_aspect_ratio(state, principal, &item.id).await
                    } else {
                        None
                    })
                },
                async {
                    Ok::<_, StatusCode>(if work_plan.read_people {
                        let people = state.people();
                        match people.list_item_actors(&item.id).await {
                            Ok(actors) => actors,
                            Err(error) => {
                                tracing::warn!(
                                    item_id = %item.id,
                                    %error,
                                    "derived actor relation is unavailable; returning an empty cast"
                                );
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    })
                },
                async {
                    emby_unplayed_episode_count(catalog, &user_id, &item)
                        .await
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                },
                load_emby_strm_item_paths(catalog, item_slice, field_set.includes(EmbyField::Path)),
            ) {
                Ok(result) => result,
                Err(status) => return status.into_response(),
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
                    primary_image_aspect_ratio: aspect_ratio,
                    include_top_level_media_streams: true,
                    unplayed_item_count,
                    image_tags: stored_image_tags
                        .as_ref()
                        .map(|tags| EmbyItemImageTags::from_item_and_stored(&item, tags)),
                    chapters_by_source: None,
                },
            )
            .with_strm_path(strm_paths.get(&item.id).map(String::as_str))
            .with_people(work_plan.read_people.then_some(actors.as_slice()));
            Json(item_view).into_response()
        }
        None => {
            if let Ok(Some(summary)) = state
                .playlists()
                .get_playlist_summary(principal, &internal_item_id)
                .await
            {
                return Json(emby_playlist_summary_json(&state.server_id, &summary))
                    .into_response();
            }
            let access = state.access();
            let library_ids = match access.accessible_library_ids(principal).await {
                Ok(library_ids) => library_ids,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let people = state.people();
            match people.find_person(&library_ids, "Actor", item_id).await {
                Ok(Some(person)) => Json(EmbyPersonView::person(
                    &person,
                    &state.server_id,
                    EmbyFieldSet::parse(fields),
                ))
                .into_response(),
                Ok(None) | Err(PeopleError::InvalidComponent(_)) => {
                    StatusCode::NOT_FOUND.into_response()
                }
                Err(PeopleError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    }
}

async fn emby_global_collection_item_detail(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    collection_item_id: &str,
    fields: Option<&str>,
    can_download: bool,
    can_delete: bool,
) -> Response {
    let catalog = state.catalog();
    let card = match catalog
        .find_global_collection_card(principal, collection_item_id)
        .await
    {
        Ok(Some(card)) => card,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(CatalogError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let item_slice = std::slice::from_ref(&card.item);
    let ctx = match load_emby_catalog_batch_context(
        state,
        &principal.user_id_string(),
        item_slice,
        fields,
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(status) => return status.into_response(),
    };
    let member_counts = [card.member_count];
    let render = EmbyCatalogBatchRenderOptions {
        server_id: &state.server_id,
        can_download,
        can_delete,
        preferred_source_id: None,
        group_counts: None,
        member_counts: Some(&member_counts),
        force_is_folder: true,
    };
    Json(ctx.item_view(&card.item, 0, &render)).into_response()
}

pub(in super::super) async fn emby_person_image(
    headers: HeaderMap,
    method: Method,
    Path((person_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    emby_person_image_response(&headers, &method, &person_id, &image_type, &query, &state).await
}

pub(in super::super) async fn emby_person_image_at_index(
    headers: HeaderMap,
    method: Method,
    Path((person_id, image_type, image_index)): Path<(String, String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if image_index.parse::<i64>().ok() != Some(0) {
        return StatusCode::NOT_FOUND.into_response();
    }
    emby_person_image_response(&headers, &method, &person_id, &image_type, &query, &state).await
}

pub(in super::super) async fn emby_person_image_response(
    headers: &HeaderMap,
    method: &Method,
    person_id: &str,
    image_type: &str,
    query: &EmbyTokenQuery,
    state: &ReadyAppState,
) -> Response {
    if normalize_image_type(image_type) != Some("POSTER") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(status) = require_emby_principal(headers, state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let people = state.people();
    let image = match people.profile_image_for_emby_name_or_id(person_id).await {
        Ok(Some(image)) => image,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(PeopleError::InvalidComponent(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let etag = format!("\"{}\"", emby_person_image_tag(person_id));
    serve_image_file(
        &image.path,
        image.content_type,
        image.content_length,
        &etag,
        headers,
        method,
    )
    .await
}

struct EmbyPrimaryImageTagMapView<'a>(Option<&'a str>);

impl Serialize for EmbyPrimaryImageTagMapView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(tag) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("Primary", tag)?;
                map.end()
            }
            None => serializer.serialize_map(Some(0))?.end(),
        }
    }
}

pub(super) struct EmbyPersonView<'a> {
    actor: &'a crate::application::people::ActorView,
    server_id: &'a str,
    person_type: &'static str,
    field_set: EmbyFieldSet,
}

impl<'a> EmbyPersonView<'a> {
    pub(super) fn person(
        actor: &'a crate::application::people::ActorView,
        server_id: &'a str,
        field_set: EmbyFieldSet,
    ) -> Self {
        Self {
            actor,
            server_id,
            person_type: "Person",
            field_set,
        }
    }

    /// A cast credit inside a media item. Emby's `BaseItemPerson.Type` is the
    /// credit type (`Actor`), not the person item type (`Person`); the standalone
    /// `/Persons` entries keep using [`Self::person`].
    pub(super) fn credit(
        actor: &'a crate::application::people::ActorView,
        server_id: &'a str,
    ) -> Self {
        Self {
            actor,
            server_id,
            person_type: "Actor",
            field_set: EmbyFieldSet::parse(None),
        }
    }
}

impl Serialize for EmbyPersonView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const EMPTY_BACKDROPS: &[&str] = &[];
        let actor = self.actor;
        let field_set = self.field_set;
        let image_tag = actor
            .image_url
            .as_ref()
            .map(|_| emby_person_image_tag(&actor.id));
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("Name", &actor.name)?;
        map.serialize_entry("ServerId", self.server_id)?;
        map.serialize_entry("Id", &actor.id)?;
        map.serialize_entry("Type", self.person_type)?;
        map.serialize_entry(
            "ImageTags",
            &EmbyPrimaryImageTagMapView(image_tag.as_deref()),
        )?;
        map.serialize_entry("BackdropImageTags", EMPTY_BACKDROPS)?;
        if field_set.includes(EmbyField::Role)
            && let Some(role) = actor.character.as_deref()
        {
            map.serialize_entry("Role", role)?;
        }
        if field_set.includes(EmbyField::PrimaryImageTag)
            && let Some(image_tag) = image_tag.as_deref()
        {
            map.serialize_entry("PrimaryImageTag", image_tag)?;
        }
        if field_set.includes(EmbyField::Overview)
            && let Some(overview) = actor.biography.as_deref()
        {
            map.serialize_entry("Overview", overview)?;
        }
        if field_set.includes(EmbyField::BirthDate)
            && let Some(birthday) = actor.birthday.as_deref()
        {
            map.serialize_entry("BirthDate", birthday)?;
        }
        if field_set.includes(EmbyField::DeathDate)
            && let Some(deathday) = actor.deathday.as_deref()
        {
            map.serialize_entry("DeathDate", deathday)?;
        }
        if field_set.includes(EmbyField::KnownForDepartment)
            && let Some(known_for_department) = actor.known_for_department.as_deref()
        {
            map.serialize_entry("KnownForDepartment", known_for_department)?;
        }
        if field_set.includes(EmbyField::PlaceOfBirth)
            && let Some(place_of_birth) = actor.place_of_birth.as_deref()
        {
            map.serialize_entry("PlaceOfBirth", place_of_birth)?;
        }
        if field_set.includes(EmbyField::ProviderIds) {
            map.serialize_entry("ProviderIds", &actor.provider_ids)?;
        }
        if field_set.includes(EmbyField::Genres) {
            map.serialize_entry("Genres", &actor.genres)?;
        }
        if field_set.includes(EmbyField::Tags) {
            map.serialize_entry("Tags", &actor.tags)?;
        }
        if field_set.includes(EmbyField::ProductionLocations) {
            map.serialize_entry("ProductionLocations", &actor.production_locations)?;
        }
        if field_set.includes(EmbyField::PremiereDate)
            && let Some(premiere_date) = actor.premiere_date.as_deref()
        {
            map.serialize_entry("PremiereDate", premiere_date)?;
        }
        if field_set.includes(EmbyField::ProductionYear)
            && let Some(production_year) = actor.production_year
        {
            map.serialize_entry("ProductionYear", &production_year)?;
        }
        if field_set.includes(EmbyField::Taglines) {
            map.serialize_entry("Taglines", &actor.taglines)?;
        }
        if field_set.includes(EmbyField::DateCreated)
            && let Some(date_created) = actor.date_created.and_then(emby_timestamp)
        {
            map.serialize_entry("DateCreated", &date_created)?;
        }
        map.end()
    }
}

pub(in super::super) fn emby_person_json_with_fields(
    actor: crate::application::people::ActorView,
    server_id: &str,
    fields: Option<&str>,
) -> Value {
    emby_person_json_with_field_set(actor, server_id, EmbyFieldSet::parse(fields))
}

pub(super) fn emby_person_json_with_field_set(
    actor: crate::application::people::ActorView,
    server_id: &str,
    field_set: EmbyFieldSet,
) -> Value {
    serde_json::to_value(EmbyPersonView::person(&actor, server_id, field_set))
        .unwrap_or(Value::Null)
}

pub(in super::super) fn emby_stable_named_id(kind: &str, name: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"lux-emby:");
    digest.update(kind.as_bytes());
    digest.update(b":");
    digest.update(name.as_bytes());
    encode_lower_hex_with_prefix(kind, &digest.finalize())
}

pub(super) struct EmbyNfoCrewCreditView<'a> {
    person_type: &'static str,
    credit: &'a crate::application::nfo::LocalNfoCredit,
}

impl<'a> EmbyNfoCrewCreditView<'a> {
    pub(super) fn new(
        person_type: &'static str,
        credit: &'a crate::application::nfo::LocalNfoCredit,
    ) -> Self {
        Self {
            person_type,
            credit,
        }
    }
}

impl Serialize for EmbyNfoCrewCreditView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("Name", &self.credit.name)?;
        if self.credit.provider_id.is_empty() {
            map.serialize_entry(
                "Id",
                &emby_stable_named_id(self.person_type, &self.credit.name),
            )?;
        } else {
            map.serialize_entry("Id", &self.credit.provider_id)?;
        }
        map.serialize_entry("Type", self.person_type)?;
        map.end()
    }
}

pub(in super::super) async fn read_local_nfo_details(
    state: &ReadyAppState,
    item_id: &str,
) -> Option<LocalNfoDetails> {
    let store = state.local_nfo();
    match store.read_item(item_id).await {
        Ok(details) => details,
        Err(error) => {
            tracing::warn!(
                item_id,
                %error,
                "derived local NFO cache is unavailable for Emby response"
            );
            None
        }
    }
}

#[cfg(test)]
pub(in super::super) fn emby_nfo_fields_requested(fields: Option<&str>) -> bool {
    EmbyFieldSet::parse(fields).nfo_fields_requested()
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) struct EmbyItemDetailWorkPlan {
    pub(in super::super) populate_image_tags: bool,
    pub(in super::super) read_nfo: bool,
    pub(in super::super) read_primary_image_aspect_ratio: bool,
    pub(in super::super) read_people: bool,
}

pub(in super::super) fn emby_item_detail_work_plan(fields: Option<&str>) -> EmbyItemDetailWorkPlan {
    // ShareLevel is a compatibility hint used by Filmly rather than a real
    // field projection. Keep its existing full-detail behavior here too, so
    // callers that pass the raw query cannot accidentally get a partial DTO.
    let normalized_fields = emby_detail_fields(fields);
    let fields = normalized_fields.as_deref();
    let lightweight_media_source_lookup =
        fields.is_some_and(is_lightweight_media_source_lookup_fields);
    let field_set = EmbyFieldSet::parse(fields);
    EmbyItemDetailWorkPlan {
        populate_image_tags: !lightweight_media_source_lookup
            && (field_set.includes(EmbyField::ImageTags)
                || field_set.includes(EmbyField::BackdropImageTags)
                || field_set.includes(EmbyField::PrimaryImageItemId)),
        read_nfo: !lightweight_media_source_lookup && field_set.nfo_fields_requested(),
        read_primary_image_aspect_ratio: !lightweight_media_source_lookup
            && field_set.includes(EmbyField::PrimaryImageAspectRatio),
        // Existing Emby detail responses include People even when the caller's
        // field list omits it. Preserve that compatibility behavior except for
        // the narrowly-scoped Redia media-source lookup.
        read_people: !lightweight_media_source_lookup,
    }
}

pub(in super::super) fn is_lightweight_media_source_lookup_fields(fields: &str) -> bool {
    let mut has_media_sources = false;
    for field in fields
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
    {
        if field.eq_ignore_ascii_case("mediasources") {
            has_media_sources = true;
        } else if field.eq_ignore_ascii_case("path") {
        } else {
            return false;
        }
    }
    has_media_sources
}

pub(in super::super) fn emby_person_image_tag(person_id: &str) -> String {
    encode_lower_hex(&Sha256::digest(person_id.as_bytes()))
}

#[derive(Deserialize, Default)]
pub(in super::super) struct EmbyItemAuxQuery {
    #[serde(flatten)]
    pub(in super::super) auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    pub(in super::super) user_id: Option<String>,
}

/// Verifies that `item_id` is visible to `principal` and returns its public Emby id.
/// Virtual catalog items (ADR-058) safely resolve without database hits.
async fn ensure_emby_item_visible(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
) -> Result<String, StatusCode> {
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(item_id).is_some() {
        return Ok(item_id.to_owned());
    }
    let internal_id = emby_internal_id(item_id);
    let catalog = state.catalog();
    match catalog.find_item(principal, &internal_id).await {
        Ok(Some(_)) => return Ok(emby_public_id(&internal_id)),
        Ok(None) | Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {}
        Err(CatalogError::Storage(_)) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    match catalog
        .find_global_collection_card(principal, &internal_id)
        .await
    {
        Ok(Some(_)) => Ok(emby_public_id(&internal_id)),
        Ok(None) | Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            Err(StatusCode::NOT_FOUND)
        }
        Err(CatalogError::Storage(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn resolve_user_item_aux_owner(
    headers: &HeaderMap,
    user_id: &str,
    item_id: &str,
    query: &EmbyTokenQuery,
    state: &ReadyAppState,
) -> Result<String, StatusCode> {
    let auth_principal = require_emby_principal(headers, state, query.api_key.as_deref()).await?;
    let principal = emby_access_principal_for_target(state, &auth_principal, Some(user_id)).await?;
    ensure_emby_item_visible(state, principal, item_id).await
}

async fn resolve_item_aux_owner(
    headers: &HeaderMap,
    item_id: &str,
    query: &EmbyItemAuxQuery,
    state: &ReadyAppState,
) -> Result<String, StatusCode> {
    let auth_principal =
        require_emby_principal(headers, state, query.auth.api_key.as_deref()).await?;
    let principal =
        emby_access_principal_for_target(state, &auth_principal, query.user_id.as_deref()).await?;
    ensure_emby_item_visible(state, principal, item_id).await
}

/// `GET /Users/{user_id}/Items/{item_id}/SpecialFeatures`: Emby returns a bare JSON array.
pub(in super::super) async fn emby_item_special_features(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_user_item_aux_owner(&headers, &user_id, &item_id, &query, &state).await {
        Ok(_) => Json(Vec::<Value>::new()).into_response(),
        Err(status) => status.into_response(),
    }
}

/// `GET /Users/{user_id}/Items/{item_id}/LocalTrailers`: Emby returns a bare JSON array.
pub(in super::super) async fn emby_item_local_trailers(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_user_item_aux_owner(&headers, &user_id, &item_id, &query, &state).await {
        Ok(_) => Json(Vec::<Value>::new()).into_response(),
        Err(status) => status.into_response(),
    }
}

/// `GET /Users/{user_id}/Items/{item_id}/Intros`: Emby returns a paged `Items` envelope.
pub(in super::super) async fn emby_item_intros(
    headers: HeaderMap,
    Path((user_id, item_id)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_user_item_aux_owner(&headers, &user_id, &item_id, &query, &state).await {
        Ok(_) => Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": 0,
        }))
        .into_response(),
        Err(status) => status.into_response(),
    }
}

/// `GET /Videos/{item_id}/AdditionalParts`: Emby returns a paged `Items` envelope.
pub(in super::super) async fn emby_video_additional_parts(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyItemAuxQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_item_aux_owner(&headers, &item_id, &query, &state).await {
        Ok(_) => Json(json!({
            "Items": [],
            "TotalRecordCount": 0,
            "StartIndex": 0,
        }))
        .into_response(),
        Err(status) => status.into_response(),
    }
}

fn empty_theme_media_result(owner_id: &str) -> Value {
    json!({
        "Items": [],
        "TotalRecordCount": 0,
        "StartIndex": 0,
        "OwnerId": owner_id,
    })
}

/// `GET /Items/{item_id}/ThemeSongs`.
pub(in super::super) async fn emby_item_theme_songs(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyItemAuxQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_item_aux_owner(&headers, &item_id, &query, &state).await {
        Ok(owner_id) => Json(empty_theme_media_result(&owner_id)).into_response(),
        Err(status) => status.into_response(),
    }
}

/// `GET /Items/{item_id}/ThemeVideos`.
pub(in super::super) async fn emby_item_theme_videos(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyItemAuxQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_item_aux_owner(&headers, &item_id, &query, &state).await {
        Ok(owner_id) => Json(empty_theme_media_result(&owner_id)).into_response(),
        Err(status) => status.into_response(),
    }
}

/// `GET /Items/{item_id}/ThemeMedia`: returns Emby `AllThemeMediaResult`.
pub(in super::super) async fn emby_item_theme_media(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyItemAuxQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    match resolve_item_aux_owner(&headers, &item_id, &query, &state).await {
        Ok(owner_id) => Json(json!({
            "ThemeVideosResult": empty_theme_media_result(&owner_id),
            "ThemeSongsResult": empty_theme_media_result(&owner_id),
            "SoundtrackSongsResult": empty_theme_media_result(&owner_id),
        }))
        .into_response(),
        Err(status) => status.into_response(),
    }
}

#[cfg(test)]
mod person_update_bounds_tests {
    use super::{EmbyPersonUpdateRequest, emby_person_update_is_bounded};
    use std::collections::BTreeMap;

    fn sample_request() -> EmbyPersonUpdateRequest {
        EmbyPersonUpdateRequest {
            name: "Actor Name".to_owned(),
            id: "104".to_owned(),
            item_type: Some("Person".to_owned()),
            overview: Some("Short bio".to_owned()),
            birth_date: None,
            death_date: None,
            known_for_department: None,
            place_of_birth: None,
            provider_ids: BTreeMap::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            production_locations: Vec::new(),
            premiere_date: None,
            production_year: None,
            taglines: Vec::new(),
        }
    }

    #[test]
    fn person_update_bounds_accept_valid_and_reject_oversized_fields() {
        assert!(emby_person_update_is_bounded(&sample_request()));

        let mut long_name = sample_request();
        long_name.name = "a".repeat(129);
        assert!(!emby_person_update_is_bounded(&long_name));

        let mut long_overview = sample_request();
        long_overview.overview = Some("b".repeat(64 * 1024 + 1));
        assert!(!emby_person_update_is_bounded(&long_overview));

        let mut too_many_tags = sample_request();
        too_many_tags.tags = vec!["tag".to_owned(); 257];
        assert!(!emby_person_update_is_bounded(&too_many_tags));
    }
}
