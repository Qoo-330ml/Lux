use super::*;

#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(super) struct LuxPeopleSearchResponse {
    has_next: bool,
    items: Vec<crate::application::people::ActorView>,
    page: i64,
    page_size: i64,
    total: i64,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct LuxPeopleSearchQuery {
    q: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

pub(super) async fn lux_search_people(
    headers: HeaderMap,
    Query(query): Query<LuxPeopleSearchQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal = match require_web_principal(&headers, &state).await {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let Some(raw_query) = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "人物搜索关键词不能为空",
        )
        .into_response();
    };
    let (offset, limit) = match page_params(query.page, query.page_size) {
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
    let library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match state
        .people()
        .search_actors(&library_ids, raw_query, offset, limit)
        .await
    {
        Ok((actors, total)) => {
            let has_next = offset + (actors.len() as i64) < total;
            Json(LuxPeopleSearchResponse {
                has_next,
                items: actors,
                page: offset / limit + 1,
                page_size: limit,
                total,
            })
            .into_response()
        }
        Err(PeopleError::InvalidComponent(_)) => api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "人物搜索关键词无效",
        )
        .into_response(),
        Err(PeopleError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn lux_get_person_items(
    headers: HeaderMap,
    Path(person_id): Path<String>,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal = match require_web_principal(&headers, &state).await {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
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
    let library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let person = match state
        .people()
        .find_person(&library_ids, "Actor", &person_id)
        .await
    {
        Ok(Some(person)) => person,
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "人物不存在",
            )
            .into_response();
        }
        Err(PeopleError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let filter = CatalogFilter {
        item_types: vec!["MOVIE".to_owned(), "SERIES".to_owned()],
        person_id: Some(person.lookup_id),
        sort_by: CatalogSort::PremiereDate,
        descending: true,
        ..CatalogFilter::default()
    };
    let catalog = state.catalog();
    match catalog
        .list_all_items_filtered(principal, &filter, offset, limit)
        .await
    {
        Ok(page) => {
            match lux_catalog_page_json_for_user(catalog, &principal.user_id_string(), &page).await
            {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => {
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

pub(super) async fn lux_get_person_image(
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    lux_get_person_image_inner(headers, None, person_id, state).await
}

pub(super) async fn lux_get_person(
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal = match require_web_principal(&headers, &state).await {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let people = state.people();
    match people.find_person(&library_ids, "Actor", &person_id).await {
        Ok(Some(mut person)) => {
            person.is_favorite = match auth_principal.user_id() {
                Some(user_id) => {
                    let user_id_str = user_id.to_string();
                    match people
                        .find_user_person_favorite(&user_id_str, &person.lookup_id)
                        .await
                    {
                        Ok(true) => true,
                        Ok(false) if person.lookup_id != person.id => match people
                            .find_user_person_favorite(&user_id_str, &person.id)
                            .await
                        {
                            Ok(is_favorite) => is_favorite,
                            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        },
                        Ok(false) => false,
                        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    }
                }
                None => false,
            };
            Json(person).into_response()
        }
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "人物不存在",
        )
        .into_response(),
        Err(PeopleError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn lux_set_person_favorite(
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxFavoriteRequest>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let library_ids = match state
        .access()
        .accessible_library_ids(AccessPrincipal::new(user.id, user.is_admin))
        .await
    {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let person = match state
        .people()
        .find_person(&library_ids, "Actor", &person_id)
        .await
    {
        Ok(Some(person)) => person,
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let people = state.people();
    let user_id = user.id.to_string();
    let favorite_result = match people
        .set_user_person_favorite(&user_id, &person.lookup_id, request.favorite)
        .await
    {
        Ok(()) if !request.favorite && person.lookup_id != person.id => {
            people
                .set_user_person_favorite(&user_id, &person.id, false)
                .await
        }
        other => other,
    };
    match favorite_result {
        Ok(()) => {
            state
                .user_events
                .publish_for_user(UserEventScope::Favorites, &user.id.to_string());
            StatusCode::NO_CONTENT.into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LuxPersonUpdateRequest {
    name: String,
    #[serde(default)]
    biography: Option<String>,
    #[serde(default)]
    birthday: Option<String>,
    #[serde(default)]
    deathday: Option<String>,
    #[serde(default)]
    known_for_department: Option<String>,
    #[serde(default)]
    place_of_birth: Option<String>,
    #[serde(default)]
    provider_ids: BTreeMap<String, String>,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    production_locations: Vec<String>,
    #[serde(default)]
    premiere_date: Option<String>,
    #[serde(default)]
    production_year: Option<i32>,
    #[serde(default)]
    taglines: Vec<String>,
}

pub(super) async fn lux_update_person(
    headers: HeaderMap,
    Path(person_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxPersonUpdateRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    let auth_principal = match require_web_principal(&headers, &state).await {
        Ok(principal) => principal,
        Err(response) => return *response,
    };
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    if !person_update_is_bounded(&request) {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "人物资料内容过长或格式无效",
        )
        .into_response();
    }
    let library_ids = match state.access().accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let update = PersonMetadataUpdate {
        name: request.name.trim().to_owned(),
        biography: clean_person_text(request.biography),
        birthday: clean_person_text(request.birthday),
        deathday: clean_person_text(request.deathday),
        known_for_department: clean_person_text(request.known_for_department),
        place_of_birth: clean_person_text(request.place_of_birth),
        provider_ids: clean_person_provider_ids(request.provider_ids),
        genres: clean_person_values(request.genres),
        tags: clean_person_values(request.tags),
        production_locations: clean_person_values(request.production_locations),
        premiere_date: clean_person_text(request.premiere_date),
        production_year: request.production_year,
        taglines: clean_person_values(request.taglines),
    };
    match state
        .people()
        .replace_person_metadata(&library_ids, &person_id, update)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "人物不存在",
            )
            .into_response();
        }
        Err(PeopleError::InvalidComponent(_)) => {
            return api_error(
                &headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "人物资料无效",
            )
            .into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    record_audit_event(
        &state,
        &headers,
        "PERSON_METADATA_EDITED",
        Some("person"),
        Some(&person_id),
        "{}",
    )
    .await;
    match state
        .people()
        .find_person(&library_ids, "Actor", &person_id)
        .await
    {
        Ok(Some(person)) => Json(person).into_response(),
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn clean_person_text(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim().to_owned();
        (!value.is_empty()).then_some(value)
    })
}

fn clean_person_values(values: Vec<String>) -> Vec<String> {
    let mut cleaned = Vec::new();
    for value in values {
        let value = value.trim().to_owned();
        if !value.is_empty() && !cleaned.contains(&value) {
            cleaned.push(value);
        }
    }
    cleaned
}

fn clean_person_provider_ids(values: BTreeMap<String, String>) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter_map(|(provider, id)| {
            let provider = provider.trim().to_owned();
            let id = id.trim().to_owned();
            (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
        })
        .collect()
}

fn person_update_is_bounded(request: &LuxPersonUpdateRequest) -> bool {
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
        && text_is_bounded(request.biography.as_ref())
        && text_is_bounded(request.birthday.as_ref())
        && text_is_bounded(request.deathday.as_ref())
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

pub(super) async fn lux_get_person_image_for_provider(
    headers: HeaderMap,
    Path((provider, person_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
) -> Response {
    lux_get_person_image_inner(headers, Some(provider), person_id, state).await
}

async fn lux_get_person_image_inner(
    headers: HeaderMap,
    provider: Option<String>,
    person_id: String,
    state: ReadyAppState,
) -> Response {
    if let Err(response) = require_web_principal(&headers, &state).await {
        return *response;
    }
    let people = state.people();
    let image = match people
        .profile_image_for_provider(provider.as_deref(), &person_id)
        .await
    {
        Ok(Some(image)) => image,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(PeopleError::InvalidComponent(_)) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let Ok(file) = tokio::fs::File::open(&image.path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", image.content_type)
        .header("Content-Length", image.content_length)
        .header("Cache-Control", "private, max-age=3600")
        .body(crate::api::buffered_reader_body(
            file,
            image.content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        ))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
