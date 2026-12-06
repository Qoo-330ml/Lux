use super::*;

pub(in super::super) fn lux_page_params(query: &LuxPageQuery) -> Result<(i64, i64), &'static str> {
    page_params(query.page, query.page_size)
}

pub(in super::super) fn metadata_page_params(
    query: &MetadataCandidateQuery,
) -> Result<(i64, i64), &'static str> {
    page_params(query.page, query.page_size)
}

pub(in super::super) fn page_params(
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<(i64, i64), &'static str> {
    let page = page.unwrap_or(1);
    let page_size = page_size.unwrap_or(50);
    if page < 1 || !(1..=100).contains(&page_size) {
        return Err("分页参数无效");
    }
    let offset = (page - 1)
        .checked_mul(page_size)
        .ok_or("分页参数超出范围")?;
    Ok((offset, page_size))
}

pub(in super::super) async fn lux_catalog_items_json_for_user(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<Vec<Value>, StorageError> {
    lux_catalog_items_json_for_user_with_projection(
        catalog,
        user_id,
        items,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

pub(in super::super) async fn lux_catalog_items_json_for_user_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Vec<Value>, StorageError> {
    let values =
        lux_catalog_item_values_by_id_with_projection(catalog, user_id, items, projection).await?;
    Ok(lux_catalog_items_from_values(items, &values))
}

pub(in super::super) async fn lux_catalog_item_values_by_id(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
) -> Result<HashMap<String, Value>, StorageError> {
    lux_catalog_item_values_by_id_with_projection(
        catalog,
        user_id,
        items,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

pub(in super::super) async fn lux_catalog_item_values_by_id_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    items: &[CatalogItem],
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<HashMap<String, Value>, StorageError> {
    let mut item_ids = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id.clone()) {
            item_ids.push(item.id.clone());
        }
    }
    let (states, pending_item_ids, local_metadata_pending_item_ids) = catalog
        .load_user_item_projection_state(user_id, &item_ids)
        .await?;
    Ok(items
        .iter()
        .map(|item| {
            let mut value = match projection {
                crate::application::catalog::CatalogItemProjection::Full => {
                    lux_catalog_item_json_with_user_state(item, states.get(&item.id))
                }
                crate::application::catalog::CatalogItemProjection::Card => {
                    lux_catalog_card_json_with_user_state(item, states.get(&item.id))
                }
            };
            if let Value::Object(object) = &mut value {
                object.insert(
                    "metadataPending".to_owned(),
                    Value::Bool(pending_item_ids.contains(&item.id)),
                );
                object.insert(
                    "localMetadataPending".to_owned(),
                    Value::Bool(local_metadata_pending_item_ids.contains(&item.id)),
                );
            }
            (item.id.clone(), value)
        })
        .collect())
}

pub(in super::super) fn lux_catalog_items_from_values(
    items: &[CatalogItem],
    values: &HashMap<String, Value>,
) -> Vec<Value> {
    items
        .iter()
        .filter_map(|item| values.get(&item.id).cloned())
        .collect()
}

pub(in super::super) async fn lux_catalog_page_json_for_user(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
) -> Result<Value, StorageError> {
    lux_catalog_page_json_for_user_with_projection(
        catalog,
        user_id,
        page,
        crate::application::catalog::CatalogItemProjection::Full,
    )
    .await
}

pub(in super::super) async fn lux_catalog_page_json_for_user_with_projection(
    catalog: &CatalogService,
    user_id: &str,
    page: &CatalogPage,
    projection: crate::application::catalog::CatalogItemProjection,
) -> Result<Value, StorageError> {
    let items =
        lux_catalog_items_json_for_user_with_projection(catalog, user_id, &page.items, projection)
            .await?;
    let mut body = json!({
        "items": items,
        "page": page.offset / page.limit + 1,
        "pageSize": page.limit,
        "hasNext": page.has_next,
    });
    if page.total_included {
        body["total"] = json!(page.total);
    }
    Ok(body)
}

pub(in super::super) fn lux_catalog_item_json(item: &CatalogItem) -> Value {
    json!({
        "id": item.id,
        "libraryId": item.library_id,
        "itemType": item.item_type,
        "title": item.title,
        "sortTitle": item.sort_title,
        "originalTitle": item.original_title,
        "overview": item.overview,
        "premiereDate": item.premiere_date,
        "lastAirDate": item.last_air_date,
        "status": item.status,
        "originalLanguage": item.original_language,
        "providerIds": item.provider_ids,
        "parentId": item.parent_id,
        "seriesId": item.series_id,
        "seriesName": item.series_name,
        "parentIndexNumber": item.season_number,
        "indexNumber": item.episode_number,
        "seasonCount": item.season_count,
        "episodeCount": item.episode_count,
        "productionYear": item.production_year,
        "rating": item.rating,
        "ratingSource": item.rating_source,
        "runtimeTicks": item.runtime_ticks,
        "imageTags": {
            "poster": item.poster_image_tag,
            "fanart": item.fanart_image_tag,
            "thumb": item.thumb_image_tag,
            "logo": item.logo_image_tag,
        },
        "mediaSources": item.media_sources.iter().map(lux_catalog_source_json).collect::<Vec<_>>(),
    })
}

pub(super) fn add_global_collection_card_fields(
    value: &mut Value,
    member_count: i64,
    poster_item_id: Option<&str>,
) {
    if let Value::Object(object) = value {
        object.insert("memberCount".to_owned(), json!(member_count));
        object.insert("posterItemId".to_owned(), json!(poster_item_id));
    }
}

pub(super) fn lux_global_collection_source_copy_json(
    source: &crate::application::catalog::GlobalCollectionSourceCopy,
) -> Value {
    json!({
        "itemId": source.item_id,
        "libraryId": source.library_id,
        "libraryName": source.library_name,
        "title": source.title,
        "posterImageTag": source.poster_image_tag,
        "versions": source.versions.iter().map(|version| json!({
            "id": version.id,
            "editionName": version.edition_name,
            "qualityLabel": version.quality_label,
            "container": version.container,
        })).collect::<Vec<_>>(),
    })
}

pub(in super::super) fn lux_catalog_item_json_with_user_state(
    item: &CatalogItem,
    user_state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    let mut value = lux_catalog_item_json(item);
    if let Value::Object(object) = &mut value {
        object.insert("userData".to_owned(), lux_user_data_json(user_state));
    }
    value
}

pub(in super::super) fn lux_catalog_card_json(item: &CatalogItem) -> Value {
    let default_duration_ticks = item
        .media_sources
        .iter()
        .find(|source| source.is_default)
        .or_else(|| item.media_sources.first())
        .and_then(|source| source.duration_ticks);
    let mut object = serde_json::Map::new();
    object.insert("id".to_owned(), json!(item.id));
    object.insert("libraryId".to_owned(), json!(item.library_id));
    object.insert("itemType".to_owned(), json!(item.item_type));
    object.insert("title".to_owned(), json!(item.title));
    object.insert("addedAt".to_owned(), json!(item.added_at));
    for (key, value) in [
        ("productionYear", item.production_year.map(Value::from)),
        ("rating", item.rating.map(Value::from)),
        ("runtimeTicks", item.runtime_ticks.map(Value::from)),
        ("episodeCount", item.episode_count.map(Value::from)),
        ("seriesId", item.series_id.as_deref().map(Value::from)),
        ("parentId", item.parent_id.as_deref().map(Value::from)),
        (
            "defaultDurationTicks",
            default_duration_ticks.map(Value::from),
        ),
    ] {
        if let Some(value) = value {
            object.insert(key.to_owned(), value);
        }
    }
    let mut image_tags = serde_json::Map::new();
    for (key, value) in [
        ("poster", item.poster_image_tag.as_ref()),
        ("fanart", item.fanart_image_tag.as_ref()),
        ("thumb", item.thumb_image_tag.as_ref()),
        ("logo", item.logo_image_tag.as_ref()),
    ] {
        if let Some(value) = value {
            image_tags.insert(key.to_owned(), json!(value));
        }
    }
    if !image_tags.is_empty() {
        object.insert("imageTags".to_owned(), Value::Object(image_tags));
    }
    Value::Object(object)
}

pub(in super::super) fn lux_catalog_card_json_with_user_state(
    item: &CatalogItem,
    user_state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    let mut value = lux_catalog_card_json(item);
    if let Value::Object(object) = &mut value {
        object.insert(
            "userData".to_owned(),
            lux_catalog_card_user_data_json(user_state),
        );
    }
    value
}

fn lux_catalog_card_user_data_json(state: Option<&crate::storage::StoredUserItemState>) -> Value {
    let mut object = serde_json::Map::new();
    if let Some(state) = state {
        if state.position_ticks != 0 {
            object.insert("positionTicks".to_owned(), json!(state.position_ticks));
        }
        if state.play_count != 0 {
            object.insert("playCount".to_owned(), json!(state.play_count));
        }
        if state.is_favorite {
            object.insert("isFavorite".to_owned(), json!(true));
        }
        if state.is_played {
            object.insert("isPlayed".to_owned(), json!(true));
        }
        if let Some(last_played_at) = state.last_played_at {
            object.insert("lastPlayedAt".to_owned(), json!(last_played_at));
        }
    }
    Value::Object(object)
}

pub(in super::super) fn apply_local_nfo_details(
    object: &mut serde_json::Map<String, Value>,
    nfo: &LocalNfoDetails,
) {
    if let Some(rating) = nfo.rating {
        object.insert("rating".to_owned(), json!(rating));
        object.insert("ratingSource".to_owned(), json!("NFO"));
    }
    if let Some(premiered) = nfo
        .premiered
        .as_deref()
        .or(nfo.release_date.as_deref())
        .or(nfo.aired.as_deref())
    {
        object.insert("premiereDate".to_owned(), json!(premiered));
    }
    if let Some(status) = nfo.status.as_deref() {
        object.insert("status".to_owned(), json!(status));
    }
    if let Some(language) = nfo.original_language.as_deref() {
        object.insert("originalLanguage".to_owned(), json!(language));
    }
    if let Some(last_air_date) = nfo.last_air_date.as_deref() {
        object.insert("lastAirDate".to_owned(), json!(last_air_date));
    }
    if let Some(runtime) = nfo.runtime {
        if let Some(runtime_ticks) = i64::from(runtime)
            .checked_mul(60)
            .and_then(|value| value.checked_mul(10_000_000))
        {
            object.insert("runtimeTicks".to_owned(), json!(runtime_ticks));
        }
    }
    if !nfo.provider_ids.is_empty() {
        let mut provider_ids = object
            .get("providerIds")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (provider, id) in
            crate::application::metadata::normalize_provider_ids(&nfo.provider_ids)
        {
            provider_ids.retain(|existing, _| !existing.eq_ignore_ascii_case(&provider));
            provider_ids.insert(provider, json!(id));
        }
        object.insert("providerIds".to_owned(), Value::Object(provider_ids));
    }
}

pub(in super::super) fn lux_user_data_json(
    state: Option<&crate::storage::StoredUserItemState>,
) -> Value {
    json!({
        "positionTicks": state.map(|value| value.position_ticks).unwrap_or_default(),
        "playCount": state.map(|value| value.play_count).unwrap_or_default(),
        "isFavorite": state.map(|value| value.is_favorite).unwrap_or(false),
        "isPlayed": state.map(|value| value.is_played).unwrap_or(false),
        "lastPlayedAt": state.and_then(|value| value.last_played_at),
    })
}

pub(in super::super) const MAX_LUX_CHAPTERS_PER_SOURCE: usize = 1_000;

pub(in super::super) fn lux_catalog_source_json(
    source: &crate::application::catalog::CatalogSource,
) -> Value {
    let mut chapters = source
        .chapters
        .iter()
        .filter(|chapter| chapter.start_position_ticks >= 0 && chapter.chapter_index >= 0)
        .collect::<Vec<_>>();
    chapters.sort_by(|left, right| {
        left.start_position_ticks
            .cmp(&right.start_position_ticks)
            .then_with(|| {
                lux_chapter_marker_rank(&left.marker_type)
                    .cmp(&lux_chapter_marker_rank(&right.marker_type))
            })
            .then(left.chapter_index.cmp(&right.chapter_index))
    });
    json!({
        "id": source.id,
        "sourceKind": source.source_kind,
        "container": source.container,
        "size": source.size,
        "bitrate": source.bitrate,
        "durationTicks": source.duration_ticks,
        "externalUrl": source.external_url,
        "editionName": source.edition_name,
        "qualityLabel": source.quality_label,
        "isDefault": source.is_default,
        "versionKey": source.version_key(),
        "partIndex": source.part_index(),
        "probeStatus": source.probe_status,
        "streams": source.streams.iter().map(|stream| json!({
            "index": stream.index,
            "type": stream.stream_type,
            "codec": stream.codec,
            "language": stream.language,
            "title": stream.title,
            "isExternal": stream.is_external,
            "isDefault": stream.is_default,
            "isForced": stream.is_forced,
            "details": &stream.details,
        })).collect::<Vec<_>>(),
        "chapters": chapters
            .into_iter()
            .take(MAX_LUX_CHAPTERS_PER_SOURCE)
            .map(lux_catalog_chapter_json)
            .collect::<Vec<_>>(),
    })
}

pub(in super::super) fn lux_chapter_marker_rank(marker_type: &str) -> u8 {
    match marker_type {
        "INTRO_START" => 0,
        "INTRO_END" => 1,
        "CREDITS_START" => 2,
        _ => 99,
    }
}

pub(in super::super) fn lux_catalog_chapter_json(
    chapter: &crate::application::catalog::CatalogChapter,
) -> Value {
    json!({
        "startPositionTicks": chapter.start_position_ticks,
        "name": chapter.name,
        "markerType": chapter.marker_type,
        "chapterIndex": chapter.chapter_index,
    })
}
