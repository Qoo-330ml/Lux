use super::*;

pub(in super::super) async fn lux_image(
    headers: HeaderMap,
    method: Method,
    Path((item_id, image_type)): Path<(String, String)>,
    Query(query): Query<LuxImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let width = match lux_image_variant_width(&state, &headers, query.w.as_deref()) {
        Ok(width) => width,
        Err(response) => return *response,
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let images = state.images();
    serve_image(
        images,
        state.image_variants(),
        principal,
        &headers,
        &method,
        ServeImageTarget {
            item_id: &item_id,
            image_type: &image_type,
            image_index: 0,
        },
        ImageVariantIntent::exact(
            width.map_or(ImageVariantRequest::Original, ImageVariantRequest::Width),
        ),
    )
    .await
    .response
}

pub(in super::super) async fn lux_image_at_index(
    headers: HeaderMap,
    method: Method,
    Path((item_id, image_type, image_index)): Path<(String, String, String)>,
    Query(query): Query<LuxImageQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Ok(image_index) = image_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let width = match lux_image_variant_width(&state, &headers, query.w.as_deref()) {
        Ok(width) => width,
        Err(response) => return *response,
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let images = state.images();
    serve_image(
        images,
        state.image_variants(),
        principal,
        &headers,
        &method,
        ServeImageTarget {
            item_id: &item_id,
            image_type: &image_type,
            image_index,
        },
        ImageVariantIntent::exact(
            width.map_or(ImageVariantRequest::Original, ImageVariantRequest::Width),
        ),
    )
    .await
    .response
}

fn lux_image_variant_width(
    state: &ReadyAppState,
    headers: &HeaderMap,
    requested: Option<&str>,
) -> Result<Option<u32>, Box<Response>> {
    let variants = state.image_variants();
    if !variants.enabled() {
        return Ok(None);
    }
    let Some(requested) = requested else {
        return Ok(None);
    };
    let Ok(width) = requested.parse::<u32>() else {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "图片宽度无效",
            )
            .into_response(),
        ));
    };
    if !crate::application::image_variants::IMAGE_VARIANT_WIDTHS.contains(&width) {
        return Err(Box::new(
            api_error(
                headers,
                StatusCode::BAD_REQUEST,
                lux::ApiErrorCode::InvalidRequest,
                "图片宽度无效",
            )
            .into_response(),
        ));
    }
    Ok(Some(width))
}

/// One stored image of an item (`GET /api/v1/items/{item_id}/images`).
// Fields stay alphabetical for the same byte-level reason as `ItemMetadata`.
// `language` is part of the wire format but Lux does not assign it yet, so it is
// always `null`.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemImage {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) content_tag: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) file_size: Option<i64>,
    pub(crate) id: String,
    pub(crate) image_index: i64,
    pub(crate) image_type: String,
    pub(crate) item_id: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) language: Option<String>,
    pub(crate) source: String,
    pub(crate) url: String,
}

/// Body of `GET /api/v1/items/{item_id}/images`.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct ItemImagesResponse {
    pub(in super::super) images: Vec<ItemImage>,
}

/// Body of `POST /api/v1/items/{item_id}/images/select`.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct ItemImageSelectResponse {
    pub(in super::super) image: ItemImage,
}

/// One candidate image returned by `POST /api/v1/items/{item_id}/images/search`.
// Fields stay alphabetical so serialized bytes match the previous `json!` macro output.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageSearchResult {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) height: Option<i32>,
    pub(crate) id: String,
    pub(crate) image_index: i64,
    pub(crate) image_type: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) language: Option<String>,
    pub(crate) source: String,
    pub(crate) url: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(crate) width: Option<i32>,
}

/// Body of `POST /api/v1/items/{item_id}/images/search`.
// Fields stay alphabetical so serialized bytes match the previous `json!` macro output.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct ImageSearchResponse {
    pub(in super::super) available_image_types: Vec<String>,
    pub(in super::super) available_languages: Vec<String>,
    pub(in super::super) filtered_by_language: usize,
    pub(in super::super) images: Vec<ImageSearchResult>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(in super::super) source: Option<String>,
}

pub(in super::super) async fn lux_list_item_images(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let access = state.access();
    match access
        .can_view_item(AccessPrincipal::new(user.id, user.is_admin), &item_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let images = require_service!(state.image_writes);
    match images.list_item_images(&item_id).await {
        Ok(images) => Json(ItemImagesResponse {
            images: images
                .iter()
                .map(|image| item_image_json(&item_id, image))
                .collect(),
        })
        .into_response(),
        Err(error) => image_write_error(&headers, error),
    }
}

pub(in super::super) async fn lux_search_item_images(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ItemImageSearchRequest>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    // Image search fans out to the external scraper, so it is a management action: any other
    // caller could otherwise drive arbitrary outbound metadata requests from a user session.
    if !user.can_manage_server {
        return api_error(
            &headers,
            StatusCode::FORBIDDEN,
            lux::ApiErrorCode::PermissionDenied,
            "需要管理员权限",
        )
        .into_response();
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let access = state.access();
    match access
        .can_view_item(AccessPrincipal::new(user.id, user.is_admin), &item_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let candidates = state.image_candidates();
    match candidates
        .search(
            &item_id,
            &request.image_type,
            request.language.as_deref(),
            request.source.as_deref(),
        )
        .await
    {
        Ok(outcome) => Json(ImageSearchResponse {
            available_image_types: outcome.available_image_types,
            available_languages: outcome.available_languages,
            filtered_by_language: outcome.filtered_by_language,
            images: outcome.images.iter().map(image_candidate_json).collect(),
            source: outcome.source,
        })
        .into_response(),
        Err(error) => image_candidate_error(&headers, error),
    }
}

pub(in super::super) async fn lux_select_item_image(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<ItemImageSelectRequest>,
) -> Response {
    if let Err(response) = require_admin(&headers, &state, true).await {
        return *response;
    }
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "媒体条目 ID 无效",
        )
        .into_response();
    }
    let images = require_service!(state.image_writes);
    let report = match images
        .download_item_image_from_scraper_candidate(&item_id, &request.image_type, &request.url)
        .await
    {
        Ok(report) => report,
        Err(error) => return image_write_error(&headers, error),
    };
    let image = match images.list_item_images(&item_id).await {
        Ok(images) => images.into_iter().find(|image| image.id == report.id),
        Err(error) => return image_write_error(&headers, error),
    };
    let Some(image) = image else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    record_audit_event(
        &state,
        &headers,
        "IMAGE_SELECTED",
        Some("item_image"),
        Some(&image.id),
        "{}",
    )
    .await;
    Json(ItemImageSelectResponse {
        image: item_image_json(&item_id, &image),
    })
    .into_response()
}

pub(in super::super) async fn emby_image(
    headers: HeaderMap,
    method: Method,
    Path((item_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    RawQuery(raw_query): RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let internal_item_id = emby_internal_id(&item_id);
    // Emby clients describe the size they render instead of the exact variant width the Web
    // client sends; the parsed box only ever narrows the answer to a cached variant.
    let display = emby_handlers::EmbyImageDisplayQuery::parse(raw_query.as_deref());
    let variant_intent = display.variant_intent();
    let filmly_compat = state.filmly_image_compat_mode == FilmlyImageCompatMode::Compat
        && is_filmly_image_request(&headers)
        && query.tag.is_none();
    let principal = match optional_emby_access_principal(&headers, &state, &query).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    // Filmly's native image loader drops Emby auth headers and image tags. Its Windows
    // WebView can also issue the backdrop request with a browser UA, so keep the exception
    // limited to untagged backdrop artwork; media streams and tagged images remain gated.
    let untagged_backdrop_compat = state.filmly_image_compat_mode == FilmlyImageCompatMode::Compat
        && principal.is_none()
        && query.tag.is_none()
        && normalize_image_type(&image_type) == Some("FANART");
    let filmly_branch = (filmly_compat || untagged_backdrop_compat) && principal.is_none();
    // One desensitized record per served image request; it reports the answer and never the
    // caller's token, URL, query string, Cookie, IP, full User-Agent or item id.
    let diagnostics = emby_image_diag::EmbyImageDiagnostics::for_request(
        &headers,
        &display,
        &image_type,
        query.tag.is_some(),
        emby_image_diag::EmbyImageAuthMode::for_request(principal.is_some(), filmly_branch),
    );
    if normalize_image_type(&image_type) == Some("POSTER")
        && let Some(response) = serve_emby_library_cover(
            &state,
            principal,
            query.tag.as_deref(),
            &headers,
            &method,
            &item_id,
            0,
        )
        .await
    {
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    if (principal.is_some() || query.tag.is_some())
        && let Some(response) = serve_emby_person_item_image(
            &state,
            &headers,
            &method,
            &item_id,
            &image_type,
            0,
            query.tag.as_deref(),
        )
        .await
    {
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    let images = state.images();
    if filmly_branch {
        let response =
            serve_filmly_compat_image(images, &headers, &method, &internal_item_id, &image_type, 0)
                .await;
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    let served = match principal {
        Some(principal) => {
            serve_image(
                images,
                state.image_variants(),
                principal,
                &headers,
                &method,
                ServeImageTarget {
                    item_id: &internal_item_id,
                    image_type: &image_type,
                    image_index: 0,
                },
                variant_intent,
            )
            .await
        }
        None => {
            serve_tagged_image(
                images,
                state.image_variants(),
                &headers,
                &method,
                ServeTaggedImageTarget {
                    item_id: &internal_item_id,
                    image_type: &image_type,
                    image_index: 0,
                    tag: query.tag.as_deref(),
                },
                variant_intent,
            )
            .await
        }
    };
    record_served_image(&diagnostics, served)
}

pub(in super::super) fn is_filmly_image_request(headers: &HeaderMap) -> bool {
    header_str(headers, "user-agent").is_some_and(is_filmly_user_agent)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in super::super) enum FilmlyImageCompatMode {
    #[default]
    Generic,
    Compat,
}

pub(in super::super) fn filmly_image_compat_mode_from_env_value(
    value: Option<&str>,
) -> FilmlyImageCompatMode {
    // The compat path serves untagged images without authentication, so it is opt-in only.
    if value.is_some_and(|value| value.trim().eq_ignore_ascii_case("compat")) {
        FilmlyImageCompatMode::Compat
    } else {
        FilmlyImageCompatMode::Generic
    }
}

pub(in super::super) fn is_filmly_user_agent(value: &str) -> bool {
    value.split_ascii_whitespace().next().is_some_and(|client| {
        client.starts_with("网易爆米花")
            || client.starts_with("%E7%BD%91%E6%98%93%E7%88%86%E7%B1%B3%E8%8A%B1")
            || client
                .get(.."Filmly/".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Filmly/"))
    })
}

pub(in super::super) async fn emby_image_at_index(
    headers: HeaderMap,
    method: Method,
    Path((item_id, image_type, image_index)): Path<(String, String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    RawQuery(raw_query): RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let Ok(image_index) = image_index.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let internal_item_id = emby_internal_id(&item_id);
    let display = emby_handlers::EmbyImageDisplayQuery::parse(raw_query.as_deref());
    let variant_intent = display.variant_intent();
    let filmly_compat = state.filmly_image_compat_mode == FilmlyImageCompatMode::Compat
        && is_filmly_image_request(&headers)
        && query.tag.is_none();
    let principal = match optional_emby_access_principal(&headers, &state, &query).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let filmly_branch = filmly_compat && principal.is_none();
    let diagnostics = emby_image_diag::EmbyImageDiagnostics::for_request(
        &headers,
        &display,
        &image_type,
        query.tag.is_some(),
        emby_image_diag::EmbyImageAuthMode::for_request(principal.is_some(), filmly_branch),
    );
    if normalize_image_type(&image_type) == Some("POSTER")
        && let Some(response) = serve_emby_library_cover(
            &state,
            principal,
            query.tag.as_deref(),
            &headers,
            &method,
            &item_id,
            image_index,
        )
        .await
    {
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    if (principal.is_some() || query.tag.is_some())
        && let Some(response) = serve_emby_person_item_image(
            &state,
            &headers,
            &method,
            &item_id,
            &image_type,
            image_index,
            query.tag.as_deref(),
        )
        .await
    {
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    let images = state.images();
    if filmly_branch {
        let response = serve_filmly_compat_image(
            images,
            &headers,
            &method,
            &internal_item_id,
            &image_type,
            image_index,
        )
        .await;
        return record_served_image(&diagnostics, ServedImage::uncached(response));
    }
    let served = match principal {
        Some(principal) => {
            serve_image(
                images,
                state.image_variants(),
                principal,
                &headers,
                &method,
                ServeImageTarget {
                    item_id: &internal_item_id,
                    image_type: &image_type,
                    image_index,
                },
                variant_intent,
            )
            .await
        }
        None => {
            serve_tagged_image(
                images,
                state.image_variants(),
                &headers,
                &method,
                ServeTaggedImageTarget {
                    item_id: &internal_item_id,
                    image_type: &image_type,
                    image_index,
                    tag: query.tag.as_deref(),
                },
                variant_intent,
            )
            .await
        }
    };
    record_served_image(&diagnostics, served)
}

async fn optional_emby_access_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
    query: &EmbyTokenQuery,
) -> Result<Option<AccessPrincipal>, StatusCode> {
    let has_credentials = emby_token_from_headers(headers).is_some() || query.api_key.is_some();
    match require_emby_principal_with_query(headers, state, query).await {
        Ok(auth_principal) => emby_access_principal(&auth_principal, None).map(Some),
        Err(StatusCode::UNAUTHORIZED) if !has_credentials => Ok(None),
        Err(status) => Err(status),
    }
}

pub(in super::super) async fn serve_emby_person_item_image(
    state: &ReadyAppState,
    headers: &HeaderMap,
    method: &Method,
    item_id: &str,
    image_type: &str,
    image_index: i64,
    tag: Option<&str>,
) -> Option<Response> {
    if image_index != 0 || normalize_image_type(image_type) != Some("POSTER") {
        return None;
    }
    let expected_tag = emby_person_image_tag(item_id);
    match tag.filter(|tag| !tag.is_empty()) {
        Some(tag) if tag != expected_tag => return None,
        _ => {}
    }
    let people = state.people();
    let image = match people.profile_image_for_emby_name_or_id(item_id).await {
        Ok(Some(image)) => image,
        Ok(None) | Err(PeopleError::InvalidComponent(_)) => return None,
        Err(_) => return Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
    };
    Some(
        serve_image_file(
            &image.path,
            image.content_type,
            image.content_length,
            &format!("\"{expected_tag}\""),
            headers,
            method,
        )
        .await,
    )
}

pub(in super::super) async fn emby_update_person_or_library_image(
    headers: HeaderMap,
    Path((item_id, image_type)): Path<(String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    update_emby_person_or_library_image(headers, item_id, image_type, None, query, state, body)
        .await
}

/// `POST /Items/{item_id}/Images/{image_type}/{image_index}`: the indexed spelling of the image
/// upload route.
///
/// Emby clients append `/0` to the same upload endpoint. The index is validated before the shared
/// handler runs: single-slot types only have index 0 (so `Primary/1` is a missing image, 404),
/// while fanart accepts `0..=MAX_MANUAL_IMAGE_INDEX` and replaces that slot in place instead of
/// appending. Malformed and negative indices are rejected as 400.
pub(in super::super) async fn emby_update_person_or_library_image_at_index(
    headers: HeaderMap,
    Path((item_id, image_type, image_index)): Path<(String, String, String)>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let Ok(image_index) = image_index.trim().parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if let Err(status) = validate_emby_image_upload_index(&image_type, image_index) {
        return status.into_response();
    }
    update_emby_person_or_library_image(
        headers,
        item_id,
        image_type,
        Some(image_index),
        query,
        state,
        body,
    )
    .await
}

fn validate_emby_image_upload_index(image_type: &str, image_index: i64) -> Result<(), StatusCode> {
    if image_index < 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    match normalize_image_type(image_type) {
        Some("FANART") if image_index > crate::application::images::MAX_MANUAL_IMAGE_INDEX => {
            Err(StatusCode::BAD_REQUEST)
        }
        Some("FANART") => Ok(()),
        // Every other image type has a single slot at index 0, so an out-of-range index names no
        // image; GET on the same path answers the same way.
        _ if image_index > 0 => Err(StatusCode::NOT_FOUND),
        _ => Ok(()),
    }
}

async fn update_emby_person_or_library_image(
    headers: HeaderMap,
    item_id: String,
    image_type: String,
    target_index: Option<i64>,
    query: EmbyTokenQuery,
    state: ReadyAppState,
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
    let image_type = image_type.trim();
    let mapped_type = normalize_image_type(image_type);
    let internal_item_id = emby_internal_id(&item_id);
    if let Ok(library_id) = internal_item_id.parse::<crate::domain::ids::LibraryId>()
        && state
            .catalog()
            .find_library(&library_id.to_string())
            .await
            .ok()
            .flatten()
            .is_some()
    {
        // A library holds exactly one cover, so the POSTER contract stays stricter than the media
        // item one. This branch only accepts a raw image body whose Content-Type names the image
        // format (the Web admin uploads through `PUT /api/v1/admin/libraries/{library_id}/cover`,
        // which Base64-encodes client-side); Base64 text is decoded only on the media item branch.
        // The 413 below reflects `TooLarge`; other cover validation failures stay 400.
        if mapped_type != Some("POSTER") {
            return StatusCode::NOT_FOUND.into_response();
        }
        if !auth_principal.can_manage_server() {
            return StatusCode::FORBIDDEN.into_response();
        }
        let covers = state.library_covers();
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        return match covers.store(library_id, content_type, &body).await {
            Ok(_) => StatusCode::NO_CONTENT.into_response(),
            Err(
                LibraryCoverError::UnsupportedContentType(_)
                | LibraryCoverError::InvalidContent { .. },
            ) => StatusCode::BAD_REQUEST.into_response(),
            // The route admits Base64-expanded bodies, so the decoded cover size is enforced here.
            Err(LibraryCoverError::TooLarge { .. }) => {
                StatusCode::PAYLOAD_TOO_LARGE.into_response()
            }
            Err(LibraryCoverError::LibraryNotFound) => StatusCode::NOT_FOUND.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    let access = state.access();
    let library_ids = match access.accessible_library_ids(principal).await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let people = state.people();
    // Actor portraits are POSTER-only; other image types fall through to the media item branch
    // (or 404 when the id is not an item) instead of hijacking a person record.
    let person = if mapped_type == Some("POSTER") {
        match people.find_person(&library_ids, "Actor", &item_id).await {
            Ok(person) => person,
            Err(PeopleError::InvalidComponent(_)) => None,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    if let Some(person) = person {
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        return match people
            .update_person_image(
                &item_id,
                &person.name,
                person.provider.as_deref(),
                content_type,
                &body,
            )
            .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(PeopleError::InvalidComponent(_) | PeopleError::InvalidImage(_)) => {
                StatusCode::BAD_REQUEST.into_response()
            }
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    // Not a library cover and not a known person: treat the id as a media item so Emby clients can
    // replace Primary/Backdrop/Logo/... artwork with a local file, raw bytes or Base64 text.
    if internal_item_id
        .parse::<crate::domain::ids::ItemId>()
        .is_err()
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(mapped_type) = mapped_type else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(images) = state.image_writes() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (content_type, image_bytes) = match decode_emby_item_image_body(&body) {
        Ok(value) => value,
        Err(status) => return status.into_response(),
    };
    match images
        .upload_item_image_with_index(
            &internal_item_id,
            mapped_type,
            target_index,
            content_type,
            &image_bytes,
        )
        .await
    {
        Ok(report) => {
            record_audit_event(
                &state,
                &headers,
                "IMAGE_UPLOADED",
                Some("item_image"),
                Some(&report.id),
                &json!({
                    "itemId": internal_item_id,
                    "imageType": report.image_type,
                    "source": "emby_item_image_upload",
                })
                .to_string(),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => emby_item_image_write_error(error),
    }
}

/// Decodes an Emby image upload body: raw image bytes or a Base64 text body.
///
/// Official clients use both spellings for `POST /Items/{Id}/Images/{Type}`. The returned content
/// type is detected from the pixels rather than trusted from the request, so a Base64 body sent
/// with `Content-Type: text/plain` (or a stale image type) still maps to the stored format.
fn decode_emby_item_image_body(body: &Bytes) -> Result<(&'static str, Vec<u8>), StatusCode> {
    if let Some(content_type) = emby_image_content_type(body) {
        return Ok((content_type, body.to_vec()));
    }
    let compact = body
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect::<Vec<_>>();
    let decoded = BASE64
        .decode(compact)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let content_type = emby_image_content_type(&decoded).ok_or(StatusCode::BAD_REQUEST)?;
    Ok((content_type, decoded))
}

fn emby_image_content_type(bytes: &[u8]) -> Option<&'static str> {
    crate::domain::image::SupportedImageFormat::sniff_magic(bytes)
        .map(crate::domain::image::SupportedImageFormat::content_type)
}

/// Emby status codes for a failed item image write: the same mapping the remote image download
/// and image delete endpoints use, without leaking Lux error DTOs into the Emby protocol.
fn emby_item_image_write_error(error: ImageWriteError) -> Response {
    let status = match error {
        ImageWriteError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        ImageWriteError::ItemNotFound => StatusCode::NOT_FOUND,
        ImageWriteError::InvalidImageType(_)
        | ImageWriteError::InvalidUrl(_)
        | ImageWriteError::UnsupportedContentType { .. }
        | ImageWriteError::InvalidContent { .. } => StatusCode::BAD_REQUEST,
        ImageWriteError::InvalidConfiguration(_) | ImageWriteError::ConcurrentModification(_) => {
            StatusCode::CONFLICT
        }
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    status.into_response()
}

pub(in super::super) struct ServeImageTarget<'a> {
    pub item_id: &'a str,
    pub image_type: &'a str,
    pub image_index: i64,
}

/// One served image response plus the variant decision the Emby diagnostic log reports.
///
/// `selection` stays `None` when the request ended without an image (401/404/403/503): no stored
/// bytes were served in that case, so there is no original-image reason to report.
pub(in super::super) struct ServedImage {
    pub response: Response,
    pub selection: Option<ImageVariantSelection>,
}

/// Whether a response from a path that never consults the variant cache actually carries an image.
///
/// Error answers (401/403/404/5xx) resolved no image at all, so the diagnostic must stay silent;
/// 2xx and 304 carry the stored bytes or their validator.
pub(super) fn response_carries_image(status: StatusCode) -> bool {
    status.is_success() || status == StatusCode::NOT_MODIFIED
}

impl ServedImage {
    /// Response from a path that never consults the variant cache (library cover, person image,
    /// Filmly compatibility). It reports the stored original only when it really served one.
    fn uncached(response: Response) -> Self {
        let selection = response_carries_image(response.status()).then_some(
            ImageVariantSelection::Original(OriginalImageReason::VariantUnavailable),
        );
        Self {
            response,
            selection,
        }
    }

    fn status(response: Response) -> Self {
        Self {
            response,
            selection: None,
        }
    }

    fn variant(response: Response, width: u32) -> Self {
        Self {
            response,
            selection: Some(ImageVariantSelection::Variant(width)),
        }
    }
}

pub(in super::super) async fn serve_image(
    images: &ImageService,
    variants: &Arc<ImageVariantService>,
    principal: AccessPrincipal,
    headers: &HeaderMap,
    method: &Method,
    target: ServeImageTarget<'_>,
    intent: ImageVariantIntent,
) -> ServedImage {
    let ServeImageTarget {
        item_id,
        image_type,
        image_index,
    } = target;
    let Some(image_type) = normalize_image_type(image_type) else {
        return ServedImage::status(StatusCode::NOT_FOUND.into_response());
    };
    let image = match images
        .resolve(principal, item_id, image_type, image_index)
        .await
    {
        Ok(Some(image)) => image,
        Ok(None) if image_type == "POSTER" => match images
            .resolve(principal, item_id, "THUMB", image_index)
            .await
        {
            Ok(Some(image)) => image,
            Ok(None) => return ServedImage::status(StatusCode::NOT_FOUND.into_response()),
            Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
                return ServedImage::status(StatusCode::FORBIDDEN.into_response());
            }
            Err(ImageError::Io { .. }) => {
                return ServedImage::status(StatusCode::NOT_FOUND.into_response());
            }
            Err(ImageError::Storage(_)) => {
                return ServedImage::status(StatusCode::SERVICE_UNAVAILABLE.into_response());
            }
        },
        Ok(None) => return ServedImage::status(StatusCode::NOT_FOUND.into_response()),
        Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
            return ServedImage::status(StatusCode::FORBIDDEN.into_response());
        }
        Err(ImageError::Io { .. }) => {
            return ServedImage::status(StatusCode::NOT_FOUND.into_response());
        }
        Err(ImageError::Storage(_)) => {
            return ServedImage::status(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
    };
    let selection = match intent.selection(source_pixel_dimensions(&image)) {
        ImageVariantSelection::Variant(width) => {
            match variants.resolve_variant(item_id, &image, width).await {
                Some(variant) => {
                    if let Some(response) = serve_variant_file(&variant, headers, method).await {
                        return ServedImage::variant(response, width);
                    }
                    ImageVariantSelection::Original(OriginalImageReason::VariantUnavailable)
                }
                None => ImageVariantSelection::Original(OriginalImageReason::VariantUnavailable),
            }
        }
        original => original,
    };
    ServedImage {
        response: serve_image_file(
            &image.path,
            image.content_type,
            image.content_length,
            &image.etag,
            headers,
            method,
        )
        .await,
        selection: Some(selection),
    }
}

/// Emits the one diagnostic event for a served image and returns the response untouched.
fn record_served_image(
    diagnostics: &emby_image_diag::EmbyImageDiagnostics,
    served: ServedImage,
) -> Response {
    if let Some(selection) = served.selection {
        diagnostics.record(selection);
    }
    served.response
}

pub(in super::super) struct ServeTaggedImageTarget<'a> {
    pub item_id: &'a str,
    pub image_type: &'a str,
    pub image_index: i64,
    pub tag: Option<&'a str>,
}

pub(in super::super) async fn serve_tagged_image(
    images: &ImageService,
    variants: &Arc<ImageVariantService>,
    headers: &HeaderMap,
    method: &Method,
    target: ServeTaggedImageTarget<'_>,
    intent: ImageVariantIntent,
) -> ServedImage {
    let ServeTaggedImageTarget {
        item_id,
        image_type,
        image_index,
        tag,
    } = target;
    let Some(tag) = tag.filter(|tag| !tag.is_empty()) else {
        return ServedImage::status(StatusCode::UNAUTHORIZED.into_response());
    };
    let Some(image_type) = normalize_image_type(image_type) else {
        return ServedImage::status(StatusCode::NOT_FOUND.into_response());
    };
    let image = match images
        .resolve_tagged(item_id, image_type, image_index, tag)
        .await
    {
        Ok(Some(image)) => image,
        Ok(None) if image_type == "POSTER" => match images
            .resolve_tagged(item_id, "THUMB", image_index, tag)
            .await
        {
            Ok(Some(image)) => image,
            Ok(None) => return ServedImage::status(StatusCode::UNAUTHORIZED.into_response()),
            Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
                return ServedImage::status(StatusCode::FORBIDDEN.into_response());
            }
            Err(ImageError::Io { .. }) => {
                return ServedImage::status(StatusCode::NOT_FOUND.into_response());
            }
            Err(ImageError::Storage(_)) => {
                return ServedImage::status(StatusCode::SERVICE_UNAVAILABLE.into_response());
            }
        },
        Ok(None) => return ServedImage::status(StatusCode::UNAUTHORIZED.into_response()),
        Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
            return ServedImage::status(StatusCode::FORBIDDEN.into_response());
        }
        Err(ImageError::Io { .. }) => {
            return ServedImage::status(StatusCode::NOT_FOUND.into_response());
        }
        Err(ImageError::Storage(_)) => {
            return ServedImage::status(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
    };
    let selection = match intent.selection(source_pixel_dimensions(&image)) {
        ImageVariantSelection::Variant(width) => {
            match variants.resolve_variant(item_id, &image, width).await {
                Some(variant) => {
                    if let Some(response) = serve_variant_file(&variant, headers, method).await {
                        return ServedImage::variant(response, width);
                    }
                    ImageVariantSelection::Original(OriginalImageReason::VariantUnavailable)
                }
                None => ImageVariantSelection::Original(OriginalImageReason::VariantUnavailable),
            }
        }
        original => original,
    };
    ServedImage {
        response: serve_image_file(
            &image.path,
            image.content_type,
            image.content_length,
            &image.etag,
            headers,
            method,
        )
        .await,
        selection: Some(selection),
    }
}

pub(in super::super) async fn serve_filmly_compat_image(
    images: &ImageService,
    headers: &HeaderMap,
    method: &Method,
    item_id: &str,
    image_type: &str,
    image_index: i64,
) -> Response {
    let Some(image_type) = normalize_image_type(image_type) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let image = match images
        .resolve_filmly_compat(item_id, image_type, image_index)
        .await
    {
        Ok(Some(image)) => image,
        Ok(None) if image_type == "POSTER" => match images
            .resolve_filmly_compat(item_id, "THUMB", image_index)
            .await
        {
            Ok(Some(image)) => image,
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
                return StatusCode::FORBIDDEN.into_response();
            }
            Err(ImageError::Io { .. }) => return StatusCode::NOT_FOUND.into_response(),
            Err(ImageError::Storage(_)) => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(ImageError::Forbidden | ImageError::TooLarge { .. }) => {
            return StatusCode::FORBIDDEN.into_response();
        }
        Err(ImageError::Io { .. }) => return StatusCode::NOT_FOUND.into_response(),
        Err(ImageError::Storage(_)) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    serve_image_file(
        &image.path,
        image.content_type,
        image.content_length,
        &image.etag,
        headers,
        method,
    )
    .await
}

pub(in super::super) async fn serve_emby_library_cover(
    state: &ReadyAppState,
    principal: Option<AccessPrincipal>,
    capability_tag: Option<&str>,
    headers: &HeaderMap,
    method: &Method,
    library_id: &str,
    image_index: i64,
) -> Option<Response> {
    let library_id = emby_internal_id(library_id)
        .parse::<crate::domain::ids::LibraryId>()
        .ok()?;
    let covers = state.library_covers();
    let cover = match covers.resolve(library_id).await {
        Ok(Some(cover)) => cover,
        Ok(None) => return None,
        Err(LibraryCoverError::Storage(_)) => {
            return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        Err(_) => return Some(StatusCode::NOT_FOUND.into_response()),
    };
    if image_index != 0 {
        return Some(StatusCode::NOT_FOUND.into_response());
    }
    if let Some(capability_tag) = capability_tag {
        if cover.etag.trim_matches('"') != capability_tag {
            return None;
        }
    } else {
        let principal = principal?;
        let access = state.access();
        match access
            .can_view_library(principal, &library_id.to_string())
            .await
        {
            Ok(true) => {}
            Ok(false) => return Some(StatusCode::NOT_FOUND.into_response()),
            Err(_) => return Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
        }
    }
    Some(
        serve_image_file(
            &cover.path,
            &cover.content_type,
            cover.content_length,
            &cover.etag,
            headers,
            method,
        )
        .await,
    )
}

/// ETag comparison per RFC 9110 §13.1.2: the `If-None-Match` list is weak-comparison based, so
/// `W/"x"` matches `"x"`, and `*` matches any current representation.
pub(in super::super) fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    if_none_match_value_matches(value, etag)
}

pub(in super::super) fn if_none_match_value_matches(value: &str, etag: &str) -> bool {
    let expected = strip_weak_prefix(etag.trim());
    value
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || strip_weak_prefix(candidate) == expected)
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

pub(in super::super) async fn serve_image_file(
    path: &FsPath,
    content_type: &str,
    content_length: u64,
    etag: &str,
    headers: &HeaderMap,
    method: &Method,
) -> Response {
    if if_none_match_matches(headers, etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("ETag", etag)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let Ok(file) = tokio::fs::File::open(path).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        crate::api::buffered_reader_body(
            file,
            content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Content-Length", content_length)
        .header("ETag", etag)
        .header("Cache-Control", "private, max-age=3600")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_variant_file(
    variant: &crate::application::image_variants::VariantFile,
    headers: &HeaderMap,
    method: &Method,
) -> Option<Response> {
    if if_none_match_matches(headers, &variant.etag) {
        return Some(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("ETag", &variant.etag)
                .header("Cache-Control", "private, max-age=31536000, immutable")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        );
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        // A concurrent startup scan or LRU eviction can delete the cache file
        // between resolution and opening it; fall back to the original image.
        let Ok(file) = tokio::fs::File::open(&variant.path).await else {
            return None;
        };
        crate::api::buffered_reader_body(
            file,
            variant.content_length,
            crate::api::ASSET_STREAM_BUFFER_BYTES,
        )
    };
    Some(
        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "image/jpeg")
            .header("Content-Length", variant.content_length)
            .header("ETag", &variant.etag)
            .header("Cache-Control", "private, max-age=31536000, immutable")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    )
}
