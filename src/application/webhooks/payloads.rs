use super::*;

pub(super) fn build_event_payload(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    data: Value,
) -> Result<Value, WebhookError> {
    let Value::Object(data) = data else {
        return Err(WebhookError::Invalid(
            "webhook event data must be a JSON object".to_owned(),
        ));
    };
    let mut data = data
        .into_iter()
        .filter(|(key, _)| event_field_allowed(event_type, key))
        .collect::<Map<_, _>>();
    data.insert("schemaVersion".to_owned(), json!(1));
    data.insert("eventId".to_owned(), json!(event_id));
    data.insert("eventType".to_owned(), json!(event_type.as_str()));
    data.insert("occurredAt".to_owned(), json!(occurred_at));
    data.insert("serverId".to_owned(), json!(server_id));
    let display_fields = notification_template::render(event_type.as_str(), occurred_at, &data);
    data.extend(display_fields);
    Ok(Value::Object(data))
}

/// External notifier plugins receive the Lux envelope plus the host-built Emby object under `emby`.
/// Plugins forward `emby` as-is, so the host stays the only place that builds payload text.
pub(super) fn external_event_payload(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    data: Value,
) -> Result<Value, WebhookError> {
    let raw = match &data {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let mut lux_payload = build_event_payload(server_id, event_id, event_type, occurred_at, data)?;
    let emby = build_emby_payload_from_lux(
        server_id,
        event_id,
        event_type,
        occurred_at,
        &lux_payload,
        raw,
    );
    if let Value::Object(object) = &mut lux_payload {
        object.insert("emby".to_owned(), emby);
    }
    Ok(lux_payload)
}

pub(super) fn build_event_payload_for_format(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    payload_format: WebhookPayloadFormat,
    data: Value,
) -> Result<Value, WebhookError> {
    // Keep the publisher's raw fields so the Emby adapter can read Emby-only fields. The Lux-native
    // payload above still applies its allow-list, so native output does not change.
    let raw = match &data {
        Value::Object(map) if payload_format != WebhookPayloadFormat::Lux => map.clone(),
        _ => Map::new(),
    };
    let lux_payload = build_event_payload(server_id, event_id, event_type, occurred_at, data)?;
    if payload_format == WebhookPayloadFormat::Lux {
        return Ok(lux_payload);
    }
    Ok(build_emby_payload_from_lux(
        server_id,
        event_id,
        event_type,
        occurred_at,
        &lux_payload,
        raw,
    ))
}

fn build_emby_payload_from_lux(
    server_id: &str,
    event_id: &str,
    event_type: WebhookEventType,
    occurred_at: i64,
    lux_payload: &Value,
    raw: Map<String, Value>,
) -> Value {
    let mut source = lux_payload.as_object().cloned().unwrap_or_default();
    for (key, value) in raw {
        source.entry(key).or_insert(value);
    }
    let lux_payload = Value::Object(source);
    let text = |key: &str| {
        lux_payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let is_resumed = event_type == WebhookEventType::PlaybackStarted
        && lux_payload.get("resumed").and_then(Value::as_bool) == Some(true);
    let is_test = event_type == WebhookEventType::JobFailed
        && lux_payload.get("test").and_then(Value::as_bool) == Some(true);
    let item_id = text("itemId");
    let play_session_id = text("playSessionId");
    let session_id = text("sessionId").or(play_session_id);
    let server_name = text("serverName")
        .or_else(|| text("libraryName"))
        .unwrap_or(server_id);
    let user_name = text("userName");
    let device_name = text("deviceName");
    let item_name = text("itemTitle").or_else(|| text("itemName"));
    let media_source = lux_payload
        .get("mediaSource")
        .filter(|value| value.is_object());
    let emby_event = if is_resumed {
        "playback.unpause"
    } else if is_test {
        "system.webhooktest"
    } else {
        emby_event_name(event_type)
    };
    let severity = match event_type {
        WebhookEventType::ScanFailed => "Error",
        WebhookEventType::JobFailed if !is_test => "Error",
        _ => "Info",
    };
    let mut payload = json!({
        "Event": emby_event,
        "EventId": event_id,
        "Timestamp": occurred_at,
        "Date": emby_date(occurred_at),
        "Severity": severity,
        "Server": { "Id": server_id, "Name": server_name, "Version": env!("CARGO_PKG_VERSION") },
        "ServerID": server_id,
        "ServerName": server_name,
        "TimeStamp": OffsetDateTime::from_unix_timestamp(occurred_at)
            .ok()
            .and_then(|value| value.format(&Rfc3339).ok())
            .unwrap_or_else(|| occurred_at.to_string()),
    });
    payload["Title"] = match (event_type, user_name, device_name, item_name) {
        (WebhookEventType::PlaybackStarted, Some(user), Some(device), Some(item)) if is_resumed => {
            json!(format!("{device} 上 {user} 已恢复播放 {item}"))
        }
        (WebhookEventType::PlaybackStarted, Some(user), Some(device), Some(item)) => {
            json!(format!("{user} 在 {device} 上开始播放 {item}"))
        }
        (WebhookEventType::PlaybackPaused, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已暂停播放 {item}"))
        }
        (WebhookEventType::PlaybackStopped, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已停止播放 {item}"))
        }
        (WebhookEventType::JobFailed, _, _, _) if is_test => json!("Test Notification"),
        (WebhookEventType::MediaAdded, _, _, Some(_)) => json!(text("title")),
        (WebhookEventType::MediaAdded, _, _, None) => {
            match (
                lux_payload.get("addedCount").and_then(Value::as_i64),
                text("libraryName"),
            ) {
                (Some(count), Some(library)) if count > 0 => {
                    json!(format!("{server_name} 上已添加了 {count} 项到 {library}"))
                }
                _ => json!(text("title")),
            }
        }
        (WebhookEventType::MediaRemoved, _, _, None) => {
            match (
                lux_payload.get("removedCount").and_then(Value::as_i64),
                text("libraryName"),
            ) {
                (Some(count), Some(library)) if count > 0 => {
                    json!(format!(
                        "{server_name} 上已移除了 {library} 中的 {count} 项"
                    ))
                }
                _ => json!(text("title")),
            }
        }
        _ => json!(text("title")),
    };
    // Emby sends a null description for pause/unpause and an empty one for start and stop.
    payload["Description"] = match event_type {
        WebhookEventType::PlaybackPaused => Value::Null,
        WebhookEventType::PlaybackStarted if is_resumed => Value::Null,
        event_type if event_type.is_playback() => json!(""),
        WebhookEventType::JobFailed if is_test => json!("Test Notification Description"),
        _ => json!(text("content").unwrap_or("")),
    };
    let payload_image_url = text("imageUrl");
    if let Some(image_url) = payload_image_url {
        payload["ImageUrl"] = json!(image_url);
        if image_url.contains("/Images/Backdrop") {
            payload["BackdropImageUrl"] = json!(image_url);
        } else {
            payload["PrimaryImageUrl"] = json!(image_url);
        }
    }
    if let Some(item_id) = item_id {
        payload["Item"] = json!({ "Id": item_id });
        payload["ItemID"] = json!(item_id);
    }
    let item_fields = [
        ("itemType", "ItemType"),
        ("itemName", "ItemName"),
        ("itemNameParent", "ItemNameParent"),
        ("itemNameGrandparent", "ItemNameGrandparent"),
        ("indexNumber", "ItemIndex"),
        ("parentIndexNumber", "ItemParentIndex"),
    ];
    for (source, target) in item_fields {
        if let Some(value) = lux_payload.get(source) {
            payload[target] = value.clone();
            if let Some(item) = payload.get_mut("Item").and_then(Value::as_object_mut) {
                let item_key = match source {
                    "itemType" => "Type",
                    "itemName" => "Name",
                    "indexNumber" => "IndexNumber",
                    "parentIndexNumber" => "ParentIndexNumber",
                    _ => continue,
                };
                item.insert(item_key.to_owned(), value.clone());
            }
        }
    }
    if let Some(item) = payload.get_mut("Item").and_then(Value::as_object_mut) {
        let emby_type = text("itemType").map(emby_item_type).unwrap_or_default();
        item.insert("ServerId".to_owned(), json!(server_id));
        item.insert("Type".to_owned(), json!(emby_type));
        item.insert("Name".to_owned(), json!(item_name));
        item.insert(
            "MediaType".to_owned(),
            json!(if emby_type == "Audio" {
                "Audio"
            } else {
                "Video"
            }),
        );
        item.insert("Overview".to_owned(), json!(text("overview")));
        item.insert(
            "ProductionYear".to_owned(),
            json!(lux_payload.get("productionYear")),
        );
        item.insert(
            "RunTimeTicks".to_owned(),
            json!(
                lux_payload
                    .get("runtimeTicks")
                    .or_else(|| lux_payload.get("durationTicks"))
            ),
        );
        item.insert(
            "ProviderIds".to_owned(),
            emby_provider_ids_value(lux_payload.get("providerIds")),
        );
        item.insert("Path".to_owned(), json!(text("itemPath")));
        item.insert(
            "MediaStreams".to_owned(),
            json!(media_source.and_then(|source| source.get("MediaStreams"))),
        );
        item.insert("FileName".to_owned(), json!(text("fileName")));
        if let Some(series_id) = text("seriesId") {
            item.insert("SeriesId".to_owned(), json!(series_id));
        }
        if let Some(season_id) = text("seasonId") {
            item.insert("SeasonId".to_owned(), json!(season_id));
        }
        if let Some(series_name) = text("seriesTitle").or_else(|| text("itemNameGrandparent")) {
            item.insert("SeriesName".to_owned(), json!(series_name));
        }
        if let Some(season_name) = text("seasonTitle")
            .or_else(|| text("itemNameParent"))
            .map(str::to_owned)
            .or_else(|| {
                lux_payload
                    .get("seasonNumber")
                    .and_then(Value::as_i64)
                    .filter(|number| *number >= 0)
                    .map(|number| {
                        if number == 0 {
                            "Specials".to_owned()
                        } else {
                            format!("Season {number}")
                        }
                    })
            })
        {
            item.insert("SeasonName".to_owned(), json!(season_name));
        }
        if !item.contains_key("IndexNumber")
            && let Some(episode_number) = lux_payload.get("episodeNumber")
        {
            item.insert("IndexNumber".to_owned(), episode_number.clone());
        }
        if !item.contains_key("ParentIndexNumber")
            && let Some(season_number) = lux_payload.get("seasonNumber")
        {
            item.insert("ParentIndexNumber".to_owned(), season_number.clone());
        }
        if let Some(container) = text("container") {
            item.insert("Container".to_owned(), json!(container));
        }
        if let Some(size) = lux_payload.get("size") {
            item.insert("Size".to_owned(), size.clone());
        }
        if let Some(bitrate) = lux_payload.get("bitrate") {
            item.insert("Bitrate".to_owned(), bitrate.clone());
        }
        if let Some(rating) = lux_payload.get("rating") {
            item.insert("CommunityRating".to_owned(), rating.clone());
        }
    }
    if let Some(play_session_id) = play_session_id {
        payload["PlaySessionId"] = json!(play_session_id);
    }
    payload["User"] = json!({ "Name": user_name, "Id": text("userId") });
    payload["Session"] = json!({
        "Id": session_id,
        "DeviceId": text("deviceId"),
        "Client": text("client"),
        "DeviceName": device_name,
        "ApplicationVersion": text("clientVersion"),
        "RemoteEndPoint": text("remoteIp"),
    });
    let mut playback_info = json!({
        "PositionTicks": lux_payload.get("positionTicks"),
        "PlaySessionId": play_session_id,
    });
    if event_type == WebhookEventType::PlaybackStopped {
        let played_to_completion = lux_payload
            .get("playedToCompletion")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                let position = lux_payload
                    .get("positionTicks")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let duration = lux_payload
                    .get("durationTicks")
                    .or_else(|| lux_payload.get("runtimeTicks"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                duration > 0 && position.saturating_mul(10) >= duration.saturating_mul(9)
            });
        playback_info["PlayedToCompletion"] = json!(played_to_completion);
    }
    payload["PlaybackInfo"] = playback_info;
    if let Some(media_source) = media_source {
        let mut media_source = media_source.clone();
        if let Some(object) = media_source.as_object_mut() {
            object.insert("Path".to_owned(), json!(text("itemPath")));
        }
        payload["PlaybackInfo"]["MediaSource"] = media_source;
    }
    let mappings = [
        ("mediaSourceId", "MediaSourceId"),
        ("positionTicks", "PositionTicks"),
        ("durationTicks", "RunTimeTicks"),
        ("isPaused", "IsPaused"),
        ("client", "Client"),
        ("deviceName", "DeviceName"),
        ("deviceType", "DeviceType"),
        ("clientVersion", "ApplicationVersion"),
        ("state", "PlaybackState"),
        ("libraryId", "LibraryId"),
        ("jobId", "JobId"),
        ("status", "Status"),
        ("errorCode", "ErrorCode"),
    ];
    for (source, target) in mappings {
        if let Some(value) = lux_payload.get(source) {
            payload[target] = value.clone();
        }
    }
    payload
}

pub(super) fn emby_date(occurred_at: i64) -> String {
    OffsetDateTime::from_unix_timestamp(occurred_at)
        .ok()
        .and_then(|value| value.format(&Rfc3339).ok())
        .map(|value| value.replace('Z', ".0000000Z"))
        .unwrap_or_else(|| occurred_at.to_string())
}

pub(super) fn emby_item_type(value: &str) -> &str {
    match value {
        "MOVIE" => "Movie",
        "EPISODE" => "Episode",
        "SERIES" => "Series",
        "SEASON" => "Season",
        "AUDIO" => "Audio",
        "MUSIC_ALBUM" => "MusicAlbum",
        "PERSON" => "Person",
        _ => value,
    }
}

fn emby_provider_ids_value(raw: Option<&Value>) -> Value {
    let Some(Value::Object(entries)) = raw else {
        return Value::Null;
    };
    let mut normalized = Map::new();
    for (key, value) in entries {
        let trimmed_key = key.trim();
        let Some(trimmed_value) = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .or_else(|| value.as_i64().map(|number| number.to_string()))
        else {
            continue;
        };
        if trimmed_key.is_empty() {
            continue;
        }
        let emby_key = match trimmed_key.to_ascii_lowercase().as_str() {
            "tmdb" => "Tmdb",
            "tvdb" => "Tvdb",
            "imdb" => "Imdb",
            "douban" => "Douban",
            _ => trimmed_key,
        };
        normalized.insert(emby_key.to_owned(), json!(trimmed_value));
    }
    Value::Object(normalized)
}

pub(super) fn plugin_event_from_payload(payload_json: &str) -> Result<Value, WebhookError> {
    let Value::Object(mut payload) = serde_json::from_str(payload_json)
        .map_err(|error| WebhookError::Serialization(error.to_string()))?
    else {
        return Err(WebhookError::Serialization(
            "notification payload must be an object".to_owned(),
        ));
    };
    let schema_version = payload.remove("schemaVersion").ok_or_else(|| {
        WebhookError::Serialization("notification schemaVersion is missing".to_owned())
    })?;
    let event_id = payload
        .remove("eventId")
        .ok_or_else(|| WebhookError::Serialization("notification eventId is missing".to_owned()))?;
    let event_type = payload.remove("eventType").ok_or_else(|| {
        WebhookError::Serialization("notification eventType is missing".to_owned())
    })?;
    let occurred_at = payload.remove("occurredAt").ok_or_else(|| {
        WebhookError::Serialization("notification occurredAt is missing".to_owned())
    })?;
    let server_id = payload.remove("serverId").ok_or_else(|| {
        WebhookError::Serialization("notification serverId is missing".to_owned())
    })?;
    Ok(json!({
        "schemaVersion": schema_version,
        "eventId": event_id,
        "eventType": event_type,
        "occurredAt": occurred_at,
        "serverId": server_id,
        "data": Value::Object(payload),
    }))
}

pub(super) fn emby_event_name(event_type: WebhookEventType) -> &'static str {
    match event_type {
        WebhookEventType::MediaAdded => "library.new",
        WebhookEventType::MediaRemoved => "library.deleted",
        WebhookEventType::ScanCompleted | WebhookEventType::ScanFailed => "system.notification",
        WebhookEventType::MetadataUpdated => "item.updated",
        WebhookEventType::JobFailed => "system.notification",
        WebhookEventType::PlaybackStarted => "playback.start",
        WebhookEventType::PlaybackPaused => "playback.pause",
        WebhookEventType::PlaybackProgress => "playback.progress",
        WebhookEventType::PlaybackStopped => "playback.stop",
        WebhookEventType::CloudStrm => "lux.cloud.strm",
        WebhookEventType::CloudOrganizer => "lux.cloud.organizer",
        WebhookEventType::CloudUpload => "lux.cloud.upload",
        WebhookEventType::CloudSubscription => "lux.cloud.subscription",
        WebhookEventType::CloudAccount => "lux.cloud.account",
        WebhookEventType::CloudSystem => "lux.cloud.system",
    }
}

pub(super) fn event_field_allowed(event_type: WebhookEventType, key: &str) -> bool {
    match key {
        "jobId" | "libraryId" | "jobType" | "status" | "processedCount" | "totalCount"
        | "durationSeconds" | "errorCode" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::ScanCompleted
                | WebhookEventType::ScanFailed
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::JobFailed
        ),
        "libraryName" => true,
        "addedCount" => matches!(
            event_type,
            WebhookEventType::MediaAdded | WebhookEventType::ScanCompleted
        ),
        "updatedCount" => matches!(event_type, WebhookEventType::ScanCompleted),
        "removedCount" => matches!(
            event_type,
            WebhookEventType::MediaRemoved | WebhookEventType::ScanCompleted
        ),
        "sampleTitles" => matches!(
            event_type,
            WebhookEventType::MediaAdded | WebhookEventType::MediaRemoved
        ),
        "episodeLabels" | "qualitySummary" => matches!(event_type, WebhookEventType::MediaAdded),
        "imageUrl" | "detailUrl" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
                | WebhookEventType::CloudStrm
                | WebhookEventType::CloudOrganizer
                | WebhookEventType::CloudUpload
                | WebhookEventType::CloudSubscription
                | WebhookEventType::CloudAccount
                | WebhookEventType::CloudSystem
        ),
        "title" | "content" | "sourceEvent" => event_type.is_cloud(),
        "removedSource" | "sourceId" | "deletedFileCount" => {
            matches!(event_type, WebhookEventType::MediaRemoved)
        }
        "failedCount" | "issueCount" | "failedSamples" | "errorMessage" => matches!(
            event_type,
            WebhookEventType::ScanCompleted
                | WebhookEventType::ScanFailed
                | WebhookEventType::JobFailed
        ),
        "itemId"
        | "itemType"
        | "itemName"
        | "itemNameParent"
        | "itemNameGrandparent"
        | "indexNumber"
        | "parentIndexNumber"
        | "productionYear" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "mode" | "candidateCount" => {
            matches!(
                event_type,
                WebhookEventType::MetadataUpdated | WebhookEventType::JobFailed
            )
        }
        "rating" => matches!(
            event_type,
            WebhookEventType::MediaAdded | WebhookEventType::MetadataUpdated
        ),
        "providerSummary" | "identificationStatus" => {
            matches!(event_type, WebhookEventType::MetadataUpdated)
        }
        "test" => matches!(event_type, WebhookEventType::JobFailed),
        "itemTitle" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "overview" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "seriesId" | "seriesTitle" | "seasonNumber" | "episodeNumber" | "seriesSeasonCount" => {
            matches!(
                event_type,
                WebhookEventType::MediaAdded
                    | WebhookEventType::MediaRemoved
                    | WebhookEventType::MetadataUpdated
                    | WebhookEventType::PlaybackStarted
                    | WebhookEventType::PlaybackPaused
                    | WebhookEventType::PlaybackProgress
                    | WebhookEventType::PlaybackStopped
            )
        }
        "container" | "size" | "bitrate" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "userName" | "playMethod" | "resumed" | "mediaSourceId" | "playSessionId" | "state"
        | "positionTicks" | "durationTicks" | "isPaused" | "client" | "deviceName"
        | "deviceType" | "clientVersion" | "videoResolution" | "videoCodec" | "videoRange"
        | "audioCodec" | "audioChannels" | "subtitleSummary" | "playedToCompletion"
        | "remoteIp" => matches!(
            event_type,
            WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        _ => false,
    }
}
