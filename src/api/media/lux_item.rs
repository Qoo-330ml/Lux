use super::*;

pub(in super::super) async fn lux_get_item(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let catalog = state.catalog();
    let database = state.database();
    match catalog.find_item(principal, &item_id).await {
        Ok(Some(item)) => {
            match load_lux_item_detail(&state, database, &item, &user.id.to_string()).await {
                Ok(mut detail) => {
                    // The local path is authorized by the same item ACL that gated the lookup
                    // above; it is never logged and is absent from list/search payloads.
                    let Ok(path) = catalog.item_local_file_path(&item).await else {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    };
                    if let Value::Object(object) = &mut detail.body {
                        object.insert("path".to_owned(), json!(path));
                    }
                    Json(detail.body).into_response()
                }
                Err(()) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(None) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
        Err(CatalogError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
        // The catalog already maps inaccessible items to `Ok(None)`; treat any leak the same
        // way rather than aborting the request.
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
    }
}

/// Page bounds of the native Lux similar-items route: 50 items by default, at most 1000 per
/// page, with a separate 1-based `page` parameter. The candidate pool itself stays bounded at
/// 10 source genres x 200 candidates; paging reaches the rest of it instead of raising `limit`.
pub(super) const LUX_SIMILAR_DEFAULT_LIMIT: i64 = 50;
pub(super) const LUX_SIMILAR_MAX_LIMIT: i64 = 1_000;

#[derive(Deserialize, Default)]
pub(in super::super) struct LuxSimilarQuery {
    /// Read as a raw string so an explicit empty value (`?limit=`) means "not provided" instead of
    /// a deserialization error; non-integers still answer 400. Like the other Lux list endpoints a
    /// page size must be positive, hence `0` is rejected together with negatives and values above
    /// the cap.
    #[serde(default)]
    limit: Option<String>,
    /// Accepted as an alias for `limit` (the Web client sends `pageSize`); when both are present
    /// they must agree, otherwise the request answers 400.
    #[serde(rename = "pageSize", alias = "page_size", default)]
    page_size: Option<String>,
    /// 1-based page; an empty value is treated as absent (page 1). The offset is `(page - 1) *
    /// limit`, computed with `checked_mul` so an absurd page answers 400 instead of overflowing.
    #[serde(default)]
    page: Option<String>,
}

fn optional_similar_page_size(raw: Option<&str>) -> Result<Option<i64>, &'static str> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<i64>()
        .map(Some)
        .map_err(|_| "相似条目分页参数无效")
}

/// Resolves the page size from `limit` and its `pageSize` alias. Empty values are absent; if both
/// are present they must agree. The bounds stay the single `limit` contract (50 default, 1-1000);
/// `pageSize` adds no separate 1-100 rule.
pub(super) fn lux_similar_limit(
    limit: Option<&str>,
    page_size: Option<&str>,
) -> Result<i64, &'static str> {
    let limit = optional_similar_page_size(limit)?;
    let page_size = optional_similar_page_size(page_size)?;
    let limit = match (limit, page_size) {
        (Some(limit), Some(page_size)) if limit != page_size => {
            return Err("相似条目分页参数无效");
        }
        (Some(limit), _) => limit,
        (None, Some(page_size)) => page_size,
        (None, None) => LUX_SIMILAR_DEFAULT_LIMIT,
    };
    if !(1..=LUX_SIMILAR_MAX_LIMIT).contains(&limit) {
        return Err("相似条目分页参数无效");
    }
    Ok(limit)
}

pub(super) fn lux_similar_page(raw: Option<&str>) -> Result<i64, &'static str> {
    let Some(raw) = raw else {
        return Ok(1);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(1);
    }
    let page = raw.parse::<i64>().map_err(|_| "相似条目分页参数无效")?;
    if page < 1 {
        return Err("相似条目分页参数无效");
    }
    Ok(page)
}

/// Authoritative similar-items lookup shared by the native Lux route and the Emby compatibility
/// adapter. `CatalogService::list_similar_items` owns the ranking, the ACL and content-restriction
/// filtering, the bounded candidate pool and `total`; neither protocol re-implements that query.
///
/// `None` means the item does not exist or the principal cannot see it, exactly like
/// `GET /api/v1/items/{item_id}`.
pub(in super::super) async fn similar_items_page(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
    offset: i64,
    limit: i64,
) -> Result<Option<CatalogPage>, CatalogError> {
    state
        .catalog()
        .list_similar_items(principal, item_id, offset, limit)
        .await
}

/// `GET /api/v1/items/{item_id}/similar?limit=50&page=1`.
///
/// The response uses the regular Lux list envelope `{items,page,pageSize,hasNext,total}` and the
/// Lux item DTO, never the Emby one. `page` is the requested 1-based page and `pageSize` is the
/// effective `limit`; `total` is the bounded candidate-pool count returned by the shared service
/// (at most 10 source genres x 200 candidates, i.e. 2000). `offset = (page - 1) * limit` is
/// applied after the bounded union has been ranked, and `hasNext` uses the standard
/// `offset + items.len() < total` rule. An offset past the pool answers 200 with an empty page.
/// The endpoint accepts `limit` (or its alias `pageSize`) and `page`; see `LuxSimilarQuery`.
pub(in super::super) async fn lux_get_similar(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxSimilarQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let limit = match lux_similar_limit(query.limit.as_deref(), query.page_size.as_deref()) {
        Ok(limit) => limit,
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
    let page_number = match lux_similar_page(query.page.as_deref()) {
        Ok(page) => page,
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
    let Some(offset) = page_number
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(limit))
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "相似条目分页参数无效",
        )
        .into_response();
    };
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let database = state.database();
    match similar_items_page(&state, principal, &item_id, offset, limit).await {
        Ok(Some(page)) => {
            match lux_catalog_page_json_for_user(database, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => api_error(
                    &headers,
                    StatusCode::SERVICE_UNAVAILABLE,
                    lux::ApiErrorCode::DatabaseUnavailable,
                    "数据库暂时不可用",
                )
                .into_response(),
            }
        }
        Ok(None) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
        Err(CatalogError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体条目不存在",
        )
        .into_response(),
    }
}

/// One distinct tag of `GET /api/v1/tags`.
///
/// Only the display name is public: the storage projection also carries the `name_key` and the
/// visible item count, and neither is part of the contract.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
pub(in super::super) struct LuxTag {
    pub(in super::super) name: String,
}

/// Body of `GET /api/v1/tags`.
///
/// The pagination field names follow the other `/api/v1` lists (`page`, `pageSize`, `total`); the
/// collection is `tags` because the endpoint returns tags rather than catalog items.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxTagsResponse {
    pub(in super::super) tags: Vec<LuxTag>,
    pub(in super::super) page: i64,
    pub(in super::super) page_size: i64,
    pub(in super::super) total: i64,
}

/// Page bounds of the native Lux tags route: 50 tags by default, at most 1000 per page.
const LUX_TAGS_DEFAULT_PAGE_SIZE: i64 = 50;

/// Single-valued query parameters of `GET /api/v1/tags`.
///
/// `page`, `pageSize` and `libraryId` are parsed from the raw query string rather than through
/// axum's `Query` extractor, so a repeated parameter answers the regular `400 INVALID_REQUEST`
/// JSON envelope instead of a plain-text extractor rejection. `itemType` is the one multi-valued
/// parameter and is collected separately by [`lux_tags_item_types`].
#[derive(Default)]
pub(in super::super) struct LuxTagsQuery {
    /// 1-based page; an empty value is treated as absent (page 1).
    page: Option<String>,
    page_size: Option<String>,
    /// Restricts the list to one library; empty means every visible library.
    library_id: Option<String>,
}

impl LuxTagsQuery {
    /// Parses the raw query and rejects a single-valued parameter that appears more than once.
    fn parse(raw_query: &RawQuery) -> Result<Self, &'static str> {
        let mut query = Self::default();
        let Some(raw) = raw_query.0.as_deref() else {
            return Ok(query);
        };
        for (name, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            let slot = match name.as_ref() {
                "page" => &mut query.page,
                "pageSize" => &mut query.page_size,
                "libraryId" => &mut query.library_id,
                // `itemType` may repeat and unknown parameters are ignored, like the other Lux
                // list endpoints.
                _ => continue,
            };
            if slot.is_some() {
                return Err("标签查询参数重复");
            }
            *slot = Some(value.into_owned());
        }
        Ok(query)
    }
}

fn lux_tags_page_size(raw: Option<&str>) -> Result<i64, &'static str> {
    let Some(raw) = raw else {
        return Ok(LUX_TAGS_DEFAULT_PAGE_SIZE);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(LUX_TAGS_DEFAULT_PAGE_SIZE);
    }
    let page_size = raw.parse::<i64>().map_err(|_| "标签分页参数无效")?;
    // The service clamps an oversized limit; the route rejects it instead, so a client cannot
    // believe it received 1000 tags while asking for more.
    if !(1..=crate::application::catalog::TAGS_MAX_PAGE_LIMIT).contains(&page_size) {
        return Err("标签分页参数无效");
    }
    Ok(page_size)
}

fn lux_tags_page(raw: Option<&str>) -> Result<i64, &'static str> {
    let Some(raw) = raw else {
        return Ok(1);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(1);
    }
    let page = raw.parse::<i64>().map_err(|_| "标签分页参数无效")?;
    if page < 1 {
        return Err("标签分页参数无效");
    }
    Ok(page)
}

/// Canonicalizes the optional `libraryId`. A malformed value is answered as not found (never as a
/// 400), because the contract only distinguishes "not visible" from "visible".
fn lux_tags_library_id(raw: Option<&str>) -> Result<Option<String>, ()> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<crate::domain::ids::LibraryId>()
        .map(|id| Some(id.to_string()))
        .map_err(|_| ())
}

/// Collects every `itemType` value, so the parameter may repeat (`itemType=A&itemType=B`) or use
/// commas (`itemType=A,B`), then applies the same normalization as
/// `/api/v1/libraries/{library_id}/items`: names are case-insensitive, unknown values are ignored,
/// an empty value means every type and an all-unknown value matches no rows.
fn lux_tags_item_types(raw_query: &RawQuery) -> Vec<String> {
    let mut values = Vec::new();
    if let Some(query) = raw_query.0.as_deref() {
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if name == "itemType" {
                values.push(value.into_owned());
            }
        }
    }
    emby_item_types_from_value(Some(values.join(",").as_str()))
}

/// `GET /api/v1/tags?libraryId=...&itemType=...&page=1&pageSize=50`.
///
/// Returns the distinct tags of the items the caller can see, ordered by the case-insensitive
/// name key, so `Star Wars` and `star wars` are one entry. `CatalogService::list_tags` owns the
/// library ACL, the content restrictions, the projection query and the total; the handler only
/// parses the query, converts `page` into an offset and maps the storage rows to the Lux DTO.
///
/// An unknown or inaccessible `libraryId` answers 404. Invalid pagination answers 400, and an
/// oversized `pageSize` is rejected instead of being clamped. A repeated `page`, `pageSize` or
/// `libraryId` also answers 400 with the same envelope, while `itemType` may repeat.
pub(in super::super) async fn lux_list_tags(
    headers: HeaderMap,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let query = match LuxTagsQuery::parse(&raw_query) {
        Ok(query) => query,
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
    let page_size = match lux_tags_page_size(query.page_size.as_deref()) {
        Ok(page_size) => page_size,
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
    let page = match lux_tags_page(query.page.as_deref()) {
        Ok(page) => page,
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
    let Some(offset) = page
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(page_size))
    else {
        return api_error(
            &headers,
            StatusCode::BAD_REQUEST,
            lux::ApiErrorCode::InvalidRequest,
            "标签分页参数无效",
        )
        .into_response();
    };
    let library_id = match lux_tags_library_id(query.library_id.as_deref()) {
        Ok(library_id) => library_id,
        Err(()) => {
            return api_error(
                &headers,
                StatusCode::NOT_FOUND,
                lux::ApiErrorCode::NotFound,
                "媒体库不存在或不可访问",
            )
            .into_response();
        }
    };
    let item_types = lux_tags_item_types(&raw_query);
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    match state
        .catalog()
        .list_tags(
            principal,
            library_id.as_deref(),
            &item_types,
            offset,
            page_size,
        )
        .await
    {
        Ok((tags, total)) => Json(LuxTagsResponse {
            tags: tags
                .into_iter()
                .map(|tag| LuxTag { name: tag.name })
                .collect(),
            page,
            page_size,
            total,
        })
        .into_response(),
        Err(CatalogError::Storage(_)) => api_error(
            &headers,
            StatusCode::SERVICE_UNAVAILABLE,
            lux::ApiErrorCode::DatabaseUnavailable,
            "数据库暂时不可用",
        )
        .into_response(),
        // Unknown, disabled, inaccessible and malformed library ids all look the same, so the
        // response never reveals whether a library exists.
        Err(CatalogError::LibraryNotFound | CatalogError::AccessDenied) => api_error(
            &headers,
            StatusCode::NOT_FOUND,
            lux::ApiErrorCode::NotFound,
            "媒体库不存在或不可访问",
        )
        .into_response(),
    }
}

pub(in super::super) struct LuxItemDetail {
    pub(in super::super) body: Value,
    pub(in super::super) user_state: Option<crate::storage::StoredUserItemState>,
}

pub(in super::super) async fn load_lux_item_detail(
    state: &ReadyAppState,
    database: &Database,
    item: &CatalogItem,
    user_id: &str,
) -> Result<LuxItemDetail, ()> {
    let (metadata_pending, local_metadata_pending, user_state, actors, nfo) = tokio::try_join!(
        async {
            database
                .list_pending_metadata_item_ids(std::slice::from_ref(&item.id))
                .await
                .map(|item_ids| item_ids.contains(&item.id))
                .map_err(|_| ())
        },
        async {
            database
                .list_pending_local_metadata_item_ids(std::slice::from_ref(&item.id))
                .await
                .map(|item_ids| item_ids.contains(&item.id))
                .map_err(|_| ())
        },
        async {
            database
                .find_user_item_state(user_id, &item.id)
                .await
                .map_err(|_| ())
        },
        async {
            let actors = {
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
            };
            Ok::<_, ()>(actors)
        },
        async {
            let nfo = {
                let local_nfo = state.local_nfo();
                match local_nfo.read_item(&item.id).await {
                    Ok(nfo) => nfo,
                    Err(error) => {
                        tracing::warn!(
                            item_id = %item.id,
                            %error,
                            "derived local NFO cache is unavailable; returning partial item detail"
                        );
                        None
                    }
                }
            };
            Ok::<_, ()>(nfo)
        },
    )
    .map_err(|_| ())?;
    let mut body = lux_catalog_item_json_with_user_state(item, user_state.as_ref());
    if let Value::Object(object) = &mut body {
        object.insert("addedAt".to_owned(), json!(item.added_at));
        object.insert("actors".to_owned(), json!(actors));
        object.insert("nfo".to_owned(), json!(nfo));
        object.insert("metadataPending".to_owned(), json!(metadata_pending));
        object.insert(
            "localMetadataPending".to_owned(),
            json!(local_metadata_pending),
        );
        if let Some(nfo) = nfo.as_ref() {
            apply_local_nfo_details(object, nfo);
        }
    }
    Ok(LuxItemDetail { body, user_state })
}

pub(in super::super) async fn lux_get_metadata(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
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
    let database = state.database();
    match database.find_media_item_metadata(&item_id).await {
        Ok(Some(metadata)) => Json(metadata_json(
            &metadata.title,
            metadata.original_title.as_deref(),
            metadata.overview.as_deref(),
            metadata.production_year,
            metadata.locked_fields_json.as_deref(),
        ))
        .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn lux_update_metadata(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateItemMetadataRequest>,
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
    let writes = state.metadata_writes();
    match writes
        .write_item_metadata(
            &item_id,
            MetadataWriteRequest {
                title: request.title,
                original_title: request.original_title,
                overview: request.overview,
                production_year: request.production_year,
                locked_fields: request.locked_fields.into_iter().collect(),
            },
        )
        .await
    {
        Ok(result) => {
            record_audit_event(
                &state,
                &headers,
                "METADATA_EDITED",
                Some("item"),
                Some(&item_id),
                "{}",
            )
            .await;
            let locked_fields_json =
                serde_json::to_string(&result.locked_fields).unwrap_or_else(|_| "[]".to_owned());
            Json(metadata_json(
                &result.title,
                result.original_title.as_deref(),
                result.overview.as_deref(),
                result.production_year.map(i64::from),
                Some(&locked_fields_json),
            ))
            .into_response()
        }
        Err(error) => metadata_write_error(&headers, error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct UpdateItemMetadataRequest {
    title: String,
    original_title: Option<String>,
    overview: Option<String>,
    production_year: Option<i32>,
    #[serde(default)]
    locked_fields: Vec<MetadataField>,
}

/// Item metadata (body of `GET`/`PATCH /api/v1/items/{item_id}/metadata`).
// Field order matters: `serde_json` runs without `preserve_order`, so the `json!`
// body this replaced emitted sorted keys, while `#[derive(Serialize)]` emits
// declaration order. Declaring the fields alphabetically keeps the response bytes
// identical - `lux_dto_tests` pins them.
#[derive(Serialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts-bindings",
    ts(export, export_to = "web/src/lib/api/generated/")
)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct ItemMetadata {
    pub(in super::super) locked_fields: Vec<MetadataField>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(in super::super) original_title: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(in super::super) overview: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub(in super::super) production_year: Option<i64>,
    pub(in super::super) title: String,
}

pub(in super::super) fn metadata_json(
    title: &str,
    original_title: Option<&str>,
    overview: Option<&str>,
    production_year: Option<i64>,
    locked_fields_json: Option<&str>,
) -> ItemMetadata {
    let locked_fields = locked_fields_json
        .and_then(|value| serde_json::from_str::<Vec<MetadataField>>(value).ok())
        .unwrap_or_default();
    ItemMetadata {
        locked_fields,
        original_title: original_title.map(str::to_owned),
        overview: overview.map(str::to_owned),
        production_year,
        title: title.to_owned(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxChildrenQuery {
    page: Option<i64>,
    page_size: Option<i64>,
    item_type: Option<String>,
    season_id: Option<String>,
}

pub(in super::super) async fn lux_get_children(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxChildrenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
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
    let catalog = state.catalog();
    let database = state.database();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let Some(parent) = (match catalog.find_item(principal, &item_id).await {
        Ok(parent) => parent,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let result = match parent.item_type.as_str() {
        "BOX_SET" => {
            catalog
                .list_collection_items(principal, &item_id, offset, limit)
                .await
        }
        "SERIES"
            if query
                .item_type
                .as_deref()
                .is_some_and(|item_type| item_type.eq_ignore_ascii_case("EPISODE"))
                || query.season_id.is_some() =>
        {
            catalog
                .list_series_episodes(
                    principal,
                    &item_id,
                    query.season_id.as_deref(),
                    offset,
                    limit,
                )
                .await
        }
        "SERIES" => {
            catalog
                .list_children(principal, &item_id, "SEASON", offset, limit)
                .await
        }
        _ => Ok(CatalogPage::new(Vec::new(), 0, offset, limit)),
    };
    match result {
        Ok(page) => {
            match lux_catalog_page_json_for_user(database, &user.id.to_string(), &page).await {
                Ok(body) => Json(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(in super::super) async fn lux_get_collection(
    headers: HeaderMap,
    Path(collection_id): Path<String>,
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
    let database = state.database();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    match catalog
        .find_global_collection_card(principal, &collection_id)
        .await
    {
        Ok(Some(card)) => {
            let collection_state = match database
                .find_user_item_state(&user.id.to_string(), &card.item.id)
                .await
            {
                Ok(state) => state,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let page = match catalog
                .list_global_collection_members(principal, &collection_id, offset, limit)
                .await
            {
                Ok(page) => page,
                Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
                    return StatusCode::NOT_FOUND.into_response();
                }
                Err(CatalogError::Storage(_)) => {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            };
            let member_items = page
                .members
                .iter()
                .map(|member| member.item.clone())
                .collect::<Vec<_>>();
            let values = match lux_catalog_items_json_for_user(
                database,
                &user.id.to_string(),
                &member_items,
            )
            .await
            {
                Ok(values) => values,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            let items = values
                .into_iter()
                .zip(&page.members)
                .map(|(mut value, member)| {
                    if let Value::Object(object) = &mut value {
                        object.insert(
                            "sources".to_owned(),
                            Value::Array(
                                member
                                    .sources
                                    .iter()
                                    .map(lux_global_collection_source_copy_json)
                                    .collect(),
                            ),
                        );
                        object.insert(
                            "preferredSourceItemId".to_owned(),
                            json!(member.preferred_source_item_id),
                        );
                        object.insert(
                            "preferredMediaSourceId".to_owned(),
                            json!(member.preferred_media_source_id),
                        );
                    }
                    value
                })
                .collect::<Vec<_>>();
            let mut collection_value =
                lux_catalog_item_json_with_user_state(&card.item, collection_state.as_ref());
            add_global_collection_card_fields(
                &mut collection_value,
                card.member_count,
                card.poster_item_id.as_deref(),
            );
            return Json(json!({
                "collection": collection_value,
                "items": items,
                "total": page.total,
                "page": page.offset / page.limit + 1,
                "pageSize": page.limit,
            }))
            .into_response();
        }
        Ok(None) => {}
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let Some(collection) = (match catalog.find_item(principal, &collection_id).await {
        Ok(collection) => collection,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if collection.item_type != "BOX_SET" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let collection_state = match database
        .find_user_item_state(&user.id.to_string(), &collection.id)
        .await
    {
        Ok(state) => state,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    match catalog
        .list_collection_items(principal, &collection_id, offset, limit)
        .await
    {
        Ok(page) => {
            let items =
                match lux_catalog_items_json_for_user(database, &user.id.to_string(), &page.items)
                    .await
                {
                    Ok(items) => items,
                    Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                };
            Json(json!({
                "collection": lux_catalog_item_json_with_user_state(&collection, collection_state.as_ref()),
                "items": items,
                "total": page.total,
                "page": page.offset / page.limit + 1,
                "pageSize": page.limit,
            }))
            .into_response()
        }
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxGlobalCollectionSourceRequest {
    source_item_id: String,
    #[serde(default)]
    media_source_id: Option<String>,
}

pub(in super::super) async fn lux_set_collection_source(
    headers: HeaderMap,
    Path((collection_id, work_item_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxGlobalCollectionSourceRequest>,
) -> Response {
    if let Err(response) = require_web_csrf(&headers, &state).await {
        return *response;
    }
    let user = match require_web_user(&headers, &state).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let catalog = state.catalog();
    match catalog
        .set_global_collection_source_preference(
            AccessPrincipal::new(user.id, user.is_admin),
            &collection_id,
            &work_item_id,
            &request.source_item_id,
            request.media_source_id.as_deref(),
        )
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(CatalogError::AccessDenied | CatalogError::LibraryNotFound) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(CatalogError::Storage(_)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
