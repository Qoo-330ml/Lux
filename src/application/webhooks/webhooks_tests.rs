use super::{
    WebhookEventType, WebhookPayloadFormat, build_event_payload, build_event_payload_for_format,
    external_event_payload, is_retryable_http_status, parse_retry_after, plugin_event_from_payload,
    provider_config_json, retry_delay, validate_optional_provider_url,
};
use reqwest::StatusCode;
use serde_json::json;
use std::time::{Duration, SystemTime};
use url::Url;

/// The idle fallback must stay well above the old 5 s poll: the worker is woken by `publish`,
/// so the periodic wake only exists for a row no in-process publisher announced.
#[test]
fn the_idle_delivery_fallback_stays_at_least_thirty_seconds() {
    assert!(
        super::DELIVERY_POLL_INTERVAL >= Duration::from_secs(30),
        "the idle delivery fallback must be at least 30 s"
    );
    assert!(
        super::DELIVERY_RETRY_INTERVAL <= Duration::from_secs(5),
        "a failing endpoint must keep the old retry cadence"
    );
}

fn test_config_dir(temp_dir: &tempfile::TempDir) -> std::path::PathBuf {
    temp_dir.path().join("config")
}

async fn test_database(
    temp_dir: &tempfile::TempDir,
) -> Result<crate::storage::Database, Box<dyn std::error::Error>> {
    Ok(crate::storage::Database::connect(&crate::config::Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: test_config_dir(temp_dir),
    })
    .await?)
}

/// A published event must reach the worker immediately: waiting for the idle fallback would
/// leave a notification unsent for up to 30 s, which is worse than the old 5 s poll.
#[tokio::test]
async fn publishing_an_event_wakes_the_delivery_worker() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
    // A closed local port keeps the delivery attempt short: the worker records the failed
    // attempt, which is what the test observes.
    service
        .create_destination("wake", "http://127.0.0.1:1/webhook", true, true, &[], None)
        .await?;
    service.spawn_worker().await;
    let published = service
        .publish(
            WebhookEventType::JobFailed,
            "wake-test",
            super::unix_now(),
            json!({"test": true}),
        )
        .await?;
    assert!(published.is_some(), "the event must be recorded");

    let started = std::time::Instant::now();
    loop {
        let attempted = service
            .list_deliveries(0, 10, None, None)
            .await?
            .0
            .iter()
            .any(|delivery| delivery.attempt_count >= 1);
        if attempted {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the worker must be woken by the enqueue, not by the idle fallback"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    service.shutdown().await;
    Ok(())
}

/// A delivery that failed is requeued one second later: the worker must keep the old short
/// cadence for that window instead of sleeping through it on the idle fallback.
#[tokio::test]
async fn a_failed_delivery_is_retried_on_the_short_cadence()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
    service
        .create_destination("retry", "http://127.0.0.1:1/webhook", true, true, &[], None)
        .await?;
    service.spawn_worker().await;
    service
        .publish(
            WebhookEventType::JobFailed,
            "retry-test",
            super::unix_now(),
            json!({"test": true}),
        )
        .await?;

    let started = std::time::Instant::now();
    loop {
        let attempts = service
            .list_deliveries(0, 10, None, None)
            .await?
            .0
            .iter()
            .map(|delivery| delivery.attempt_count)
            .max()
            .unwrap_or(0);
        if attempts >= 2 {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a requeued delivery must be retried on the short cadence, not the idle fallback"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    service.shutdown().await;
    Ok(())
}

/// Shutdown must not wait for the idle fallback.
#[tokio::test]
async fn shutdown_stops_the_delivery_worker_within_the_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
    service.spawn_worker().await;
    tokio::time::timeout(Duration::from_secs(2), service.shutdown())
        .await
        .expect("shutdown must stop an idle delivery worker");
    Ok(())
}

#[test]
fn retry_after_accepts_seconds_and_caps_long_delays() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    assert_eq!(parse_retry_after(Some("120"), now), Some(120));
    assert_eq!(parse_retry_after(Some("999999"), now), Some(7_200));
    assert_eq!(parse_retry_after(Some("-1"), now), None);
    assert_eq!(parse_retry_after(Some("not-a-delay"), now), None);
}

#[test]
fn retry_after_accepts_http_dates_relative_to_now() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let retry_at = now + Duration::from_secs(45);
    let header = httpdate::fmt_http_date(retry_at);

    assert_eq!(parse_retry_after(Some(&header), now), Some(45));
    assert_eq!(
        parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT"), now),
        Some(0)
    );
}

#[test]
fn retryable_http_statuses_are_limited_to_transient_responses() {
    assert!(is_retryable_http_status(StatusCode::REQUEST_TIMEOUT));
    assert!(is_retryable_http_status(StatusCode::TOO_EARLY));
    assert!(is_retryable_http_status(StatusCode::TOO_MANY_REQUESTS));
    assert!(is_retryable_http_status(StatusCode::BAD_GATEWAY));
    assert!(!is_retryable_http_status(StatusCode::TEMPORARY_REDIRECT));
    assert!(!is_retryable_http_status(StatusCode::BAD_REQUEST));
    assert!(!is_retryable_http_status(StatusCode::UNAUTHORIZED));
    assert_eq!(retry_delay(1), 1);
}

#[tokio::test]
async fn dns_resolution_rejects_reserved_localhost_targets() {
    let url = Url::parse("http://localhost:8097/hook").expect("test URL should parse");
    let result = super::resolve_webhook_address(&url, false).await;
    assert!(matches!(result, Err(super::WebhookError::Invalid(_))));
}

#[test]
fn url_checks_fold_the_trailing_root_dot_before_the_private_name_gate() {
    for value in [
        "http://localhost./hooks",
        "http://Router.Local./hooks",
        "http://nas.internal./hooks",
        "http://box.home.arpa./hooks",
    ] {
        assert!(
            matches!(
                super::validate_webhook_url(value, false),
                Err(super::WebhookUrlError::PrivateNetwork)
            ),
            "{value} must require explicit private-network approval"
        );
    }
    // The approval keeps local receivers usable, and a public name with a root dot is still a
    // public name.
    assert!(super::validate_webhook_url("http://nas.internal./hooks", true).is_ok());
    assert!(super::validate_webhook_url("https://hooks.example.com./hook", false).is_ok());
}

#[test]
fn event_payload_keeps_only_fields_allowed_for_its_event_type() {
    let payload = build_event_payload(
        "server-1",
        "event-1",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        json!({
            "libraryId": "library-1",
            "path": "/srv/media/movie.mkv",
            "token": "secret-token",
            "strmUrl": "https://user:password@example.test/movie"
        }),
    )
    .expect("object payload should be accepted");
    assert_eq!(payload["libraryId"], "library-1");
    assert!(payload.get("path").is_none());
    assert!(payload.get("token").is_none());
    assert!(payload.get("strmUrl").is_none());
}

#[test]
fn playback_events_use_stable_names_and_safe_fields() {
    assert_eq!(
        WebhookEventType::PlaybackStarted.as_str(),
        "PLAYBACK_STARTED"
    );
    assert_eq!(WebhookEventType::PlaybackPaused.as_str(), "PLAYBACK_PAUSED");
    assert_eq!(
        WebhookEventType::PlaybackProgress.as_str(),
        "PLAYBACK_PROGRESS"
    );
    assert_eq!(
        WebhookEventType::PlaybackStopped.as_str(),
        "PLAYBACK_STOPPED"
    );
    let payload = build_event_payload(
        "server-1",
        "event-playback",
        WebhookEventType::PlaybackProgress,
        1_700_000_000,
        json!({
            "itemId": "item-1",
            "mediaSourceId": "source-1",
            "positionTicks": 123,
            "durationTicks": 456,
            "client": "VidHub",
            "deviceName": "Living Room",
            "userId": "private-user-id",
            "path": "/private/movie.mkv"
        }),
    )
    .expect("playback payload should be accepted");
    assert_eq!(payload["itemId"], "item-1");
    assert_eq!(payload["positionTicks"], 123);
    assert_eq!(payload["durationTicks"], 456);
    assert_eq!(payload["client"], "VidHub");
    assert!(payload.get("userId").is_none());
    assert!(payload.get("path").is_none());
}

#[test]
fn playback_display_fields_are_whitelisted_without_exposing_paths() {
    let payload = build_event_payload(
        "server-1",
        "event-playback-display",
        WebhookEventType::PlaybackStopped,
        1_700_000_000,
        json!({
            "itemId": "item-1",
            "itemTitle": "第二集",
            "seriesTitle": "示例剧集",
            "seasonNumber": 2,
            "episodeNumber": 5,
            "seriesSeasonCount": 2,
            "libraryName": "剧集库",
            "userName": "alice",
            "positionTicks": 10_800_000_000_i64,
            "durationTicks": 27_000_000_000_i64,
            "container": "mkv",
            "videoResolution": "4K",
            "videoCodec": "HEVC",
            "videoRange": "HDR10",
            "audioCodec": "EAC3",
            "audioChannels": "5.1",
            "subtitleSummary": "简体中文 (ASS)",
            "size": 7_690_000_000_i64,
            "bitrate": 4_980_000_i64,
            "playMethod": "DirectStream",
            "playedToCompletion": false,
            "overview": "Amid nerves, crushes and big reveals.",
            "remoteIp": "122.96.10.20",
            "resumed": true,
            "path": "/private/movie.mkv",
            "externalUrl": "https://user:password@example.test/movie"
        }),
    )
    .expect("playback display payload should be accepted");
    assert_eq!(payload["itemTitle"], "第二集");
    assert_eq!(payload["seriesTitle"], "示例剧集");
    assert_eq!(payload["seasonNumber"], 2);
    assert_eq!(payload["episodeNumber"], 5);
    assert_eq!(payload["seriesSeasonCount"], 2);
    assert_eq!(payload["libraryName"], "剧集库");
    assert_eq!(payload["userName"], "alice");
    assert_eq!(payload["container"], "mkv");
    assert_eq!(payload["size"], 7_690_000_000_i64);
    assert_eq!(payload["bitrate"], 4_980_000_i64);
    assert_eq!(payload["playMethod"], "DirectStream");
    assert_eq!(payload["overview"], "Amid nerves, crushes and big reveals.");
    assert_eq!(payload["remoteIp"], "122.96.10.20");
    assert_eq!(payload["resumed"], true);
    assert_eq!(payload["source"], "lux");
    assert_eq!(
        payload["title"],
        "⏹️ alice 停止播放 · 示例剧集 · 第2季 第5集 · 第二集"
    );
    assert_eq!(
        payload["content"],
        "●●●●○○○○○○ 40.0% · 18:00 / 45:00\nMKV · 直接串流 · 4K HEVC HDR10 · EAC3 5.1\n字幕：简体中文 (ASS)\n大小：7.69GB · 4.98Mbps\n媒体库：剧集库\nIP：122.96.10.20\n简介：Amid nerves, crushes and big reveals."
    );
    assert_eq!(payload["body"], payload["content"]);
    assert_eq!(payload["timestamp"], "2023-11-14T22:13:20Z");
    assert!(payload.get("path").is_none());
    assert!(payload.get("externalUrl").is_none());
}

#[test]
fn playback_started_includes_media_specs_ip_and_overview() {
    let payload = build_event_payload(
        "server-1",
        "event-playback-start-rich",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        json!({
            "itemId": "item-1",
            "itemTitle": "盗梦空间",
            "productionYear": 2010,
            "libraryName": "电影库",
            "userName": "alice",
            "positionTicks": 0,
            "durationTicks": 88_800_000_000_i64,
            "container": "mkv",
            "videoResolution": "4K",
            "videoCodec": "HEVC",
            "audioCodec": "TRUEHD",
            "audioChannels": "7.1",
            "size": 52_400_000_000_i64,
            "bitrate": 48_000_000_i64,
            "playMethod": "DirectPlay",
            "client": "Infuse",
            "deviceName": "Apple TV",
            "remoteIp": "192.0.2.10",
            "overview": "梦中梦的盗窃行动。"
        }),
    )
    .expect("playback start payload should be accepted");
    assert_eq!(payload["title"], "▶️ alice 开始播放 · 盗梦空间（2010）");
    assert_eq!(
        payload["content"],
        "○○○○○○○○○○ 0.0% · 00:00 / 2:28:00\nMKV · 直接播放 · 4K HEVC · TRUEHD 7.1\n大小：52.4GB · 48Mbps\n媒体库：电影库\n设备：Infuse · Apple TV\nIP：192.0.2.10\n简介：梦中梦的盗窃行动。"
    );
}

#[test]
fn scan_display_fields_include_human_readable_summary_changes_and_duration() {
    let payload = build_event_payload(
        "server-1",
        "event-scan-display",
        WebhookEventType::ScanCompleted,
        1_700_000_000,
        json!({
            "libraryId": "library-1",
            "libraryName": "电影库",
            "jobType": "RECONCILE_LIBRARY",
            "status": "COMPLETED",
            "processedCount": 12_480,
            "totalCount": 12_480,
            "addedCount": 12,
            "updatedCount": 3,
            "removedCount": 1,
            "durationSeconds": 3_661,
        }),
    )
    .expect("scan display payload should be accepted");
    assert_eq!(payload["title"], "✅ 电影库扫描完成");
    assert_eq!(
        payload["content"],
        "媒体库：电影库 · 全量校验\n变更：新增 12 · 更新 3 · 移除 1\n处理 12,480 / 12,480 项 · 耗时 1小时1分1秒"
    );
    assert_eq!(payload["body"], payload["content"]);
    assert_eq!(payload["libraryName"], "电影库");
    assert_eq!(payload["durationSeconds"], 3_661);
}

#[test]
fn media_added_display_fields_include_sample_titles_and_scan_context() {
    let payload = build_event_payload(
        "server-1",
        "event-media-added-display",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        json!({
            "libraryName": "电影库",
            "jobType": "RECONCILE_LIBRARY",
            "status": "COMPLETED",
            "addedCount": 3,
            "sampleTitles": ["盗梦空间（2010）", "星际穿越（2014）"],
            "processedCount": 12_480,
            "totalCount": 12_480,
            "durationSeconds": 3_661,
        }),
    )
    .expect("media added payload should be accepted");
    assert_eq!(payload["title"], "✨ 电影库新入库 3 项");
    assert_eq!(
        payload["content"],
        "· 盗梦空间（2010）\n· 星际穿越（2014）\n· … 等共 3 项\n媒体库：电影库"
    );
    assert_eq!(payload["body"], payload["content"]);
}

#[test]
fn media_removed_display_fields_identify_item_source_and_file_count() {
    let payload = build_event_payload(
        "server-1",
        "event-media-removed-display",
        WebhookEventType::MediaRemoved,
        1_700_000_000,
        json!({
            "itemId": "item-1",
            "itemTitle": "示例电影",
            "itemType": "MOVIE",
            "productionYear": 2024,
            "libraryName": "电影库",
            "removedSource": "MANUAL",
            "removedCount": 1,
            "deletedFileCount": 3,
        }),
    )
    .expect("media removed payload should be accepted");
    assert_eq!(payload["title"], "🗑️ 媒体已移除 · 示例电影（2024）");
    assert_eq!(
        payload["content"],
        "手动删除 · 电影 · 移除 1 项 · 删除 3 个文件\n媒体库：电影库"
    );
    assert_eq!(payload["body"], payload["content"]);
}

#[test]
fn metadata_updated_display_fields_include_match_details_and_overview() {
    let payload = build_event_payload(
        "server-1",
        "event-metadata-updated-display",
        WebhookEventType::MetadataUpdated,
        1_700_000_000,
        json!({
            "itemId": "item-1",
            "itemTitle": "示例电影",
            "itemType": "MOVIE",
            "productionYear": 2024,
            "rating": 8.4,
            "identificationStatus": "IDENTIFIED",
            "providerSummary": "TMDb 27205 · IMDb tt1375666",
            "overview": "一部关于梦境与潜意识的科幻影片。",
            "libraryName": "电影库",
            "mode": "FILL_MISSING",
            "status": "COMPLETED",
            "candidateCount": 1,
        }),
    )
    .expect("metadata updated payload should be accepted");
    assert_eq!(payload["title"], "🏷️ 元数据已更新 · 示例电影（2024）");
    assert_eq!(
        payload["content"],
        "电影 · 2024 · ★ 8.4\n匹配：已识别 · TMDb 27205 · IMDb tt1375666\n媒体库：电影库 · 补全缺失\n简介：一部关于梦境与潜意识的科幻影片。"
    );
    assert_eq!(payload["body"], payload["content"]);
}

#[test]
fn job_failed_display_fields_translate_task_error_progress_and_samples() {
    let payload = build_event_payload(
        "server-1",
        "event-job-failed-display",
        WebhookEventType::JobFailed,
        1_700_000_000,
        json!({
            "libraryName": "电影库",
            "jobType": "METADATA_REIDENTIFY",
            "mode": "FULL_REFRESH",
            "status": "FAILED",
            "processedCount": 8,
            "totalCount": 12,
            "failedCount": 4,
            "failedSamples": ["电影A", "电影B"],
            "durationSeconds": 125,
            "errorCode": "ITEM_FAILED",
        }),
    )
    .expect("job failed payload should be accepted");
    assert_eq!(payload["title"], "❌ 电影库元数据刷新失败");
    assert_eq!(
        payload["content"],
        "媒体库：电影库 · 元数据刷新（刷新全部）\n处理 8 / 12 项 · 耗时 2分5秒\n失败 4 项\n失败条目：\n· 电影A\n· 电影B\n错误：媒体项目处理失败（ITEM_FAILED）"
    );
    assert_eq!(payload["body"], payload["content"]);
}

#[test]
fn job_test_notification_has_a_meaningful_display() {
    let payload = build_event_payload(
        "server-1",
        "event-job-test",
        WebhookEventType::JobFailed,
        1_700_000_000,
        json!({"test": true}),
    )
    .expect("test notification payload should be accepted");
    assert_eq!(payload["title"], "🔔 Lux 通知测试成功");
    assert_eq!(
        payload["content"],
        "当前通知通道配置正常，可正常接收 Lux 入库与系统提醒。"
    );
    assert_eq!(payload["body"], payload["content"]);
}

#[test]
fn playback_remote_ip_is_allowed_for_playback_events_and_blocked_for_non_playback() {
    let playback = build_event_payload(
        "server-1",
        "event-playback-start",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        json!({"itemId": "item-1", "remoteIp": "122.96.10.20"}),
    )
    .expect("playback payload should be accepted");
    assert_eq!(playback["remoteIp"], "122.96.10.20");

    let non_playback = build_event_payload(
        "server-1",
        "event-scan",
        WebhookEventType::ScanCompleted,
        1_700_000_000,
        json!({"libraryId": "library-1", "remoteIp": "122.96.10.20"}),
    )
    .expect("scan payload should be accepted");
    assert!(non_playback.get("remoteIp").is_none());
}

#[test]
fn emby_payload_adapter_keeps_a_separate_stable_contract() {
    assert_eq!(
        WebhookPayloadFormat::from_wire_name("emby"),
        Some(WebhookPayloadFormat::Emby)
    );
    let payload = build_event_payload_for_format(
        "server-1",
        "event-emby",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "itemId": "item-1",
            "itemType": "Episode",
            "itemName": "第二集",
            "itemNameParent": "第二季",
            "itemNameGrandparent": "示例剧集",
            "indexNumber": 2,
            "parentIndexNumber": 2,
            "playSessionId": "session-1",
            "positionTicks": 42,
            "itemTitle": "第二集",
            "seriesTitle": "示例剧集",
            "seasonNumber": 2,
            "seriesSeasonCount": 2,
            "path": "/private/movie.mkv"
        }),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(payload["Event"], "playback.start");
    assert_eq!(payload["Item"]["Id"], "item-1");
    assert_eq!(payload["ItemID"], "item-1");
    assert_eq!(payload["ItemType"], "Episode");
    assert_eq!(payload["ItemName"], "第二集");
    assert_eq!(payload["ItemNameParent"], "第二季");
    assert_eq!(payload["ItemNameGrandparent"], "示例剧集");
    assert_eq!(payload["ItemIndex"], 2);
    assert_eq!(payload["ItemParentIndex"], 2);
    assert_eq!(payload["ServerID"], "server-1");
    assert_eq!(payload["PlaySessionId"], "session-1");
    assert_eq!(payload["PositionTicks"], 42);
    assert!(payload.get("seriesTitle").is_none());
    assert!(payload.get("seasonNumber").is_none());
    assert!(payload.get("path").is_none());
    assert!(payload.get("userId").is_none());
}

#[test]
fn emby_playback_payload_matches_emby_envelope_and_text() {
    let payload = build_event_payload_for_format(
        "server-1",
        "event-emby-start",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "itemId": "item-1",
            "itemType": "MOVIE",
            "itemName": "示例电影",
            "itemTitle": "示例电影",
            "productionYear": 2024,
            "runtimeTicks": 72_000_000_000_i64,
            "providerIds": {"Imdb": "tt1", "Tmdb": "2"},
            "overview": "简介",
            "userId": "1234",
            "userName": "alice",
            "serverName": "Lux 服务器",
            "playSessionId": "session-1",
            "positionTicks": 42,
            "client": "Lux",
            "deviceName": "Chrome",
            "clientVersion": "1.2.3",
            "remoteIp": "192.0.2.10"
        }),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(payload["Event"], "playback.start");
    assert_eq!(payload["Title"], "alice 在 Chrome 上开始播放 示例电影");
    assert_eq!(payload["Severity"], "Info");
    assert_eq!(payload["Date"], "2023-11-14T22:13:20.0000000Z");
    assert_eq!(payload["Server"]["Name"], "Lux 服务器");
    assert_eq!(payload["User"]["Name"], "alice");
    assert_eq!(payload["User"]["Id"], "1234");
    assert_eq!(payload["Session"]["Client"], "Lux");
    assert_eq!(payload["Session"]["DeviceName"], "Chrome");
    assert_eq!(payload["Session"]["ApplicationVersion"], "1.2.3");
    assert_eq!(payload["Session"]["RemoteEndPoint"], "192.0.2.10");
    assert_eq!(payload["Item"]["Type"], "Movie");
    assert_eq!(payload["Item"]["MediaType"], "Video");
    assert_eq!(payload["Item"]["ProductionYear"], 2024);
    assert_eq!(payload["Item"]["RunTimeTicks"], 72_000_000_000_i64);
    assert_eq!(payload["Item"]["ProviderIds"]["Imdb"], "tt1");
    assert_eq!(payload["PlaybackInfo"]["PositionTicks"], 42);
    assert_eq!(payload["PlaybackInfo"]["PlaySessionId"], "session-1");
    assert!(payload.get("path").is_none());
    assert!(payload["Item"]["Path"].is_null());
}

#[test]
fn emby_playback_payload_includes_local_path_and_file_name_only_for_emby() {
    let data = json!({
        "itemId": "item-1",
        "itemType": "MOVIE",
        "itemTitle": "示例电影",
        "userName": "alice",
        "deviceName": "Chrome",
        "playSessionId": "session-1",
        "itemPath": "/media/movies/示例电影.mkv",
        "fileName": "示例电影.mkv",
        "remoteIp": "192.0.2.10"
    });
    let emby = build_event_payload_for_format(
        "server-1",
        "event-emby-path",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        data.clone(),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(emby["Item"]["Path"], "/media/movies/示例电影.mkv");
    assert_eq!(emby["Item"]["FileName"], "示例电影.mkv");

    let native = build_event_payload_for_format(
        "server-1",
        "event-native-path",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Lux,
        data,
    )
    .expect("native payload should be accepted");
    assert!(native.get("itemPath").is_none());
    assert!(native.get("fileName").is_none());
}

#[test]
fn emby_playback_payload_carries_media_source_and_streams() {
    let data = json!({
        "itemId": "item-1",
        "itemType": "MOVIE",
        "itemTitle": "示例电影",
        "playSessionId": "session-1",
        "itemPath": "/media/movies/示例电影.mkv",
        "mediaSource": {
            "Id": "item-1",
            "Container": "mkv",
            "Size": 1234,
            "MediaStreams": [
                {"Type": "Video", "Codec": "hevc", "Index": 0},
                {"Type": "Audio", "Codec": "aac", "Index": 1}
            ]
        }
    });
    let emby = build_event_payload_for_format(
        "server-1",
        "event-emby-source",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        data.clone(),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(emby["Item"]["MediaStreams"][0]["Type"], "Video");
    assert_eq!(emby["Item"]["MediaStreams"][1]["Codec"], "aac");
    assert_eq!(emby["PlaybackInfo"]["MediaSource"]["Container"], "mkv");
    assert_eq!(emby["PlaybackInfo"]["MediaSource"]["Size"], 1234);
    assert_eq!(
        emby["PlaybackInfo"]["MediaSource"]["Path"],
        "/media/movies/示例电影.mkv"
    );

    let native = build_event_payload_for_format(
        "server-1",
        "event-native-source",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Lux,
        data,
    )
    .expect("native payload should be accepted");
    assert!(native.get("mediaSource").is_none());
}

#[test]
fn emby_playback_pause_uses_the_server_pause_wording() {
    let payload = build_event_payload_for_format(
        "server-1",
        "event-emby-pause",
        WebhookEventType::PlaybackPaused,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "itemId": "item-1",
            "itemTitle": "示例电影",
            "userName": "alice",
            "deviceName": "Chrome",
            "playSessionId": "session-1",
            "positionTicks": 42,
            "remoteIp": "192.0.2.10"
        }),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(payload["Event"], "playback.pause");
    assert_eq!(payload["Title"], "Chrome 上 alice 已暂停播放 示例电影");
    assert!(payload["Description"].is_null());
}

#[test]
fn external_plugin_payload_carries_the_host_built_emby_object_only_for_plugins() {
    let data = json!({
        "itemId": "item-1",
        "itemType": "MOVIE",
        "itemTitle": "示例电影",
        "userName": "alice",
        "deviceName": "Chrome",
        "playSessionId": "session-1",
        "itemPath": "/media/movies/示例电影.mkv",
        "fileName": "示例电影.mkv",
        "remoteIp": "192.0.2.10"
    });
    let plugin = external_event_payload(
        "server-1",
        "event-plugin",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        data.clone(),
    )
    .expect("plugin payload should be accepted");
    assert_eq!(plugin["emby"]["Event"], "playback.start");
    assert_eq!(
        plugin["emby"]["Title"],
        "alice 在 Chrome 上开始播放 示例电影"
    );
    assert_eq!(plugin["emby"]["Item"]["Path"], "/media/movies/示例电影.mkv");
    assert!(plugin.get("itemPath").is_none());

    let native = build_event_payload_for_format(
        "server-1",
        "event-native",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Lux,
        data,
    )
    .expect("native payload should be accepted");
    assert!(native.get("emby").is_none());
}

#[test]
fn emby_playback_stop_title_follows_emby_wording() {
    let payload = build_event_payload_for_format(
        "server-1",
        "event-emby-stop",
        WebhookEventType::PlaybackStopped,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "itemId": "item-1",
            "itemType": "EPISODE",
            "itemName": "第一集",
            "seriesTitle": "示例剧",
            "seasonNumber": 2,
            "episodeNumber": 3,
            "userName": "alice",
            "serverName": "Lux 服务器",
            "playSessionId": "session-1",
            "deviceId": "dev-1",
            "positionTicks": 9_500,
            "durationTicks": 10_000,
            "deviceName": "Chrome",
            "remoteIp": "192.0.2.10"
        }),
    )
    .expect("Emby payload should be accepted");
    assert_eq!(payload["Event"], "playback.stop");
    assert_eq!(payload["Title"], "Chrome 上 alice 已停止播放 第一集");
    assert_eq!(payload["Item"]["Type"], "Episode");
    assert_eq!(payload["Item"]["SeriesName"], "示例剧");
    assert_eq!(payload["Item"]["SeasonName"], "Season 2");
    assert_eq!(payload["Item"]["IndexNumber"], 3);
    assert_eq!(payload["Item"]["ParentIndexNumber"], 2);
    assert_eq!(payload["Session"]["Id"], "session-1");
    assert_eq!(payload["Session"]["DeviceId"], "dev-1");
    assert_eq!(payload["PlaybackInfo"]["PlayedToCompletion"], true);
}

#[test]
fn emby_playback_unpause_test_and_library_events_match_emby_contract() {
    let unpause = build_event_payload_for_format(
        "server-1",
        "event-emby-unpause",
        WebhookEventType::PlaybackStarted,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "itemId": "item-1",
            "itemTitle": "示例电影",
            "userName": "alice",
            "deviceName": "Chrome",
            "resumed": true,
            "playSessionId": "session-1",
        }),
    )
    .expect("Emby unpause payload should be accepted");
    assert_eq!(unpause["Event"], "playback.unpause");
    assert_eq!(unpause["Title"], "Chrome 上 alice 已恢复播放 示例电影");
    assert!(unpause["Description"].is_null());

    let test_event = build_event_payload_for_format(
        "server-1",
        "event-emby-test",
        WebhookEventType::JobFailed,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({"test": true}),
    )
    .expect("Emby test payload should be accepted");
    assert_eq!(test_event["Event"], "system.webhooktest");
    assert_eq!(test_event["Title"], "Test Notification");
    assert_eq!(test_event["Description"], "Test Notification Description");
    assert_eq!(test_event["Severity"], "Info");

    let added = build_event_payload_for_format(
        "server-1",
        "event-emby-added",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({
            "serverName": "Lux 主服",
            "libraryName": "电影库",
            "addedCount": 2,
            "sampleTitles": ["盗梦空间（2010）", "星际穿越（2014）"],
        }),
    )
    .expect("Emby media added payload should be accepted");
    assert_eq!(added["Event"], "library.new");
    assert_eq!(added["Title"], "Lux 主服 上已添加了 2 项到 电影库");
    assert!(
        added["Description"]
            .as_str()
            .is_some_and(|text| text.contains("盗梦空间（2010）"))
    );

    let failed = build_event_payload_for_format(
        "server-1",
        "event-emby-failed",
        WebhookEventType::ScanFailed,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        json!({"libraryName": "电影库", "errorCode": "SCAN_IO"}),
    )
    .expect("Emby scan failed payload should be accepted");
    assert_eq!(failed["Severity"], "Error");
}

#[test]
fn external_provider_receives_an_envelope_with_data_separated() {
    let payload = build_event_payload(
        "server-1",
        "event-1",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        json!({"libraryId": "library-1", "addedCount": 2}),
    )
    .expect("payload should be accepted");
    let envelope = plugin_event_from_payload(
        &serde_json::to_string(&payload).expect("payload should serialize"),
    )
    .expect("plugin envelope should be accepted");
    assert_eq!(envelope["eventType"], "MEDIA_ADDED");
    assert_eq!(envelope["data"]["libraryId"], "library-1");
    assert_eq!(envelope["data"]["addedCount"], 2);
    assert_eq!(envelope["data"]["source"], "lux");
    assert_eq!(envelope["data"]["title"], "✨ 新入库 2 项");
    assert_eq!(
        envelope["data"]["content"],
        "新增 2 项媒体\n媒体库：library-1"
    );
    assert_eq!(envelope["data"]["body"], envelope["data"]["content"]);
    assert!(envelope["data"].get("eventId").is_none());
}

#[test]
fn provider_config_rejects_secret_like_keys() {
    assert!(provider_config_json(&json!({"chatId": "chat-1"})).is_ok());
    assert!(provider_config_json(&json!({"botToken": "secret"})).is_err());
    assert!(provider_config_json(&json!(["not-an-object"])).is_err());
}

#[test]
fn external_provider_target_accepts_safe_query_parameters() {
    let url = validate_optional_provider_url(
        "http://192.168.10.50:5401/api/service/notify?route_id=route_of0j&title={title}&content={content}",
        true,
    )
    .expect("provider target URL should validate")
    .expect("non-empty provider target URL should be retained");
    assert_eq!(url.host_str(), Some("192.168.10.50"));
    assert!(url.query().is_some());

    let unrestricted_url = validate_optional_provider_url(
        "http://user:pass@192.168.10.50:5401/notify?token=secret#fragment",
        true,
    )
    .expect("provider target URL metadata should be accepted")
    .expect("non-empty provider target URL should be retained");
    assert_eq!(unrestricted_url.username(), "user");
    assert_eq!(unrestricted_url.password(), Some("pass"));
    assert_eq!(unrestricted_url.fragment(), Some("fragment"));
    assert!(validate_optional_provider_url("http://192.168.10.50:5401/notify", false,).is_err());
}

/// Seeds notification providers; `true` declares a per-destination credential.
async fn notification_provider_service_with(
    temp_dir: &tempfile::TempDir,
    providers: &[(&str, bool)],
) -> Result<super::WebhookService, Box<dyn std::error::Error>> {
    let config_dir = test_config_dir(temp_dir);
    let database = test_database(temp_dir).await?;
    for (plugin_id, declares_secret) in providers {
        seed_notification_provider(&config_dir, plugin_id, *declares_secret).await?;
        database.install_plugin(plugin_id).await?;
    }
    let plugins =
        crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
    let service = super::WebhookService::new(database, config_dir)?.with_plugins(plugins);
    Ok(service)
}

/// Seeds one notification provider that may declare a per-destination credential.
async fn notification_provider_service(
    temp_dir: &tempfile::TempDir,
    declares_secret: bool,
) -> Result<super::WebhookService, Box<dyn std::error::Error>> {
    notification_provider_service_with(temp_dir, &[("org.lux.test-notifier", declares_secret)])
        .await
}

async fn seed_notification_provider(
    config_dir: &std::path::Path,
    plugin_id: &str,
    declares_secret: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let plugin_dir = config_dir.join(format!("plugins/{plugin_id}/binaries"));
    tokio::fs::create_dir_all(&plugin_dir).await?;
    tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
    let mut config_fields = vec![
        json!({
            "key": "serverUrl",
            "label": "服务地址",
            "type": "text",
            "required": true
        }),
        json!({
            "key": "sound",
            "label": "铃声",
            "type": "select",
            "required": false,
            "options": [
                {"value": "default", "label": "默认"},
                {"value": "alarm", "label": "警报"}
            ]
        }),
        json!({
            "key": "volume",
            "label": "音量",
            "type": "number",
            "required": false,
            "minimum": 1,
            "maximum": 15
        }),
    ];
    if declares_secret {
        config_fields.push(json!({
            "key": "secret",
            "label": "设备密钥",
            "type": "password",
            "required": true,
            "sensitive": true
        }));
    }
    tokio::fs::write(
        config_dir.join(format!("plugins/{plugin_id}/manifest.json")),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": plugin_id,
            "name": format!("Test notifier {plugin_id}"),
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "notification",
            "category": "NOTIFICATION",
            "capabilities": ["notification.send"],
            "configFields": config_fields,
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    Ok(())
}

async fn stored_secret(service: &super::WebhookService, destination_id: &str) -> Option<String> {
    super::read_secret_map(&service.secret_path())
        .await
        .expect("the secret store must be readable")
        .get(destination_id)
        .cloned()
}

/// A notifier that declares `secret` keeps the administrator's credential as the target
/// secret: it never reaches `providerConfig`, the destination view or the delivery payload.
#[tokio::test]
async fn a_declared_secret_field_is_stored_outside_the_provider_config()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;

    let (destination, secret) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    assert_eq!(secret, "device-key-1");
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-1")
    );
    assert!(
        destination.provider_config.get("secret").is_none(),
        "the credential must not enter the provider config"
    );
    assert!(destination.secret_configured);

    let listed = service.list_destinations(0, 10).await?;
    assert_eq!(listed.len(), 1);
    assert!(listed[0].secret_configured);
    let serialized = serde_json::to_string(&listed)?;
    assert!(
        !serialized.contains("device-key-1"),
        "no destination response may contain the credential"
    );

    let stored_config = service
        .database
        .notifications()
        .find_notification_destination(&destination.id)
        .await?
        .expect("the destination must exist")
        .provider_config_json;
    assert!(!stored_config.contains("device-key-1"));
    Ok(())
}

/// Updating with an empty credential keeps the stored one; a new value replaces it.
#[tokio::test]
async fn updating_a_declared_secret_only_changes_it_when_a_value_is_submitted()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    service
        .update_destination_with_provider(
            &destination.id,
            Some("bark renamed"),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&json!({"serverUrl": "https://bark.example.invalid"})),
            Some(""),
        )
        .await?;
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-1"),
        "an empty update must keep the stored credential"
    );

    service
        .update_destination_with_provider(
            &destination.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("device-key-2"),
        )
        .await?;
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-2")
    );
    Ok(())
}

/// A channel credential must be submitted: the host must not invent one for a third party.
#[tokio::test]
async fn creating_a_declared_secret_provider_requires_the_credential()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let config = json!({"serverUrl": "https://bark.example.invalid"});

    for secret in [None, Some(""), Some("   ")] {
        let result = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                secret,
                "LUX",
                PLUGIN_ID,
                &config,
            )
            .await;
        assert!(
            matches!(result, Err(super::WebhookError::Invalid(_))),
            "creating a declared-secret provider without a credential must fail"
        );
    }
    assert!(service.list_destinations(0, 10).await?.is_empty());
    Ok(())
}

/// Rotating a declared-secret provider overwrites it with the submitted value.
#[tokio::test]
async fn rotating_a_declared_secret_provider_overwrites_it()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    assert!(
        matches!(
            service.rotate_secret(&destination.id, None).await,
            Err(super::WebhookError::Invalid(_))
        ),
        "a declared-secret provider must not rotate to a generated value"
    );
    assert_eq!(
        service
            .rotate_secret(&destination.id, Some("device-key-3"))
            .await?,
        "device-key-3"
    );
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-3")
    );
    Ok(())
}

/// A provider declares its per-destination settings, so the host rejects a config the plugin
/// cannot receive: a missing required value, an unknown key, a wrong type or an invalid option.
#[tokio::test]
async fn provider_config_is_validated_against_the_provider_manifest()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;

    let rejected = [
        json!({}),
        json!({"serverUrl": "   "}),
        json!({"serverUrl": "https://bark.example.invalid", "unknownKey": 1}),
        json!({"serverUrl": 42}),
        json!({"serverUrl": "https://bark.example.invalid", "sound": "airhorn"}),
        json!({"serverUrl": "https://bark.example.invalid", "volume": 99}),
        json!({"serverUrl": "https://bark.example.invalid", "volume": "loud"}),
    ];
    for config in rejected {
        let result = service
            .create_destination_with_provider(
                "bark",
                "",
                true,
                false,
                &[],
                Some("device-key-1"),
                "LUX",
                PLUGIN_ID,
                &config,
            )
            .await;
        assert!(
            matches!(result, Err(super::WebhookError::Invalid(_))),
            "provider config {config} should be rejected"
        );
    }
    assert!(service.list_destinations(0, 10).await?.is_empty());

    service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({
                "serverUrl": "https://bark.example.invalid",
                "sound": "alarm",
                "volume": 8
            }),
        )
        .await?;
    Ok(())
}

/// The same field contract applies when an administrator edits a destination.
#[tokio::test]
async fn updating_a_destination_validates_the_submitted_provider_config()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    for config in [
        json!({}),
        json!({"serverUrl": "https://bark.example.invalid", "volume": 0}),
    ] {
        let result = service
            .update_destination_with_provider(
                &destination.id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&config),
                None,
            )
            .await;
        assert!(
            matches!(result, Err(super::WebhookError::Invalid(_))),
            "provider config {config} should be rejected on update"
        );
    }

    let updated = service
        .update_destination_with_provider(
            &destination.id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&json!({
                "serverUrl": "https://bark.example.invalid",
                "volume": 15
            })),
            None,
        )
        .await?;
    assert_eq!(updated.provider_config["volume"], 15);
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-1"),
        "a config-only update must keep the credential"
    );
    Ok(())
}

/// A credential belongs to exactly one provider: switching the provider never reuses the
/// stored value, because the new provider would silently receive another service's secret.
#[tokio::test]
async fn switching_to_a_secret_provider_requires_a_new_credential()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, generated) = service
        .create_destination(
            "local",
            "http://127.0.0.1:8787/hooks",
            true,
            true,
            &[],
            None,
        )
        .await?;
    assert!(generated.starts_with("lux_wh_"));
    let config = json!({"serverUrl": "https://bark.example.invalid"});

    let rejected = service
        .update_destination_with_provider(
            &destination.id,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(PLUGIN_ID),
            Some(&config),
            None,
        )
        .await;
    assert!(
        matches!(rejected, Err(super::WebhookError::Invalid(_))),
        "switching providers must not reuse the previous credential"
    );
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some(generated.as_str()),
        "a rejected provider change must keep the old destination unchanged"
    );

    let updated = service
        .update_destination_with_provider(
            &destination.id,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(PLUGIN_ID),
            Some(&config),
            Some("device-key-9"),
        )
        .await?;
    assert_eq!(updated.provider_plugin_id, PLUGIN_ID);
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some("device-key-9")
    );
    Ok(())
}

/// Switching back to the built-in webhook host generates a fresh HMAC secret instead of
/// keeping the previous provider's credential.
#[tokio::test]
async fn switching_to_the_builtin_webhook_regenerates_the_secret()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    let updated = service
        .update_destination_with_provider(
            &destination.id,
            None,
            Some("http://127.0.0.1:8787/hooks"),
            None,
            Some(true),
            None,
            None,
            Some(super::BUILTIN_WEBHOOK_PROVIDER_ID),
            Some(&json!({})),
            None,
        )
        .await?;
    assert_eq!(
        updated.provider_plugin_id,
        super::BUILTIN_WEBHOOK_PROVIDER_ID
    );
    let secret = stored_secret(&service, &destination.id)
        .await
        .expect("the built-in provider must always own a secret");
    assert!(secret.starts_with("lux_wh_"), "unexpected secret {secret}");
    assert_ne!(secret, "device-key-1");
    Ok(())
}

/// A provider without a declared credential cannot use the previous provider's secret, so the
/// stored value is dropped instead of being forwarded to it.
#[tokio::test]
async fn switching_to_a_provider_without_a_credential_clears_the_old_secret()
-> Result<(), Box<dyn std::error::Error>> {
    const SECRET_PLUGIN_ID: &str = "org.lux.test-notifier";
    const PLAIN_PLUGIN_ID: &str = "org.lux.test-plain-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service_with(
        &temp_dir,
        &[(SECRET_PLUGIN_ID, true), (PLAIN_PLUGIN_ID, false)],
    )
    .await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            SECRET_PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    let updated = service
        .update_destination_with_provider(
            &destination.id,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(PLAIN_PLUGIN_ID),
            Some(&json!({"serverUrl": "https://plain.example.invalid"})),
            None,
        )
        .await?;
    assert_eq!(updated.provider_plugin_id, PLAIN_PLUGIN_ID);
    assert!(!updated.secret_configured);
    assert!(
        stored_secret(&service, &destination.id).await.is_none(),
        "the previous provider's credential must not survive the switch"
    );
    Ok(())
}

/// The destination row and its credential live in two stores: when the row write fails, the
/// credential change is rolled back so the destination stays consistent with its provider.
#[tokio::test]
async fn a_failed_destination_write_restores_the_previous_credential()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_ID: &str = "org.lux.test-notifier";
    let temp_dir = tempfile::tempdir()?;
    let service = notification_provider_service(&temp_dir, true).await?;
    let (destination, _) = service
        .create_destination_with_provider(
            "bark",
            "",
            true,
            false,
            &[],
            Some("device-key-1"),
            "LUX",
            PLUGIN_ID,
            &json!({"serverUrl": "https://bark.example.invalid"}),
        )
        .await?;

    for change in [
        super::SecretChange::Set("device-key-2".to_owned()),
        super::SecretChange::Clear,
    ] {
        let result = service
            .write_destination_with_secret(
                &destination.id,
                Some("device-key-1".to_owned()),
                Some(change.clone()),
                async {
                    Err(super::WebhookError::Storage(
                        crate::storage::StorageError::Conflict(
                            "forced destination write failure".to_owned(),
                        ),
                    ))
                },
            )
            .await;
        assert!(result.is_err(), "the helper must surface the write failure");
        assert_eq!(
            stored_secret(&service, &destination.id).await.as_deref(),
            Some("device-key-1"),
            "{change:?} must be rolled back after a failed write"
        );
    }
    Ok(())
}

/// The built-in webhook provider keeps generating its own HMAC secret.
#[tokio::test]
async fn the_builtin_webhook_provider_still_generates_and_rotates_its_secret()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
    let (destination, secret) = service
        .create_destination(
            "local",
            "http://127.0.0.1:8787/hooks",
            true,
            true,
            &[],
            None,
        )
        .await?;
    assert!(secret.starts_with("lux_wh_"), "unexpected secret {secret}");

    let rotated = service.rotate_secret(&destination.id, None).await?;
    assert!(rotated.starts_with("lux_wh_"));
    assert_ne!(rotated, secret);
    assert_eq!(
        stored_secret(&service, &destination.id).await.as_deref(),
        Some(rotated.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn webhook_http_clients_pool_pinned_and_literal_targets_and_stay_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    use std::net::SocketAddr;

    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;

    let literal = super::WebhookTarget {
        host: "127.0.0.1".to_owned(),
        addresses: Vec::new(),
    };
    let _ = service.client_for_target(&literal)?;
    let _ = service.client_for_target(&literal)?;
    assert_eq!(
        service.cached_pinned_client_count(),
        0,
        "IP literals must share the literal client without using pinned cache slots"
    );

    let ip_a = SocketAddr::from(([93, 184, 216, 34], 443));
    let ip_b = SocketAddr::from(([93, 184, 216, 35], 443));
    let ip_c = SocketAddr::from(([93, 184, 216, 36], 443));
    let target_ab = super::WebhookTarget {
        host: "hooks.example.test".to_owned(),
        addresses: vec![ip_a, ip_b],
    };
    let target_ba = super::WebhookTarget {
        host: "hooks.example.test".to_owned(),
        addresses: vec![ip_b, ip_a],
    };
    let target_changed = super::WebhookTarget {
        host: "hooks.example.test".to_owned(),
        addresses: vec![ip_c],
    };

    let _ = service.client_for_target(&target_ab)?;
    let _ = service.client_for_target(&target_ba)?;
    assert_eq!(
        service.cached_pinned_client_count(),
        1,
        "rotated DNS answer order must reuse the same pinned client"
    );

    let _ = service.client_for_target(&target_changed)?;
    assert_eq!(
        service.cached_pinned_client_count(),
        2,
        "a changed DNS address set must never reuse the previous pinned client"
    );

    for index in 0..40_u8 {
        let target = super::WebhookTarget {
            host: format!("hook-{index}.example.test"),
            addresses: vec![SocketAddr::from(([93, 184, 217, index + 1], 443))],
        };
        let _ = service.client_for_target(&target)?;
    }
    assert_eq!(
        service.cached_pinned_client_count(),
        super::WEBHOOK_PINNED_CLIENT_CACHE_CAPACITY,
        "pinned webhook client cache must stay bounded"
    );
    Ok(())
}

#[test]
fn emby_library_new_single_item_payload_includes_provider_ids_series_and_path() {
    let movie_data = json!({
        "serverName": "Lux 主服",
        "libraryId": "lib-movies",
        "libraryName": "电影库",
        "addedCount": 1,
        "sampleTitles": ["盗梦空间（2010）"],
        "itemId": "movie-1",
        "itemType": "MOVIE",
        "itemName": "盗梦空间",
        "itemTitle": "盗梦空间",
        "productionYear": 2010,
        "overview": "梦境盗窃故事",
        "rating": 8.8,
        "runtimeTicks": 88_800_000_000_i64,
        "providerIds": {"tmdb": "27205", "imdb": "tt1375666"},
        "itemPath": "/media/movies/Inception (2010)/Inception (2010).mkv",
        "fileName": "Inception (2010).mkv",
        "container": "mkv",
        "size": 12_345_678,
        "bitrate": 8_000_000,
    });
    let emby_movie = build_event_payload_for_format(
        "server-1",
        "event-movie-new",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        movie_data.clone(),
    )
    .expect("Emby movie library.new payload should build");
    assert_eq!(emby_movie["Event"], "library.new");
    assert_eq!(emby_movie["Title"], "🎬 新片入库 · 盗梦空间（2010）");
    assert_eq!(emby_movie["Item"]["ServerId"], "server-1");
    assert_eq!(emby_movie["Item"]["Id"], "movie-1");
    assert_eq!(emby_movie["Item"]["Type"], "Movie");
    assert_eq!(emby_movie["Item"]["MediaType"], "Video");
    assert_eq!(emby_movie["Item"]["Name"], "盗梦空间");
    assert_eq!(emby_movie["Item"]["ProductionYear"], 2010);
    assert_eq!(emby_movie["Item"]["RunTimeTicks"], 88_800_000_000_i64);
    assert_eq!(emby_movie["Item"]["ProviderIds"]["Tmdb"], "27205");
    assert_eq!(emby_movie["Item"]["ProviderIds"]["Imdb"], "tt1375666");
    assert_eq!(
        emby_movie["Item"]["Path"],
        "/media/movies/Inception (2010)/Inception (2010).mkv"
    );
    assert_eq!(emby_movie["Item"]["FileName"], "Inception (2010).mkv");
    assert_eq!(emby_movie["Item"]["Container"], "mkv");
    assert_eq!(emby_movie["Item"]["Size"], 12_345_678);
    assert_eq!(emby_movie["Item"]["Bitrate"], 8_000_000);
    assert_eq!(emby_movie["Item"]["CommunityRating"], 8.8);

    let plugin_movie = external_event_payload(
        "server-1",
        "event-movie-plugin",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        movie_data.clone(),
    )
    .expect("plugin payload should include host-built Emby object");
    assert_eq!(plugin_movie["emby"]["Event"], "library.new");
    assert_eq!(plugin_movie["emby"]["Item"]["ProviderIds"]["Tmdb"], "27205");
    assert!(plugin_movie.get("itemPath").is_none());
    assert!(plugin_movie.get("providerIds").is_none());

    let lux_movie = build_event_payload_for_format(
        "server-1",
        "event-movie-lux",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        WebhookPayloadFormat::Lux,
        movie_data,
    )
    .expect("Lux payload should keep allow-list");
    assert!(lux_movie.get("itemPath").is_none());
    assert!(lux_movie.get("fileName").is_none());
    assert!(lux_movie.get("providerIds").is_none());
    assert!(lux_movie.get("emby").is_none());

    let episode_data = json!({
        "serverName": "Lux 主服",
        "libraryId": "lib-tv",
        "libraryName": "剧集库",
        "addedCount": 1,
        "sampleTitles": ["绝命毒师 · 第1季 第2集 · Cat's in the Bag"],
        "itemId": "ep-2",
        "itemType": "EPISODE",
        "itemName": "Cat's in the Bag",
        "itemTitle": "Cat's in the Bag",
        "seriesId": "series-1",
        "seriesTitle": "绝命毒师",
        "seasonId": "season-1",
        "seasonTitle": "第 1 季",
        "seasonNumber": 1,
        "episodeNumber": 2,
        "providerIds": {"tmdb": "1396", "tvdb": "81189"},
        "itemPath": "/media/tv/Breaking Bad/Season 01/S01E02.mkv",
        "fileName": "S01E02.mkv",
    });
    let emby_episode = build_event_payload_for_format(
        "server-1",
        "event-ep-new",
        WebhookEventType::MediaAdded,
        1_700_000_000,
        WebhookPayloadFormat::Emby,
        episode_data,
    )
    .expect("Emby episode library.new payload should build");
    assert_eq!(emby_episode["Event"], "library.new");
    assert_eq!(emby_episode["Item"]["Type"], "Episode");
    assert_eq!(emby_episode["Item"]["SeriesId"], "series-1");
    assert_eq!(emby_episode["Item"]["SeasonId"], "season-1");
    assert_eq!(emby_episode["Item"]["SeriesName"], "绝命毒师");
    assert_eq!(emby_episode["Item"]["SeasonName"], "第 1 季");
    assert_eq!(emby_episode["Item"]["ParentIndexNumber"], 1);
    assert_eq!(emby_episode["Item"]["IndexNumber"], 2);
    assert_eq!(emby_episode["Item"]["ProviderIds"]["Tmdb"], "1396");
    assert_eq!(emby_episode["Item"]["ProviderIds"]["Tvdb"], "81189");
}

#[tokio::test]
async fn emby_audience_routing_separates_emby_and_non_emby_subscribers()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = test_config_dir(&temp_dir);
    let plugin_dir = config_dir.join("plugins/org.lux.webhook/binaries");
    tokio::fs::create_dir_all(&plugin_dir).await?;
    tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
    tokio::fs::write(
        config_dir.join("plugins/org.lux.webhook/manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": "org.lux.webhook",
            "name": "Webhook",
            "version": "0.1.6",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "notification",
            "category": "NOTIFICATION",
            "capabilities": ["notification.send"],
            "configFields": [
                {
                    "key": "payloadFormat",
                    "label": "载荷格式",
                    "type": "select",
                    "required": false,
                    "options": [
                        {"value": "LUX", "label": "Lux"},
                        {"value": "EMBY", "label": "Emby"}
                    ],
                    "default": "LUX"
                }
            ],
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;

    let database = test_database(&temp_dir).await?;
    database.install_plugin("org.lux.webhook").await?;
    let plugins =
        crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
    let service = super::WebhookService::new(database.clone(), config_dir)?.with_plugins(plugins);

    let events = vec!["MEDIA_ADDED".to_owned()];
    let (builtin_lux, _) = service
        .create_destination_with_format(
            "builtin-lux",
            "http://127.0.0.1:8787/lux",
            true,
            true,
            &events,
            None,
            "LUX",
        )
        .await?;
    let (builtin_emby, _) = service
        .create_destination_with_format(
            "builtin-emby",
            "http://127.0.0.1:8787/emby",
            true,
            true,
            &events,
            None,
            "EMBY",
        )
        .await?;
    let (plugin_lux, _) = service
        .create_destination_with_provider(
            "plugin-lux",
            "http://127.0.0.1:8787/plugin-lux",
            true,
            true,
            &events,
            None,
            "LUX",
            "org.lux.webhook",
            &json!({"payloadFormat": "LUX"}),
        )
        .await?;
    let (plugin_emby, _) = service
        .create_destination_with_provider(
            "plugin-emby",
            "http://127.0.0.1:8787/plugin-emby",
            true,
            true,
            &events,
            None,
            "LUX",
            "org.lux.webhook",
            &json!({"payloadFormat": "EMBY"}),
        )
        .await?;

    assert!(service.has_emby_subscribers("MEDIA_ADDED").await);
    assert!(service.has_non_emby_subscribers("MEDIA_ADDED").await);
    database.reset_query_count();
    assert!(service.has_emby_subscribers("MEDIA_ADDED").await);
    assert!(service.has_non_emby_subscribers("MEDIA_ADDED").await);
    assert_eq!(database.query_count(), 0);

    service
        .publish_to_audience(
            WebhookEventType::MediaAdded,
            "scan:job-1:MEDIA_ADDED",
            1_700_000_000,
            json!({"addedCount": 2, "libraryName": "电影库"}),
            super::WebhookDeliveryAudience::NonEmbyOnly,
        )
        .await?;
    service
        .publish_to_audience(
            WebhookEventType::MediaAdded,
            "scan:job-1:MEDIA_ADDED:item:movie-1",
            1_700_000_000,
            json!({
                "addedCount": 1,
                "libraryName": "电影库",
                "itemId": "movie-1",
                "itemType": "MOVIE",
                "itemTitle": "盗梦空间",
                "providerIds": {"tmdb": "27205"},
            }),
            super::WebhookDeliveryAudience::EmbyOnly,
        )
        .await?;

    let (deliveries, total) = service.list_deliveries(0, 20, None, None).await?;
    assert_eq!(total, 4);
    let mut by_destination = std::collections::BTreeMap::new();
    for delivery in deliveries {
        by_destination
            .entry(delivery.destination_id)
            .or_insert_with(Vec::new)
            .push(delivery.event_id);
    }
    assert_eq!(by_destination.get(&builtin_lux.id).map(Vec::len), Some(1));
    assert_eq!(by_destination.get(&plugin_lux.id).map(Vec::len), Some(1));
    assert_eq!(by_destination.get(&builtin_emby.id).map(Vec::len), Some(1));
    assert_eq!(by_destination.get(&plugin_emby.id).map(Vec::len), Some(1));

    // Verify plugin_emby got the per-item payload while plugin_lux got the summary payload.
    let plugin_emby_payload: String = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ?",
    )
    .bind(&plugin_emby.id)
    .fetch_one(database.pool())
    .await?;
    let plugin_emby_json: serde_json::Value = serde_json::from_str(&plugin_emby_payload)?;
    assert_eq!(plugin_emby_json["emby"]["Event"], "library.new");
    assert_eq!(plugin_emby_json["emby"]["Item"]["Id"], "movie-1");
    assert_eq!(
        plugin_emby_json["emby"]["Item"]["ProviderIds"]["Tmdb"],
        "27205"
    );

    let plugin_lux_payload: String = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ?",
    )
    .bind(&plugin_lux.id)
    .fetch_one(database.pool())
    .await?;
    let plugin_lux_json: serde_json::Value = serde_json::from_str(&plugin_lux_payload)?;
    assert_eq!(plugin_lux_json["addedCount"], 2);
    assert!(plugin_lux_json.get("itemId").is_none());
    Ok(())
}

#[tokio::test]
async fn publish_cloud_event_records_deliveries_and_renders_readable_content()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let service = super::WebhookService::new(database, test_config_dir(&temp_dir))?;
    let (all_dest, _) = service
        .create_destination(
            "统一推送",
            "http://127.0.0.1:8787/all",
            true,
            true,
            &[],
            None,
        )
        .await?;
    let (cloud_only_dest, _) = service
        .create_destination(
            "仅订阅通知",
            "http://127.0.0.1:8787/cloud",
            true,
            true,
            &["CLOUD_SUBSCRIPTION".to_owned()],
            None,
        )
        .await?;
    let (media_only_dest, _) = service
        .create_destination(
            "仅媒体通知",
            "http://127.0.0.1:8787/media",
            true,
            true,
            &["MEDIA_ADDED".to_owned()],
            None,
        )
        .await?;

    service
        .publish_cloud_event(
            WebhookEventType::CloudSubscription,
            "cloud:sub:test-1",
            1_700_000_000,
            "订阅追更命中",
            "已转存《三体》第 8 集并触发 STRM 更新",
            Some("https://image.tmdb.org/t/p/w500/poster.jpg"),
            Some("https://lux.example.com/admin/discover"),
            Some("subscription_matched"),
        )
        .await?;

    let (deliveries, total) = service.list_deliveries(0, 20, None, None).await?;
    assert_eq!(
        total, 2,
        "media-only destination must not receive cloud events"
    );
    let dest_ids: std::collections::BTreeSet<&str> = deliveries
        .iter()
        .map(|d| d.destination_id.as_str())
        .collect();
    assert!(dest_ids.contains(all_dest.id.as_str()));
    assert!(dest_ids.contains(cloud_only_dest.id.as_str()));
    assert!(!dest_ids.contains(media_only_dest.id.as_str()));
    for delivery in deliveries {
        assert_eq!(delivery.event_type, "CLOUD_SUBSCRIPTION");
        assert_eq!(delivery.title.as_deref(), Some("订阅追更命中"));
        assert!(
            delivery
                .content
                .as_deref()
                .unwrap_or_default()
                .contains("《三体》第 8 集")
        );
    }
    Ok(())
}

#[tokio::test]
async fn wecom_callback_config_validates_preserves_secrets_bridges_and_cleans_up()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = test_config_dir(&temp_dir);
    let database = test_database(&temp_dir).await?;
    let plugin_dir = config_dir.join(format!("plugins/{}/binaries", super::WECOM_APP_PROVIDER_ID));
    tokio::fs::create_dir_all(&plugin_dir).await?;
    tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
    let manifest = json!({
        "formatVersion": 1,
        "id": super::WECOM_APP_PROVIDER_ID,
        "name": "企业微信自建应用",
        "description": "WeCom app notifier",
        "version": "0.1.0",
        "apiVersion": 1,
        "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
        "type": "notification",
        "category": "NOTIFICATION",
        "capabilities": ["notification.send"],
        "configFields": [
            {"key": "corpId", "label": "企业 ID", "type": "text", "required": true},
            {"key": "agentId", "label": "AgentId", "type": "number", "required": true},
            {"key": "toUser", "label": "接收成员", "type": "text", "required": false, "defaultValue": "@all"},
            {"key": "secret", "label": "应用 Secret", "type": "password", "required": true, "sensitive": true}
        ],
        "permissions": {"network": [], "filesystem": []},
        "files": []
    });
    tokio::fs::write(
        config_dir.join(format!(
            "plugins/{}/manifest.json",
            super::WECOM_APP_PROVIDER_ID
        )),
        serde_json::to_vec_pretty(&manifest)?,
    )
    .await?;
    database
        .install_plugin(super::WECOM_APP_PROVIDER_ID)
        .await?;
    let plugins =
        crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
    let service = super::WebhookService::new(database, config_dir)?.with_plugins(plugins);

    let (destination, _) = service
        .create_destination_with_provider(
            "企微主通道",
            "",
            true,
            false,
            &[],
            Some("wecom-app-secret-123"),
            "LUX",
            super::WECOM_APP_PROVIDER_ID,
            &json!({"corpId": "ww123456", "agentId": 1000002, "toUser": "@all"}),
        )
        .await?;

    let initial = service
        .get_wecom_callback_config(&destination.id, Some("wk-demo-key"))
        .await?;
    assert!(initial.supported);
    assert!(!initial.enabled);
    assert!(!initial.token_configured);
    assert!(!initial.encoding_aes_key_configured);
    assert!(initial.webhook_key_configured);
    assert_eq!(
        initial.callback_path,
        format!(
            "/api/hex/wechatwork/callback/{}?key=wk-demo-key",
            destination.id
        )
    );

    // Invalid EncodingAESKey length must fail validation
    let bad_aes = service
        .update_wecom_callback_config(
            &destination.id,
            true,
            Some("cb-token"),
            Some("too-short"),
            Some("AdminA"),
            false,
            Some("wk-demo-key"),
        )
        .await;
    assert!(bad_aes.is_err());

    let valid_aes = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
    let updated = service
        .update_wecom_callback_config(
            &destination.id,
            true,
            Some("cb-token-1"),
            Some(valid_aes),
            Some("AdminA,AdminB"),
            false,
            Some("wk-demo-key"),
        )
        .await?;
    assert!(updated.enabled);
    assert!(updated.token_configured);
    assert!(updated.encoding_aes_key_configured);
    assert_eq!(updated.admin_users, "AdminA,AdminB");

    // Updating admin_users without passing secrets preserves existing Token & EncodingAESKey
    let preserved = service
        .update_wecom_callback_config(
            &destination.id,
            true,
            None,
            None,
            Some("AdminA"),
            false,
            Some("wk-demo-key"),
        )
        .await?;
    assert!(preserved.token_configured);
    assert!(preserved.encoding_aes_key_configured);
    assert_eq!(preserved.admin_users, "AdminA");

    let bridged = service
        .resolve_wecom_app_for_bridge(&destination.id)
        .await?
        .expect("wecom app should resolve for bridge");
    assert_eq!(bridged.destination_id, destination.id);
    assert_eq!(bridged.corp_id, "ww123456");
    assert_eq!(bridged.agent_id, "1000002");
    assert_eq!(bridged.secret, "wecom-app-secret-123");
    assert_eq!(bridged.token, "cb-token-1");
    assert_eq!(bridged.encoding_aes_key, valid_aes);
    assert_eq!(bridged.admin_users, "AdminA");
    assert!(bridged.enabled);

    let listed = service.list_wecom_apps_for_bridge().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].destination_id, destination.id);

    // Deleting destination must remove stored callback secrets
    service.delete_destination(&destination.id).await?;
    assert!(
        service
            .resolve_wecom_app_for_bridge(&destination.id)
            .await?
            .is_none()
    );
    Ok(())
}
