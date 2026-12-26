use super::*;

pub(in super::super) struct EmbyItemImageTags<'a> {
    pub(super) poster: Option<&'a str>,
    pub(super) fanart: Option<&'a str>,
    pub(super) fanart_tags: Vec<&'a str>,
    pub(super) thumb: Option<&'a str>,
    pub(super) logo: Option<&'a str>,
    pub(super) banner: Option<&'a str>,
    pub(super) disc: Option<&'a str>,
    pub(super) art: Option<&'a str>,
    pub(super) wallpaper: Option<&'a str>,
    pub(super) series_primary: Option<&'a str>,
    pub(super) series_fanart_tags: Vec<&'a str>,
    pub(super) series_logo: Option<&'a str>,
    pub(super) series_thumb: Option<&'a str>,
}

impl<'a> EmbyItemImageTags<'a> {
    pub(super) fn from_item(item: &'a CatalogItem) -> Self {
        Self {
            poster: item.poster_image_tag.as_deref(),
            fanart: item.fanart_image_tag.as_deref(),
            fanart_tags: item.fanart_image_tags.iter().map(String::as_str).collect(),
            thumb: item.thumb_image_tag.as_deref(),
            logo: item.logo_image_tag.as_deref(),
            banner: item.banner_image_tag.as_deref(),
            disc: item.disc_image_tag.as_deref(),
            art: item.art_image_tag.as_deref(),
            wallpaper: item.wallpaper_image_tag.as_deref(),
            series_primary: item.series_primary_image_tag.as_deref(),
            series_fanart_tags: item
                .series_fanart_image_tags
                .iter()
                .map(String::as_str)
                .collect(),
            series_logo: item.series_logo_image_tag.as_deref(),
            series_thumb: item.series_thumb_image_tag.as_deref(),
        }
    }

    /// Projects stored image-tag rows onto a borrowed `CatalogItem` with the exact semantics of
    /// [`CatalogService::populate_image_tags`], avoiding full-page item clones on cached pages.
    pub(in super::super) fn from_item_and_stored(
        item: &'a CatalogItem,
        stored: &'a HashMap<String, Vec<crate::storage::StoredCatalogImageTag>>,
    ) -> Self {
        let mut poster = item.poster_image_tag.as_deref();
        let mut fanart = item.fanart_image_tag.as_deref();
        let mut fanart_tags = Vec::new();
        let mut thumb = item.thumb_image_tag.as_deref();
        let mut logo = item.logo_image_tag.as_deref();
        let mut banner = item.banner_image_tag.as_deref();
        let mut disc = item.disc_image_tag.as_deref();
        let mut art = item.art_image_tag.as_deref();
        let mut wallpaper = item.wallpaper_image_tag.as_deref();
        if let Some(item_tags) = stored.get(&item.id) {
            for tag in item_tags {
                if tag.image_type != "FANART" && tag.image_index != 0 {
                    continue;
                }
                match tag.image_type.as_str() {
                    "POSTER" => poster = Some(tag.id.as_str()),
                    "FANART" => fanart_tags.push(tag.id.as_str()),
                    "THUMB" => thumb = Some(tag.id.as_str()),
                    "LOGO" => logo = Some(tag.id.as_str()),
                    "BANNER" => banner = Some(tag.id.as_str()),
                    "DISC" => disc = Some(tag.id.as_str()),
                    "ART" => art = Some(tag.id.as_str()),
                    "WALLPAPER" => wallpaper = Some(tag.id.as_str()),
                    _ => {}
                }
            }
            fanart = fanart_tags.first().copied();
        }

        let mut series_primary = item.series_primary_image_tag.as_deref();
        let mut series_fanart_tags: Vec<&'a str> = item
            .series_fanart_image_tags
            .iter()
            .map(String::as_str)
            .collect();
        let mut series_logo = item.series_logo_image_tag.as_deref();
        let mut series_thumb = item.series_thumb_image_tag.as_deref();
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE")
            && let Some(series_id) = item.series_id.as_deref().or(item.parent_id.as_deref())
            && let Some(series_tags) = stored.get(series_id)
        {
            let mut series_fanart = Vec::new();
            for tag in series_tags {
                match tag.image_type.as_str() {
                    "POSTER" if tag.image_index == 0 => {
                        series_primary = Some(tag.id.as_str());
                    }
                    "FANART" if tag.image_index == 0 => {
                        series_fanart.push(tag.id.as_str());
                    }
                    "LOGO" if tag.image_index == 0 => {
                        series_logo = Some(tag.id.as_str());
                    }
                    "THUMB" if tag.image_index == 0 => {
                        series_thumb = Some(tag.id.as_str());
                    }
                    _ => {}
                }
            }
            series_fanart_tags = series_fanart;
        }

        Self {
            poster,
            fanart,
            fanart_tags,
            thumb,
            logo,
            banner,
            disc,
            art,
            wallpaper,
            series_primary,
            series_fanart_tags,
            series_logo,
            series_thumb,
        }
    }
}

pub(in super::super) struct EmbyItemJsonOptions<'a> {
    pub(super) nfo: Option<&'a LocalNfoDetails>,
    pub(super) can_download: bool,
    pub(super) can_delete: bool,
    pub(super) field_set: EmbyFieldSet,
    pub(super) primary_image_aspect_ratio: Option<f64>,
    pub(super) include_top_level_media_streams: bool,
    pub(super) unplayed_item_count: Option<i64>,
    pub(super) image_tags: Option<EmbyItemImageTags<'a>>,
    pub(super) chapters_by_source:
        Option<&'a HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
}

pub(in super::super) fn emby_catalog_item_json_with_state_and_aspect_ratio(
    item: &CatalogItem,
    server_id: &str,
    user_state: Option<&crate::storage::StoredUserItemState>,
    options: EmbyItemJsonOptions<'_>,
) -> Value {
    let EmbyItemJsonOptions {
        nfo,
        can_download,
        can_delete,
        field_set,
        primary_image_aspect_ratio,
        include_top_level_media_streams,
        unplayed_item_count,
        image_tags: image_tags_override,
        chapters_by_source,
    } = options;
    let tags = image_tags_override.unwrap_or_else(|| EmbyItemImageTags::from_item(item));
    let public_item_id = emby_public_id(&item.id);
    let default_source = item
        .media_sources
        .iter()
        .find(|source| source.is_default)
        .or_else(|| item.media_sources.first());
    let runtime_ticks = emby_item_runtime_ticks(item);
    let played_percentage = user_state.and_then(|state| {
        if state.position_ticks <= 0 {
            return None;
        }
        let runtime_ticks = runtime_ticks.filter(|value| *value > 0)?;
        Some((state.position_ticks.max(0) as f64 * 100.0 / runtime_ticks as f64).clamp(0.0, 100.0))
    });
    let mut image_tags = serde_json::Map::new();
    if let Some(tag) = tags.poster {
        image_tags.insert("Primary".to_owned(), Value::String(tag.to_owned()));
    } else if item.item_type == "EPISODE"
        && let Some(tag) = tags.thumb
    {
        // Filmly requests episode thumbnails through the standard Primary
        // image tag. A local Kodi-style `-thumb` image is the episode's
        // primary artwork when no dedicated poster exists.
        image_tags.insert("Primary".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.logo {
        image_tags.insert("Logo".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.thumb {
        image_tags.insert("Thumb".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.banner {
        image_tags.insert("Banner".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.disc {
        image_tags.insert("Disc".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.art {
        image_tags.insert("Art".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.wallpaper {
        image_tags.insert("Wallpaper".to_owned(), Value::String(tag.to_owned()));
    }
    if let Some(tag) = tags.fanart_tags.first().copied().or(tags.fanart) {
        // Emby exposes the first backdrop through `ImageTags` as well as the
        // full list in `BackdropImageTags`. Filmly derives its backdrop tag
        // from `ImageTags["Backdrop"]`, so an item without this key renders no
        // background even though `BackdropImageTags` is populated.
        image_tags.insert("Backdrop".to_owned(), Value::String(tag.to_owned()));
    }
    let parent_id = emby_public_id(item.parent_id.as_deref().unwrap_or(&item.library_id));
    let child_count = match item.item_type.as_str() {
        "SERIES" => item.season_count,
        "SEASON" => item.episode_count,
        _ => None,
    };
    let recursive_item_count = match item.item_type.as_str() {
        "SERIES" | "SEASON" => item.episode_count,
        _ => None,
    };
    let index_number = if item.item_type == "SEASON" {
        item.season_number
    } else {
        item.episode_number
    };
    let season_id = if item.item_type == "EPISODE" {
        item.parent_id.as_deref().map(emby_public_id)
    } else {
        None
    };
    // Emby always exposes the series relationship on season and episode DTOs.
    // Filmly uses the season's SeriesId to construct the subsequent Episodes URL.
    let series_id = item
        .series_id
        .as_deref()
        .or_else(|| (item.item_type == "SEASON").then_some(item.parent_id.as_deref())?)
        .map(emby_public_id);
    let season_name = if item.item_type == "SEASON" {
        Some(item.title.clone())
    } else if item.item_type == "EPISODE" {
        item.season_number
            .map(|number| format!("Season {number:02}"))
    } else {
        None
    };
    let is_folder = matches!(
        item.item_type.as_str(),
        "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
    );
    // Emby advertises sync capability on item details for playable media and
    // series containers. The list projection intentionally keeps the legacy
    // compact capability shape used by existing clients.
    let basic_sync_requested = field_set.explicitly_includes(EmbyField::BasicSyncInfo);
    let supports_sync = (!is_folder || item.item_type == "SERIES")
        && (include_top_level_media_streams
            || (basic_sync_requested && item.item_type == "EPISODE"));
    let mut user_data = serde_json::Map::from_iter([
        (
            "PlaybackPositionTicks".to_owned(),
            Value::from(
                user_state
                    .map(|state| state.position_ticks)
                    .unwrap_or_default(),
            ),
        ),
        (
            "PlayCount".to_owned(),
            Value::from(user_state.map(|state| state.play_count).unwrap_or_default()),
        ),
        (
            "IsFavorite".to_owned(),
            Value::Bool(user_state.map(|state| state.is_favorite).unwrap_or(false)),
        ),
        (
            "Played".to_owned(),
            Value::Bool(user_state.map(|state| state.is_played).unwrap_or(false)),
        ),
        (
            "HideFromResume".to_owned(),
            Value::Bool(
                user_state
                    .map(|state| state.hide_from_resume)
                    .unwrap_or(false),
            ),
        ),
    ]);
    if let Some(played_percentage) = played_percentage {
        user_data.insert(
            "PlayedPercentage".to_owned(),
            Value::from(played_percentage),
        );
    }
    if let Some(last_played_at) = user_state.and_then(|state| state.last_played_at)
        && let Some(last_played_date) = emby_timestamp(last_played_at)
    {
        user_data.insert("LastPlayedDate".to_owned(), Value::String(last_played_date));
    }
    if let Some(unplayed_item_count) = unplayed_item_count
        && matches!(item.item_type.as_str(), "SERIES" | "SEASON")
    {
        user_data.insert(
            "UnplayedItemCount".to_owned(),
            Value::from(unplayed_item_count),
        );
    }

    let backdrop_image_tags = if tags.fanart_tags.is_empty() {
        match tags.fanart {
            Some(tag) => Value::Array(vec![Value::String(tag.to_owned())]),
            None => Value::Array(Vec::new()),
        }
    } else {
        Value::Array(
            tags.fanart_tags
                .iter()
                .map(|tag| Value::String((*tag).to_owned()))
                .collect(),
        )
    };
    let mut object = serde_json::Map::from_iter([
        ("Name".to_owned(), Value::String(item.title.clone())),
        ("Id".to_owned(), Value::String(public_item_id.clone())),
        ("ServerId".to_owned(), Value::String(server_id.to_owned())),
        (
            "Type".to_owned(),
            Value::String(emby_item_type(&item.item_type).to_owned()),
        ),
        ("IsFolder".to_owned(), Value::Bool(is_folder)),
        ("ParentId".to_owned(), Value::String(parent_id)),
        ("ImageTags".to_owned(), Value::Object(image_tags)),
        ("BackdropImageTags".to_owned(), backdrop_image_tags),
        ("UserData".to_owned(), Value::Object(user_data)),
    ]);
    // Emby reports a media type only for playable items; folders, series and box sets leave it
    // null so clients do not treat them as videos.
    if let Some(media_type) = emby_media_type(&item.item_type) {
        object.insert("MediaType".to_owned(), Value::String(media_type.to_owned()));
    }

    if field_set.is_all() {
        object.extend([
            (
                "SortName".to_owned(),
                Value::String(item.sort_title.clone()),
            ),
            (
                "ForcedSortName".to_owned(),
                Value::String(item.sort_title.clone()),
            ),
            (
                "OriginalTitle".to_owned(),
                Value::String(item.original_title.clone().unwrap_or_default()),
            ),
            ("SupportsSync".to_owned(), Value::Bool(supports_sync)),
            ("CanDelete".to_owned(), Value::Bool(can_delete)),
            ("LockData".to_owned(), Value::Bool(false)),
            ("LockedFields".to_owned(), Value::Array(Vec::new())),
            ("ExternalUrls".to_owned(), Value::Array(Vec::new())),
            ("RemoteTrailers".to_owned(), Value::Array(Vec::new())),
            ("Taglines".to_owned(), Value::Array(Vec::new())),
            ("Genres".to_owned(), Value::Array(Vec::new())),
            ("GenreItems".to_owned(), Value::Array(Vec::new())),
            ("Studios".to_owned(), Value::Array(Vec::new())),
            ("TagItems".to_owned(), Value::Array(Vec::new())),
            ("LocalTrailerCount".to_owned(), Value::from(0)),
            ("Etag".to_owned(), Value::String(emby_item_etag(&item.id))),
            (
                "DisplayPreferencesId".to_owned(),
                Value::String(public_item_id.clone()),
            ),
            (
                "PresentationUniqueKey".to_owned(),
                Value::String(public_item_id.clone()),
            ),
            (
                "ParentBackdropImageTags".to_owned(),
                Value::Array(
                    tags.series_fanart_tags
                        .iter()
                        .map(|tag| Value::String((*tag).to_owned()))
                        .collect(),
                ),
            ),
            (
                "ProviderIds".to_owned(),
                json!(emby_provider_ids(&item.provider_ids)),
            ),
            (
                "CanDownload".to_owned(),
                Value::Bool(can_download && !is_folder),
            ),
        ]);
        // Emby always emits the item's creation/modification timestamps and a
        // filesystem path on detail DTOs. Lux ids are UUIDv7, so the embedded
        // timestamp is the real item creation time; the path is a stable
        // placeholder unless the authorized Emby STRM projection can supply
        // the indexed `.strm` file path.
        if let Some(created) = emby_timestamp(item.added_at) {
            object.insert("DateCreated".to_owned(), Value::String(created));
        }
        if let Some(saved) = emby_timestamp(item.updated_at) {
            object.insert("DateLastSaved".to_owned(), Value::String(saved.clone()));
            object.insert("DateModified".to_owned(), Value::String(saved));
        }
        object.insert(
            "Path".to_owned(),
            Value::String(emby_safe_path(item, default_source)),
        );
        if matches!(item.item_type.as_str(), "MOVIE" | "SERIES") {
            object.insert("OfficialRating".to_owned(), Value::String(String::new()));
        }
        if item.item_type == "SERIES" {
            object.extend([
                ("AirDays".to_owned(), Value::Array(Vec::new())),
                ("DisplayOrder".to_owned(), Value::String("Aired".to_owned())),
            ]);
            emby_insert_optional(&mut object, "Status", item.status.clone().map(Value::from));
        }
        if let Some(file_name) = emby_file_name(item, default_source) {
            object.insert("FileName".to_owned(), Value::String(file_name));
        }
        if !is_folder {
            emby_insert_optional(
                &mut object,
                "PartCount",
                default_source.map(|source| {
                    Value::from(crate::application::catalog::catalog_source_part_count(
                        &item.media_sources,
                        source,
                    ))
                }),
            );
            emby_insert_optional(
                &mut object,
                "Container",
                default_source
                    .and_then(|source| source.container.as_deref())
                    .map(|value| Value::String(emby_container_name(value).to_owned())),
            );
            emby_insert_optional(
                &mut object,
                "Size",
                default_source
                    .and_then(|source| source.size)
                    .map(Value::from),
            );
            emby_insert_optional(
                &mut object,
                "Bitrate",
                default_source
                    .and_then(|source| source.bitrate)
                    .map(Value::from),
            );
            if let Some(width) = emby_video_stream_dimension(default_source, "Width") {
                object.insert("Width".to_owned(), Value::from(width));
            }
            if let Some(height) = emby_video_stream_dimension(default_source, "Height") {
                object.insert("Height".to_owned(), Value::from(height));
            }
        }
        emby_insert_optional(
            &mut object,
            "CollectionType",
            (item.item_type == "BOX_SET").then(|| Value::String("movies".to_owned())),
        );
        emby_insert_optional(
            &mut object,
            "PrimaryImageItemId",
            tags.poster.map(|_| Value::String(public_item_id)),
        );
        emby_insert_optional(
            &mut object,
            "SeriesId",
            series_id.as_ref().map(|value| Value::String(value.clone())),
        );
        emby_insert_optional(
            &mut object,
            "SeriesName",
            item.series_name.clone().map(Value::String),
        );
        emby_insert_optional(
            &mut object,
            "SeriesPrimaryImageTag",
            tags.series_primary.map(|tag| Value::String(tag.to_owned())),
        );
        emby_insert_optional(&mut object, "SeasonName", season_name.map(Value::String));
        emby_insert_optional(
            &mut object,
            "ParentLogoItemId",
            series_id.as_ref().map(|value| Value::String(value.clone())),
        );
        emby_insert_optional(
            &mut object,
            "ParentBackdropItemId",
            series_id.as_ref().map(|value| Value::String(value.clone())),
        );
        emby_insert_optional(&mut object, "SeasonId", season_id.map(Value::String));
        emby_insert_optional(&mut object, "IndexNumber", index_number.map(Value::from));
        emby_insert_optional(
            &mut object,
            "ParentIndexNumber",
            item.season_number.map(Value::from),
        );
        emby_insert_optional(&mut object, "Index", item.episode_number.map(Value::from));
        emby_insert_optional(
            &mut object,
            "ProductionYear",
            item.production_year.map(Value::from),
        );
        emby_insert_optional(
            &mut object,
            "PremiereDate",
            emby_datetime(item.premiere_date.as_deref()),
        );
        emby_insert_optional(&mut object, "CommunityRating", item.rating.map(Value::from));
        emby_insert_optional(
            &mut object,
            "Overview",
            item.overview.clone().map(Value::String),
        );
        emby_insert_optional(&mut object, "RunTimeTicks", runtime_ticks.map(Value::from));
        emby_insert_optional(&mut object, "ChildCount", child_count.map(Value::from));
        emby_insert_optional(
            &mut object,
            "RecursiveItemCount",
            recursive_item_count.map(Value::from),
        );
        if item.item_type == "EPISODE" {
            emby_insert_optional(
                &mut object,
                "ParentLogoImageTag",
                tags.series_logo.map(|tag| Value::String(tag.to_owned())),
            );
            emby_insert_optional(
                &mut object,
                "ParentThumbImageTag",
                tags.series_thumb.map(|tag| Value::String(tag.to_owned())),
            );
            emby_insert_optional(
                &mut object,
                "ParentThumbItemId",
                series_id.map(Value::String),
            );
        }
        if let Some(aspect_ratio) = primary_image_aspect_ratio {
            object.insert(
                "PrimaryImageAspectRatio".to_owned(),
                Value::from(aspect_ratio),
            );
        }
    } else {
        if matches!(item.item_type.as_str(), "SEASON" | "EPISODE") {
            emby_insert_optional(
                &mut object,
                "SeriesId",
                series_id.as_ref().map(|value| Value::String(value.clone())),
            );
            emby_insert_optional(
                &mut object,
                "SeriesName",
                item.series_name.clone().map(Value::String),
            );
            emby_insert_optional(
                &mut object,
                "SeriesPrimaryImageTag",
                tags.series_primary.map(|tag| Value::String(tag.to_owned())),
            );
            emby_insert_optional(&mut object, "SeasonName", season_name.map(Value::String));
            emby_insert_optional(
                &mut object,
                "ParentLogoItemId",
                series_id.as_ref().map(|value| Value::String(value.clone())),
            );
            emby_insert_optional(
                &mut object,
                "ParentBackdropItemId",
                series_id.as_ref().map(|value| Value::String(value.clone())),
            );
            object.insert(
                "ParentBackdropImageTags".to_owned(),
                Value::Array(
                    tags.series_fanart_tags
                        .iter()
                        .map(|tag| Value::String((*tag).to_owned()))
                        .collect(),
                ),
            );
            emby_insert_optional(&mut object, "IndexNumber", index_number.map(Value::from));
            emby_insert_optional(&mut object, "ChildCount", child_count.map(Value::from));
            if item.item_type == "EPISODE" {
                emby_insert_optional(&mut object, "SeasonId", season_id.map(Value::String));
                emby_insert_optional(
                    &mut object,
                    "ParentIndexNumber",
                    item.season_number.map(Value::from),
                );
                emby_insert_optional(&mut object, "Index", item.episode_number.map(Value::from));
            }
        }
        if field_set.includes(EmbyField::BasicSyncInfo) {
            object.insert("SupportsSync".to_owned(), Value::Bool(supports_sync));
        }
        let want_date_modified = field_set.includes(EmbyField::DateModified);
        let want_date_created = field_set.includes(EmbyField::DateCreated);
        let want_date_last_saved = field_set.includes(EmbyField::DateLastSaved);
        let updated_timestamp = (want_date_modified || want_date_last_saved)
            .then(|| emby_timestamp(item.updated_at))
            .flatten();
        if want_date_modified && let Some(modified) = updated_timestamp.as_ref() {
            object.insert("DateModified".to_owned(), Value::String(modified.clone()));
        }
        if (want_date_created || want_date_last_saved)
            && let Some(created) = emby_timestamp(item.added_at)
        {
            if want_date_created {
                object.insert("DateCreated".to_owned(), Value::String(created.clone()));
            }
            if want_date_last_saved {
                object.insert(
                    "DateLastSaved".to_owned(),
                    Value::String(updated_timestamp.unwrap_or(created)),
                );
            }
        }
        if field_set.includes(EmbyField::Path) {
            object.insert(
                "Path".to_owned(),
                Value::String(emby_safe_path(item, default_source)),
            );
        }
        if field_set.includes(EmbyField::CanDownload) {
            object.insert(
                "CanDownload".to_owned(),
                Value::Bool(can_download && !is_folder),
            );
        }
        if field_set.includes(EmbyField::CanDelete) {
            object.insert("CanDelete".to_owned(), Value::Bool(can_delete));
        }
        if field_set.includes(EmbyField::Overview) {
            emby_insert_optional(
                &mut object,
                "Overview",
                item.overview.clone().map(Value::String),
            );
        }
        if field_set.includes(EmbyField::PremiereDate)
            || (item.item_type == "EPISODE" && field_set.includes(EmbyField::MediaSources))
        {
            emby_insert_optional(
                &mut object,
                "PremiereDate",
                emby_datetime(item.premiere_date.as_deref()),
            );
        }
        if field_set.includes(EmbyField::ProviderIds) {
            object.insert(
                "ProviderIds".to_owned(),
                json!(emby_provider_ids(&item.provider_ids)),
            );
        }
        if field_set.includes(EmbyField::People) {
            // Catalog pages do not load the potentially large people snapshot;
            // preserve Emby's non-null collection contract for clients that
            // map this field eagerly. Full item details add the populated list.
            object.insert("People".to_owned(), Value::Array(Vec::new()));
        }
        if field_set.includes(EmbyField::Genres) {
            object.insert("Genres".to_owned(), Value::Array(Vec::new()));
            object.insert("GenreItems".to_owned(), Value::Array(Vec::new()));
        } else if field_set.includes(EmbyField::GenreItems) {
            object.insert("GenreItems".to_owned(), Value::Array(Vec::new()));
        }
        if field_set.includes(EmbyField::ProductionYear) {
            emby_insert_optional(
                &mut object,
                "ProductionYear",
                item.production_year.map(Value::from),
            );
        }
        if field_set.includes(EmbyField::CommunityRating) {
            emby_insert_optional(&mut object, "CommunityRating", item.rating.map(Value::from));
        }
        if field_set.includes(EmbyField::RunTimeTicks) {
            emby_insert_optional(&mut object, "RunTimeTicks", runtime_ticks.map(Value::from));
        }
        if field_set.includes(EmbyField::ChildCount) {
            emby_insert_optional(&mut object, "ChildCount", child_count.map(Value::from));
        }
        if field_set.includes(EmbyField::RecursiveItemCount) {
            emby_insert_optional(
                &mut object,
                "RecursiveItemCount",
                recursive_item_count.map(Value::from),
            );
        }
        if field_set.includes(EmbyField::Container) || field_set.includes(EmbyField::MediaSources) {
            emby_insert_optional(
                &mut object,
                "Container",
                default_source
                    .and_then(|source| source.container.as_deref())
                    .map(|value| Value::String(emby_container_name(value).to_owned())),
            );
        }
        if field_set.includes(EmbyField::Size) {
            emby_insert_optional(
                &mut object,
                "Size",
                default_source
                    .and_then(|source| source.size)
                    .map(Value::from),
            );
        }
        if field_set.includes(EmbyField::Bitrate) || field_set.includes(EmbyField::MediaSources) {
            emby_insert_optional(
                &mut object,
                "Bitrate",
                default_source
                    .and_then(|source| source.bitrate)
                    .map(Value::from),
            );
        }
        if item.item_type == "EPISODE" {
            emby_insert_optional(
                &mut object,
                "ParentLogoImageTag",
                tags.series_logo.map(|tag| Value::String(tag.to_owned())),
            );
            emby_insert_optional(
                &mut object,
                "ParentThumbImageTag",
                tags.series_thumb.map(|tag| Value::String(tag.to_owned())),
            );
            emby_insert_optional(
                &mut object,
                "ParentThumbItemId",
                series_id.map(Value::String),
            );
        }
        if field_set.includes(EmbyField::PrimaryImageAspectRatio) {
            emby_insert_optional(
                &mut object,
                "PrimaryImageAspectRatio",
                primary_image_aspect_ratio.map(Value::from),
            );
        }
    }
    let mut value = Value::Object(object);
    let include_media_streams = !is_folder
        && (field_set.is_all()
            || field_set.includes(EmbyField::MediaStreams)
            || field_set.includes(EmbyField::MediaSources));
    if !is_folder
        && field_set.includes(EmbyField::MediaSources)
        && let Value::Object(object) = &mut value
    {
        let include_chapters = field_set.includes(EmbyField::Chapters);
        object.insert(
            "MediaSources".to_owned(),
            Value::Array(
                item.media_sources
                    .iter()
                    .map(|source| {
                        let mut value = emby_media_source_json_for_item_with_chapters(
                            item,
                            source,
                            include_media_streams,
                            false,
                            include_chapters,
                            chapters_by_source,
                        );
                        if let Value::Object(object) = &mut value {
                            object.insert(
                                "RunTimeTicks".to_owned(),
                                emby_source_runtime_ticks(item, source)
                                    .map(Value::from)
                                    .unwrap_or(Value::Null),
                            );
                        }
                        value
                    })
                    .collect(),
            ),
        );
    }
    if !is_folder
        && include_top_level_media_streams
        && let Value::Object(object) = &mut value
    {
        object.insert(
            "MediaStreams".to_owned(),
            Value::Array(
                default_source
                    .map(|source| {
                        source
                            .streams
                            .iter()
                            .map(|stream| emby_media_source_stream_json(&item.id, source, stream))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
        );
    }
    if !is_folder
        && field_set.includes(EmbyField::Chapters)
        && let Value::Object(object) = &mut value
    {
        object.insert(
            "Chapters".to_owned(),
            Value::Array(
                default_source
                    .map(|source| emby_source_chapters_json(source, chapters_by_source))
                    .unwrap_or_default(),
            ),
        );
    }
    apply_emby_nfo_details_with_field_set(&mut value, item, nfo, field_set);
    value
}

fn apply_emby_nfo_details_with_field_set(
    value: &mut Value,
    item: &CatalogItem,
    nfo: Option<&LocalNfoDetails>,
    field_set: EmbyFieldSet,
) {
    let Some(nfo) = nfo else {
        return;
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };

    if field_set.includes(EmbyField::CommunityRating)
        && let Some(rating) = nfo.rating
    {
        object.insert("CommunityRating".to_owned(), json!(rating));
    }
    if field_set.includes(EmbyField::PremiereDate)
        && let Some(date) = nfo
            .premiered
            .as_deref()
            .or(nfo.release_date.as_deref())
            .or(nfo.aired.as_deref())
            .or(item.premiere_date.as_deref())
    {
        object.insert(
            "PremiereDate".to_owned(),
            emby_datetime(Some(date)).unwrap_or(Value::Null),
        );
    }
    if field_set.includes(EmbyField::EndDate)
        && let Some(date) = nfo.last_air_date.as_deref()
    {
        object.insert(
            "EndDate".to_owned(),
            emby_datetime(Some(date)).unwrap_or(Value::Null),
        );
    }
    if field_set.includes(EmbyField::RunTimeTicks)
        && let Some(runtime) = nfo.runtime
        && let Some(runtime_ticks) = i64::from(runtime)
            .checked_mul(60)
            .and_then(|value| value.checked_mul(10_000_000))
    {
        object.insert("RunTimeTicks".to_owned(), json!(runtime_ticks));
    }
    if field_set.includes(EmbyField::OriginalLanguage)
        && let Some(language) = nfo.original_language.as_deref()
    {
        object.insert("OriginalLanguage".to_owned(), json!(language));
    }
    if field_set.includes(EmbyField::Status)
        && let Some(status) = nfo.status.as_deref()
    {
        object.insert("Status".to_owned(), json!(status));
    }
    if field_set.includes(EmbyField::OfficialRating)
        && let Some(certification) = nfo.certification.as_deref()
    {
        object.insert("OfficialRating".to_owned(), json!(certification));
    }
    if field_set.includes(EmbyField::ProviderIds) {
        let mut provider_ids = item.provider_ids.clone();
        provider_ids.extend(nfo.provider_ids.clone());
        object.insert(
            "ProviderIds".to_owned(),
            json!(emby_provider_ids(&provider_ids)),
        );
    }
    if field_set.includes(EmbyField::Taglines)
        && !nfo.tagline.as_deref().unwrap_or_default().is_empty()
    {
        object.insert("Taglines".to_owned(), json!([nfo.tagline]));
    }
    if field_set.includes(EmbyField::Genres) && !nfo.genres.is_empty() {
        object.insert("Genres".to_owned(), json!(nfo.genres));
    }
    if field_set.includes(EmbyField::GenreItems) && !nfo.genres.is_empty() {
        object.insert(
            "GenreItems".to_owned(),
            json!(
                nfo.genres
                    .iter()
                    .map(|name| {
                        json!({
                            "Name": name,
                            "Id": emby_stable_named_id("genre", name),
                        })
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    if field_set.includes(EmbyField::Studios) && !nfo.studios.is_empty() {
        object.insert(
            "Studios".to_owned(),
            json!(
                nfo.studios
                    .iter()
                    .map(|name| {
                        json!({
                            "Name": name,
                            "Id": emby_stable_named_id("studio", name),
                        })
                    })
                    .collect::<Vec<_>>()
            ),
        );
    }
    if field_set.includes(EmbyField::RemoteTrailers) && !nfo.trailers.is_empty() {
        let trailers = nfo
            .trailers
            .iter()
            .enumerate()
            .map(|(index, url)| json!({ "Url": url, "Name": format!("Trailer {}", index + 1) }))
            .collect::<Vec<_>>();
        object.insert("RemoteTrailers".to_owned(), json!(trailers));
    }
    if (field_set.includes(EmbyField::ExternalUrls) || field_set.includes(EmbyField::HomePageUrl))
        && let Some(website) = nfo.website.as_deref()
    {
        object.insert(
            "ExternalUrls".to_owned(),
            json!([{ "Name": "Website", "Url": website }]),
        );
    }
}

pub(in super::super) fn emby_insert_optional(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<Value>,
) {
    if let Some(value) = value {
        object.insert(key.to_owned(), value);
    }
}

/// Lowercase hex encoder using a single pre-sized allocation instead of
/// per-byte `format!("{byte:02x}")` heap allocations on hot Emby DTO paths.
pub(super) fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Encodes `"{prefix}-{lower_hex(bytes)}"` in a single allocation.
pub(super) fn encode_lower_hex_with_prefix(prefix: &str, bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(prefix.len() + 1 + bytes.len() * 2);
    out.push_str(prefix);
    out.push('-');
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Stable, server-local identifier that mirrors Emby's per-item Etag. Emby uses
/// a content hash; Lux derives one from the item id so it stays stable across
/// requests without leaking library paths.
pub(in super::super) fn emby_item_etag(item_id: &str) -> String {
    encode_lower_hex(&Sha256::digest(item_id.as_bytes()))
}

/// Emby serializes timestamps as UTC with seven fractional digits, e.g.
/// `2026-03-29T17:51:26.0000000Z`. Lux stores unix seconds in user state.
pub(in super::super) fn emby_timestamp(unix_seconds: i64) -> Option<String> {
    let datetime = time::OffsetDateTime::from_unix_timestamp(unix_seconds).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.0000000Z",
        datetime.year(),
        u8::from(datetime.month()),
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second(),
    ))
}

/// Emby exposes a display filename on every item DTO. Lux does not store source
/// file names, so derive a stable, harmless label from the title and container.
pub(in super::super) fn emby_file_name(
    item: &CatalogItem,
    default_source: Option<&CatalogSource>,
) -> Option<String> {
    if matches!(
        item.item_type.as_str(),
        "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
    ) {
        return Some(item.title.clone());
    }
    let container = default_source
        .and_then(|source| source.container.as_deref())
        .filter(|value| !value.is_empty())
        .unwrap_or("strm");
    Some(format!("{}.{}", item.title, container))
}

/// Emby clients use `mkv` for Matroska media, while ffprobe reports the
/// container as `matroska,webm`. Keep this normalization at the Emby boundary
/// and leave the stored probe value unchanged.
pub(in super::super) fn emby_container_name(container: &str) -> &str {
    if container.eq_ignore_ascii_case("matroska,webm") {
        "mkv"
    } else {
        container
    }
}

/// Emby's PlaybackInfo wire value for Matroska uses the `mkv` file extension.
/// Normalize all probe aliases so clients and external Emby proxies select
/// the standard `/Videos/.../stream.mkv` entrypoint.
pub(in super::super) fn emby_playback_container_name(container: &str) -> &str {
    if ["mkv", "matroska", "matroska,webm"]
        .iter()
        .any(|value| container.eq_ignore_ascii_case(value))
    {
        "mkv"
    } else {
        emby_container_name(container)
    }
}

/// Fallback path for Emby item DTOs. Authorized STRM DTOs replace this label
/// with the indexed `.strm` filesystem path; STRM media-source paths keep the
/// raw external playback target while local media sources use synthetic paths.
pub(in super::super) fn emby_safe_path(
    item: &CatalogItem,
    default_source: Option<&CatalogSource>,
) -> String {
    let title = &item.title;
    if matches!(
        item.item_type.as_str(),
        "SERIES" | "SEASON" | "BOX_SET" | "FOLDER"
    ) {
        return format!("/media/{}/{title}", item.library_id);
    }
    let container = if default_source.is_some_and(|source| source.source_kind == "STRM_URL") {
        "strm"
    } else {
        default_source
            .and_then(|source| source.container.as_deref())
            .filter(|value| !value.is_empty())
            .unwrap_or("strm")
    };
    format!("/media/{}/{title}.{container}", item.library_id)
}

fn emby_media_source_display_name(source: &CatalogSource) -> &str {
    // Emby clients display the media filename as the source label. Keep the
    // quality and edition labels available in their dedicated DTO fields and
    // use them only when no filename is available.
    source
        .file_name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            source
                .edition_name
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            source
                .quality_label
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or("Default")
}

fn emby_safe_media_source_file_name(raw: &str) -> Option<&str> {
    raw.trim()
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !matches!(*value, "." | ".."))
}

fn emby_synthetic_media_source_path(
    scope_id: &str,
    source: &CatalogSource,
    preferred_fallback_label: Option<&str>,
) -> Option<String> {
    if source.source_kind != "LOCAL_FILE" {
        return source.external_url.clone();
    }
    if let Some(file_name) = source
        .file_name
        .as_deref()
        .and_then(emby_safe_media_source_file_name)
    {
        return Some(format!("/media/{scope_id}/{file_name}"));
    }
    let label = preferred_fallback_label
        .and_then(emby_safe_media_source_file_name)
        .or_else(|| emby_safe_media_source_file_name(emby_media_source_display_name(source)))
        .unwrap_or("Default");
    let container = source
        .container
        .as_deref()
        .map(emby_playback_container_name)
        .filter(|value| {
            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
    if let Some(container) = container {
        let suffix = format!(".{container}");
        let already_suffixed = label
            .get(label.len().saturating_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(&suffix));
        if !already_suffixed {
            return Some(format!("/media/{scope_id}/{label}.{container}"));
        }
    }
    Some(format!("/media/{scope_id}/{label}"))
}

/// Builds the Emby `MediaSourceInfo.Path` value for an item's media source.
///
/// STRM sources preserve their raw external target so downstream Emby 302
/// proxies continue to inspect the playback target directly. Local files have
/// no `external_url`, and emitting `null` causes strict Emby clients (such as
/// Filmly) to fail while deserializing episode and playback payloads. Reuse the
/// synthetic `/media/{library_id}/...` shape so host filesystem paths stay
/// hidden and unprobed local files never receive a misleading `.strm` suffix.
pub(in super::super) fn emby_safe_media_source_path(
    item: &CatalogItem,
    source: &CatalogSource,
) -> Option<String> {
    emby_synthetic_media_source_path(&item.library_id, source, Some(item.title.as_str()))
}

/// Reads a video stream dimension (Width or Height) from the default source's
/// probe details, matching Emby's per-item Width/Height fields.
pub(in super::super) fn emby_video_stream_dimension(
    default_source: Option<&CatalogSource>,
    emby_key: &str,
) -> Option<i64> {
    let stream = default_source?
        .streams
        .iter()
        .find(|stream| stream.stream_type.eq_ignore_ascii_case("video"))?;
    let value = stream
        .details
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(emby_key))?
        .1;
    value.as_i64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<i64>().ok())
    })
}

pub(in super::super) async fn emby_primary_image_aspect_ratio(
    state: &ReadyAppState,
    principal: AccessPrincipal,
    item_id: &str,
) -> Option<f64> {
    if let Some((width, height)) = state
        .catalog()
        .find_primary_image_dimensions(item_id)
        .await
        .ok()?
        && width > 0
        && height > 0
    {
        return Some(f64::from(width) / f64::from(height));
    }

    let images = state.images();
    let image = images
        .resolve(principal, item_id, "POSTER", 0)
        .await
        .ok()??;
    let dimensions = read_image_dimensions(&image.path).await?;
    let width = dimensions.0;
    let height = dimensions.1;
    if width <= 0 || height <= 0 {
        return None;
    }
    let _ = state
        .catalog()
        .set_item_image_dimensions(item_id, "POSTER", 0, width, height)
        .await;
    Some(f64::from(width) / f64::from(height))
}

pub(in super::super) fn emby_datetime(value: Option<&str>) -> Option<Value> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let value = if value.contains('T') {
        value.to_owned()
    } else {
        format!("{value}T00:00:00.0000000Z")
    };
    Some(json!(value))
}

pub(in super::super) fn emby_provider_ids(
    provider_ids: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if provider_ids.is_empty() {
        return BTreeMap::new();
    }
    crate::application::metadata::normalize_provider_ids(provider_ids)
        .into_iter()
        .map(|(name, value)| {
            let mapped = match name.as_str() {
                "tmdb" => "Tmdb",
                "tvdb" => "Tvdb",
                "imdb" => "Imdb",
                _ => name.as_str(),
            };
            (mapped.to_owned(), value)
        })
        .collect()
}

#[cfg(test)]
pub(in super::super) fn emby_media_source_json_with_resolver(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
) -> Value {
    emby_media_source_json_with_resolver_and_chapters(
        item_id,
        source,
        include_media_streams,
        strm_resolver_available,
        true,
    )
}

pub(in super::super) fn emby_item_runtime_ticks(
    item: &crate::application::catalog::CatalogItem,
) -> Option<i64> {
    item.runtime_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| {
            item.media_sources
                .iter()
                .find(|source| source.is_default)
                .and_then(|source| source.duration_ticks)
                .filter(|ticks| *ticks > 0)
        })
        .or_else(|| {
            item.media_sources
                .iter()
                .find_map(|source| source.duration_ticks)
                .filter(|ticks| *ticks > 0)
        })
}

pub(in super::super) fn emby_source_runtime_ticks(
    item: &crate::application::catalog::CatalogItem,
    source: &crate::application::catalog::CatalogSource,
) -> Option<i64> {
    source
        .duration_ticks
        .filter(|ticks| *ticks > 0)
        .or_else(|| emby_item_runtime_ticks(item))
}

pub(in super::super) fn emby_media_source_json_for_item(
    item: &CatalogItem,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
) -> Value {
    emby_media_source_json_for_item_with_chapters(
        item,
        source,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        None,
    )
}

fn emby_media_source_json_for_item_with_chapters(
    item: &CatalogItem,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
    chapters_by_source: Option<&HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
) -> Value {
    let media_source_path = emby_safe_media_source_path(item, source);
    emby_media_source_json_with_path(
        &item.id,
        source,
        media_source_path,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        chapters_by_source,
    )
}

#[cfg(test)]
pub(in super::super) fn emby_media_source_json_with_resolver_and_chapters(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
) -> Value {
    let public_item_id = emby_public_id(item_id);
    let media_source_path = emby_synthetic_media_source_path(&public_item_id, source, None);
    emby_media_source_json_with_path(
        item_id,
        source,
        media_source_path,
        include_media_streams,
        strm_resolver_available,
        include_chapters,
        None,
    )
}

fn emby_media_source_json_with_path(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    media_source_path: Option<String>,
    include_media_streams: bool,
    strm_resolver_available: bool,
    include_chapters: bool,
    chapters_by_source: Option<&HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
) -> Value {
    let public_item_id = emby_public_id(item_id);
    let strm_target_kind = (source.source_kind == "STRM_URL").then(|| {
        source
            .external_url
            .as_deref()
            .map(classify_strm_target)
            .map_or(StrmTargetKind::Empty, |target| target.kind)
    });
    // External Emby proxies consume the raw Path for both URL and path STRM
    // targets. Keep their wire representation identical while preserving the
    // URL resolver as Lux's direct-play fallback when no proxy takes over.
    let is_proxy_compatible_strm_target = emby_source_needs_proxy_identity(source);
    let is_resolver_target = strm_resolver_available
        && matches!(
            strm_target_kind,
            Some(StrmTargetKind::Smb | StrmTargetKind::Ftp)
        );
    let direct_stream_url = if source.source_kind == "LOCAL_FILE"
        || is_proxy_compatible_strm_target
        || is_resolver_target
    {
        Some(emby_media_source_stream_url(item_id, source))
    } else {
        None
    };
    let is_remote_playback =
        is_resolver_target || matches!(strm_target_kind, Some(StrmTargetKind::Url));
    let is_playable =
        source.source_kind == "LOCAL_FILE" || is_proxy_compatible_strm_target || is_remote_playback;
    let default_audio_stream_index = source
        .streams
        .iter()
        .find(|stream| stream.stream_type == "AUDIO" && stream.is_default)
        .or_else(|| {
            source
                .streams
                .iter()
                .find(|stream| stream.stream_type == "AUDIO")
        })
        .map(|stream| stream.index)
        .unwrap_or(-1);
    let media_source_name = emby_media_source_display_name(source);
    let mut value = json!({
        "Id": emby_public_source_id(&source.id, &source.source_kind),
        "ItemId": public_item_id,
        "Name": media_source_name,
        "Edition": source.edition_name,
        "Quality": source.quality_label,
        "VideoType": source.quality_label,
        "Container": source
            .container
            .as_deref()
            .map(emby_playback_container_name),
        "Size": source.size,
        "Bitrate": source.bitrate,
        "RunTimeTicks": source.duration_ticks,
        "Path": media_source_path,
        "IsDefault": source.is_default,
        "Protocol": if is_remote_playback { "Http" } else { "File" },
        "Type": "Default",
        "IsRemote": is_remote_playback,
        "SupportsDirectPlay": is_playable,
        "SupportsDirectStream": is_playable,
        "SupportsProbing": !source.probe_status.eq_ignore_ascii_case("FAILED"),
        // Emby advertises transcoding capability for external URL/path STRM
        // sources even when the external playback proxy owns the actual
        // fallback. Lux still does not create a local HLS session for these
        // sources; the capability bit keeps the external Emby contract
        // compatible with the upstream response.
        "SupportsTranscoding": is_proxy_compatible_strm_target,
        "DirectStreamUrl": direct_stream_url,
        // Android clients deserialize this compatibility field as a number,
        // even while a source is waiting for media probing and has no audio
        // stream yet. Keep the wire type numeric without selecting a video
        // stream as audio.
        "DefaultAudioStreamIndex": default_audio_stream_index,
        "Formats": [],
        "HasMixedProtocols": false,
        "IsInfiniteStream": false,
        "ReadAtNativeFramerate": false,
        "RequiredHttpHeaders": {},
        "RequiresClosing": false,
        "RequiresOpening": false,
        "RequiresLooping": false,
        // Some Android clients use an independent media request stack and
        // drop the Emby auth headers sent to PlaybackInfo. This standard Emby
        // flag tells them to append the current API key to the direct URL,
        // while keeping the long-lived token out of the response URL itself.
        "AddApiKeyToDirectStreamUrl": true,
    });
    if include_chapters && let Value::Object(object) = &mut value {
        object.insert(
            "Chapters".to_owned(),
            Value::Array(emby_source_chapters_json(source, chapters_by_source)),
        );
    }
    if include_media_streams && let Value::Object(object) = &mut value {
        object.insert(
            "MediaStreams".to_owned(),
            Value::Array(
                source
                    .streams
                    .iter()
                    .map(|stream| emby_media_source_stream_json(item_id, source, stream))
                    .collect(),
            ),
        );
    }
    value
}

pub(in super::super) fn emby_source_needs_strm_resolver(
    source: &crate::application::catalog::CatalogSource,
) -> bool {
    source.source_kind == "STRM_URL"
        && source.external_url.as_deref().is_some_and(|target| {
            matches!(
                classify_strm_target(target).kind,
                StrmTargetKind::Smb | StrmTargetKind::Ftp
            )
        })
}

pub(in super::super) fn emby_media_source_stream_url(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
) -> String {
    emby_media_source_stream_url_parts(
        item_id,
        &source.id,
        &source.source_kind,
        source.container.as_deref(),
    )
}

pub(in super::super) fn emby_media_source_stream_url_parts(
    item_id: &str,
    source_id: &str,
    source_kind: &str,
    container: Option<&str>,
) -> String {
    let item_id = emby_public_id(item_id);
    let stream_suffix = container
        .map(emby_container_name)
        .filter(|container| !(source_kind == "STRM_URL" && container.eq_ignore_ascii_case("strm")))
        .filter(|container| {
            !container.is_empty() && container.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .map(|container| format!(".{container}"))
        .unwrap_or_default();
    let source_id = emby_public_source_id(source_id, source_kind);
    format!("/Videos/{item_id}/stream{stream_suffix}?MediaSourceId={source_id}")
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn emby_signed_direct_stream_url(
    service: &WebPlaybackSessionService,
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    user: &UserRecord,
    play_session_id: &str,
    expires_at: i64,
    api_key: Option<&str>,
    device_id: &str,
) -> Option<String> {
    emby_signed_direct_stream_url_parts(
        service,
        item_id,
        EmbyStreamSourceParts {
            id: &source.id,
            kind: &source.source_kind,
            container: source.container.as_deref(),
        },
        user,
        play_session_id,
        expires_at,
        api_key,
        device_id,
    )
}

/// The source fields an Emby stream URL is built from.
pub(in super::super) struct EmbyStreamSourceParts<'a> {
    pub(in super::super) id: &'a str,
    pub(in super::super) kind: &'a str,
    pub(in super::super) container: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn emby_signed_direct_stream_url_parts(
    service: &WebPlaybackSessionService,
    item_id: &str,
    source: EmbyStreamSourceParts<'_>,
    user: &UserRecord,
    play_session_id: &str,
    expires_at: i64,
    api_key: Option<&str>,
    device_id: &str,
) -> Option<String> {
    let user_id = user.id.to_string();
    let signature = service.sign_emby_direct_stream_v2(
        &user_id,
        user.is_admin,
        item_id,
        source.id,
        play_session_id,
        expires_at,
    )?;
    let mut url =
        emby_media_source_stream_url_parts(item_id, source.id, source.kind, source.container);
    // Emby's standard video endpoint requires the PlaybackInfo session ID and
    // uses `static=true` to select direct streaming. External proxies use the
    // same context to associate the independent media request with playback.
    if !device_id.is_empty() && !device_id.eq_ignore_ascii_case("unknown") {
        url.push_str("&DeviceId=");
        url.push_str(&percent_encode_filename(device_id));
    }
    url.push_str("&PlaySessionId=");
    url.push_str(&percent_encode_filename(play_session_id));
    url.push_str("&static=true");
    if let Some(api_key) = api_key.filter(|api_key| !api_key.is_empty()) {
        // Some clients advertise AddApiKeyToDirectStreamUrl but drop the
        // token on their independent media request. External proxies need
        // the token to map the request back to the proxy user before
        // resolving a STRM.
        url.push_str("&api_key=");
        url.push_str(&percent_encode_filename(api_key));
    }
    // Some external Emby proxies use the standard UserId query parameter as
    // their local username/identity lookup key. Lux's UUID is intentionally
    // kept in the signed ticket; the login name is only an untrusted proxy
    // hint and never authorizes the Lux request.
    url.push_str("&UserId=");
    url.push_str(&percent_encode_filename(&user.username_normalized));
    url.push_str("&luxPlaybackUserId=");
    url.push_str(&percent_encode_filename(&user_id));
    url.push_str("&luxPlaybackAdmin=");
    url.push_str(if user.is_admin { "1" } else { "0" });
    url.push_str("&luxPlaybackTicketVersion=");
    url.push_str(EMBY_DIRECT_STREAM_TICKET_VERSION);
    url.push_str("&luxPlaybackExpires=");
    url.push_str(&expires_at.to_string());
    url.push_str("&luxPlaybackSignature=");
    url.push_str(&percent_encode_filename(&signature));
    Some(url)
}

fn emby_chapter_parts_json(
    start_position_ticks: i64,
    name: Option<&str>,
    marker_type: &str,
    chapter_index: i64,
) -> Value {
    let mut value = json!({
        "StartPositionTicks": start_position_ticks,
        "MarkerType": match marker_type {
            "INTRO_START" => "IntroStart",
            "INTRO_END" => "IntroEnd",
            "CREDITS_START" => "CreditsStart",
            _ => "Chapter",
        },
        "ChapterIndex": chapter_index,
    });
    if let Some(name) = name.filter(|name| !name.is_empty())
        && let Value::Object(object) = &mut value
    {
        object.insert("Name".to_owned(), json!(name));
    }
    value
}

fn emby_source_chapters_json(
    source: &crate::application::catalog::CatalogSource,
    chapters_by_source: Option<&HashMap<String, Vec<crate::storage::StoredMediaChapter>>>,
) -> Vec<Value> {
    match chapters_by_source {
        Some(by_source) => by_source
            .get(&source.id)
            .map(|chapters| {
                chapters
                    .iter()
                    .map(|chapter| {
                        emby_chapter_parts_json(
                            chapter.start_position_ticks,
                            chapter.name.as_deref(),
                            &chapter.marker_type,
                            chapter.chapter_index,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        None => source.chapters.iter().map(emby_chapter_json).collect(),
    }
}

pub(in super::super) fn emby_chapter_json(
    chapter: &crate::application::catalog::CatalogChapter,
) -> Value {
    emby_chapter_parts_json(
        chapter.start_position_ticks,
        chapter.name.as_deref(),
        &chapter.marker_type,
        chapter.chapter_index,
    )
}

pub(in super::super) fn is_http_strm_target(value: &str) -> bool {
    matches!(classify_strm_target(value).kind, StrmTargetKind::Url)
}

pub(in super::super) fn normalize_strm_http_location(value: &str) -> Option<HeaderValue> {
    if value.is_ascii() {
        return HeaderValue::from_str(value).ok();
    }
    if !is_http_strm_target(value) {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    HeaderValue::from_str(url.as_str()).ok()
}

/// Emby's `MediaType` is only set for playable items.
pub(super) fn emby_media_type(item_type: &str) -> Option<&'static str> {
    match item_type {
        "MOVIE" | "EPISODE" | "UNRESOLVED" | "VIDEO" => Some("Video"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        emby_item_etag, emby_provider_ids, encode_lower_hex, encode_lower_hex_with_prefix,
    };
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    #[test]
    fn emby_provider_ids_prefers_canonical_lowercase_key_over_mixed_case_duplicates() {
        let input = BTreeMap::from([
            ("Tmdb".to_owned(), "32798".to_owned()),
            ("tmdb".to_owned(), "91097".to_owned()),
            ("IMDB".to_owned(), "tt2".to_owned()),
            ("imdb".to_owned(), "tt1".to_owned()),
            ("Tvdb".to_owned(), "362356".to_owned()),
        ]);
        assert_eq!(
            emby_provider_ids(&input),
            BTreeMap::from([
                ("Imdb".to_owned(), "tt1".to_owned()),
                ("Tmdb".to_owned(), "91097".to_owned()),
                ("Tvdb".to_owned(), "362356".to_owned()),
            ])
        );
        assert!(emby_provider_ids(&BTreeMap::new()).is_empty());
    }

    #[test]
    fn lower_hex_encoders_match_sha256_etag_and_prefixed_ids() {
        assert_eq!(encode_lower_hex(&[0x00, 0x0a, 0xfe, 0x9b]), "000afe9b");
        assert_eq!(
            encode_lower_hex_with_prefix("genre", b"sci-fi"),
            "genre-7363692d6669"
        );
        let expected_etag = Sha256::digest(b"item-42")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(emby_item_etag("item-42"), expected_etag);
    }
}
