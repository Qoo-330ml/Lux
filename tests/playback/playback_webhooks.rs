use crate::realtime::RealtimeChannel;
use crate::test_http::{cookie_value, emby_public_id};
use axum::{Router, body::Bytes, extract::State, response::IntoResponse, routing::post};
use luxd::{
    api::{AppState, app_with_state},
    application::{
        libraries::LibraryService,
        scanner::LibraryScanner,
        setup::SetupService,
        webhooks::{WebhookEventType, WebhookService},
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::mpsc};

#[tokio::test]
async fn playback_webhooks_and_home_events_follow_emby_progress()
-> Result<(), Box<dyn std::error::Error>> {
    let (sender, mut receiver) = mpsc::channel::<Bytes>(8);
    let receiver_app = Router::new()
        .route(
            "/hook",
            post(
                |State(sender): State<mpsc::Sender<Bytes>>, body: Bytes| async move {
                    let _ = sender.send(body).await;
                    ().into_response()
                },
            ),
        )
        .with_state(sender);
    let receiver_listener = TcpListener::bind("127.0.0.1:0").await?;
    let receiver_address = receiver_listener.local_addr()?;
    let receiver_server =
        tokio::spawn(async move { axum::serve(receiver_listener, receiver_app).await });

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    for (season, episode) in [
        (1, "First Night S01E01.mkv"),
        (2, "Second Night S02E01.mkv"),
    ] {
        let season_dir = root.join(format!("Playback Hook Show/Season {season:02}"));
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(season_dir.join(episode), b"video").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE item_type = 'EPISODE' AND season_number = 2 AND episode_number = 1",
    )
    .fetch_one(database.pool())
    .await?;
    let item_title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(item_title, "Second Night");
    let emby_item_id = emby_public_id(&item_id);

    let webhook_service = WebhookService::new(database.clone(), temp_dir.path().join("config"))?;
    webhook_service
        .create_destination(
            "Playback receiver",
            &format!("http://{receiver_address}/hook"),
            true,
            true,
            &[
                "PLAYBACK_STARTED".to_owned(),
                "PLAYBACK_PAUSED".to_owned(),
                "PLAYBACK_PROGRESS".to_owned(),
                "PLAYBACK_STOPPED".to_owned(),
            ],
            Some("playback-webhook-secret"),
        )
        .await?;

    let app_state = AppState::ready(
        config,
        database.clone(),
        setup,
        WebAuthService::new(database.clone())?,
        EmbyAuthService::new(database.clone())?,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server =
        tokio::spawn(async move { axum::serve(listener, app_with_state(app_state)).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let login = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="PlaybackHookTest", Device="Mac", DeviceId="playback-hook-device", Version="1""#,
        )
        .json(&json!({ "Username": "admin", "Pw": "correct password" }))
        .send()
        .await?;
    let token = login.json::<Value>().await?["AccessToken"]
        .as_str()
        .ok_or("missing admin token")?
        .to_owned();

    let common = json!({
        "ItemId": emby_item_id,
        "PlaySessionId": "playback-hook-session",
        "PositionTicks": 100,
        "RunTimeTicks": 10_000,
        "PlayMethod": "DirectPlay",
        "Client": "PlaybackHookTest",
        "DeviceName": "Mac",
        "DeviceId": "playback-hook-device",
        "ApplicationVersion": "1",
        "DeviceType": "Desktop"
    });
    let playing = client
        .post(format!("{base_url}/Sessions/Playing"))
        .header("X-Emby-Token", &token)
        .json(&common)
        .send()
        .await?;
    assert_eq!(playing.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);
    let started: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing started event")?)?;
    assert_eq!(started["eventType"], "PLAYBACK_STARTED");
    assert_eq!(started["itemId"], emby_item_id);
    assert_eq!(started["itemTitle"], "Second Night");
    assert_eq!(started["seriesTitle"], "Playback Hook Show");
    assert_eq!(started["seasonNumber"], 2);
    assert_eq!(started["episodeNumber"], 1);
    assert_eq!(started["seriesSeasonCount"], 2);
    assert_eq!(started["libraryName"], "Shows");
    assert_eq!(started["userName"], "Admin");
    assert_eq!(started["playMethod"], "DirectPlay");
    assert_eq!(started["resumed"], false);
    assert_eq!(started["source"], "lux");
    assert_eq!(
        started["title"],
        "▶️ Admin 开始播放 · Playback Hook Show · 第2季 第1集 · Second Night"
    );
    assert_eq!(started["body"], started["content"]);
    assert!(started["content"].as_str().is_some_and(|value| {
        value.contains("直接播放")
            && value.contains("媒体库：Shows")
            && value.contains("设备：PlaybackHookTest · Mac")
    }));
    assert!(started.get("userId").is_none());

    let web_login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "correct password" }))
        .send()
        .await?;
    let cookies = format!(
        "lux_session={}; lux_csrf={}",
        cookie_value(web_login.headers(), "lux_session"),
        cookie_value(web_login.headers(), "lux_csrf")
    );
    let mut user_events = RealtimeChannel::connect(&base_url, &cookies).await?;

    let paused = client
        .post(format!("{base_url}/Sessions/Playing/Progress"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": common["ItemId"],
            "PlaySessionId": common["PlaySessionId"],
            "PositionTicks": 1_000,
            "RunTimeTicks": 10_000,
            "IsPaused": true,
            "PlayMethod": "DirectPlay"
        }))
        .send()
        .await?;
    assert_eq!(paused.status(), reqwest::StatusCode::NO_CONTENT);
    let home_event = tokio::time::timeout(
        std::time::Duration::from_millis(2_000),
        user_events.next_user_invalidation(),
    )
    .await
    .expect("timed out waiting for the home invalidation after Emby progress")
    .expect("the realtime connection closed before the home invalidation");
    assert_eq!(home_event["scope"], "home");
    assert_eq!(home_event["channel"], "user");
    assert!(
        home_event.get("itemId").is_none(),
        "a directory-level home invalidation must not carry an itemId: {home_event}"
    );
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);
    let paused_event: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing paused event")?)?;
    assert_eq!(paused_event["eventType"], "PLAYBACK_PAUSED");

    let resumed = client
        .post(format!("{base_url}/Sessions/Playing/Progress"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": common["ItemId"],
            "PlaySessionId": common["PlaySessionId"],
            "PositionTicks": 1_725,
            "RunTimeTicks": 10_000,
            "PlayMethod": "DirectPlay"
        }))
        .send()
        .await?;
    assert_eq!(resumed.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);
    let resumed_event: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing resumed event")?)?;
    assert_eq!(resumed_event["eventType"], "PLAYBACK_STARTED");
    assert_eq!(resumed_event["resumed"], true);

    sqlx::query(
        "UPDATE playback_sessions SET last_event_at = last_event_at - 31
         WHERE play_session_id = ?",
    )
    .bind("playback-hook-session")
    .execute(database.pool())
    .await?;
    let progress = client
        .post(format!("{base_url}/Sessions/Playing/Progress"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": common["ItemId"],
            "PlaySessionId": common["PlaySessionId"],
            "PositionTicks": 2_500,
            "RunTimeTicks": 10_000,
            "Client": "PlaybackHookTest",
            "DeviceId": "playback-hook-device"
        }))
        .send()
        .await?;
    assert_eq!(progress.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);
    let progress_event: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing progress event")?)?;
    assert_eq!(progress_event["eventType"], "PLAYBACK_PROGRESS");
    assert_eq!(progress_event["positionTicks"], 2_500);

    let repeated = client
        .post(format!("{base_url}/Sessions/Playing/Progress"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": common["ItemId"],
            "PlaySessionId": common["PlaySessionId"],
            "PositionTicks": 2_600,
            "RunTimeTicks": 10_000
        }))
        .send()
        .await?;
    assert_eq!(repeated.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 0);

    let stopped = client
        .post(format!("{base_url}/Sessions/Playing/Stopped"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": common["ItemId"],
            "PlaySessionId": common["PlaySessionId"],
            "PositionTicks": 600
        }))
        .send()
        .await?;
    assert_eq!(stopped.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);
    let stopped_event: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing stopped event")?)?;
    assert_eq!(stopped_event["eventType"], "PLAYBACK_STOPPED");
    assert_eq!(stopped_event["itemId"], emby_item_id);

    let event_types: Vec<String> =
        sqlx::query_scalar("SELECT event_type FROM notification_events ORDER BY occurred_at, id")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        event_types,
        vec![
            WebhookEventType::PlaybackStarted.as_str().to_owned(),
            WebhookEventType::PlaybackPaused.as_str().to_owned(),
            WebhookEventType::PlaybackStarted.as_str().to_owned(),
            WebhookEventType::PlaybackProgress.as_str().to_owned(),
            WebhookEventType::PlaybackStopped.as_str().to_owned(),
        ]
    );

    server.abort();
    receiver_server.abort();
    Ok(())
}

#[tokio::test]
async fn playback_webhook_uses_series_tagged_image_url_accessible_without_auth()
-> Result<(), Box<dyn std::error::Error>> {
    let (sender, mut receiver) = mpsc::channel::<Bytes>(4);
    let receiver_app = Router::new()
        .route(
            "/hook",
            post(
                |State(sender): State<mpsc::Sender<Bytes>>, body: Bytes| async move {
                    let _ = sender.send(body).await;
                    ().into_response()
                },
            ),
        )
        .with_state(sender);
    let receiver_listener = TcpListener::bind("127.0.0.1:0").await?;
    let receiver_address = receiver_listener.local_addr()?;
    let receiver_server =
        tokio::spawn(async move { axum::serve(receiver_listener, receiver_app).await });

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let show_dir = root.join("Series Cover Show");
    let season_dir = show_dir.join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(season_dir.join("Pilot S01E01.mkv"), b"video").await?;
    let series_fanart_path = show_dir.join("fanart.png");
    let episode_still_path = season_dir.join("episode_still.png");
    let tiny_png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    tokio::fs::write(&series_fanart_path, tiny_png).await?;
    tokio::fs::write(&episode_still_path, tiny_png).await?;

    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;
    let (episode_id, series_id): (String, String) =
        sqlx::query_as("SELECT id, series_id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    let series_image_id = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'FANART', 0, ?, ?, 'series-tag', 'LOCAL')",
    )
    .bind(&series_image_id)
    .bind(&series_id)
    .bind(series_fanart_path.to_string_lossy().as_ref())
    .bind(i64::try_from(tiny_png.len())?)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'FANART', 0, ?, ?, 'ep-tag', 'LOCAL')",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(&episode_id)
    .bind(episode_still_path.to_string_lossy().as_ref())
    .bind(i64::try_from(tiny_png.len())?)
    .execute(database.pool())
    .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let base_url = format!("http://{address}");
    sqlx::query(
        "INSERT INTO server_settings (key, value)
         VALUES ('public_base_url', ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = unixepoch()",
    )
    .bind(&base_url)
    .execute(database.pool())
    .await?;

    let app_state = AppState::ready(
        config,
        database.clone(),
        setup,
        WebAuthService::new(database.clone())?,
        EmbyAuthService::new(database.clone())?,
    );

    let webhook_service = WebhookService::new(database.clone(), temp_dir.path().join("config"))?;
    webhook_service
        .create_destination(
            "Playback image receiver",
            &format!("http://{receiver_address}/hook"),
            true,
            true,
            &["PLAYBACK_STARTED".to_owned()],
            Some("playback-image-secret"),
        )
        .await?;

    let server =
        tokio::spawn(async move { axum::serve(listener, app_with_state(app_state)).await });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let login = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="PlaybackImageTest", Device="Mac", DeviceId="playback-image-device", Version="1""#,
        )
        .json(&json!({ "Username": "admin", "Pw": "correct password" }))
        .send()
        .await?;
    let token = login.json::<Value>().await?["AccessToken"]
        .as_str()
        .ok_or("missing admin token")?
        .to_owned();

    let playing = client
        .post(format!("{base_url}/Sessions/Playing"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "ItemId": emby_public_id(&episode_id),
            "PlaySessionId": "playback-image-session",
            "PositionTicks": 100,
            "RunTimeTicks": 10_000,
            "PlayMethod": "DirectPlay",
            "Client": "PlaybackImageTest",
            "DeviceName": "Mac",
            "DeviceId": "playback-image-device",
            "ApplicationVersion": "1",
            "DeviceType": "Desktop"
        }))
        .send()
        .await?;
    assert_eq!(playing.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(webhook_service.process_ready_deliveries().await?, 1);

    let started: Value =
        serde_json::from_slice(&receiver.recv().await.ok_or("missing started event")?)?;
    let expected_image_url = format!(
        "{base_url}/emby/Items/{series_id}/Images/Backdrop?tag={series_image_id}&maxWidth=960"
    );
    assert_eq!(started["imageUrl"], expected_image_url);
    assert_eq!(started["image"], expected_image_url);
    assert_eq!(started["seriesId"], emby_public_id(&series_id));

    // External notifiers like WeCom fetch picurl with zero auth headers -> must return 200 OK.
    let image_response = client.get(&expected_image_url).send().await?;
    assert_eq!(image_response.status(), reqwest::StatusCode::OK);
    let image_bytes = image_response.bytes().await?;
    assert!(!image_bytes.is_empty());

    server.abort();
    receiver_server.abort();
    Ok(())
}
