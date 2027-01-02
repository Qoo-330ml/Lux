use serde::ser::SerializeSeq;

use super::*;

pub(in super::super) async fn lux_get_item(
    WebAuth(auth): WebAuth,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let user = auth.user;
    let client_ip = auth.client_ip.map(|ip| ip.to_string());
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if let Some(vid) = crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id) {
        let item = state
            .virtual_catalog()
            .get_lux_item_detail(principal, vid)
            .await
            .ok_or_else(|| ApiError::not_found(&headers, "媒体条目不存在"))?;
        return Ok(Json(item).into_response());
    }
    let catalog = state.catalog();
    let mut item = catalog
        .find_item(principal, &item_id)
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => ApiError::service_unavailable(&headers, "数据库暂时不可用"),
            // The catalog already maps inaccessible items to `Ok(None)`; treat any leak the same
            // way rather than aborting the request.
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => {
                ApiError::not_found(&headers, "媒体条目不存在")
            }
        })?
        .ok_or_else(|| ApiError::not_found(&headers, "媒体条目不存在"))?;
    let user_id = user.id.to_string();
    if let Some(hexgate) = state.hexgate() {
        crate::application::hexgate_bridges::enrich_item_cloud_subtitles(hexgate, &mut item).await;
        if let Some(default_strm) = item
            .media_sources
            .iter()
            .find(|s| s.is_default && s.source_kind.eq_ignore_ascii_case("STRM_URL"))
            .or_else(|| {
                item.media_sources
                    .iter()
                    .find(|s| s.source_kind.eq_ignore_ascii_case("STRM_URL"))
            })
            && let Some(external_url) = default_strm.external_url.as_deref()
        {
            crate::application::hexgate_bridges::schedule_detail_preheat_for_strm(
                hexgate,
                &item.id,
                external_url,
                &user_id,
                client_ip.as_deref().unwrap_or(""),
                client_user_agent(&headers).unwrap_or(""),
            );
        }
    }
    // The local path is authorized by the same item ACL that gated the lookup
    // above; it is never logged and is absent from list/search payloads.
    let (detail, path) = tokio::try_join!(
        async {
            load_lux_item_detail_data(&state, &item, &user_id)
                .await
                .map_err(|()| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .item_local_file_path(&item)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
    )?;
    let view = LuxItemDetailView::new(
        &item,
        detail.user_state.as_ref(),
        detail.metadata_pending,
        detail.local_metadata_pending,
        &detail.actors,
        detail.nfo.as_ref(),
    )
    .with_path(path.as_deref());
    Ok(Json(view).into_response())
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
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxSimilarQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let limit =
        lux_similar_limit(query.limit.as_deref(), query.page_size.as_deref()).api_err(&headers)?;
    let page_number = lux_similar_page(query.page.as_deref()).api_err(&headers)?;
    let offset = page_number
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(limit))
        .ok_or_else(|| ApiError::bad_request(&headers, "相似条目分页参数无效"))?;
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return Ok(Json(json!({
            "items": [],
            "page": page_number,
            "pageSize": limit,
            "total": 0,
            "hasNext": false,
        }))
        .into_response());
    }
    let page = similar_items_page(&state, principal, &item_id, offset, limit)
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => ApiError::service_unavailable(&headers, "数据库暂时不可用"),
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => {
                ApiError::not_found(&headers, "媒体条目不存在")
            }
        })?
        .ok_or_else(|| ApiError::not_found(&headers, "媒体条目不存在"))?;
    let response = lux_catalog_page_response_for_user(state.catalog(), &user.id.to_string(), &page)
        .await
        .map_err(|_| ApiError::service_unavailable(&headers, "数据库暂时不可用"))?;
    Ok(response)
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
    WebUser(user): WebUser,
    headers: HeaderMap,
    raw_query: RawQuery,
    State(state): State<ReadyAppState>,
) -> JsonResult<LuxTagsResponse> {
    let query = LuxTagsQuery::parse(&raw_query).api_err(&headers)?;
    let page_size = lux_tags_page_size(query.page_size.as_deref()).api_err(&headers)?;
    let page = lux_tags_page(query.page.as_deref()).api_err(&headers)?;
    let offset = page
        .checked_sub(1)
        .and_then(|pages| pages.checked_mul(page_size))
        .ok_or_else(|| ApiError::bad_request(&headers, "标签分页参数无效"))?;
    let library_id = lux_tags_library_id(query.library_id.as_deref())
        .map_err(|()| ApiError::not_found(&headers, "媒体库不存在或不可访问"))?;
    let item_types = lux_tags_item_types(&raw_query);
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let (tags, total) = state
        .catalog()
        .list_tags(
            principal,
            library_id.as_deref(),
            &item_types,
            offset,
            page_size,
        )
        .await
        .map_err(|error| match error {
            CatalogError::Storage(_) => ApiError::service_unavailable(&headers, "数据库暂时不可用"),
            // Unknown, disabled, inaccessible and malformed library ids all look the same, so the
            // response never reveals whether a library exists.
            CatalogError::LibraryNotFound | CatalogError::AccessDenied => {
                ApiError::not_found(&headers, "媒体库不存在或不可访问")
            }
        })?;
    Ok(Json(LuxTagsResponse {
        tags: tags
            .into_iter()
            .map(|tag| LuxTag { name: tag.name })
            .collect(),
        page,
        page_size,
        total,
    }))
}

pub(in super::super) struct LuxItemDetail {
    pub(in super::super) body: Value,
    pub(in super::super) user_state: Option<crate::storage::StoredUserItemState>,
}

struct LuxItemDetailData {
    metadata_pending: bool,
    local_metadata_pending: bool,
    user_state: Option<crate::storage::StoredUserItemState>,
    actors: Vec<crate::application::people::ActorView>,
    nfo: Option<LocalNfoDetails>,
}

async fn load_lux_item_detail_data(
    state: &ReadyAppState,
    item: &CatalogItem,
    user_id: &str,
) -> Result<LuxItemDetailData, ()> {
    let ((metadata_pending, local_metadata_pending, user_state), actors, nfo) = tokio::try_join!(
        async {
            state
                .catalog()
                .load_single_item_projection_state(user_id, &item.id)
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
    Ok(LuxItemDetailData {
        metadata_pending,
        local_metadata_pending,
        user_state,
        actors,
        nfo,
    })
}

pub(in super::super) async fn load_lux_item_detail(
    state: &ReadyAppState,
    item: &CatalogItem,
    user_id: &str,
) -> Result<LuxItemDetail, ()> {
    let detail = load_lux_item_detail_data(state, item, user_id).await?;
    let view = LuxItemDetailView::new(
        item,
        detail.user_state.as_ref(),
        detail.metadata_pending,
        detail.local_metadata_pending,
        &detail.actors,
        detail.nfo.as_ref(),
    );
    let body = serde_json::to_value(view).unwrap_or(Value::Null);
    Ok(LuxItemDetail {
        body,
        user_state: detail.user_state,
    })
}

pub(in super::super) async fn lux_get_metadata(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
) -> JsonResult<ItemMetadata> {
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return Err(ApiError::bad_request(&headers, "媒体条目 ID 无效"));
    }
    if !state
        .access()
        .can_view_item(AccessPrincipal::new(user.id, user.is_admin), &item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let metadata = state
        .catalog()
        .find_media_item_metadata(&item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(metadata_json(
        &metadata.title,
        metadata.original_title.as_deref(),
        metadata.overview.as_deref(),
        metadata.production_year,
        metadata.locked_fields_json.as_deref(),
    )))
}

pub(in super::super) async fn lux_update_metadata(
    _admin: AdminCsrfUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    State(state): State<ReadyAppState>,
    Json(request): Json<UpdateItemMetadataRequest>,
) -> JsonResult<ItemMetadata> {
    if item_id.parse::<crate::domain::ids::ItemId>().is_err() {
        return Err(ApiError::bad_request(&headers, "媒体条目 ID 无效"));
    }
    let result = state
        .metadata_writes()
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
        .api_err(&headers)?;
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
    Ok(Json(metadata_json(
        &result.title,
        result.original_title.as_deref(),
        result.overview.as_deref(),
        result.production_year.map(i64::from),
        Some(&locked_fields_json),
    )))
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
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<LuxChildrenQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let (offset, limit) = page_params(query.page, query.page_size).api_err(&headers)?;
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    if let Some(vid) = crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id) {
        use crate::application::virtual_catalog::{VirtualItemId, VirtualItemKind};
        let (items, total) = match vid.kind {
            VirtualItemKind::Series
                if query
                    .item_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("EPISODE"))
                    || query.season_id.is_some() =>
            {
                let season_filter = query
                    .season_id
                    .as_deref()
                    .and_then(VirtualItemId::parse_emby_id);
                state
                    .virtual_catalog()
                    .list_lux_episodes(
                        principal,
                        vid,
                        season_filter,
                        offset as usize,
                        limit as usize,
                    )
                    .await
                    .ok_or(StatusCode::NOT_FOUND)?
            }
            VirtualItemKind::Series => state
                .virtual_catalog()
                .list_lux_seasons(principal, vid, offset as usize, limit as usize)
                .await
                .ok_or(StatusCode::NOT_FOUND)?,
            VirtualItemKind::Season => {
                let series_vid = vid.series_parent().ok_or(StatusCode::NOT_FOUND)?;
                state
                    .virtual_catalog()
                    .list_lux_episodes(
                        principal,
                        series_vid,
                        Some(vid),
                        offset as usize,
                        limit as usize,
                    )
                    .await
                    .ok_or(StatusCode::NOT_FOUND)?
            }
            _ => (Vec::new(), 0),
        };
        let has_next = (offset as usize).saturating_add(items.len()) < total;
        return Ok(Json(json!({
            "items": items,
            "page": offset / limit + 1,
            "pageSize": limit,
            "total": total,
            "hasNext": has_next,
        }))
        .into_response());
    }
    let parent = catalog
        .find_item(principal, &item_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let page = match parent.item_type.as_str() {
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
    }
    .map_err(|error| match error {
        CatalogError::AccessDenied | CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    let response = lux_catalog_page_response_for_user(catalog, &user.id.to_string(), &page)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(response)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxGlobalCollectionMemberView<'a> {
    #[serde(flatten)]
    item: LuxCatalogItemView<'a>,
    preferred_media_source_id: Option<&'a str>,
    preferred_source_item_id: Option<&'a str>,
    sources: LuxGlobalCollectionSourceCopiesView<'a>,
}

struct LuxGlobalCollectionMembersListView<'a> {
    members: &'a [crate::application::catalog::GlobalCollectionMember],
    projection_state: &'a LuxCatalogProjectionState,
}

impl Serialize for LuxGlobalCollectionMembersListView<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.members.len()))?;
        for member in self.members {
            let view = LuxGlobalCollectionMemberView {
                item: LuxCatalogItemView::for_list(&member.item, self.projection_state),
                preferred_media_source_id: member.preferred_media_source_id.as_deref(),
                preferred_source_item_id: member.preferred_source_item_id.as_deref(),
                sources: LuxGlobalCollectionSourceCopiesView::new(&member.sources),
            };
            seq.serialize_element(&view)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LuxCollectionResponseView<C, I> {
    collection: C,
    items: I,
    page: i64,
    page_size: i64,
    total: i64,
}

pub(in super::super) async fn lux_get_collection(
    WebUser(user): WebUser,
    headers: HeaderMap,
    Path(collection_id): Path<String>,
    Query(query): Query<LuxPageQuery>,
    State(state): State<ReadyAppState>,
) -> ApiResult {
    let (offset, limit) = lux_page_params(&query).api_err(&headers)?;
    let catalog = state.catalog();
    let principal = AccessPrincipal::new(user.id, user.is_admin);
    let user_id = user.id.to_string();
    if let Some(card) = catalog
        .find_global_collection_card(principal, &collection_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        let (collection_state, page) = tokio::try_join!(
            async {
                catalog
                    .find_user_item_state(&user_id, &card.item.id)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
            },
            async {
                catalog
                    .list_global_collection_members(principal, &collection_id, offset, limit)
                    .await
                    .map_err(|error| match error {
                        CatalogError::AccessDenied | CatalogError::LibraryNotFound => {
                            StatusCode::NOT_FOUND
                        }
                        CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                    })
            },
        )?;
        let member_item_refs = page
            .members
            .iter()
            .map(|member| &member.item)
            .collect::<Vec<_>>();
        let projection_state =
            load_lux_catalog_projection_state_for_refs(catalog, &user_id, &member_item_refs)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let response = LuxCollectionResponseView {
            collection: LuxGlobalCollectionCardView::new(
                LuxCatalogItemView::new_with_user_state(&card.item, collection_state.as_ref()),
                card.member_count,
                card.poster_item_id.as_deref(),
            ),
            items: LuxGlobalCollectionMembersListView {
                members: &page.members,
                projection_state: &projection_state,
            },
            page: page.offset / page.limit + 1,
            page_size: page.limit,
            total: page.total,
        };
        return Ok(Json(response).into_response());
    }
    let collection = catalog
        .find_item(principal, &collection_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if collection.item_type != "BOX_SET" {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let (collection_state, page) = tokio::try_join!(
        async {
            catalog
                .find_user_item_state(&user_id, &collection.id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        },
        async {
            catalog
                .list_collection_items(principal, &collection_id, offset, limit)
                .await
                .map_err(|error| match error {
                    CatalogError::AccessDenied | CatalogError::LibraryNotFound => {
                        StatusCode::NOT_FOUND
                    }
                    CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                })
        },
    )?;
    let projection_state = load_lux_catalog_projection_state(catalog, &user_id, &page.items)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let response = LuxCollectionResponseView {
        collection: LuxCatalogItemView::new_with_user_state(&collection, collection_state.as_ref()),
        items: LuxCatalogItemsListView::new(
            &page.items,
            &projection_state,
            crate::application::catalog::CatalogItemProjection::Full,
        ),
        page: page.offset / page.limit + 1,
        page_size: page.limit,
        total: page.total,
    };
    Ok(Json(response).into_response())
}

// Keep `src/api/media.rs`'s `use lux_dto::{add_global_collection_card_fields,
// lux_global_collection_source_copy_json}` import referenced across non-test builds without
// editing `src/api/media.rs`.
#[allow(dead_code)]
fn _legacy_global_collection_value_compat(
    value: &mut Value,
    member_count: i64,
    poster_item_id: Option<&str>,
    source: &crate::application::catalog::GlobalCollectionSourceCopy,
) -> Value {
    add_global_collection_card_fields(value, member_count, poster_item_id);
    lux_global_collection_source_copy_json(source)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LuxGlobalCollectionSourceRequest {
    source_item_id: String,
    #[serde(default)]
    media_source_id: Option<String>,
}

pub(in super::super) async fn lux_set_collection_source(
    WebCsrfUser(user): WebCsrfUser,
    Path((collection_id, work_item_id)): Path<(String, String)>,
    State(state): State<ReadyAppState>,
    Json(request): Json<LuxGlobalCollectionSourceRequest>,
) -> ApiResult<StatusCode> {
    state
        .catalog()
        .set_global_collection_source_preference(
            AccessPrincipal::new(user.id, user.is_admin),
            &collection_id,
            &work_item_id,
            &request.source_item_id,
            request.media_source_id.as_deref(),
        )
        .await
        .map_err(|error| match error {
            CatalogError::AccessDenied | CatalogError::LibraryNotFound => StatusCode::NOT_FOUND,
            CatalogError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};

    use serde_json::{Value, json};

    use super::{
        LuxCatalogItemView, LuxCatalogItemsListView, LuxCatalogProjectionState,
        LuxCollectionResponseView, LuxGlobalCollectionCardView, LuxGlobalCollectionMembersListView,
        add_global_collection_card_fields, lux_catalog_item_json_with_user_state,
        lux_global_collection_source_copy_json,
    };
    use crate::{
        application::catalog::{
            CatalogItem, CatalogItemProjection, GlobalCollectionMember, GlobalCollectionSourceCopy,
            GlobalCollectionSourceVersion,
        },
        storage::StoredUserItemState,
    };

    fn sample_item(id: &str, item_type: &str, title: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: "lib-1".to_owned(),
            item_type: item_type.to_owned(),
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
            rating: Some(8.0),
            rating_source: None,
            runtime_ticks: Some(60_000_000_000),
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

    #[test]
    fn collection_response_views_match_legacy_value_assembly() {
        let collection = sample_item("col-1", "BOX_SET", "Trilogy");
        let member_item = sample_item("mov-1", "MOVIE", "Part 1");
        let member_state = StoredUserItemState {
            position_ticks: 5_000,
            is_played: false,
            is_favorite: true,
            hide_from_resume: false,
            play_count: 1,
            last_played_at: Some(1_700_000_999),
            version: 1,
        };
        let projection_state = LuxCatalogProjectionState {
            user_states: HashMap::from([(member_item.id.clone(), member_state.clone())]),
            pending_item_ids: HashSet::from([member_item.id.clone()]),
            local_metadata_pending_item_ids: HashSet::new(),
        };
        let source_copy = GlobalCollectionSourceCopy {
            item_id: "src-1".to_owned(),
            library_id: "lib-1".to_owned(),
            library_name: "Movies".to_owned(),
            title: "Part 1".to_owned(),
            poster_image_tag: Some("poster-1".to_owned()),
            versions: vec![GlobalCollectionSourceVersion {
                id: "ver-1".to_owned(),
                edition_name: None,
                quality_label: Some("1080p".to_owned()),
                container: Some("mkv".to_owned()),
            }],
        };
        let members = vec![GlobalCollectionMember {
            item: member_item.clone(),
            sources: vec![source_copy.clone()],
            preferred_source_item_id: Some("src-1".to_owned()),
            preferred_media_source_id: None,
        }];

        // Global collection response parity
        let global_view = LuxCollectionResponseView {
            collection: LuxGlobalCollectionCardView::new(
                LuxCatalogItemView::new_with_user_state(&collection, None),
                3,
                Some("mov-1"),
            ),
            items: LuxGlobalCollectionMembersListView {
                members: &members,
                projection_state: &projection_state,
            },
            page: 1,
            page_size: 50,
            total: 1,
        };
        let actual_global: Value =
            serde_json::from_str(&serde_json::to_string(&global_view).expect("serialize"))
                .expect("parse");

        let mut expected_collection = lux_catalog_item_json_with_user_state(&collection, None);
        add_global_collection_card_fields(&mut expected_collection, 3, Some("mov-1"));
        let mut expected_member =
            lux_catalog_item_json_with_user_state(&member_item, Some(&member_state));
        if let Value::Object(object) = &mut expected_member {
            object.insert("metadataPending".to_owned(), Value::Bool(true));
            object.insert("localMetadataPending".to_owned(), Value::Bool(false));
            object.insert(
                "sources".to_owned(),
                Value::Array(vec![lux_global_collection_source_copy_json(&source_copy)]),
            );
            object.insert("preferredSourceItemId".to_owned(), json!("src-1"));
            object.insert("preferredMediaSourceId".to_owned(), Value::Null);
        }
        assert_eq!(
            actual_global,
            json!({
                "collection": expected_collection,
                "items": [expected_member],
                "total": 1,
                "page": 1,
                "pageSize": 50,
            })
        );

        // Regular BOX_SET collection response parity
        let regular_items = vec![member_item.clone()];
        let regular_view = LuxCollectionResponseView {
            collection: LuxCatalogItemView::new_with_user_state(&collection, None),
            items: LuxCatalogItemsListView::new(
                &regular_items,
                &projection_state,
                CatalogItemProjection::Full,
            ),
            page: 1,
            page_size: 50,
            total: 1,
        };
        let actual_regular: Value =
            serde_json::from_str(&serde_json::to_string(&regular_view).expect("serialize"))
                .expect("parse");
        let mut expected_regular_item =
            lux_catalog_item_json_with_user_state(&member_item, Some(&member_state));
        if let Value::Object(object) = &mut expected_regular_item {
            object.insert("metadataPending".to_owned(), Value::Bool(true));
            object.insert("localMetadataPending".to_owned(), Value::Bool(false));
        }
        assert_eq!(
            actual_regular,
            json!({
                "collection": lux_catalog_item_json_with_user_state(&collection, None),
                "items": [expected_regular_item],
                "total": 1,
                "page": 1,
                "pageSize": 50,
            })
        );
    }
}
