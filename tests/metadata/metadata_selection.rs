use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::common::{TestScraper, TestScraperConfig};
use axum::{
    Json, Router,
    body::Body,
    extract::Path as AxumPath,
    extract::State as AxumState,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use luxd::{
    api::{AppState, app_with_state},
    application::{
        candidates::{
            MetadataCandidateService, MetadataSelectionError, MetadataSelectionMode,
            MetadataSelectionService,
        },
        images::ImageWriteService,
        libraries::LibraryService,
        metadata::MetadataEnricher,
        metadata_paths::{library_item_directory, lux_person_directory, people_directory},
        people::{ActorCredit, PeopleService},
        reidentify::{MetadataRefreshMode, MetadataReidentifyService},
        scanner::LibraryScanner,
        scraper::ScraperProvider,
        setup::SetupService,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Notify};
use uuid::Uuid;

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

#[tokio::test]
async fn selecting_candidate_without_credits_preserves_existing_people_relation()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    PeopleService::new(fixture.config.config_dir.clone())
        .with_database(fixture.database.clone())
        .persist_item_actors(
            &fixture.item_id,
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "Existing actor".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;
    let relation_path =
        library_item_directory(&fixture.config.config_dir, &fixture.item_id)?.join("people.json");
    let before = tokio::fs::read(&relation_path).await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online title",
            "overview": "Online overview",
            "providerIds": {"Tmdb": "603"}
        }),
    )
    .await?;
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    );

    selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    let after = tokio::fs::read(&relation_path).await?;
    assert_eq!(after, before);
    Ok(())
}

#[tokio::test]
async fn admin_selection_fills_missing_fields_and_writes_nfo_and_images()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(true).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let fallback_path = fixture.movie_dir.join("Example.Movie.2020-thumb.jpg");
    tokio::fs::write(&fallback_path, b"ffmpeg-fallback").await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'THUMB', 0, ?, ?, 'fallback', 'STRM_FFMPEG')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&fixture.item_id)
    .bind(fallback_path.to_string_lossy().as_ref())
    .bind(14_i64)
    .execute(fixture.database.pool())
    .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "overview": "Online Overview",
            "tagline": "速度与信念",
            "website": "https://example.invalid/movie",
            "productionYear": 2025,
            "status": "Released",
            "originalLanguage": "zh",
            "setName": "飞驰人生",
            "setId": "1281825",
            "posterUrl": "https://image.tmdb.org/t/p/original/poster.jpg",
            "backdropUrl": "https://image.tmdb.org/t/p/original/backdrop.jpg",
            "rating": 8.6,
            "votes": 123,
            "runtime": 126,
            "certification": "PG-13",
            "premiereDate": "2025-02-17",
            "countries": ["China"],
            "genres": ["剧情", "喜剧"],
            "studios": ["Stub Films"],
            "providerIds": {"Tmdb": "7", "Imdb": "tt0000007"},
            "directors": [{"providerId": "11", "name": "导演甲"}],
            "writers": [{"providerId": "12", "name": "编剧甲"}],
            "actors": [{
                "id": "9",
                "name": "演员甲",
                "character": "角色甲",
                "order": 0,
                "person": {
                    "biography": "演员甲的生平介绍",
                    "birthday": "1970-01-01",
                    "knownForDepartment": "Acting",
                    "placeOfBirth": "测试城市"
                }
            }],
            "trailers": ["https://www.youtube.com/watch?v=abc123"],
            "images": {
                "POSTER": [format!("{image_url}/poster")],
                "FANART": [format!("{image_url}/fanart")],
                "THUMB": [format!("{image_url}/thumb")]
            }
        }),
    )
    .await?;
    let item_id = fixture.item_id.clone();
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;

    let response = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/identify/candidates/{candidate_id}/select"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "fillMissing" }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["status"], "ONLINE_CONFIRMED");
    assert_eq!(body["mode"], "fillMissing");
    assert_eq!(body["imageTypes"], json!(["POSTER", "FANART", "THUMB"]));

    let nfo = tokio::fs::read_to_string(&fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<title>本地标题</title>"));
    assert!(nfo.contains("<plot>Online Overview</plot>"));
    assert!(nfo.contains("<tagline>速度与信念</tagline>"));
    assert!(nfo.contains("<website>https://example.invalid/movie</website>"));
    assert!(nfo.contains("<status>Released</status>"));
    assert!(nfo.contains("<language>zh</language>"));
    assert!(nfo.contains("<set>飞驰人生</set>"));
    assert!(nfo.contains("<setid>1281825</setid>"));
    assert!(nfo.contains("<rating>8.6</rating>"));
    assert!(nfo.contains("<runtime>126</runtime>"));
    assert!(nfo.contains("<mpaa>PG-13</mpaa>"));
    assert!(nfo.contains("<genre>剧情</genre>"));
    assert!(nfo.contains("<country>China</country>"));
    assert!(nfo.contains("<studio>Stub Films</studio>"));
    assert!(nfo.contains("<director tmdbid=\"11\">导演甲</director>"));
    assert!(nfo.contains("<actor>"));
    assert!(nfo.contains("<name>演员甲</name>"));
    assert!(nfo.contains("<tmdbid>9</tmdbid>"));
    assert!(nfo.contains("<trailer>https://www.youtube.com/watch?v=abc123</trailer>"));
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("poster.png")).await?,
        PNG_1X1
    );
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("backdrop.webp")).await?,
        b"RIFF\x04\x00\x00\x00WEBP"
    );
    assert_eq!(tokio::fs::read(&fallback_path).await?, PNG_1X1);
    let status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(status, "ONLINE_CONFIRMED");
    let rating: Option<f64> = sqlx::query_scalar("SELECT rating FROM media_items WHERE id = ?")
        .bind(&item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    assert_eq!(rating, Some(8.6));
    let rating_source: Option<String> =
        sqlx::query_scalar("SELECT rating_source FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(rating_source.as_deref(), Some("TMDB"));
    let detail = client
        .get(format!("{base_url}/api/v1/items/{item_id}"))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body: Value = detail.json().await?;
    assert_eq!(detail_body["rating"], 8.6);
    assert_eq!(detail_body["ratingSource"], "NFO");
    assert_eq!(detail_body["nfo"]["tagline"], "速度与信念");
    assert_eq!(
        detail_body["nfo"]["website"],
        "https://example.invalid/movie"
    );
    assert_eq!(detail_body["nfo"]["genres"], json!(["剧情", "喜剧"]));
    assert_eq!(detail_body["nfo"]["directors"][0]["name"], "导演甲");
    assert_eq!(
        detail_body["nfo"]["trailers"][0],
        "https://www.youtube.com/watch?v=abc123"
    );
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "SELECTED");
    let image_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND source = 'TMDB'",
    )
    .bind(&item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(image_count, 3);
    let fallback_required: i64 =
        sqlx::query_scalar("SELECT poster_fallback_required FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(fallback_required, 0);

    lux_server.abort();
    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn empty_typed_image_map_falls_back_to_candidate_poster_url()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "productionYear": 2020,
            "posterUrl": format!("{image_url}/poster"),
            "backdropUrl": format!("{image_url}/fanart"),
            "images": {}
        }),
    )
    .await?;

    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    );
    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    assert!(report.image_types.contains(&"POSTER"));
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("poster.png")).await?,
        PNG_1X1
    );
    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn metadata_selection_refreshes_cached_catalog_and_home_images()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "overview": "Online Overview",
            "productionYear": 2020,
            "images": { "POSTER": [format!("{image_url}/poster")] }
        }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;
    let list_url = format!("{base_url}/api/v1/libraries/{library_id}/items?pageSize=10");

    let before_list = client
        .get(&list_url)
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert!(before_list["items"][0]["imageTags"]["poster"].is_null());
    let before_home = client
        .get(format!("{base_url}/api/v1/home"))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert!(before_home["recentlyAdded"][0]["imageTags"]["poster"].is_null());

    let response = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{}/identify/candidates/{candidate_id}/select",
            fixture.item_id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "fillMissing" }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let poster_id: String = sqlx::query_scalar(
        "SELECT id FROM item_images WHERE item_id = ? AND image_type = 'POSTER' LIMIT 1",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    let detail = client
        .get(format!("{base_url}/api/v1/items/{}", fixture.item_id))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(detail["imageTags"]["poster"], poster_id);

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut list_poster = None;
    let mut home_poster = None;
    while Instant::now() < deadline {
        let list = client
            .get(&list_url)
            .header(COOKIE, &cookies)
            .send()
            .await?
            .json::<Value>()
            .await?;
        list_poster = list["items"][0]["imageTags"]["poster"]
            .as_str()
            .map(str::to_owned);
        let home = client
            .get(format!("{base_url}/api/v1/home"))
            .header(COOKIE, &cookies)
            .send()
            .await?
            .json::<Value>()
            .await?;
        home_poster = home["recentlyAdded"][0]["imageTags"]["poster"]
            .as_str()
            .map(str::to_owned);
        if list_poster.as_deref() == Some(poster_id.as_str())
            && home_poster.as_deref() == Some(poster_id.as_str())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(list_poster.as_deref(), Some(poster_id.as_str()));
    assert_eq!(home_poster.as_deref(), Some(poster_id.as_str()));

    lux_server.abort();
    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn full_refresh_preserves_locked_nfo_fields_and_replaces_existing_images()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(true).await?;
    tokio::fs::write(fixture.movie_dir.join("poster.png"), b"old-poster").await?;
    sqlx::query("UPDATE media_items SET locked_fields_json = ? WHERE id = ?")
        .bind(json!(["title"]).to_string())
        .bind(&fixture.item_id)
        .execute(fixture.database.pool())
        .await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "overview": "Online Overview",
            "tagline": "Full refresh tagline",
            "genres": ["New genre"],
            "posterUrl": format!("{image_url}/poster")
        }),
    )
    .await?;
    let service = ImageWriteService::with_config(fixture.database.clone(), local_image_config())?;
    let selection = MetadataSelectionService::new(fixture.database.clone(), service);

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert_eq!(report.mode, MetadataSelectionMode::RefreshUnlocked);
    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<title>本地标题</title>"));
    assert!(nfo.contains("<plot>Online Overview</plot>"));
    let nfo_details_json: String =
        sqlx::query_scalar("SELECT json FROM media_item_nfo_cache WHERE item_id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    let nfo_details: Value = serde_json::from_str(&nfo_details_json)?;
    assert_eq!(nfo_details["tagline"], "Full refresh tagline");
    assert_eq!(nfo_details["genres"], json!(["New genre"]));
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("poster.png")).await?,
        PNG_1X1
    );
    let fallback_required: i64 =
        sqlx::query_scalar("SELECT poster_fallback_required FROM media_items WHERE id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(fallback_required, 0);

    image_server.abort();
    Ok(())
}

/// A `Primary`/`Poster` typed image feeds both `POSTER` and `DISC`, so the stored candidate JSON
/// carries the same URL under both keys. That disc entry is only a fallback: refreshing an item
/// that already has a disc must not replace `disc.jpg` with the poster bytes.
#[tokio::test]
async fn full_refresh_keeps_existing_disc_artwork_when_the_candidate_only_has_a_poster()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let disc_path = fixture.movie_dir.join("disc.jpg");
    tokio::fs::write(&disc_path, b"existing-disc").await?;
    let poster_url = format!("{image_url}/poster");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": {
                "POSTER": [poster_url.clone()],
                "DISC": [poster_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert_eq!(
        report.image_types,
        vec!["POSTER"],
        "a poster-derived DISC must not be written when the item already has disc artwork"
    );
    assert_eq!(
        tokio::fs::read(&disc_path).await?,
        b"existing-disc",
        "a full refresh must not overwrite the existing disc artwork with the poster"
    );
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("poster.png")).await?,
        PNG_1X1,
        "the poster itself must still be refreshed"
    );

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn full_refresh_still_fills_a_missing_disc_with_the_poster_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let poster_url = format!("{image_url}/poster");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": {
                "POSTER": [poster_url.clone()],
                "DISC": [poster_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert!(
        report.image_types.contains(&"DISC"),
        "an item without disc artwork must still get the poster fallback"
    );
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("disc.png")).await?,
        PNG_1X1
    );
    let source_url: Option<String> = sqlx::query_scalar(
        "SELECT source_url FROM item_images WHERE item_id = ? AND image_type = 'DISC'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(source_url.as_deref(), Some(poster_url.as_str()));

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn full_refresh_uses_an_explicit_disc_candidate_over_existing_disc_artwork()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let disc_path = fixture.movie_dir.join("disc.jpg");
    tokio::fs::write(&disc_path, b"existing-disc").await?;
    let disc_url = format!("{image_url}/disc");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": {
                "POSTER": [format!("{image_url}/poster")],
                "DISC": [disc_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert!(report.image_types.contains(&"DISC"));
    assert_eq!(
        tokio::fs::read(&disc_path).await?,
        PNG_1X1,
        "an explicit Disc candidate keeps the overwrite semantics of a full refresh"
    );
    let source_url: Option<String> = sqlx::query_scalar(
        "SELECT source_url FROM item_images WHERE item_id = ? AND image_type = 'DISC'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(source_url.as_deref(), Some(disc_url.as_str()));

    image_server.abort();
    Ok(())
}

/// The explicit `Disc` candidate is tried first, but when every explicit URL fails the poster
/// URLs are still available as the last attempt for an item that has no disc artwork.
#[tokio::test]
async fn full_refresh_falls_back_to_the_poster_when_the_explicit_disc_candidate_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let poster_url = format!("{image_url}/poster");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": {
                "POSTER": [poster_url.clone()],
                "DISC": [format!("{image_url}/missing-disc"), poster_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert!(
        report.image_types.contains(&"DISC"),
        "a failing explicit Disc candidate must fall back to the poster"
    );
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("disc.png")).await?,
        PNG_1X1,
        "the fallback writes the poster bytes as the disc artwork"
    );
    let source_url: Option<String> = sqlx::query_scalar(
        "SELECT source_url FROM item_images WHERE item_id = ? AND image_type = 'DISC'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(source_url.as_deref(), Some(poster_url.as_str()));

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn full_refresh_does_not_add_a_poster_disc_when_the_explicit_disc_succeeds()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let disc_url = format!("{image_url}/disc-webp");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": {
                "POSTER": [format!("{image_url}/poster")],
                "DISC": [disc_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert!(report.image_types.contains(&"DISC"));
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("disc.webp")).await?,
        b"RIFF\x04\x00\x00\x00WEBP",
        "the disc must keep the explicit candidate bytes"
    );
    assert!(
        !fixture.movie_dir.join("disc.png").exists(),
        "a successful explicit Disc candidate must not add the poster fallback"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'DISC'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(rows, 1);
    let source_url: Option<String> = sqlx::query_scalar(
        "SELECT source_url FROM item_images WHERE item_id = ? AND image_type = 'DISC'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(source_url.as_deref(), Some(disc_url.as_str()));

    image_server.abort();
    Ok(())
}

/// A `disc.jpg` symlink makes the existing-artwork probe fail. That optional check must not fail
/// the whole selection: NFO writeback and the poster continue, and the fallback is simply skipped.
#[cfg(unix)]
#[tokio::test]
async fn full_refresh_survives_a_symlinked_disc_artwork_probe()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(true).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let target = fixture.movie_dir.join("external-disc.jpg");
    tokio::fs::write(&target, b"existing-disc").await?;
    let disc_path = fixture.movie_dir.join("disc.jpg");
    std::os::unix::fs::symlink(&target, &disc_path)?;
    let poster_url = format!("{image_url}/poster");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "overview": "Online Overview",
            "images": {
                "POSTER": [poster_url.clone()],
                "DISC": [poster_url.clone()]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert_eq!(
        report.image_types,
        vec!["POSTER"],
        "a failed disc probe skips the fallback instead of failing the selection"
    );
    assert!(
        tokio::fs::symlink_metadata(&disc_path)
            .await?
            .file_type()
            .is_symlink(),
        "the symlinked disc artwork must stay untouched"
    );
    assert_eq!(tokio::fs::read(&target).await?, b"existing-disc");
    assert_eq!(
        tokio::fs::read(fixture.movie_dir.join("poster.png")).await?,
        PNG_1X1
    );
    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<title>Online Title</title>"));
    assert!(nfo.contains("<plot>Online Overview</plot>"));

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn full_refresh_keeps_nfo_when_image_download_fails() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = prepare_fixture(true).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "overview": "Online Overview",
            "posterUrl": format!("{image_url}/missing")
        }),
    )
    .await?;
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        fixture.config.config_dir.clone(),
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert_eq!(report.status, "ONLINE_CONFIRMED");
    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<plot>Online Overview</plot>"));
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "SELECTED");

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn one_media_image_selection_is_bounded_to_four_concurrent_downloads()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let active = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let handler_active = Arc::clone(&active);
    let handler_maximum = Arc::clone(&maximum);
    let handler_requests = Arc::clone(&requests);
    let app = Router::new().route(
        "/{image_type}",
        get(move || {
            let active = Arc::clone(&handler_active);
            let maximum = Arc::clone(&handler_maximum);
            let requests = Arc::clone(&handler_requests);
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(current, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Response::builder()
                    .header(CONTENT_TYPE, "image/png")
                    .body(Body::from(PNG_1X1.to_vec()))
                    .expect("test image response should be valid")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let image_url = format!("http://{address}");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Movie",
            "overview": "Online overview",
            "productionYear": 2020,
            "providerIds": {"Tmdb": "603"},
            "images": {
                "POSTER": [format!("{image_url}/poster")],
                "FANART": [format!("{image_url}/fanart")],
                "LOGO": [format!("{image_url}/logo")],
                "THUMB": [format!("{image_url}/thumb")],
                "DISC": [format!("{image_url}/disc")]
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    assert_eq!(report.image_types.len(), 5);
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    assert!(maximum.load(Ordering::SeqCst) <= 4);
    assert!(maximum.load(Ordering::SeqCst) > 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_selection_preserves_existing_actor_relation_without_credits()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(true).await?;
    let people = PeopleService::new(fixture.config.config_dir.clone())
        .with_database(fixture.database.clone());
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        fixture.config.config_dir.clone(),
    );
    let first_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Initial Title",
            "actors": [{
                "id": "9",
                "name": "Existing Actor",
                "character": "Existing Role",
                "order": 0
            }]
        }),
    )
    .await?;
    selection
        .select(
            &fixture.item_id,
            &first_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    MetadataEnricher::new(fixture.database.clone())
        .enrich_movie_library(library_id.parse()?)
        .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Online Title", "overview": "Online Overview" }),
    )
    .await?;

    selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    let actors = people.list_item_actors(&fixture.item_id).await?;
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].name, "Existing Actor");
    assert_eq!(actors[0].character.as_deref(), Some("Existing Role"));
    Ok(())
}

#[tokio::test]
async fn fill_missing_skips_a_backoff_image_and_uses_the_next_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let failed_url = format!("{image_url}/poster-second");
    let usable_url = format!("{image_url}/poster");
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Online Title",
            "images": { "POSTER": [failed_url, usable_url] }
        }),
    )
    .await?;
    let candidate_key =
        Sha256::digest(format!("TMDB\0POSTER\0{image_url}/poster-second").as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
    sqlx::query(
        "INSERT INTO metadata_image_attempts
         (item_id, image_type, candidate_key, status, attempt_count, next_retry_at)
         VALUES (?, 'POSTER', ?, 'FAILED', 1, 9223372036854775807)",
    )
    .bind(&fixture.item_id)
    .bind(candidate_key)
    .execute(fixture.database.pool())
    .await?;

    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    );
    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    assert_eq!(report.image_types, vec!["POSTER"]);
    let poster = fixture.movie_dir.join("poster.png");
    assert_eq!(tokio::fs::read(poster).await?, PNG_1X1);

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn selection_records_the_scraper_that_confirmed_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Backup Match", "productionYear": 2020 }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select_with_scraper(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
            Some("org.lux.backup"),
            false,
        )
        .await?;

    let source: Option<String> =
        sqlx::query_scalar("SELECT metadata_scraper_id FROM media_items WHERE id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(source.as_deref(), Some("org.lux.backup"));
    Ok(())
}

#[tokio::test]
async fn supplemental_selection_preserves_existing_rich_nfo_and_fills_missing_lists()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(true).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        "<movie><title>本地标题</title><genre>本地类型</genre></movie>",
    )
    .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Supplement Title",
            "genres": ["在线类型"],
            "studios": ["补充制作公司"]
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select_with_scraper(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
            Some("org.lux.supplement"),
            true,
        )
        .await?;

    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<genre>本地类型</genre>"));
    assert!(nfo.contains("<genre>在线类型</genre>"));
    assert!(nfo.contains("<studio>补充制作公司</studio>"));
    let source: Option<String> =
        sqlx::query_scalar("SELECT metadata_scraper_id FROM media_items WHERE id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(source, None);
    Ok(())
}

#[tokio::test]
async fn supplemental_selection_appends_multiple_backdrops_after_main_image()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let main_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "主来源标题",
            "images": { "FANART": [format!("{image_url}/fanart")] }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );
    selection
        .select(
            &fixture.item_id,
            &main_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    let supplemental_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "补充来源标题",
            "images": {
                "FANART": [
                    format!("{image_url}/fanart"),
                    format!("{image_url}/fanart-supplement-1"),
                    format!("{image_url}/fanart-supplement-2")
                ]
            }
        }),
    )
    .await?;
    selection
        .select_with_scraper(
            &fixture.item_id,
            &supplemental_candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
            Some("org.lux.supplement"),
            true,
        )
        .await?;

    let images: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT image_index, local_path, source
         FROM item_images
         WHERE item_id = ? AND image_type = 'FANART'
         ORDER BY image_index",
    )
    .bind(&fixture.item_id)
    .fetch_all(fixture.database.pool())
    .await?;
    assert_eq!(images.len(), 3);
    assert_eq!(images[0].0, 0);
    assert!(images[0].1.ends_with("backdrop.webp"));
    assert_eq!(images[0].2, "TMDB");
    assert_eq!(images[1].0, 1);
    assert!(images[1].1.ends_with("backdrop1.webp"));
    assert_eq!(images[1].2, "org.lux.supplement");
    assert_eq!(images[2].0, 2);
    assert!(images[2].1.ends_with("backdrop2.webp"));
    assert_eq!(images[2].2, "org.lux.supplement");

    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<title>主来源标题</title>"));
    image_server.abort();
    Ok(())
}

/// LUX-887: two refreshes with a rescan in between must never make two image rows of one item
/// share a file. Regression: the rescan moved a downloaded `-backdrop` file to another index and
/// the next refresh reused it under a second index, leaving the first row's content tag stale.
#[tokio::test]
async fn rescan_between_image_refreshes_keeps_indexes_on_their_own_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Example Movie (2020)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    // Two media files force the media-prefixed image names the bug report describes.
    tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"fixture").await?;
    tokio::fs::write(movie_dir.join("Companion.Movie.2021.mkv"), b"fixture").await?;
    for sidecar in [
        "poster.jpg",
        "disc.jpg",
        "logo.jpg",
        "fanart.jpg",
        "fanart1.jpg",
        "fanart2.jpg",
        "fanart3.jpg",
        "thumb.jpg",
        "banner.jpg",
        "art.jpg",
        "wallpaper.jpg",
    ] {
        tokio::fs::write(
            movie_dir.join(sidecar),
            format!("local-{sidecar}").as_bytes(),
        )
        .await?;
    }
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let enricher = MetadataEnricher::new(database.clone());
    enricher.enrich_movie_library(library.id).await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT ms.item_id
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path LIKE '%Example.Movie.2020.mkv'",
    )
    .fetch_one(database.pool())
    .await?;

    let (image_url, image_server) = start_varied_image_stub().await?;
    let selection = MetadataSelectionService::new(
        database.clone(),
        ImageWriteService::with_config(database.clone(), local_image_config())?,
    );
    let refresh = |round: &'static str| {
        let image_url = image_url.clone();
        json!({
            "title": format!("Refresh {round}"),
            "images": {
                "POSTER": [
                    format!("{image_url}/{round}-poster-a"),
                    format!("{image_url}/{round}-poster-b")
                ],
                "FANART": [
                    format!("{image_url}/{round}-fanart-0"),
                    format!("{image_url}/{round}-fanart-1"),
                    format!("{image_url}/{round}-fanart-2"),
                    format!("{image_url}/{round}-fanart-3")
                ],
                "LOGO": [format!("{image_url}/{round}-logo")]
            }
        })
    };

    let first_candidate = insert_candidate(&database, &item_id, refresh("first")).await?;
    let first_report = selection
        .select(
            &item_id,
            &first_candidate,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;
    assert!(first_report.image_types.contains(&"FANART"));
    // The scanning-approved `fanart{k}` sidecars must be reused instead of a fresh `-backdrop{k}`.
    for image_index in 1..=3 {
        for extension in ["jpg", "png", "webp"] {
            assert!(
                !movie_dir
                    .join(format!(
                        "Example.Movie.2020-backdrop{image_index}.{extension}"
                    ))
                    .exists(),
                "FANART/{image_index} must reuse fanart{image_index}.jpg instead of a new file"
            );
        }
        let path: String = sqlx::query_scalar(
            "SELECT local_path FROM item_images
             WHERE item_id = ? AND image_type = 'FANART' AND image_index = ?",
        )
        .bind(&item_id)
        .bind(image_index)
        .fetch_one(database.pool())
        .await?;
        assert!(
            path.ends_with(&format!("fanart{image_index}.jpg")),
            "FANART/{image_index} should stay on fanart{image_index}.jpg, got {path}"
        );
    }

    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    enricher.enrich_movie_library(library.id).await?;

    let second_candidate = insert_candidate(&database, &item_id, refresh("second")).await?;
    selection
        .select(
            &item_id,
            &second_candidate,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    let rows: Vec<(String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT image_type, image_index, local_path, content_tag
         FROM item_images
         WHERE item_id = ?
         ORDER BY local_path, image_type, image_index",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await?;
    for pair in rows.windows(2) {
        assert_ne!(
            pair[0].2, pair[1].2,
            "{}:{} and {}:{} share the registered path {}",
            pair[0].0, pair[0].1, pair[1].0, pair[1].1, pair[0].2
        );
    }
    let fanart_count = rows
        .iter()
        .filter(|(image_type, ..)| image_type == "FANART")
        .count();
    assert_eq!(
        fanart_count, 4,
        "the local fanart sidecars must stay registered at indexes 0..3"
    );
    for (image_type, image_index, path, content_tag) in &rows {
        let bytes = tokio::fs::read(path).await?;
        let expected = format!("{:x}", Sha256::digest(&bytes));
        assert_eq!(
            content_tag.as_deref(),
            Some(expected.as_str()),
            "{image_type}/{image_index} at {path} keeps a stale content tag"
        );
    }

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn batch_confirmation_selects_the_highest_scored_pending_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let low_candidate_id = Uuid::now_v7().to_string();
    let high_candidate_id = Uuid::now_v7().to_string();
    for (candidate_id, provider_id, score, title) in [
        (&low_candidate_id, "601", 72.0_f64, "低分候选"),
        (&high_candidate_id, "602", 88.0_f64, "高分候选"),
    ] {
        sqlx::query(
            "INSERT INTO metadata_candidates
             (id, item_id, provider, provider_id, candidate_json, score, status)
             VALUES (?, ?, 'TMDB', ?, ?, ?, 'PENDING')",
        )
        .bind(candidate_id)
        .bind(&fixture.item_id)
        .bind(provider_id)
        .bind(json!({ "title": title, "productionYear": 2020 }).to_string())
        .bind(score)
        .execute(fixture.database.pool())
        .await?;
    }
    let service = ImageWriteService::with_config(fixture.database.clone(), local_image_config())?;
    let selection = MetadataSelectionService::new(fixture.database.clone(), service);

    let report = selection.confirm_best_pending(&fixture.item_id).await?;

    assert_eq!(report.candidate_id, high_candidate_id);
    assert_eq!(report.status, "ONLINE_CONFIRMED");
    let high_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&high_candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(high_status, "SELECTED");
    let low_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&low_candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(low_status, "REJECTED");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_selections_for_one_item_are_serialized()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let first_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "First Selection",
            "images": { "POSTER": ["http://127.0.0.1/replaced-below"] }
        }),
    )
    .await?;
    let second_candidate_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO metadata_candidates
         (id, item_id, provider, provider_id, candidate_json, score, status)
         VALUES (?, ?, 'TMDB', '604', ?, 99, 'PENDING')",
    )
    .bind(&second_candidate_id)
    .bind(&fixture.item_id)
    .bind(json!({ "title": "Second Selection" }).to_string())
    .execute(fixture.database.pool())
    .await?;

    let download_started = Arc::new(Notify::new());
    let release_download = Arc::new(Notify::new());
    let app = Router::new().route(
        "/poster",
        get({
            let download_started = Arc::clone(&download_started);
            let release_download = Arc::clone(&release_download);
            move || {
                let download_started = Arc::clone(&download_started);
                let release_download = Arc::clone(&release_download);
                async move {
                    download_started.notify_one();
                    release_download.notified().await;
                    Response::builder()
                        .header(CONTENT_TYPE, "image/png")
                        .body(Body::from(PNG_1X1.to_vec()))
                        .unwrap()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let image_server = tokio::spawn(async move { axum::serve(listener, app).await });
    sqlx::query("UPDATE metadata_candidates SET candidate_json = ? WHERE id = ?")
        .bind(
            json!({
                "title": "First Selection",
                "images": { "POSTER": [format!("http://{address}/poster")] }
            })
            .to_string(),
        )
        .bind(&first_candidate_id)
        .execute(fixture.database.pool())
        .await?;

    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    );
    let first_selection = {
        let selection = selection.clone();
        let item_id = fixture.item_id.clone();
        let candidate_id = first_candidate_id.clone();
        tokio::spawn(async move {
            selection
                .select(&item_id, &candidate_id, MetadataSelectionMode::FillMissing)
                .await
        })
    };
    download_started.notified().await;
    let second_selection = {
        let item_id = fixture.item_id.clone();
        let candidate_id = second_candidate_id.clone();
        tokio::spawn(async move {
            selection
                .select(&item_id, &candidate_id, MetadataSelectionMode::FillMissing)
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    let second_finished_before_first = second_selection.is_finished();
    release_download.notify_one();

    let first_result = first_selection.await?;
    let second_result = second_selection.await?;
    assert!(
        !second_finished_before_first,
        "the second selection must wait for the first item write-back"
    );
    assert!(
        first_result.is_ok(),
        "the first selection must win instead of failing with a concurrent write"
    );
    assert!(matches!(
        second_result,
        Err(MetadataSelectionError::CandidateNotPending(_))
    ));
    let first_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(first_candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(first_status, "SELECTED");

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_batch_confirm_pending_metadata_items() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = prepare_fixture(false).await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "待确认候选", "productionYear": 2020 }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;

    let response = client
        .post(format!("{base_url}/api/v1/admin/metadata/confirm"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [fixture.item_id] }))
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["confirmedCount"], 1);
    assert_eq!(body["failedCount"], 0);
    assert_eq!(body["failedItemIds"], json!([]));
    let status: String = sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
        .bind(candidate_id)
        .fetch_one(fixture.database.pool())
        .await?;
    assert_eq!(status, "SELECTED");

    // A stale pending page still receives the original 200 result so the detail UI invalidates
    // its queries; only actual write-back failures become single-item HTTP errors.
    let response = client
        .post(format!("{base_url}/api/v1/admin/metadata/confirm"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [fixture.item_id] }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    assert_eq!(body["confirmedCount"], 0);
    assert_eq!(body["failedCount"], 1);
    assert_eq!(body["failedItemIds"], json!([fixture.item_id]));

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn single_batch_confirmation_explains_a_permanent_nfo_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        vec![b'x'; 1024 * 1024 + 1],
    )
    .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Still Pending" }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let (cookies, csrf) = login(&client, &base_url).await?;

    let response = client
        .post(format!("{base_url}/api/v1/admin/metadata/confirm"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [fixture.item_id] }))
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = response.json().await?;
    assert_eq!(
        body["error"]["message"],
        "本地 NFO 文件过大，请先清理或改名后再试"
    );
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "PENDING");

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_selection_persists_cast_in_config_and_detail_api()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let profile_dir = fixture.config.config_dir.join("people/profiles");
    tokio::fs::create_dir_all(&profile_dir).await?;
    tokio::fs::write(profile_dir.join("9.png"), PNG_1X1).await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "演员电影",
            "actors": [{
                "id": 9,
                "name": "演员甲",
                "character": "角色甲",
                "order": 0,
                "profileUrl": "https://image.tmdb.org/t/p/w185/profile.jpg",
                "person": {
                    "biography": "演员甲的生平介绍",
                    "birthday": "1970-01-01",
                    "knownForDepartment": "Acting",
                    "placeOfBirth": "测试城市"
                }
            }]
        }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;

    let selected = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{}/identify/candidates/{candidate_id}/select",
            fixture.item_id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "fillMissing" }))
        .send()
        .await?;
    assert_eq!(selected.status(), StatusCode::OK);
    let selected_body: Value = selected.json().await?;
    assert_eq!(selected_body["actorCount"], 1);

    let people_file =
        library_item_directory(&fixture.config.config_dir, &fixture.item_id)?.join("people.json");
    let people: Value = serde_json::from_slice(&tokio::fs::read(people_file).await?)?;
    assert_eq!(people["schemaVersion"], 5);
    assert_eq!(people["actors"][0]["name"], "演员甲");
    assert_eq!(people["actors"][0]["provider"], "tmdb");
    let person_key = people["actors"][0]["personKey"]
        .as_str()
        .ok_or("missing canonical person key")?;
    let person_dir = lux_person_directory(
        &fixture.config.config_dir,
        people["actors"][0]["name"]
            .as_str()
            .ok_or("missing actor name")?,
        person_key,
    )?;
    assert!(person_dir.join("person.nfo").exists());

    let detail = client
        .get(format!("{base_url}/api/v1/items/{}", fixture.item_id))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body: Value = detail.json().await?;
    assert_eq!(detail_body["actors"][0]["name"], "演员甲");
    assert_eq!(detail_body["actors"][0]["character"], "角色甲");
    assert_eq!(detail_body["actors"][0]["biography"], "演员甲的生平介绍");
    assert_eq!(detail_body["actors"][0]["birthday"], "1970-01-01");
    assert_eq!(detail_body["actors"][0]["knownForDepartment"], "Acting");
    assert_eq!(detail_body["actors"][0]["placeOfBirth"], "测试城市");
    assert_eq!(
        detail_body["actors"][0]["imageUrl"],
        "/api/v1/people/9/image"
    );

    let profile = client
        .get(format!("{base_url}/api/v1/people/9/image"))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(profile.status(), StatusCode::OK);
    assert_eq!(
        profile
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/png")
    );

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn local_nfo_cast_is_exposed_by_detail_api_without_selection()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        r#"<movie><title>本地演员电影</title><actor><name>演员甲</name><role>角色甲</role><type>Actor</type><tmdbid>9</tmdbid><order>0</order></actor><actor><name>演员乙</name><role>角色乙</role><type>Actor</type><tmdbid>10</tmdbid><order>1</order></actor></movie>"#,
    )
    .await?;
    let person_dir = people_directory(&fixture.config.config_dir, "演员甲", "tmdb", "9")?;
    tokio::fs::create_dir_all(&person_dir).await?;
    tokio::fs::write(person_dir.join("folder.png"), PNG_1X1).await?;

    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    let people = PeopleService::new(fixture.config.config_dir.clone());
    MetadataEnricher::new(fixture.database.clone())
        .with_people(people)
        .enrich_movie_library(library_id.parse()?)
        .await?;

    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, _) = login(&client, &base_url).await?;
    let detail = client
        .get(format!("{base_url}/api/v1/items/{}", fixture.item_id))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let body: Value = detail.json().await?;
    assert_eq!(body["actors"][0]["name"], "演员甲");
    assert_eq!(body["actors"][0]["imageUrl"], "/api/v1/people/9/image");
    assert_eq!(body["actors"][1]["name"], "演员乙");
    assert!(body["actors"][1]["imageUrl"].is_null());

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn local_nfo_cast_exposes_all_one_hundred_actors_in_detail_api()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let mut nfo = String::from("<movie><title>百人演员电影</title>");
    for order in 0..100 {
        let number = order + 1;
        nfo.push_str(&format!(
            "<actor><name>演员{number}</name><role>角色{number}</role><type>Actor</type><order>{order}</order></actor>"
        ));
    }
    nfo.push_str("</movie>");
    tokio::fs::write(fixture.movie_dir.join("movie.nfo"), nfo).await?;

    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    MetadataEnricher::new(fixture.database.clone())
        .with_people(PeopleService::new(fixture.config.config_dir.clone()))
        .enrich_movie_library(library_id.parse()?)
        .await?;

    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, _) = login(&client, &base_url).await?;
    let detail = client
        .get(format!("{base_url}/api/v1/items/{}", fixture.item_id))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(detail.status(), StatusCode::OK);
    let body: Value = detail.json().await?;
    let actors = body["actors"].as_array().ok_or("missing actors")?;
    assert_eq!(actors.len(), 100);
    assert_eq!(actors[0]["name"], "演员1");
    assert_eq!(actors[0]["character"], "角色1");
    assert_eq!(actors[99]["name"], "演员100");
    assert_eq!(actors[99]["character"], "角色100");

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_selection_writes_only_configured_candidate_image_types()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    configure_image_strategy(&fixture.database, &fixture.item_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Configured Images",
            "images": {
                "POSTER": [
                    format!("{image_url}/poster-first"),
                    format!("{image_url}/poster-second")
                ],
                "LOGO": [format!("{image_url}/logo")],
                "THUMB": [format!("{image_url}/thumb")],
                "BANNER": [format!("{image_url}/banner")],
                "DISC": [],
                "ART": [format!("{image_url}/art")],
                "WALLPAPER": [format!("{image_url}/wallpaper")]
            }
        }),
    )
    .await?;
    let service = ImageWriteService::with_config(fixture.database.clone(), local_image_config())?;
    let selection = MetadataSelectionService::new(fixture.database.clone(), service);

    let report = selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await?;

    assert_eq!(report.image_types, vec!["POSTER", "LOGO", "THUMB", "ART"]);
    let image_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT image_type, local_path FROM item_images WHERE item_id = ? ORDER BY image_type",
    )
    .bind(&fixture.item_id)
    .fetch_all(fixture.database.pool())
    .await?;
    let image_names = image_rows
        .iter()
        .map(|(image_type, path)| {
            (
                image_type.clone(),
                std::path::Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        image_names,
        vec![
            ("ART".to_owned(), "art.png".to_owned()),
            ("LOGO".to_owned(), "logo.png".to_owned()),
            ("POSTER".to_owned(), "poster.png".to_owned()),
            ("THUMB".to_owned(), "thumb.png".to_owned()),
        ]
    );
    assert!(fixture.movie_dir.join("poster.png").exists());
    assert!(!fixture.movie_dir.join("poster-second.png").exists());
    assert!(!fixture.movie_dir.join("banner.png").exists());
    assert!(!fixture.movie_dir.join("wallpaper.png").exists());

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn image_failure_does_not_block_selection_or_nfo_writeback()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Retry Title",
            "posterUrl": format!("{image_url}/bad")
        }),
    )
    .await?;
    let item_id = fixture.item_id.clone();
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;
    let path = format!(
        "{base_url}/api/v1/admin/items/{item_id}/identify/candidates/{candidate_id}/select"
    );

    let failed = client
        .post(&path)
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "refreshUnlocked" }))
        .send()
        .await?;
    assert_eq!(failed.status(), StatusCode::OK);
    let status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(status, "ONLINE_CONFIRMED");
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "SELECTED");
    let image_attempt: (String, Option<i64>) = sqlx::query_as(
        "SELECT status, next_retry_at
         FROM metadata_image_attempts
         WHERE item_id = ?",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(image_attempt.0, "UNAVAILABLE");
    assert!(image_attempt.1.is_none());
    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<title>Retry Title</title>"));
    let image_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_images WHERE item_id = ?")
        .bind(&item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    assert_eq!(image_count, 0);

    lux_server.abort();
    image_server.abort();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn selection_failure_after_writeback_checks_does_not_confirm_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let fixture = prepare_fixture(false).await?;
    symlink(
        fixture.movie_dir.join("missing-thumb.jpg"),
        fixture.movie_dir.join("thumb.jpg"),
    )?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Retry Without Confirmation" }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = login(&client, &base_url).await?;

    let response = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{}/identify/candidates/{candidate_id}/select",
            fixture.item_id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "refreshUnlocked" }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = response.json().await?;
    assert_eq!(body["error"]["message"], "图片路径不在媒体根目录内");

    let item_status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(item_status, "LOCAL_CONFIRMED");
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "PENDING");

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn invalid_local_nfo_is_a_permanent_selection_error_and_preserves_the_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let original_nfo = "<movie><title>broken</movie>";
    tokio::fs::write(fixture.movie_dir.join("movie.nfo"), original_nfo).await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Must Not Confirm" }),
    )
    .await?;
    let (base_url, lux_server) = start_lux(&fixture).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let (cookies, csrf) = login(&client, &base_url).await?;

    let response = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{}/identify/candidates/{candidate_id}/select",
            fixture.item_id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "fillMissing" }))
        .send()
        .await?;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = response.json().await?;
    assert_eq!(
        body["error"]["message"],
        "本地 NFO 格式无效，请修复或改名后再试"
    );
    assert_eq!(
        tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?,
        original_nfo
    );
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(candidate_status, "PENDING");

    lux_server.abort();
    Ok(())
}

#[tokio::test]
async fn series_and_season_selection_writes_to_their_media_directories()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let (image_url, image_server) = start_image_stub().await?;
    let series_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.series_id,
        json!({
            "title": "Online Series",
            "originalTitle": "Online Series Original",
            "overview": "Online Series Overview",
            "premiereDate": "2020-01-01",
            "endDate": "2020-02-01",
            "status": "Ended",
            "originalLanguage": "en",
            "rating": 8.0,
            "votes": 456,
            "runtime": 45,
            "countries": ["China"],
            "genres": ["剧情", "悬疑"],
            "studios": ["Stub Series"],
            "providerIds": {
                "Tmdb": "603",
                "Imdb": "tt0000603",
                "Tvdb": "480823"
            },
            "directors": [{"providerId": "11", "name": "导演甲"}],
            "writers": [{"providerId": "12", "name": "编剧甲"}],
            "actors": [{
                "id": "10",
                "name": "演员甲",
                "character": "角色甲",
                "order": 0
            }],
            "trailers": ["https://example.invalid/trailer"],
            "posterUrl": format!("{image_url}/poster")
        }),
    )
    .await?;
    let season_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.season_id,
        json!({
            "title": "Online Season",
            "overview": "Online Season Overview",
            "posterUrl": format!("{image_url}/poster")
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.series_id,
            &series_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("series selection failed: {error:?}"))?;
    selection
        .select(
            &fixture.season_id,
            &season_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("season selection failed: {error:?}"))?;
    let lifecycle: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT premiere_date, last_air_date, status, original_language
             FROM media_items WHERE id = ?",
    )
    .bind(&fixture.series_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(lifecycle.0.as_deref(), Some("2020-01-01"));
    assert_eq!(lifecycle.1.as_deref(), Some("2020-02-01"));
    assert_eq!(lifecycle.2.as_deref(), Some("Ended"));
    assert_eq!(lifecycle.3.as_deref(), Some("en"));
    assert!(
        tokio::fs::read_to_string(fixture.series_dir.join("tvshow.nfo"))
            .await?
            .contains("<plot>Online Series Overview</plot>")
    );
    let series_nfo = tokio::fs::read_to_string(fixture.series_dir.join("tvshow.nfo")).await?;
    assert!(series_nfo.starts_with("<tvshow>"));
    assert!(series_nfo.contains("<originaltitle>Online Series Original</originaltitle>"));
    assert!(series_nfo.contains("<rating>8</rating>"));
    assert!(series_nfo.contains("<votes>456</votes>"));
    assert!(series_nfo.contains("<premiered>2020-01-01</premiered>"));
    assert!(series_nfo.contains("<releasedate>2020-01-01</releasedate>"));
    assert!(series_nfo.contains("<lastaired>2020-02-01</lastaired>"));
    assert!(series_nfo.contains("<runtime>45</runtime>"));
    assert!(series_nfo.contains("<status>Ended</status>"));
    assert!(series_nfo.contains("<language>en</language>"));
    assert!(series_nfo.contains("<country>China</country>"));
    assert!(series_nfo.contains("<genre>剧情</genre>"));
    assert!(series_nfo.contains("<genre>悬疑</genre>"));
    assert!(series_nfo.contains("<studio>Stub Series</studio>"));
    assert!(series_nfo.contains("<uniqueid type=\"tmdb\" default=\"true\">603</uniqueid>"));
    assert!(series_nfo.contains("<uniqueid type=\"imdb\">tt0000603</uniqueid>"));
    assert!(series_nfo.contains("<uniqueid type=\"tvdb\">480823</uniqueid>"));
    assert!(series_nfo.contains("<director tmdbid=\"11\">导演甲</director>"));
    assert!(series_nfo.contains("<writer tmdbid=\"12\">编剧甲</writer>"));
    assert!(series_nfo.contains("<name>演员甲</name>"));
    assert!(series_nfo.contains("<role>角色甲</role>"));
    assert!(series_nfo.contains("<tmdbid>10</tmdbid>"));
    assert!(series_nfo.contains("<trailer>https://example.invalid/trailer</trailer>"));
    assert!(fixture.series_dir.join("poster.png").exists());
    assert!(!fixture.root.join("Drama").join("tvshow.nfo").exists());
    assert!(
        tokio::fs::read_to_string(fixture.season_dir.join("season01.nfo"))
            .await?
            .contains("<plot>Online Season Overview</plot>")
    );
    assert!(fixture.season_dir.join("poster.png").exists());

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn series_selection_writes_tvshow_nfo_when_the_season_directory_has_a_version_label()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture_with_season_directory("Season 1 DV").await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.series_id,
        json!({
            "title": "Online Series",
            "overview": "Online Series Overview",
            "providerIds": { "Tmdb": "603" }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.series_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("series selection failed: {error:?}"))?;

    let series_nfo = tokio::fs::read_to_string(fixture.series_dir.join("tvshow.nfo")).await?;
    assert!(series_nfo.starts_with("<tvshow>"));
    assert!(series_nfo.contains("<plot>Online Series Overview</plot>"));
    assert!(
        !fixture.series_dir.join("Season 01").exists(),
        "writeback must not invent a season directory"
    );
    Ok(())
}

#[tokio::test]
async fn scraper_role_policy_limits_which_source_may_supply_artwork()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    for (position, scraper_id, role) in [
        (0_i64, "org.lux.tmdb", "PRIMARY"),
        (1, "org.lux.supplement", "SUPPLEMENT"),
    ] {
        sqlx::query(
            "INSERT INTO library_scrapers (library_id, scraper_id, position, role)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&library_id)
        .bind(scraper_id)
        .bind(position)
        .bind(role)
        .execute(fixture.database.pool())
        .await?;
    }
    set_library_image_strategy(
        &fixture.database,
        &fixture.item_id,
        json!({
            "poster": true,
            "backdrop": true,
            "artwork": false,
            "banner": false,
            "logo": true,
            "thumbnail": true,
            "thumbnailScrapingMode": "SCRAPER_FIRST",
            "disc": false,
            "wallpaper": false,
            "writeToMetadata": false,
            "maxBackdropCount": 4,
            "minDownloadWidth": 0,
            "levels": {
                "movie": {
                    "artworks": {
                        "poster": { "scraperRoles": ["PRIMARY"] },
                        "backdrop": { "scraperRoles": ["PRIMARY"] }
                    }
                }
            }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let supplement_candidate = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Supplement Movie",
            "posterUrl": format!("{image_url}/poster"),
            "fanartUrl": format!("{image_url}/fanart")
        }),
    )
    .await?;
    selection
        .select_with_scraper(
            &fixture.item_id,
            &supplement_candidate,
            MetadataSelectionMode::FillMissing,
            Some("org.lux.supplement"),
            true,
        )
        .await
        .map_err(|error| format!("supplement selection failed: {error:?}"))?;
    assert!(
        !fixture.movie_dir.join("poster.png").exists(),
        "a SUPPLEMENT source must not supply PRIMARY-only artwork"
    );
    let written: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type IN ('POSTER', 'FANART')",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(written, 0);

    let primary_candidate = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Primary Movie",
            "posterUrl": format!("{image_url}/poster")
        }),
    )
    .await?;
    selection
        .select_with_scraper(
            &fixture.item_id,
            &primary_candidate,
            MetadataSelectionMode::FillMissing,
            Some("org.lux.tmdb"),
            false,
        )
        .await
        .map_err(|error| format!("primary selection failed: {error:?}"))?;
    assert!(fixture.movie_dir.join("poster.png").exists());

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn keep_and_fill_overwrite_policies_protect_existing_images()
-> Result<(), Box<dyn std::error::Error>> {
    for (overwrite, mode) in [
        ("KEEP", MetadataSelectionMode::RefreshUnlocked),
        ("FILL", MetadataSelectionMode::RefreshUnlocked),
        ("OVERWRITE", MetadataSelectionMode::FillMissing),
    ] {
        let fixture = prepare_fixture(false).await?;
        let (image_url, image_server) = start_image_stub().await?;
        let poster_path = fixture.movie_dir.join("poster.png");
        tokio::fs::write(&poster_path, b"old-poster").await?;
        set_library_image_strategy(
            &fixture.database,
            &fixture.item_id,
            json!({
                "poster": true,
                "backdrop": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "thumbnailScrapingMode": "SCRAPER_FIRST",
                "disc": false,
                "wallpaper": false,
                "writeToMetadata": false,
                "maxBackdropCount": 1,
                "minDownloadWidth": 0,
                "levels": {
                    "movie": { "artworks": { "poster": { "overwrite": overwrite } } }
                }
            }),
        )
        .await?;
        let candidate_id = insert_candidate(
            &fixture.database,
            &fixture.item_id,
            json!({ "title": "Online Movie", "posterUrl": format!("{image_url}/poster") }),
        )
        .await?;
        let selection = MetadataSelectionService::new(
            fixture.database.clone(),
            ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        );

        selection
            .select(&fixture.item_id, &candidate_id, mode)
            .await
            .map_err(|error| format!("selection failed for {overwrite}: {error:?}"))?;

        assert_eq!(
            tokio::fs::read(&poster_path).await?,
            b"old-poster",
            "{overwrite} policy must not replace an existing poster in {mode:?} mode"
        );
        image_server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn backdrop_max_count_limits_downloaded_images() -> Result<(), Box<dyn std::error::Error>> {
    for (max_count, expected) in [(2_i64, 2_i64), (0, 0)] {
        let fixture = prepare_fixture(false).await?;
        let (image_url, image_server) = start_image_stub().await?;
        set_library_image_strategy(
            &fixture.database,
            &fixture.item_id,
            json!({
                "poster": true,
                "backdrop": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "thumbnailScrapingMode": "SCRAPER_FIRST",
                "disc": false,
                "wallpaper": false,
                "writeToMetadata": false,
                "maxBackdropCount": 4,
                "minDownloadWidth": 0,
                "levels": {
                    "movie": {
                        "artworks": {
                            "backdrop": { "enabled": true, "maxCount": max_count }
                        }
                    }
                }
            }),
        )
        .await?;
        let candidate_id = insert_candidate(
            &fixture.database,
            &fixture.item_id,
            json!({
                "title": "Online Movie",
                "images": {
                    "FANART": [
                        format!("{image_url}/fanart"),
                        format!("{image_url}/fanart-supplement-1"),
                        format!("{image_url}/fanart-supplement-2")
                    ]
                }
            }),
        )
        .await?;
        let selection = MetadataSelectionService::new(
            fixture.database.clone(),
            ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        );

        selection
            .select(
                &fixture.item_id,
                &candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await
            .map_err(|error| format!("selection failed for maxCount {max_count}: {error:?}"))?;

        let backdrops: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
        )
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
        assert_eq!(
            backdrops, expected,
            "maxCount {max_count} must cap the stored backdrops"
        );
        image_server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn overwrite_policy_replaces_existing_image_on_full_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let poster_path = fixture.movie_dir.join("poster.png");
    tokio::fs::write(&poster_path, b"old-poster").await?;
    set_library_image_strategy(
        &fixture.database,
        &fixture.item_id,
        json!({
            "poster": true,
            "backdrop": true,
            "artwork": false,
            "banner": false,
            "logo": true,
            "thumbnail": true,
            "thumbnailScrapingMode": "SCRAPER_FIRST",
            "disc": false,
            "wallpaper": false,
            "writeToMetadata": false,
            "maxBackdropCount": 1,
            "minDownloadWidth": 0,
            "levels": {
                "movie": { "artworks": { "poster": { "overwrite": "OVERWRITE" } } }
            }
        }),
    )
    .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({ "title": "Online Movie", "posterUrl": format!("{image_url}/poster") }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.item_id,
            &candidate_id,
            MetadataSelectionMode::RefreshUnlocked,
        )
        .await
        .map_err(|error| format!("selection failed: {error:?}"))?;

    assert_eq!(tokio::fs::read(&poster_path).await?, PNG_1X1);

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn level_overrides_enable_and_disable_posters_per_media_level()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let (image_url, image_server) = start_image_stub().await?;
    set_library_image_strategy(
        &fixture.database,
        &fixture.series_id,
        json!({
            "poster": true,
            "backdrop": true,
            "artwork": false,
            "banner": false,
            "logo": true,
            "thumbnail": true,
            "thumbnailScrapingMode": "SCRAPER_FIRST",
            "disc": false,
            "wallpaper": false,
            "writeToMetadata": false,
            "maxBackdropCount": 1,
            "minDownloadWidth": 0,
            "levels": {
                "series": { "artworks": { "poster": { "enabled": false } } },
                "season": { "artworks": { "poster": { "enabled": true } } }
            }
        }),
    )
    .await?;
    let series_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.series_id,
        json!({ "title": "Online Series", "posterUrl": format!("{image_url}/poster") }),
    )
    .await?;
    let season_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.season_id,
        json!({ "title": "Online Season", "posterUrl": format!("{image_url}/poster") }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.series_id,
            &series_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("series selection failed: {error:?}"))?;
    selection
        .select(
            &fixture.season_id,
            &season_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("season selection failed: {error:?}"))?;

    assert!(
        !fixture.series_dir.join("poster.png").exists(),
        "the series level disabled posters, so no series poster may be written"
    );
    assert!(
        fixture.season_dir.join("poster.png").exists(),
        "the season level enabled posters, so the season poster must be written"
    );
    let season_posters: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&fixture.season_id)
    .fetch_one(fixture.database.pool())
    .await?;
    let series_posters: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&fixture.series_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(season_posters, 1);
    assert_eq!(series_posters, 0);

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn screenshot_only_source_policy_skips_online_images()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let (image_url, image_server) = start_image_stub().await?;
    set_library_image_strategy(
        &fixture.database,
        &fixture.series_id,
        json!({
            "poster": true,
            "backdrop": true,
            "artwork": false,
            "banner": false,
            "logo": true,
            "thumbnail": true,
            "thumbnailScrapingMode": "SCRAPER_FIRST",
            "disc": false,
            "wallpaper": false,
            "writeToMetadata": false,
            "maxBackdropCount": 1,
            "minDownloadWidth": 0,
            "levels": {
                "series": {
                    "artworks": {
                        "poster": { "enabled": true, "sources": ["SCREENSHOT"] },
                        "backdrop": { "enabled": true, "sources": ["SCREENSHOT"] }
                    }
                }
            }
        }),
    )
    .await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &fixture.series_id,
        json!({
            "title": "Online Series",
            "posterUrl": format!("{image_url}/poster"),
            "fanartUrl": format!("{image_url}/fanart")
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.series_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await
        .map_err(|error| format!("series selection failed: {error:?}"))?;

    let online_images: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND source <> 'LOCAL'",
    )
    .bind(&fixture.series_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(online_images, 0);
    assert!(!fixture.series_dir.join("poster.png").exists());
    assert!(!fixture.series_dir.join("backdrop.png").exists());

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn episode_selection_downloads_fanart_when_ffmpeg_thumbnail_is_indexed()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let episode_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
            .fetch_one(fixture.database.pool())
            .await?;
    let thumbnail_path = fixture.season_dir.join("Example.Show.S01E01-thumb.jpg");
    let thumbnail_bytes = b"existing-ffmpeg-thumbnail";
    tokio::fs::write(&thumbnail_path, thumbnail_bytes).await?;
    let existing_fanart_path = fixture.season_dir.join("Example.Show.S01E01-thumb1.jpg");
    let existing_fanart_bytes = b"existing-fanart-variant";
    tokio::fs::write(&existing_fanart_path, existing_fanart_bytes).await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'THUMB', 0, ?, ?, 'thumbnail', 'STRM_FFMPEG')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&episode_id)
    .bind(thumbnail_path.to_string_lossy().as_ref())
    .bind(i64::try_from(thumbnail_bytes.len())?)
    .execute(fixture.database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'FANART', 1, ?, ?, 'fanart', 'TMDB')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&episode_id)
    .bind(existing_fanart_path.to_string_lossy().as_ref())
    .bind(i64::try_from(existing_fanart_bytes.len())?)
    .execute(fixture.database.pool())
    .await?;
    configure_image_strategy(&fixture.database, &episode_id).await?;
    let (image_url, image_server) = start_image_stub().await?;
    let candidate_id = insert_candidate(
        &fixture.database,
        &episode_id,
        json!({
            "title": "Online Episode",
            "images": { "FANART": [format!("{image_url}/fanart")] }
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    let report = selection
        .select(
            &episode_id,
            &candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    assert_eq!(report.image_types, vec!["FANART"]);
    assert_eq!(tokio::fs::read(&thumbnail_path).await?, thumbnail_bytes);
    let fanart_path: String = sqlx::query_scalar(
        "SELECT local_path
         FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' AND image_index = 0",
    )
    .bind(&episode_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert!(fanart_path.contains("Example.Show.S01E01-fanart"));
    assert_eq!(
        tokio::fs::read(fanart_path).await?,
        b"RIFF\x04\x00\x00\x00WEBP"
    );

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn episode_image_policy_skips_online_stills() -> Result<(), Box<dyn std::error::Error>> {
    for policy in ["LOCAL_SCREENSHOT", "NONE"] {
        let fixture = prepare_series_fixture().await?;
        let episode_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
                .fetch_one(fixture.database.pool())
                .await?;
        let (image_url, image_server) = start_image_stub().await?;
        set_library_image_strategy(
            &fixture.database,
            &fixture.series_id,
            json!({
                "poster": true,
                "backdrop": true,
                "artwork": false,
                "banner": false,
                "logo": true,
                "thumbnail": true,
                "thumbnailScrapingMode": "SCRAPER_FIRST",
                "disc": false,
                "wallpaper": false,
                "writeToMetadata": false,
                "maxBackdropCount": 4,
                "minDownloadWidth": 0,
                "levels": {
                    "episode": { "episodeImagePolicy": policy }
                }
            }),
        )
        .await?;
        let candidate_id = insert_candidate(
            &fixture.database,
            &episode_id,
            json!({
                "title": "Online Episode",
                "images": { "FANART": [format!("{image_url}/fanart")] }
            }),
        )
        .await?;
        let selection = MetadataSelectionService::new(
            fixture.database.clone(),
            ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        );

        let report = selection
            .select(
                &episode_id,
                &candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await
            .map_err(|error| format!("selection failed for {policy}: {error:?}"))?;

        assert!(
            report.image_types.is_empty(),
            "{policy} must not download online stills"
        );
        let stills: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
        )
        .bind(&episode_id)
        .fetch_one(fixture.database.pool())
        .await?;
        assert_eq!(stills, 0, "{policy} must not store FANART stills");
        image_server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn series_candidate_search_persists_cast_data() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let tmdb_app = Router::new().fallback(any(|request: Request<Body>| async move {
        let body = match request.uri().path() {
            "/3/search/tv" => json!({
                "page": 1,
                "total_pages": 1,
                "total_results": 1,
                "results": [{
                    "id": 8,
                    "name": "Example Show",
                    "original_name": "Example Show",
                    "overview": "Series overview",
                    "first_air_date": "2020-01-01",
                    "original_language": "en",
                    "vote_average": 8.0
                }]
            }),
            "/3/tv/8" => json!({
                "id": 8,
                "name": "Example Show",
                "original_name": "Example Show Original",
                "overview": "Series overview",
                "first_air_date": "2020-01-01",
                "last_air_date": "2020-02-01",
                "status": "Ended",
                "original_language": "en",
                "vote_average": 8.0
            }),
            "/3/tv/8/credits" => json!({
                "cast": [{
                    "id": 10,
                    "name": "剧集演员",
                    "character": "剧集角色",
                    "profile_path": null,
                    "order": 0
                }]
            }),
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        Json(body).into_response()
    }));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let candidates = MetadataCandidateService::new(fixture.database.clone());

    let page = candidates
        .search_and_store(
            &fixture.series_id,
            "Example Show",
            Some(2020),
            &ScraperProvider::from_adapter(tmdb),
        )
        .await?;

    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].candidate["actors"][0]["name"], "剧集演员");
    assert_eq!(
        page.items[0].candidate["actors"][0]["character"],
        "剧集角色"
    );
    assert_eq!(page.items[0].candidate["premiereDate"], "2020-01-01");
    assert_eq!(page.items[0].candidate["endDate"], "2020-02-01");
    assert_eq!(page.items[0].candidate["status"], "Ended");
    assert_eq!(page.items[0].candidate["originalLanguage"], "en");

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn automatic_full_metadata_search_fetches_details_for_every_selectable_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let non_best_details_requests = Arc::new(AtomicUsize::new(0));
    let tmdb_app = Router::new()
        .fallback(any(
            |AxumState(non_best_details_requests): AxumState<Arc<AtomicUsize>>,
             request: Request<Body>| async move {
                let path = request.uri().path();
                if path == "/3/search/movie" {
                    return Json(json!({
                        "page": 1,
                        "total_pages": 1,
                        "total_results": 2,
                        "results": [
                            {
                                "id": 1,
                                "title": "Example Movie",
                                "original_title": "Example Movie",
                                "release_date": "2020-01-01"
                            },
                            {
                                "id": 2,
                                "title": "Unrelated Movie",
                                "original_title": "Unrelated Movie",
                                "release_date": "2020-01-01"
                            }
                        ]
                    }))
                    .into_response();
                }
                if path == "/3/movie/1" {
                    return Json(json!({
                        "id": 1,
                        "title": "Example Movie",
                        "original_title": "Example Movie",
                        "overview": "Best result",
                        "release_date": "2020-01-01",
                        "original_language": "en"
                    }))
                    .into_response();
                }
                if path == "/3/movie/2" {
                    non_best_details_requests.fetch_add(1, Ordering::SeqCst);
                    return Json(json!({
                        "id": 2,
                        "title": "Unrelated Movie",
                        "original_title": "Unrelated Movie",
                        "overview": "Selectable alternative details",
                        "release_date": "2020-01-01",
                        "original_language": "en"
                    }))
                    .into_response();
                }
                StatusCode::NOT_FOUND.into_response()
            },
        ))
        .with_state(non_best_details_requests.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let candidates = MetadataCandidateService::new(fixture.database.clone());
    let scraper = ScraperProvider::from_adapter(tmdb);

    let page = candidates
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &scraper,
        )
        .await?;

    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].provider_id, "1");
    assert_eq!(page.items[1].provider_id, "2");
    assert_eq!(
        page.items[1].candidate["overview"],
        "Selectable alternative details"
    );
    let stored_candidate_json: String =
        sqlx::query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = ?")
            .bind(&page.items[1].id)
            .fetch_one(fixture.database.pool())
            .await?;
    let stored_candidate: Value = serde_json::from_str(&stored_candidate_json)?;
    assert_eq!(stored_candidate["metadataDetailsVersion"], 2);
    assert_eq!(non_best_details_requests.load(Ordering::SeqCst), 1);

    let mut legacy_candidate = stored_candidate;
    legacy_candidate
        .as_object_mut()
        .expect("candidate is an object")
        .remove("metadataDetailsVersion");
    sqlx::query("UPDATE metadata_candidates SET candidate_json = ? WHERE id = ?")
        .bind(legacy_candidate.to_string())
        .bind(&page.items[1].id)
        .execute(fixture.database.pool())
        .await?;
    non_best_details_requests.store(0, Ordering::SeqCst);
    let fresh_tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let repeated_page = candidates
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &ScraperProvider::from_adapter(fresh_tmdb),
        )
        .await?;
    assert_eq!(repeated_page.items.len(), 2);
    let refreshed_candidate_json: String =
        sqlx::query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = ?")
            .bind(&repeated_page.items[1].id)
            .fetch_one(fixture.database.pool())
            .await?;
    let refreshed_candidate: Value = serde_json::from_str(&refreshed_candidate_json)?;
    assert_eq!(refreshed_candidate["metadataDetailsVersion"], 2);
    assert_eq!(non_best_details_requests.load(Ordering::SeqCst), 1);
    let stored_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ? AND status = 'PENDING'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(stored_count, 2);

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn automatic_matching_reuses_an_unexpired_pending_candidate_without_search()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Pending Movie",
            "productionYear": 2020,
            "providerIds": {"Tmdb": "603"},
            "metadataFetched": true,
            "metadataDetailsVersion": 2,
            "overview": "Cached overview"
        }),
    )
    .await?;
    sqlx::query(
        "UPDATE metadata_candidates SET provider = 'org.lux.tmdb', score = 0 WHERE item_id = ?",
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    for index in 0..50 {
        sqlx::query(
            "INSERT INTO metadata_candidates
             (id, item_id, provider, provider_id, candidate_json, score, status)
             VALUES (?, ?, 'DOUBAN', ?, ?, 100, 'PENDING')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&fixture.item_id)
        .bind(format!("douban-{index}"))
        .bind(
            json!({
                "title": format!("Other Provider {index}"),
                "metadataFetched": true,
                "metadataDetailsVersion": 2
            })
            .to_string(),
        )
        .execute(fixture.database.pool())
        .await?;
    }
    let search_requests = Arc::new(AtomicUsize::new(0));
    let handler_search_requests = Arc::clone(&search_requests);
    let detail_requests = Arc::new(AtomicUsize::new(0));
    let handler_detail_requests = Arc::clone(&detail_requests);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let search_requests = Arc::clone(&handler_search_requests);
        let detail_requests = Arc::clone(&handler_detail_requests);
        async move {
            if request.uri().path() == "/3/movie/603" {
                detail_requests.fetch_add(1, Ordering::SeqCst);
                return Json(json!({
                    "id": 603,
                    "title": "Pending Movie",
                    "overview": "Hydrated pending overview",
                    "release_date": "2020-01-01",
                    "original_language": "en"
                }))
                .into_response();
            }
            search_requests.fetch_add(1, Ordering::SeqCst);
            StatusCode::NOT_FOUND.into_response()
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(listener, tmdb_app).await });
    let scraper = ScraperProvider::from_adapter(TestScraper::new(TestScraperConfig {
        base_url: format!("http://{address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?);

    let page = MetadataCandidateService::new(fixture.database.clone())
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &scraper,
        )
        .await?;

    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].provider_id, "603");
    assert_eq!(page.items[0].candidate["overview"], "Cached overview");
    assert_eq!(search_requests.load(Ordering::SeqCst), 0);
    assert_eq!(detail_requests.load(Ordering::SeqCst), 0);
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn automatic_matching_expands_only_the_best_pending_candidate_once()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Pending Movie",
            "productionYear": 2020,
            "providerIds": {"Tmdb": "603"}
        }),
    )
    .await?;
    let detail_requests = Arc::new(AtomicUsize::new(0));
    let handler_detail_requests = Arc::clone(&detail_requests);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let detail_requests = Arc::clone(&handler_detail_requests);
        async move {
            if request.uri().path() == "/3/movie/603" {
                detail_requests.fetch_add(1, Ordering::SeqCst);
                return Json(json!({
                    "id": 603,
                    "title": "Hydrated Movie",
                    "overview": "Hydrated overview",
                    "release_date": "2020-01-01",
                    "original_language": "en"
                }))
                .into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(listener, tmdb_app).await });
    let config = TestScraperConfig {
        base_url: format!("http://{address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    };
    let first_scraper = ScraperProvider::from_adapter(TestScraper::new(config.clone())?);
    let candidates = MetadataCandidateService::new(fixture.database.clone());
    let first_page = candidates
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &first_scraper,
        )
        .await?;
    assert_eq!(
        first_page.items[0].candidate["overview"],
        "Hydrated overview"
    );
    let stored_candidate_json: String =
        sqlx::query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = ?")
            .bind(&first_page.items[0].id)
            .fetch_one(fixture.database.pool())
            .await?;
    let stored_candidate: Value = serde_json::from_str(&stored_candidate_json)?;
    assert_eq!(stored_candidate["metadataDetailsVersion"], 2);

    let second_scraper = ScraperProvider::from_adapter(TestScraper::new(config)?);
    let second_page = candidates
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &second_scraper,
        )
        .await?;
    assert_eq!(
        second_page.items[0].candidate["overview"],
        "Hydrated overview"
    );
    assert_eq!(detail_requests.load(Ordering::SeqCst), 1);
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn expired_pending_candidates_are_not_reused_by_automatic_matching()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    insert_candidate(
        &fixture.database,
        &fixture.item_id,
        json!({
            "title": "Expired Movie",
            "productionYear": 2020,
            "providerIds": {"Tmdb": "603"},
            "metadataFetched": true
        }),
    )
    .await?;
    sqlx::query(
        "UPDATE metadata_candidates SET expires_at = unixepoch() - 1
         WHERE item_id = ?",
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;

    let searches = Arc::new(AtomicUsize::new(0));
    let handler_searches = Arc::clone(&searches);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let searches = Arc::clone(&handler_searches);
        async move {
            let path = request.uri().path();
            if path == "/3/search/movie" {
                searches.fetch_add(1, Ordering::SeqCst);
                return Json(json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 1,
                    "results": [{
                        "id": 604,
                        "title": "Fresh Movie",
                        "release_date": "2020-01-01",
                        "original_language": "en"
                    }]
                }))
                .into_response();
            }
            if path.ends_with("/images") {
                return Json(json!({"posters": [], "backdrops": []})).into_response();
            }
            if path.ends_with("/credits") {
                return Json(json!({"cast": [], "crew": []})).into_response();
            }
            if path.ends_with("/external_ids") {
                return Json(json!({})).into_response();
            }
            if path.ends_with("/videos") || path.ends_with("/release_dates") {
                return Json(json!({"results": []})).into_response();
            }
            Json(json!({
                "id": 604,
                "title": "Fresh Movie",
                "release_date": "2020-01-01",
                "original_language": "en"
            }))
            .into_response()
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(listener, tmdb_app).await });
    let scraper = ScraperProvider::from_adapter(TestScraper::new(TestScraperConfig {
        base_url: format!("http://{address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?);

    let page = MetadataCandidateService::new(fixture.database.clone())
        .search_and_store_for_automatic_match(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &scraper,
        )
        .await?;

    assert!(searches.load(Ordering::SeqCst) >= 1);
    assert!(page.items.iter().any(|item| item.provider_id == "604"));
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn requested_movie_details_failure_does_not_store_a_sparse_candidate()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let tmdb_app = Router::new().fallback(any(|request: Request<Body>| async move {
        if request.uri().path() == "/3/search/movie" {
            Json(json!({
                "page": 1,
                "total_pages": 1,
                "total_results": 1,
                "results": [{
                    "id": 1,
                    "title": "Example Movie",
                    "original_title": "Example Movie",
                    "overview": "Search summary only",
                    "release_date": "2020-01-01",
                    "vote_average": 8.0
                }]
            }))
            .into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    }));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let service = MetadataCandidateService::new(fixture.database.clone());

    let result = service
        .search_and_store(
            &fixture.item_id,
            "Example Movie",
            Some(2020),
            &ScraperProvider::from_adapter(tmdb),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(service.list_pending(0, 50).await?.total, 0);

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_requests_the_missing_credits_capability_without_images()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        "<movie><title>Example Movie</title><originaltitle>Example Movie</originaltitle><plot>Overview</plot><year>2020</year><rating>8.0</rating><premiered>2020-01-01</premiered><language>en</language><director tmdbid=\"director-1\">Director</director><writer tmdbid=\"writer-1\">Writer</writer><trailer>https://example.invalid/trailer</trailer></movie>",
    )
    .await?;
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    MetadataEnricher::new(fixture.database.clone())
        .enrich_movie_library(library_id.parse()?)
        .await?;
    let metadata_dir = library_item_directory(&fixture.config.config_dir, &fixture.item_id)?;
    tokio::fs::create_dir_all(&metadata_dir).await?;
    for image_type in ["poster", "fanart", "logo", "thumb"] {
        tokio::fs::write(metadata_dir.join(format!("{image_type}.png")), PNG_1X1).await?;
    }
    sqlx::query(
        "UPDATE libraries
         SET scraper_id = 'tmdb'
         WHERE id = (SELECT library_id FROM media_items WHERE id = ?)",
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items SET
            original_title = 'Example Movie', overview = 'Overview', production_year = 2020,
            premiere_date = '2020-01-01', original_language = 'en', rating = 8.0,
            provider_ids_json = ?, metadata_scraper_id = 'tmdb',
            metadata_provenance_json = ?
         WHERE id = ?",
    )
    .bind(json!({"Tmdb": "1", "Imdb": "tt1"}).to_string())
    .bind(
        json!({
            "title": "LOCAL_NFO",
            "originalTitle": "LOCAL_NFO",
            "overview": "LOCAL_NFO",
            "productionYear": "LOCAL_NFO"
        })
        .to_string(),
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    let local_nfo_json = json!({
        "rating": 8.0,
        "releaseDate": "2020-01-01",
        "originalLanguage": "en",
        "directors": [{"provider_id": "director-1", "name": "Director"}],
        "writers": [{"provider_id": "writer-1", "name": "Writer"}],
        "trailers": ["https://example.invalid/trailer"]
    })
    .to_string();
    sqlx::query(
        "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
         VALUES (?, ?, length(CAST(? AS BLOB)))",
    )
    .bind(&fixture.item_id)
    .bind(&local_nfo_json)
    .bind(&local_nfo_json)
    .execute(fixture.database.pool())
    .await?;

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let handler_calls = Arc::clone(&calls);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let calls = Arc::clone(&handler_calls);
        async move {
            let path = request.uri().path().to_owned();
            calls
                .lock()
                .expect("request call list should not be poisoned")
                .push(path.clone());
            if path == "/3/movie/1/credits" {
                Json(json!({"cast": [], "crew": []})).into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    }));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let images = ImageWriteService::with_config_and_config_dir(
        fixture.database.clone(),
        local_image_config(),
        fixture.config.config_dir.clone(),
    )?;
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        images,
        fixture.config.config_dir.clone(),
    );
    let service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        ScraperProvider::from_adapter(tmdb),
        Some(selection.clone()),
    );
    let job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&job.id).await;

    let first_calls = calls
        .lock()
        .expect("request call list should not be poisoned")
        .clone();
    assert_eq!(first_calls.len(), 1);
    assert!(first_calls.iter().any(|path| path == "/3/movie/1/credits"));
    let finished = service.get_job(&job.id).await?;
    assert_eq!(finished.status, "COMPLETED");
    tokio::fs::write(metadata_dir.join("poster.png"), PNG_1X1).await?;
    let second_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&second_job.id).await;
    let calls_after_complete = calls
        .lock()
        .expect("request call list should not be poisoned")
        .clone();
    assert_eq!(calls_after_complete, vec!["/3/movie/1/credits"]);
    assert_eq!(service.get_job(&second_job.id).await?.status, "COMPLETED");

    let capability_status: String = sqlx::query_scalar(
        "SELECT status FROM metadata_capability_attempts
         WHERE item_id = ? AND capability = 'CREDITS'",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(capability_status, "UNAVAILABLE");

    let fresh_tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let fresh_service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        ScraperProvider::from_adapter(fresh_tmdb),
        Some(selection),
    );
    let third_job = fresh_service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    fresh_service.run(&third_job.id).await;
    assert_eq!(
        calls
            .lock()
            .expect("request call list should not be poisoned")
            .as_slice(),
        ["/3/movie/1/credits"]
    );

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn metadata_candidate_refresh_counts_all_capabilities_and_reuses_cache()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let handler_calls = Arc::clone(&calls);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let calls = Arc::clone(&handler_calls);
        async move {
            let path = request.uri().path().to_owned();
            calls
                .lock()
                .expect("request call list should not be poisoned")
                .push(path.clone());
            let body = match path.as_str() {
                "/3/search/movie" => json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 1,
                    "results": [{
                        "id": 7,
                        "title": "Example Movie",
                        "original_title": "Example Movie",
                        "overview": "Search overview",
                        "release_date": "2020-01-01",
                        "original_language": "en"
                    }]
                }),
                "/3/movie/7" => json!({
                    "id": 7,
                    "title": "Example Movie",
                    "original_title": "Example Movie",
                    "overview": "Movie overview",
                    "release_date": "2020-01-01",
                    "original_language": "en"
                }),
                "/3/movie/7/release_dates" => json!({"results": []}),
                "/3/movie/7/images" => json!({"posters": [], "backdrops": []}),
                "/3/movie/7/credits" => json!({"cast": [], "crew": []}),
                "/3/movie/7/external_ids" => json!({"imdb_id": "tt7"}),
                "/3/movie/7/videos" => json!({"results": []}),
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            Json(body).into_response()
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let candidates = MetadataCandidateService::new(fixture.database.clone());
    let scraper = ScraperProvider::from_adapter(tmdb);

    candidates
        .search_and_store(&fixture.item_id, "Example Movie", Some(2020), &scraper)
        .await?;
    let mut first_calls = calls
        .lock()
        .expect("request call list should not be poisoned")
        .clone();
    first_calls.sort();
    assert_eq!(
        first_calls,
        vec![
            "/3/movie/7".to_owned(),
            "/3/movie/7/credits".to_owned(),
            "/3/movie/7/external_ids".to_owned(),
            "/3/movie/7/images".to_owned(),
            "/3/movie/7/videos".to_owned(),
            "/3/search/movie".to_owned(),
        ]
    );

    candidates
        .search_and_store(&fixture.item_id, "Example Movie", Some(2020), &scraper)
        .await?;
    let second_calls = calls
        .lock()
        .expect("request call list should not be poisoned")
        .clone();
    assert_eq!(second_calls.len(), first_calls.len());

    server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_does_not_repeat_an_explicitly_empty_image_result()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let nfo_details = json!({
        "rating": 8.0,
        "releaseDate": "2020-01-01",
        "originalLanguage": "en",
        "directors": [{"provider_id": "director-1", "name": "Director"}],
        "writers": [{"provider_id": "writer-1", "name": "Writer"}],
        "trailers": ["https://example.invalid/trailer"]
    });
    PeopleService::new(fixture.config.config_dir.clone())
        .with_database(fixture.database.clone())
        .persist_item_actors(&fixture.item_id, "tmdb", &[])
        .await?;
    sqlx::query(
        "UPDATE libraries
         SET scraper_id = 'tmdb'
         WHERE id = (SELECT library_id FROM media_items WHERE id = ?)",
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items SET
            original_title = 'Example Movie', overview = 'Overview', production_year = 2020,
            premiere_date = '2020-01-01', original_language = 'en', rating = 8.0,
            provider_ids_json = ?, metadata_scraper_id = 'tmdb',
            metadata_provenance_json = ?
         WHERE id = ?",
    )
    .bind(json!({"Tmdb": "1", "Imdb": "tt1"}).to_string())
    .bind(
        json!({
            "title": "LOCAL_NFO",
            "originalTitle": "LOCAL_NFO",
            "overview": "LOCAL_NFO",
            "productionYear": "LOCAL_NFO"
        })
        .to_string(),
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
         VALUES (?, ?, length(CAST(? AS BLOB)))",
    )
    .bind(&fixture.item_id)
    .bind(nfo_details.to_string())
    .bind(nfo_details.to_string())
    .execute(fixture.database.pool())
    .await?;

    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let handler_calls = Arc::clone(&calls);
    let tmdb_app = Router::new().fallback(any(move |request: Request<Body>| {
        let calls = Arc::clone(&handler_calls);
        async move {
            let path = request.uri().path().to_owned();
            calls
                .lock()
                .expect("request call list should not be poisoned")
                .push(path.clone());
            if path == "/3/movie/1/images" {
                Json(json!({"id": 1, "backdrops": [], "posters": []})).into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    }));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb_config = TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    };
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    );
    let selection_for_second_run = selection.clone();
    let service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        ScraperProvider::from_adapter(TestScraper::new(tmdb_config.clone())?),
        Some(selection),
    );
    let first_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&first_job.id).await;
    assert_eq!(
        calls
            .lock()
            .expect("request call list should not be poisoned")
            .as_slice(),
        ["/3/movie/1/images"]
    );
    PeopleService::new(fixture.config.config_dir.clone())
        .with_database(fixture.database.clone())
        .persist_item_actors(&fixture.item_id, "tmdb", &[])
        .await?;
    sqlx::query(
        "UPDATE media_item_nfo_cache
         SET json = ?, bytes = length(CAST(? AS BLOB)), updated_at = unixepoch()
         WHERE item_id = ?",
    )
    .bind(nfo_details.to_string())
    .bind(nfo_details.to_string())
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;

    let second_service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        ScraperProvider::from_adapter(TestScraper::new(tmdb_config)?),
        Some(selection_for_second_run),
    );
    let second_job = second_service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    second_service.run(&second_job.id).await;
    assert_eq!(
        calls
            .lock()
            .expect("request call list should not be poisoned")
            .as_slice(),
        ["/3/movie/1/images"]
    );
    let unavailable_image_types: Vec<String> = sqlx::query_scalar(
        "SELECT image_type FROM metadata_image_attempts
         WHERE item_id = ? AND status = 'UNAVAILABLE' AND error_code = 'NO_IMAGE'
         ORDER BY image_type ASC",
    )
    .bind(&fixture.item_id)
    .fetch_all(fixture.database.pool())
    .await?;
    assert_eq!(
        unavailable_image_types,
        vec!["FANART", "LOGO", "POSTER", "THUMB"]
    );

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn workflow_two_scan_automatically_matches_and_writes_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    sqlx::query("UPDATE libraries SET scraper_id = 'tmdb' WHERE id = ?")
        .bind(&library_id)
        .execute(fixture.database.pool())
        .await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"Tmdb":"999"}"#)
        .bind(&fixture.item_id)
        .execute(fixture.database.pool())
        .await?;

    let actor_detail_started = Arc::new(Notify::new());
    let actor_detail_release = Arc::new(Notify::new());
    let tmdb_app = Router::new()
        .route(
            "/3/movie/999",
            get(|| async {
                Json(json!({
                    "id": 999,
                    "title": "Example Movie",
                    "original_title": "Example Movie",
                    "overview": "Automatically matched overview.",
                    "release_date": "2020-04-01",
                    "original_language": "en"
                }))
            }),
        )
        .route(
            "/3/movie/999/credits",
            get(|| async {
                Json(json!({
                    "cast": [{
                        "id": 10,
                        "name": "后台演员",
                        "character": "后台角色",
                        "order": 0
                    }]
                }))
            }),
        )
        .route("/3/person/10", {
            let actor_detail_started_for_route = Arc::clone(&actor_detail_started);
            let actor_detail_release_for_route = Arc::clone(&actor_detail_release);
            get(move || {
                let actor_detail_started = Arc::clone(&actor_detail_started_for_route);
                let actor_detail_release = Arc::clone(&actor_detail_release_for_route);
                async move {
                    actor_detail_started.notify_one();
                    actor_detail_release.notified().await;
                    Json(json!({
                        "id": 10,
                        "name": "后台演员",
                        "biography": "后台补全的人物简介",
                        "birthday": "1970-01-01"
                    }))
                }
            })
        })
        .fallback(any(|| async { (StatusCode::NOT_FOUND, Json(json!({}))) }));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(3),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
        fixture.config.config_dir.clone(),
    );
    let metadata = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        ScraperProvider::from_adapter(tmdb),
        Some(selection),
    );
    let scan_jobs = luxd::application::scanner::ScanJobService::new(fixture.database.clone());
    let scan_job = scan_jobs
        .create_movie_scan_job_with_metadata(library_id.parse()?, true)
        .await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&scan_job.id)
        .execute(fixture.database.pool())
        .await?;
    scan_jobs
        .run_to_completion_with_metadata(&scan_job.id, 100, None, Some(metadata))
        .await?;

    let metadata_job_status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM metadata_reidentify_jobs ORDER BY created_at DESC LIMIT 1",
            )
            .fetch_one(fixture.database.pool())
            .await?;
            if matches!(status.as_str(), "COMPLETED" | "FAILED") {
                return Ok::<_, sqlx::Error>(status);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    assert_eq!(metadata_job_status, "COMPLETED");
    tokio::time::timeout(Duration::from_secs(1), actor_detail_started.notified()).await?;
    actor_detail_release.notify_one();
    let status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&fixture.item_id)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(status, "ONLINE_CONFIRMED");
    let nfo = tokio::fs::read_to_string(fixture.movie_dir.join("movie.nfo")).await?;
    assert!(nfo.contains("<plot>Automatically matched overview.</plot>"));
    let score: f64 = sqlx::query_scalar(
        "SELECT score FROM metadata_candidates WHERE item_id = ? AND status = 'SELECTED' LIMIT 1",
    )
    .bind(&fixture.item_id)
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(score, 100.0);
    let mode: String = sqlx::query_scalar(
        "SELECT mode FROM metadata_reidentify_jobs ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(fixture.database.pool())
    .await?;
    assert_eq!(mode, MetadataRefreshMode::FillMissing.as_str());

    let people_file =
        library_item_directory(&fixture.config.config_dir, &fixture.item_id)?.join("people.json");
    let people: Value = serde_json::from_slice(&tokio::fs::read(&people_file).await?)?;
    let person_key = people["actors"][0]["personKey"]
        .as_str()
        .ok_or("background person key missing")?;
    let person_nfo = lux_person_directory(
        &fixture.config.config_dir,
        people["actors"][0]["name"]
            .as_str()
            .ok_or("background actor name missing")?,
        person_key,
    )?
    .join("person.nfo");
    let enrichment_started = Instant::now();
    let mut enriched = false;
    while enrichment_started.elapsed() < Duration::from_secs(3) {
        if tokio::fs::read_to_string(&person_nfo)
            .await
            .is_ok_and(|contents| contents.contains("后台补全的人物简介"))
        {
            enriched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(enriched, "background actor metadata was not persisted");

    tmdb_server.abort();
    Ok(())
}

#[derive(Clone)]
struct ActorProfileStubScraper {
    calls: Arc<Mutex<Vec<&'static str>>>,
    cast: Vec<luxd::application::scraper::ScraperActorCredit>,
}

impl luxd::application::scraper::ScraperAdapter for ActorProfileStubScraper {
    fn provider_key(&self) -> &str {
        "tmdb"
    }

    fn search(
        &self,
        _request: luxd::application::scraper::ScraperSearchRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperSearchResponse,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async {
            self.calls.lock().expect("calls lock").push("search");
            Ok(luxd::application::scraper::ScraperSearchResponse::default())
        })
    }

    fn get(
        &self,
        request: luxd::application::scraper::ScraperGetRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperMetadata,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async move {
            if matches!(
                request.item_type,
                luxd::application::scraper::ScraperItemType::Person
            ) {
                return Ok(luxd::application::scraper::ScraperMetadata::default());
            }
            self.calls.lock().expect("calls lock").push("get");
            Ok(luxd::application::scraper::ScraperMetadata::default())
        })
    }

    fn bundle(
        &self,
        _request: luxd::application::scraper::ScraperGetRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperMetadataBundle,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async {
            self.calls.lock().expect("calls lock").push("bundle");
            Err(luxd::application::scraper::ScraperError::Plugin(
                luxd::application::plugins::PluginServiceError::Unavailable(
                    "bundle disabled in actor profile test stub".to_owned(),
                ),
            ))
        })
    }

    fn images(
        &self,
        _request: luxd::application::scraper::ScraperImageRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperImagesResponse,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async {
            self.calls.lock().expect("calls lock").push("images");
            Ok(luxd::application::scraper::ScraperImagesResponse::default())
        })
    }

    fn credits(
        &self,
        _request: luxd::application::scraper::ScraperGetRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperCreditsResponse,
            luxd::application::scraper::ScraperError,
        >,
    > {
        let cast = self.cast.clone();
        Box::pin(async move {
            self.calls.lock().expect("calls lock").push("credits");
            Ok(luxd::application::scraper::ScraperCreditsResponse {
                cast,
                crew: Vec::new(),
            })
        })
    }

    fn external_ids(
        &self,
        _request: luxd::application::scraper::ScraperGetRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperExternalIdsResponse,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async {
            self.calls.lock().expect("calls lock").push("external_ids");
            Ok(luxd::application::scraper::ScraperExternalIdsResponse::default())
        })
    }

    fn trailers(
        &self,
        _request: luxd::application::scraper::ScraperGetRequest,
    ) -> luxd::application::scraper::ScraperFuture<
        '_,
        Result<
            luxd::application::scraper::ScraperTrailersResponse,
            luxd::application::scraper::ScraperError,
        >,
    > {
        Box::pin(async {
            self.calls.lock().expect("calls lock").push("trailers");
            Ok(luxd::application::scraper::ScraperTrailersResponse::default())
        })
    }
}

#[tokio::test]
async fn fill_missing_backfills_missing_actor_avatars_for_existing_nfo_cast_and_stops_after_sync()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        r#"<movie>
  <title>Example Movie</title>
  <originaltitle>Example Movie</originaltitle>
  <plot>Overview</plot>
  <year>2020</year>
  <premiered>2020-01-01</premiered>
  <rating>8.0</rating>
  <director tmdbid="101">Director</director>
  <credits tmdbid="102">Writer</credits>
  <trailer>https://example.invalid/trailer</trailer>
  <uniqueid type="tmdb" default="true">603</uniqueid>
  <uniqueid type="imdb">tt0133093</uniqueid>
  <actor>
    <name>基努·里维斯</name>
    <role>尼奥</role>
    <order>0</order>
    <tmdbid>6384</tmdbid>
  </actor>
  <actor>
    <name>Laurence Fishburne</name>
    <role>墨菲斯</role>
    <order>1</order>
  </actor>
  <actor>
    <name>无头像演员</name>
    <role>路人</role>
    <order>2</order>
    <tmdbid>99999</tmdbid>
  </actor>
</movie>"#,
    )
    .await?;
    tokio::fs::write(fixture.movie_dir.join("poster.png"), PNG_1X1).await?;

    let people = PeopleService::with_image_download_config(
        fixture.config.config_dir.clone(),
        local_image_config(),
        None,
    )
    .with_database(fixture.database.clone());
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    MetadataEnricher::new(fixture.database.clone())
        .with_people(people.clone())
        .enrich_movie_library(library_id.parse()?)
        .await?;
    set_library_image_strategy(
        &fixture.database,
        &fixture.item_id,
        json!({
            "poster": true,
            "backdrop": false,
            "artwork": false,
            "banner": false,
            "logo": false,
            "thumbnail": false,
            "disc": false,
            "wallpaper": false
        }),
    )
    .await?;
    sqlx::query("UPDATE libraries SET scraper_id = 'tmdb' WHERE id = ?")
        .bind(&library_id)
        .execute(fixture.database.pool())
        .await?;
    sqlx::query(
        "UPDATE media_items SET
            original_language = 'en',
            provider_ids_json = ?,
            metadata_scraper_id = 'tmdb',
            identification_status = 'ONLINE_CONFIRMED'
         WHERE id = ?",
    )
    .bind(json!({"tmdb": "603", "imdb": "tt0133093"}).to_string())
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;
    // Simulate a pre-fix run that already marked CREDITS as AVAILABLE without syncing actor avatars.
    sqlx::query(
        "INSERT INTO metadata_capability_attempts
             (item_id, provider, provider_id, capability, status)
         VALUES (?, 'tmdb', '603', 'CREDITS', 'AVAILABLE')",
    )
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;

    let (image_url, image_server) = start_image_stub().await?;
    let calls = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let scraper = ScraperProvider::from_adapter(ActorProfileStubScraper {
        calls: Arc::clone(&calls),
        cast: vec![
            luxd::application::scraper::ScraperActorCredit {
                provider_id: "6384".to_owned(),
                name: Some("Keanu Reeves".to_owned()),
                character: Some("Neo".to_owned()),
                order: Some(0),
                profile_url: Some(format!("{image_url}/poster")),
            },
            luxd::application::scraper::ScraperActorCredit {
                provider_id: "2975".to_owned(),
                name: Some("Laurence Fishburne".to_owned()),
                character: Some("Morpheus".to_owned()),
                order: Some(1),
                profile_url: Some(format!("{image_url}/poster-first")),
            },
            luxd::application::scraper::ScraperActorCredit {
                provider_id: "99999".to_owned(),
                name: Some("No Photo Actor".to_owned()),
                character: Some("Extra".to_owned()),
                order: Some(2),
                profile_url: None,
            },
            luxd::application::scraper::ScraperActorCredit {
                provider_id: "530".to_owned(),
                name: Some("Carrie-Anne Moss".to_owned()),
                character: Some("Trinity".to_owned()),
                order: Some(3),
                profile_url: Some(format!("{image_url}/logo")),
            },
        ],
    });
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    )
    .with_people(people.clone());
    let service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        scraper,
        Some(selection),
    );

    let first_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&first_job.id).await;

    assert_eq!(
        calls.lock().expect("calls lock").as_slice(),
        ["credits"],
        "fill-missing should only request credits when only actor avatars are missing"
    );

    let actors = people.list_item_actors(&fixture.item_id).await?;
    assert_eq!(
        actors.len(),
        3,
        "fill-missing must keep the existing 3 NFO actors without appending extra online actors"
    );
    assert_eq!(actors[0].name, "基努·里维斯");
    assert_eq!(actors[0].character.as_deref(), Some("尼奥"));
    assert!(
        actors[0].image_url.is_some(),
        "actor matched by tmdbid must have its avatar downloaded"
    );
    assert_eq!(actors[1].name, "Laurence Fishburne");
    assert_eq!(actors[1].character.as_deref(), Some("墨菲斯"));
    assert!(
        actors[1].image_url.is_some(),
        "actor without tmdbid in NFO must receive its id and avatar via fill-missing"
    );
    assert_eq!(actors[2].name, "无头像演员");
    assert!(
        actors[2].image_url.is_none(),
        "actor without upstream profile_url remains without an avatar"
    );
    assert!(
        people
            .profile_image_for_provider(Some("tmdb"), "6384")
            .await?
            .is_some()
    );
    assert!(
        people
            .profile_image_for_provider(Some("tmdb"), "2975")
            .await?
            .is_some()
    );

    let people_file =
        library_item_directory(&fixture.config.config_dir, &fixture.item_id)?.join("people.json");
    let stored_people: Value = serde_json::from_slice(&tokio::fs::read(&people_file).await?)?;
    assert_eq!(stored_people["onlineProfilesSynced"], true);

    let second_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&second_job.id).await;
    assert_eq!(
        calls.lock().expect("calls lock").as_slice(),
        ["credits"],
        "a second fill-missing run must not refetch credits when an actor genuinely has no upstream avatar"
    );

    image_server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_backs_off_transient_actor_avatar_failures_and_retries_when_due()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_fixture(false).await?;
    tokio::fs::write(
        fixture.movie_dir.join("movie.nfo"),
        r#"<movie>
  <title>Example Movie</title>
  <originaltitle>Example Movie</originaltitle>
  <plot>Overview</plot>
  <year>2020</year>
  <premiered>2020-01-01</premiered>
  <rating>8.0</rating>
  <director tmdbid="101">Director</director>
  <credits tmdbid="102">Writer</credits>
  <trailer>https://example.invalid/trailer</trailer>
  <uniqueid type="tmdb" default="true">603</uniqueid>
  <uniqueid type="imdb">tt0133093</uniqueid>
  <actor>
    <name>基努·里维斯</name>
    <role>尼奥</role>
    <order>0</order>
    <tmdbid>6384</tmdbid>
  </actor>
</movie>"#,
    )
    .await?;
    tokio::fs::write(fixture.movie_dir.join("poster.png"), PNG_1X1).await?;

    let people = PeopleService::with_image_download_config(
        fixture.config.config_dir.clone(),
        local_image_config(),
        None,
    )
    .with_database(fixture.database.clone());
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(&fixture.item_id)
        .fetch_one(fixture.database.pool())
        .await?;
    MetadataEnricher::new(fixture.database.clone())
        .with_people(people.clone())
        .enrich_movie_library(library_id.parse()?)
        .await?;
    set_library_image_strategy(
        &fixture.database,
        &fixture.item_id,
        json!({
            "poster": true,
            "backdrop": false,
            "artwork": false,
            "banner": false,
            "logo": false,
            "thumbnail": false,
            "disc": false,
            "wallpaper": false
        }),
    )
    .await?;
    sqlx::query("UPDATE libraries SET scraper_id = 'tmdb' WHERE id = ?")
        .bind(&library_id)
        .execute(fixture.database.pool())
        .await?;
    sqlx::query(
        "UPDATE media_items SET
            original_language = 'en',
            provider_ids_json = ?,
            metadata_scraper_id = 'tmdb',
            identification_status = 'ONLINE_CONFIRMED'
         WHERE id = ?",
    )
    .bind(json!({"tmdb": "603", "imdb": "tt0133093"}).to_string())
    .bind(&fixture.item_id)
    .execute(fixture.database.pool())
    .await?;

    let fail_avatar = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = Arc::clone(&fail_avatar);
    let avatar_app = Router::new().route(
        "/actor.png",
        get(move || {
            let fail_flag = Arc::clone(&fail_flag);
            async move {
                if fail_flag.load(Ordering::SeqCst) {
                    Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Body::empty())
                        .unwrap()
                } else {
                    Response::builder()
                        .header(CONTENT_TYPE, "image/png")
                        .body(Body::from(PNG_1X1.to_vec()))
                        .unwrap()
                }
            }
        }),
    );
    let avatar_listener = TcpListener::bind("127.0.0.1:0").await?;
    let avatar_address = avatar_listener.local_addr()?;
    let avatar_server = tokio::spawn(async move { axum::serve(avatar_listener, avatar_app).await });

    let calls = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let scraper = ScraperProvider::from_adapter(ActorProfileStubScraper {
        calls: Arc::clone(&calls),
        cast: vec![luxd::application::scraper::ScraperActorCredit {
            provider_id: "6384".to_owned(),
            name: Some("Keanu Reeves".to_owned()),
            character: Some("Neo".to_owned()),
            order: Some(0),
            profile_url: Some(format!("http://{avatar_address}/actor.png")),
        }],
    });
    let selection = MetadataSelectionService::with_config_dir(
        fixture.database.clone(),
        ImageWriteService::with_config_and_config_dir(
            fixture.database.clone(),
            local_image_config(),
            fixture.config.config_dir.clone(),
        )?,
        fixture.config.config_dir.clone(),
    )
    .with_people(people.clone());
    let service = MetadataReidentifyService::with_selection(
        fixture.database.clone(),
        scraper,
        Some(selection),
    );

    let first_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&first_job.id).await;
    assert_eq!(calls.lock().expect("calls lock").as_slice(), ["credits"]);
    assert!(
        people
            .profile_image_for_provider(Some("tmdb"), "6384")
            .await?
            .is_none()
    );

    let people_file =
        library_item_directory(&fixture.config.config_dir, &fixture.item_id)?.join("people.json");
    let mut stored_people: Value = serde_json::from_slice(&tokio::fs::read(&people_file).await?)?;
    assert!(
        stored_people.get("onlineProfilesSynced").is_none(),
        "transient download failure must not mark online profiles as synced"
    );
    assert_eq!(stored_people["profileSyncAttempts"], 1);
    assert!(
        stored_people["profileSyncRetryAfter"]
            .as_i64()
            .is_some_and(|retry_after| retry_after > 0)
    );

    // Immediate retry during backoff is suppressed.
    let second_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&second_job.id).await;
    assert_eq!(
        calls.lock().expect("calls lock").as_slice(),
        ["credits"],
        "fill-missing must respect backoff after a transient avatar download failure"
    );

    // Expire backoff and let the upstream image recover.
    stored_people["profileSyncRetryAfter"] = json!(1);
    tokio::fs::write(&people_file, serde_json::to_vec_pretty(&stored_people)?).await?;
    fail_avatar.store(false, Ordering::SeqCst);

    let third_job = service
        .create_item_refresh_job(&fixture.item_id, MetadataRefreshMode::FillMissing)
        .await?;
    service.run(&third_job.id).await;
    assert_eq!(
        calls.lock().expect("calls lock").as_slice(),
        ["credits", "credits"],
        "fill-missing must retry actor avatar download after backoff expires"
    );
    assert!(
        people
            .profile_image_for_provider(Some("tmdb"), "6384")
            .await?
            .is_some(),
        "actor avatar must be downloaded once the upstream recovers"
    );
    let synced_people: Value = serde_json::from_slice(&tokio::fs::read(&people_file).await?)?;
    assert_eq!(synced_people["onlineProfilesSynced"], true);
    assert!(synced_people.get("profileSyncRetryAfter").is_none());

    avatar_server.abort();
    Ok(())
}

struct Fixture {
    _temp_dir: TempDir,
    config: Config,
    database: Database,
    setup: SetupService,
    item_id: String,
    movie_dir: std::path::PathBuf,
}

struct SeriesFixture {
    _temp_dir: TempDir,
    database: Database,
    root: std::path::PathBuf,
    series_dir: std::path::PathBuf,
    season_dir: std::path::PathBuf,
    series_id: String,
    season_id: String,
}

async fn prepare_fixture(with_local_nfo: bool) -> Result<Fixture, Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Example Movie (2020)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"fixture").await?;
    if with_local_nfo {
        tokio::fs::write(
            movie_dir.join("movie.nfo"),
            "<movie><title>本地标题</title><custom>keep</custom></movie>",
        )
        .await?;
    }
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    if with_local_nfo {
        MetadataEnricher::new(database.clone())
            .enrich_movie_library(library.id)
            .await?;
    }
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    Ok(Fixture {
        _temp_dir: temp_dir,
        config,
        database,
        setup,
        item_id,
        movie_dir,
    })
}

async fn prepare_series_fixture() -> Result<SeriesFixture, Box<dyn std::error::Error>> {
    prepare_series_fixture_with_season_directory("Season 01").await
}

async fn prepare_series_fixture_with_season_directory(
    season_directory: &str,
) -> Result<SeriesFixture, Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path().join("Shows");
    let series_dir = root.join("Drama").join("Example Show (2020)");
    let season_dir = series_dir.join(season_directory);
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(season_dir.join("Example.Show.S01E01.mkv"), b"fixture").await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;
    let series_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SERIES' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    let season_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SEASON' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    Ok(SeriesFixture {
        _temp_dir: temp_dir,
        database,
        root,
        series_dir,
        season_dir,
        series_id,
        season_id,
    })
}

async fn insert_candidate(
    database: &Database,
    item_id: &str,
    candidate: Value,
) -> Result<String, Box<dyn std::error::Error>> {
    let candidate_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO metadata_candidates
         (id, item_id, provider, provider_id, candidate_json, score, status)
         VALUES (?, ?, 'TMDB', '603', ?, 100, 'PENDING')",
    )
    .bind(&candidate_id)
    .bind(item_id)
    .bind(candidate.to_string())
    .execute(database.pool())
    .await?;
    Ok(candidate_id)
}

async fn configure_image_strategy(
    database: &Database,
    item_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
        .bind(
            json!({
                "images": {
                    "poster": true,
                    "artwork": true,
                    "banner": false,
                    "logo": true,
                    "thumbnail": true,
                    "disc": true,
                    "wallpaper": false
                }
            })
            .to_string(),
        )
        .bind(library_id)
        .execute(database.pool())
        .await?;
    Ok(())
}

async fn set_library_image_strategy(
    database: &Database,
    item_id: &str,
    images: Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
        .bind(json!({ "images": images }).to_string())
        .bind(library_id)
        .execute(database.pool())
        .await?;
    Ok(())
}

async fn start_image_stub()
-> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    let app = Router::new().route(
        "/{name}",
        get(|path: axum::extract::Path<String>| async move {
            match path.0.as_str() {
                "poster" => Response::builder()
                    .header(CONTENT_TYPE, "image/png")
                    .body(Body::from(PNG_1X1.to_vec()))
                    .unwrap(),
                "fanart" | "fanart-supplement-1" | "fanart-supplement-2" | "disc-webp" => {
                    Response::builder()
                        .header(CONTENT_TYPE, "image/webp")
                        .body(Body::from(b"RIFF\x04\x00\x00\x00WEBP".to_vec()))
                        .unwrap()
                }
                "poster-second" => Response::builder()
                    .header(CONTENT_TYPE, "image/png")
                    .body(Body::from(b"broken".to_vec()))
                    .unwrap(),
                "poster-first" | "logo" | "thumb" | "banner" | "art" | "wallpaper" | "disc" => {
                    Response::builder()
                        .header(CONTENT_TYPE, "image/png")
                        .body(Body::from(PNG_1X1.to_vec()))
                        .unwrap()
                }
                "bad" => Response::builder()
                    .header(CONTENT_TYPE, "image/png")
                    .body(Body::from(b"broken".to_vec()))
                    .unwrap(),
                _ => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap(),
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    Ok((
        format!("http://{address}"),
        tokio::spawn(async move { axum::serve(listener, app).await }),
    ))
}

/// Serves a different (still valid) PNG payload per request path so a refresh always changes the
/// file content and therefore its content tag.
async fn start_varied_image_stub()
-> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    let app = Router::new().route(
        "/{name}",
        get(|AxumPath(name): AxumPath<String>| async move {
            let mut body = PNG_1X1.to_vec();
            body.extend_from_slice(name.as_bytes());
            Response::builder()
                .header(CONTENT_TYPE, "image/png")
                .body(Body::from(body))
                .unwrap()
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    Ok((
        format!("http://{address}"),
        tokio::spawn(async move { axum::serve(listener, app).await }),
    ))
}

async fn start_lux(
    fixture: &Fixture,
) -> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    let auth = WebAuthService::new(fixture.database.clone())?;
    let emby_auth = EmbyAuthService::new(fixture.database.clone())?;
    let app = app_with_state(AppState::ready_with_proxy_and_image_config(
        fixture.config.clone(),
        fixture.database.clone(),
        fixture.setup.clone(),
        auth,
        emby_auth,
        None,
        local_image_config(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    Ok((
        format!("http://{address}"),
        tokio::spawn(async move { axum::serve(listener, app).await }),
    ))
}

async fn login(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "correct password" }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let session = cookie_value(response.headers(), "lux_session");
    let csrf = cookie_value(response.headers(), "lux_csrf");
    Ok((format!("lux_session={session}; lux_csrf={csrf}"), csrf))
}

fn cookie_value(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let (pair, _) = value.split_once(';')?;
            let (cookie_name, cookie_value) = pair.split_once('=')?;
            (cookie_name == name).then(|| cookie_value.to_owned())
        })
        .expect("expected cookie")
}

/// The metadata fixtures serve images from a loopback stub, which production downloads reject.
fn local_image_config() -> luxd::application::images::ImageDownloadConfig {
    luxd::application::images::ImageDownloadConfig {
        allow_loopback_http: true,
        direct_connection_only: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn season_and_episode_selection_writes_standard_root_tags()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = prepare_series_fixture().await?;
    let episode_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
            .fetch_one(fixture.database.pool())
            .await?;
    tokio::fs::write(
        fixture.season_dir.join("Example.Show.S01E01.nfo"),
        "<movie><title>旧单集错误标签</title></movie>",
    )
    .await?;

    let season_candidate_id = insert_candidate(
        &fixture.database,
        &fixture.season_id,
        json!({
            "title": "第 1 季",
            "overview": "第一季简介"
        }),
    )
    .await?;
    let episode_candidate_id = insert_candidate(
        &fixture.database,
        &episode_id,
        json!({
            "title": "第 1 集",
            "overview": "第一集简介"
        }),
    )
    .await?;
    let selection = MetadataSelectionService::new(
        fixture.database.clone(),
        ImageWriteService::with_config(fixture.database.clone(), local_image_config())?,
    );

    selection
        .select(
            &fixture.season_id,
            &season_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;
    selection
        .select(
            &episode_id,
            &episode_candidate_id,
            MetadataSelectionMode::FillMissing,
        )
        .await?;

    let season_nfo = tokio::fs::read_to_string(fixture.season_dir.join("season01.nfo")).await?;
    assert!(season_nfo.starts_with("<season>"), "{season_nfo}");
    assert!(season_nfo.ends_with("</season>"), "{season_nfo}");

    let episode_nfo =
        tokio::fs::read_to_string(fixture.season_dir.join("Example.Show.S01E01.nfo")).await?;
    assert!(episode_nfo.starts_with("<episodedetails>"), "{episode_nfo}");
    assert!(episode_nfo.ends_with("</episodedetails>"), "{episode_nfo}");
    assert!(!episode_nfo.contains("<movie>"), "{episode_nfo}");
    Ok(())
}

#[tokio::test]
async fn series_selection_with_conflicting_local_tvshow_nfo_skips_polluted_actors_and_ids()
-> Result<(), Box<dyn std::error::Error>> {
    for supplemental in [false, true] {
        let temp_dir = tempfile::tempdir()?;
        let root = temp_dir.path().join("Shows");
        let series_dir = root.join("中国动漫/2019/灵笼 (2019) {tmdb-91097}");
        let season_dir = series_dir.join("Season 2");
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(season_dir.join("灵笼-S02E06.mkv"), b"episode").await?;
        tokio::fs::write(
            series_dir.join("tvshow.nfo"),
            r#"<tvshow>
  <title>夏威夷特勤组</title>
  <year>2010</year>
  <plot>错配旧简介</plot>
  <rating>7.9</rating>
  <uniqueid type="Tmdb" default="true">32798</uniqueid>
  <uniqueid type="IMDB">tt0118480</uniqueid>
  <tmdbid>32798</tmdbid>
  <imdbid>tt0118480</imdbid>
  <tvdbid>73068</tvdbid>
  <actor><name>矢岛晶子</name><role>错配角色</role><tmdbid>999001</tmdbid></actor>
</tvshow>"#,
        )
        .await?;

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
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;
        let series_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SERIES' LIMIT 1")
                .fetch_one(database.pool())
                .await?;

        let candidate_id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO metadata_candidates
             (id, item_id, provider, provider_id, candidate_json, score, status)
             VALUES (?, ?, 'TMDB', '91097', ?, 100, 'PENDING')",
        )
        .bind(&candidate_id)
        .bind(&series_id)
        .bind(
            json!({
                "title": "灵笼",
                "overview": "末日废土科幻动画",
                "productionYear": 2019,
                "providerIds": { "Tmdb": "91097", "Tvdb": "362356" },
                "actors": [{
                    "id": "2001",
                    "name": "黄莺",
                    "character": "冉冰",
                    "order": 0
                }]
            })
            .to_string(),
        )
        .execute(database.pool())
        .await?;

        let people = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::with_config_and_config_dir(
                database.clone(),
                local_image_config(),
                config.config_dir.clone(),
            )?,
            config.config_dir.clone(),
        )
        .with_people(people.clone());

        selection
            .select_with_scraper(
                &series_id,
                &candidate_id,
                MetadataSelectionMode::FillMissing,
                Some("tmdb"),
                supplemental,
            )
            .await?;

        let stored_provider_ids_json: String =
            sqlx::query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        let stored_provider_ids: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&stored_provider_ids_json)?;
        assert_eq!(
            stored_provider_ids.get("tmdb").map(String::as_str),
            Some("91097")
        );
        assert!(
            !stored_provider_ids.contains_key("Tmdb"),
            "{stored_provider_ids:?}"
        );
        assert!(
            !stored_provider_ids
                .keys()
                .any(|k| k.eq_ignore_ascii_case("imdb")),
            "conflicting imdb id must not leak into DB: {stored_provider_ids:?}"
        );

        let indexed_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT provider, provider_id FROM media_item_provider_ids WHERE media_item_id = ? ORDER BY provider, provider_id",
        )
        .bind(&series_id)
        .fetch_all(database.pool())
        .await?;
        assert!(
            indexed_rows
                .iter()
                .all(|(p, id)| !(p == "tmdb" && id == "32798") && id != "tt0118480"),
            "{indexed_rows:?}"
        );

        let actors = people.list_item_actors(&series_id).await?;
        assert_eq!(actors.len(), 1, "supplemental={supplemental}: {actors:?}");
        assert_eq!(actors[0].name, "黄莺");

        let written_nfo = tokio::fs::read_to_string(series_dir.join("tvshow.nfo")).await?;
        assert!(!written_nfo.contains("矢岛晶子"), "{written_nfo}");
        assert!(!written_nfo.contains("32798"), "{written_nfo}");
        assert!(!written_nfo.contains("tt0118480"), "{written_nfo}");
        if !supplemental {
            assert!(!written_nfo.contains("73068"), "{written_nfo}");
            assert_eq!(
                written_nfo.matches("<uniqueid type=\"tmdb\"").count(),
                1,
                "{written_nfo}"
            );
            assert_eq!(
                written_nfo.matches("<tmdbid>91097</tmdbid>").count(),
                1,
                "{written_nfo}"
            );
            assert!(
                written_nfo.contains("<tmdbid>91097</tmdbid>"),
                "{written_nfo}"
            );
            assert!(
                written_nfo.contains("<tvdbid>362356</tvdbid>"),
                "{written_nfo}"
            );

            let fixture = Fixture {
                _temp_dir: temp_dir,
                config,
                database: database.clone(),
                setup,
                item_id: series_id.clone(),
                movie_dir: series_dir.clone(),
            };
            let (base_url, lux_server) = start_lux(&fixture).await?;
            let client = reqwest::Client::builder().no_proxy().build()?;
            let emby_login = client
                .post(format!("{base_url}/Users/AuthenticateByName"))
                .header(
                    reqwest::header::AUTHORIZATION,
                    r#"Emby Client="MetadataSelectionTest", Device="Mac", DeviceId="test-device", Version="1""#,
                )
                .json(&json!({ "Username": "Admin", "Pw": "correct password" }))
                .send()
                .await?;
            assert_eq!(emby_login.status(), StatusCode::OK);
            let emby_login_body: Value = emby_login.json().await?;
            let user_id = emby_login_body["User"]["Id"]
                .as_str()
                .ok_or("missing emby user id")?
                .to_owned();
            let emby_token = emby_login_body["AccessToken"]
                .as_str()
                .ok_or("missing emby access token")?
                .to_owned();

            let by_provider = client
                .get(format!(
                    "{base_url}/emby/Users/{user_id}/Items?AnyProviderIdEquals=tmdb.91097&Recursive=true"
                ))
                .header("X-Emby-Token", &emby_token)
                .send()
                .await?;
            assert_eq!(by_provider.status(), StatusCode::OK);
            let by_provider_body: Value = by_provider.json().await?;
            assert_eq!(
                by_provider_body["TotalRecordCount"], 1,
                "{by_provider_body}"
            );
            assert_eq!(by_provider_body["Items"][0]["ProviderIds"]["Tmdb"], "91097");
            assert_eq!(
                by_provider_body["Items"][0]["ProviderIds"]["Tvdb"],
                "362356"
            );
            assert!(
                by_provider_body["Items"][0]["ProviderIds"]
                    .get("Imdb")
                    .is_none(),
                "{by_provider_body}"
            );
            lux_server.abort();
        }
    }
    Ok(())
}
