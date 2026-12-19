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
    let mut payload = build_event_payload_for_format(
        server_id,
        event_id,
        event_type,
        occurred_at,
        WebhookPayloadFormat::Lux,
        data.clone(),
    )?;
    let emby = build_event_payload_for_format(
        server_id,
        event_id,
        event_type,
        occurred_at,
        WebhookPayloadFormat::Emby,
        data,
    )?;
    if let Value::Object(object) = &mut payload {
        object.insert("emby".to_owned(), emby);
    }
    Ok(payload)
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
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let lux_payload = build_event_payload(server_id, event_id, event_type, occurred_at, data)?;
    if payload_format == WebhookPayloadFormat::Lux {
        return Ok(lux_payload);
    }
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
    let item_id = text("itemId");
    let play_session_id = text("playSessionId");
    let server_name = text("serverName")
        .or_else(|| text("libraryName"))
        .unwrap_or(server_id);
    let user_name = text("userName");
    let device_name = text("deviceName");
    let item_name = text("itemTitle").or_else(|| text("itemName"));
    let media_source = lux_payload
        .get("mediaSource")
        .filter(|value| value.is_object());
    let mut payload = json!({
        "Event": emby_event_name(event_type),
        "EventId": event_id,
        "Timestamp": occurred_at,
        "Date": emby_date(occurred_at),
        "Severity": "Info",
        "Server": { "Id": server_id, "Name": server_name, "Version": env!("CARGO_PKG_VERSION") },
        "ServerID": server_id,
        "ServerName": server_name,
        "TimeStamp": OffsetDateTime::from_unix_timestamp(occurred_at)
            .ok()
            .and_then(|value| value.format(&Rfc3339).ok())
            .unwrap_or_else(|| occurred_at.to_string()),
    });
    payload["Title"] = match (event_type, user_name, device_name, item_name) {
        (WebhookEventType::PlaybackStarted, Some(user), Some(device), Some(item)) => {
            json!(format!("{user} 在 {device} 上开始播放 {item}"))
        }
        (WebhookEventType::PlaybackPaused, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已暂停播放 {item}"))
        }
        (WebhookEventType::PlaybackStopped, Some(user), Some(device), Some(item)) => {
            json!(format!("{device} 上 {user} 已停止播放 {item}"))
        }
        _ => json!(text("title")),
    };
    // Emby sends a null description for pause and an empty one for start and stop.
    payload["Description"] = match event_type {
        WebhookEventType::PlaybackPaused => Value::Null,
        event_type if event_type.is_playback() => json!(""),
        _ => json!(text("content").unwrap_or("")),
    };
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
        item.insert(
            "Type".to_owned(),
            json!(text("itemType").map(emby_item_type).unwrap_or_default()),
        );
        item.insert("Name".to_owned(), json!(item_name));
        item.insert("MediaType".to_owned(), json!("Video"));
        item.insert("Overview".to_owned(), json!(text("overview")));
        item.insert(
            "ProductionYear".to_owned(),
            json!(lux_payload.get("productionYear")),
        );
        item.insert(
            "RunTimeTicks".to_owned(),
            json!(lux_payload.get("runtimeTicks")),
        );
        item.insert(
            "ProviderIds".to_owned(),
            json!(lux_payload.get("providerIds")),
        );
        item.insert("Path".to_owned(), json!(text("itemPath")));
        item.insert(
            "MediaStreams".to_owned(),
            json!(media_source.and_then(|source| source.get("MediaStreams"))),
        );
        item.insert("FileName".to_owned(), json!(text("fileName")));
    }
    if let Some(play_session_id) = play_session_id {
        payload["PlaySessionId"] = json!(play_session_id);
    }
    payload["User"] = json!({ "Name": user_name, "Id": text("userId") });
    payload["Session"] = json!({
        "Client": text("client"),
        "DeviceName": device_name,
        "ApplicationVersion": text("clientVersion"),
        "RemoteEndPoint": text("remoteIp"),
    });
    payload["PlaybackInfo"] = json!({
        "PositionTicks": lux_payload.get("positionTicks"),
        "PlaySessionId": play_session_id,
    });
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
    Ok(payload)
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
    }
}

pub(super) fn event_field_allowed(event_type: WebhookEventType, key: &str) -> bool {
    match key {
        "jobId" | "libraryId" | "libraryName" | "jobType" | "status" | "processedCount"
        | "totalCount" | "durationSeconds" | "errorCode" => matches!(
            event_type,
            WebhookEventType::MediaAdded
                | WebhookEventType::MediaRemoved
                | WebhookEventType::ScanCompleted
                | WebhookEventType::ScanFailed
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::JobFailed
        ),
        "addedCount" => matches!(event_type, WebhookEventType::MediaAdded),
        "removedCount" => matches!(event_type, WebhookEventType::MediaRemoved),
        "sourceId" | "deletedFileCount" => {
            matches!(event_type, WebhookEventType::MediaRemoved)
        }
        "itemId"
        | "itemType"
        | "itemName"
        | "itemNameParent"
        | "itemNameGrandparent"
        | "indexNumber"
        | "parentIndexNumber" => matches!(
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
        "test" => matches!(event_type, WebhookEventType::JobFailed),
        "itemTitle" => matches!(
            event_type,
            WebhookEventType::MediaRemoved
                | WebhookEventType::MetadataUpdated
                | WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "userName" | "container" | "size" | "bitrate" | "overview" | "playMethod" | "resumed"
        | "mediaSourceId" | "playSessionId" | "state" | "positionTicks" | "durationTicks"
        | "isPaused" | "client" | "deviceName" | "deviceType" | "clientVersion" => matches!(
            event_type,
            WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "seriesTitle" | "seasonNumber" | "seriesSeasonCount" => matches!(
            event_type,
            WebhookEventType::PlaybackStarted
                | WebhookEventType::PlaybackPaused
                | WebhookEventType::PlaybackProgress
                | WebhookEventType::PlaybackStopped
        ),
        "remoteIp" => matches!(event_type, WebhookEventType::PlaybackStopped),
        _ => false,
    }
}
