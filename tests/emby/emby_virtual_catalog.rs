use std::sync::Arc;

use axum::{Json, Router, extract::Path as AxumPath, routing::get};
use hexgate_db::{MediaRequestGroupPolicyRow, VirtualCatalogSettings};
use hexgate_server::hexgate_organizer::tmdb::TmdbClient;
use luxd::{
    api::{AppState, app_with_state},
    application::{
        hexgate::{EmbeddedHexgateConfig, EmbeddedHexgateHandle},
        libraries::LibraryService,
        setup::SetupService,
        virtual_catalog::VirtualItemId,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService, users::UserStore},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn spawn_mock_tmdb_server() -> Result<String, Box<dyn std::error::Error>> {
    let app = Router::new()
        .route(
            "/3/search/multi",
            get(|| async {
                Json(json!({
                    "results": [
                        {
                            "id": 91001,
                            "media_type": "tv",
                            "name": "庆余年",
                            "original_name": "Joy of Life",
                            "overview": "范闲初入京都风云。",
                            "poster_path": "/qyn_poster.jpg",
                            "backdrop_path": "/qyn_backdrop.jpg",
                            "first_air_date": "2019-11-26",
                            "vote_average": 8.4,
                            "popularity": 120.5,
                            "genre_ids": [18]
                        },
                        {
                            "id": 91002,
                            "media_type": "tv",
                            "name": "已在库剧集",
                            "original_name": "Owned Show",
                            "overview": "本地已入库，应当被去重过滤。",
                            "poster_path": "/owned_poster.jpg",
                            "backdrop_path": "/owned_backdrop.jpg",
                            "first_air_date": "2023-05-01",
                            "vote_average": 7.9,
                            "popularity": 80.0,
                            "genre_ids": [18]
                        },
                        {
                            "id": 81001,
                            "media_type": "movie",
                            "title": "庆余年大电影",
                            "original_title": "Joy of Life Movie",
                            "overview": "未入库测试电影。",
                            "poster_path": "/qyn_movie.jpg",
                            "backdrop_path": "/qyn_movie_bg.jpg",
                            "release_date": "2026-01-01",
                            "vote_average": 8.1,
                            "popularity": 95.0,
                            "genre_ids": [28]
                        }
                    ]
                }))
            }),
        )
        .route(
            "/3/search/tv",
            get(|| async {
                Json(json!({
                    "results": [
                        {
                            "id": 91001,
                            "name": "庆余年",
                            "original_name": "Joy of Life",
                            "overview": "范闲初入京都风云。",
                            "poster_path": "/qyn_poster.jpg",
                            "backdrop_path": "/qyn_backdrop.jpg",
                            "first_air_date": "2019-11-26",
                            "vote_average": 8.4,
                            "popularity": 120.5,
                            "genre_ids": [18]
                        },
                        {
                            "id": 91002,
                            "name": "已在库剧集",
                            "original_name": "Owned Show",
                            "overview": "本地已入库，应当被去重过滤。",
                            "poster_path": "/owned_poster.jpg",
                            "backdrop_path": "/owned_backdrop.jpg",
                            "first_air_date": "2023-05-01",
                            "vote_average": 7.9,
                            "popularity": 80.0,
                            "genre_ids": [18]
                        }
                    ]
                }))
            }),
        )
        .route(
            "/3/search/movie",
            get(|| async {
                Json(json!({
                    "results": [
                        {
                            "id": 81001,
                            "title": "庆余年大电影",
                            "original_title": "Joy of Life Movie",
                            "overview": "未入库测试电影。",
                            "poster_path": "/qyn_movie.jpg",
                            "backdrop_path": "/qyn_movie_bg.jpg",
                            "release_date": "2026-01-01",
                            "vote_average": 8.1,
                            "popularity": 95.0,
                            "genre_ids": [28]
                        }
                    ]
                }))
            }),
        )
        .route(
            "/3/tv/{id}",
            get(|AxumPath(id): AxumPath<i64>| async move {
                Json(json!({
                    "id": id,
                    "name": "庆余年",
                    "original_name": "Joy of Life",
                    "overview": "范闲初入京都风云。",
                    "tagline": "万里长风",
                    "poster_path": "/qyn_poster.jpg",
                    "backdrop_path": "/qyn_backdrop.jpg",
                    "first_air_date": "2019-11-26",
                    "vote_average": 8.4,
                    "episode_run_time": [45],
                    "genres": [{"id": 18, "name": "剧情"}],
                    "seasons": [
                        {
                            "season_number": 1,
                            "name": "第 1 季",
                            "overview": "第一季简介",
                            "poster_path": "/qyn_s1.jpg",
                            "air_date": "2019-11-26",
                            "episode_count": 2
                        },
                        {
                            "season_number": 2,
                            "name": "第 2 季",
                            "overview": "第二季简介",
                            "poster_path": "/qyn_s2.jpg",
                            "air_date": "2024-05-16",
                            "episode_count": 2
                        }
                    ],
                    "external_ids": { "imdb_id": "tt11306376" },
                    "credits": {
                        "cast": [{"id": 1001, "name": "张若昀", "character": "范闲"}],
                        "crew": [{"id": 2001, "name": "孙皓", "job": "Director"}]
                    },
                    "images": { "logos": [] }
                }))
            }),
        )
        .route(
            "/3/tv/{id}/season/{season}",
            get(|AxumPath((_id, season)): AxumPath<(i64, i32)>| async move {
                Json(json!({
                    "season_number": season,
                    "name": format!("第 {season} 季"),
                    "overview": format!("第 {season} 季剧情"),
                    "poster_path": format!("/qyn_s{season}.jpg"),
                    "air_date": "2019-11-26",
                    "episodes": [
                        {
                            "episode_number": 1,
                            "name": format!("S{season} 第 1 集"),
                            "overview": "第一集简介",
                            "air_date": "2019-11-26",
                            "runtime": 45
                        },
                        {
                            "episode_number": 2,
                            "name": format!("S{season} 第 2 集"),
                            "overview": "第二集简介",
                            "air_date": "2019-11-27",
                            "runtime": 46
                        }
                    ]
                }))
            }),
        )
        .route(
            "/3/movie/{id}",
            get(|AxumPath(id): AxumPath<i64>| async move {
                Json(json!({
                    "id": id,
                    "title": "庆余年大电影",
                    "original_title": "Joy of Life Movie",
                    "overview": "未入库测试电影。",
                    "tagline": "银幕版",
                    "poster_path": "/qyn_movie.jpg",
                    "backdrop_path": "/qyn_movie_bg.jpg",
                    "release_date": "2026-01-01",
                    "vote_average": 8.1,
                    "runtime": 120,
                    "genres": [{"id": 28, "name": "动作"}],
                    "external_ids": { "imdb_id": "tt99981001" },
                    "credits": {
                        "cast": [{"id": 1001, "name": "张若昀", "character": "范闲"}],
                        "crew": [{"id": 2001, "name": "孙皓", "job": "Director"}]
                    },
                    "images": { "logos": [] }
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}/3"))
}

async fn login_emby(
    client: &reqwest::Client,
    base_url: &str,
    username: &str,
    password: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            "X-Emby-Authorization",
            "MediaBrowser Client=\"Infuse\", Device=\"Test\", DeviceId=\"dev-1\", Version=\"1.0\"",
        )
        .json(&json!({ "Username": username, "Pw": password }))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await?;
    let token = body["AccessToken"]
        .as_str()
        .ok_or("missing AccessToken")?
        .to_owned();
    let user_id = body["User"]["Id"]
        .as_str()
        .ok_or("missing User.Id")?
        .to_owned();
    Ok((token, user_id))
}

#[tokio::test]
async fn emby_virtual_catalog_search_detail_guards_and_media_request_lifecycle()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup.complete("Admin", "Admin", "correct password").await?;
    let viewer = UserStore::new(database.clone())?
        .create_user("viewer", "Viewer", "viewer password", false)
        .await?;

    // Create a TV library containing TMDB 91002 so deduplication can be verified.
    let libraries = LibraryService::new(database.clone());
    let tv_lib = libraries
        .create_library("TV Shows", LibraryKind::Series, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             identity_key, has_available_source
         ) VALUES ('owned-tv-91002', ?, 'SERIES', '已在库剧集', '已在库剧集',
                   'ONLINE_CONFIRMED', 'tmdb:tv:91002', 1)",
    )
    .bind(tv_lib.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_provider_ids (media_item_id, item_type, provider, provider_id)
         VALUES ('owned-tv-91002', 'SERIES', 'tmdb', '91002')",
    )
    .execute(database.pool())
    .await?;

    let mock_tmdb_url = spawn_mock_tmdb_server().await?;
    let hex_dir = config_dir.join("hexgate");
    let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
        config_path: hex_dir.join("config.yaml"),
        db_path: hex_dir.join("hexgate.db"),
        playback_listen_addr: None,
    })
    .await
    .map_err(std::io::Error::other)?;

    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state = AppState::ready(config, database.clone(), setup, web_auth, emby_auth)
        .with_hexgate(hexgate.clone());

    // Configure mock TMDB client AFTER `with_hexgate` (which attaches host metadata bridge
    // and invalidates any previously cached TmdbClient) so every TMDB call stays 100% offline.
    {
        let mut cfg = hexgate.state().config.write();
        cfg.organizer.tmdb_api_key = "test-tmdb-key".to_owned();
        cfg.organizer.tmdb_language = "zh-CN".to_owned();
        cfg.organizer.region = "CN".to_owned();
    }
    let mock_client = Arc::new(
        TmdbClient::with_options("test-tmdb-key", "zh-CN", "CN", None)
            .with_base_urls(vec![mock_tmdb_url]),
    );
    hexgate
        .state()
        .set_override_tmdb_client_for_tests(mock_client);

    // Seed viewer's wallet row with 100 granules in hexgate.db.
    sqlx::query(
        "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, granules, created_at, updated_at)
         VALUES (?, 'viewer', 100, datetime('now'), datetime('now'))",
    )
    .bind(viewer.id.to_string())
    .execute(hexgate.state().store.pool())
    .await?;

    let app = app_with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::builder().no_proxy().build()?;

    let (admin_token, admin_uid) =
        login_emby(&client, &base_url, "Admin", "correct password").await?;
    let (viewer_token, viewer_uid) =
        login_emby(&client, &base_url, "viewer", "viewer password").await?;

    let tv_vid = VirtualItemId::tmdb_series(91001).ok_or("tv vid")?;
    let tv_emby_id = tv_vid.to_emby_id();
    let movie_vid = VirtualItemId::tmdb_movie(81001).ok_or("movie vid")?;
    let movie_emby_id = movie_vid.to_emby_id();

    // 1. Feature disabled by default: search has no virtual items, detail returns 404.
    let disabled_search: Value = client
        .get(format!(
            "{base_url}/Users/{viewer_uid}/Items?SearchTerm=%E5%BA%86%E4%BD%99%E5%B9%B4"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(disabled_search["Items"].as_array().map(Vec::len), Some(0));

    let disabled_detail = client
        .get(format!("{base_url}/Users/{viewer_uid}/Items/{tv_emby_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?;
    assert_eq!(disabled_detail.status(), StatusCode::NOT_FOUND);

    // 2. Enable virtual catalog + set default policy (request_review, series cost 50 granules).
    hexgate
        .state()
        .store
        .save_virtual_catalog_settings(&VirtualCatalogSettings {
            enabled: true,
            search_timeout_ms: 2000,
            max_virtual_results: 10,
            ..VirtualCatalogSettings::default()
        })
        .await?;
    hexgate
        .state()
        .store
        .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
            group_id: hexgate_db::DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned(),
            mode: "request_review".to_owned(),
            max_pending_requests: 5,
            max_requests_per_day: 5,
            max_requests_per_week: 20,
            granules_cost_movie: 0,
            granules_cost_series: 50,
            default_rule_set_id: None,
            updated_at: String::new(),
        })
        .await?;

    // 3. Search returns virtual TMDB results, deduplicates already-owned TMDB 91002.
    let search_res: Value = client
        .get(format!(
            "{base_url}/Users/{viewer_uid}/Items?SearchTerm=%E5%BA%86%E4%BD%99%E5%B9%B4"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    let items = search_res["Items"].as_array().ok_or("Items array")?;
    assert!(
        items.iter().any(|i| i["Id"].as_str() == Some(&tv_emby_id)),
        "expected virtual TV 91001 in search results: {items:?}"
    );
    assert!(
        items
            .iter()
            .any(|i| i["Id"].as_str() == Some(&movie_emby_id)),
        "expected virtual Movie 81001 in search results: {items:?}"
    );
    let owned_vid = VirtualItemId::tmdb_series(91002)
        .ok_or("owned vid")?
        .to_emby_id();
    assert!(
        !items.iter().any(|i| i["Id"].as_str() == Some(&owned_vid)),
        "already-in-library TMDB 91002 must be deduplicated out of virtual results"
    );

    // Search/Hints also includes virtual entries.
    let hints_res: Value = client
        .get(format!(
            "{base_url}/Search/Hints?SearchTerm=%E5%BA%86%E4%BD%99%E5%B9%B4"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        hints_res["SearchHints"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|h| h["Id"].as_str() == Some(&tv_emby_id)))
    );

    // 4. Virtual detail, seasons, episodes, PlaybackInfo & write guards.
    let detail_res: Value = client
        .get(format!("{base_url}/Users/{viewer_uid}/Items/{tv_emby_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(detail_res["Id"].as_str(), Some(tv_emby_id.as_str()));
    assert_eq!(detail_res["Type"].as_str(), Some("Series"));
    assert_eq!(detail_res["ProviderIds"]["Tmdb"].as_str(), Some("91001"));
    assert_eq!(detail_res["CanDownload"].as_bool(), Some(false));
    assert_eq!(detail_res["CanDelete"].as_bool(), Some(false));
    assert!(
        detail_res["Overview"]
            .as_str()
            .unwrap_or("")
            .contains("未入库")
    );

    let seasons_res: Value = client
        .get(format!("{base_url}/Shows/{tv_emby_id}/Seasons"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(seasons_res["TotalRecordCount"].as_i64(), Some(2));
    let s1_id = seasons_res["Items"][0]["Id"]
        .as_str()
        .ok_or("season 1 id")?
        .to_owned();

    let episodes_res: Value = client
        .get(format!(
            "{base_url}/Shows/{tv_emby_id}/Episodes?SeasonId={s1_id}"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(episodes_res["TotalRecordCount"].as_i64(), Some(2));
    assert_eq!(
        episodes_res["Items"][0]["LocationType"].as_str(),
        Some("Virtual")
    );

    let pb_info: Value = client
        .post(format!("{base_url}/Items/{movie_emby_id}/PlaybackInfo"))
        .header("X-Emby-Token", &viewer_token)
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pb_info["MediaSources"].as_array().map(Vec::len), Some(0));

    // Guards: Delete / Refresh / MarkPlayed -> 422; Ancestors/Similar/MediaSegments -> 200 empty; Playing -> 204
    assert_eq!(
        client
            .delete(format!("{base_url}/Items/{tv_emby_id}"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        client
            .post(format!("{base_url}/Items/{tv_emby_id}/Refresh"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        client
            .post(format!(
                "{base_url}/Users/{viewer_uid}/PlayedItems/{tv_emby_id}"
            ))
            .header("X-Emby-Token", &viewer_token)
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let ancestors: Value = client
        .get(format!("{base_url}/Items/{tv_emby_id}/Ancestors"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(ancestors.as_array().map(Vec::len), Some(0));
    let similar: Value = client
        .get(format!("{base_url}/Items/{tv_emby_id}/Similar"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(similar["TotalRecordCount"].as_i64(), Some(0));
    let segs: Value = client
        .get(format!("{base_url}/MediaSegments/{tv_emby_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(segs["TotalRecordCount"].as_i64(), Some(0));
    assert_eq!(
        client
            .post(format!("{base_url}/Sessions/Playing"))
            .header("X-Emby-Token", &viewer_token)
            .json(&json!({ "ItemId": tv_emby_id, "PositionTicks": 0 }))
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );

    // 5. Phase 2 & 3: Viewer favorites virtual TV -> creates pending request + deducts 50 granules.
    let fav_resp = client
        .post(format!(
            "{base_url}/Users/{viewer_uid}/FavoriteItems/{tv_emby_id}"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?;
    assert_eq!(fav_resp.status(), StatusCode::OK);
    let fav_json: Value = fav_resp.json().await?;
    assert_eq!(fav_json["IsFavorite"].as_bool(), Some(true));

    let wallet_after_submit: i64 =
        sqlx::query_scalar("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(viewer.id.to_string())
            .fetch_one(hexgate.state().store.pool())
            .await?;
    assert_eq!(wallet_after_submit, 50);

    // Appears in Emby FavoriteItems.
    let fav_list: Value = client
        .get(format!("{base_url}/Users/{viewer_uid}/FavoriteItems"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        fav_list["Items"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|i| i["Id"].as_str() == Some(&tv_emby_id)))
    );

    // Unfavorite while pending withdraws request and refunds granules.
    let unfav_resp = client
        .delete(format!(
            "{base_url}/Users/{viewer_uid}/FavoriteItems/{tv_emby_id}"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?;
    assert_eq!(unfav_resp.status(), StatusCode::OK);
    let wallet_after_withdraw: i64 =
        sqlx::query_scalar("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(viewer.id.to_string())
            .fetch_one(hexgate.state().store.pool())
            .await?;
    assert_eq!(wallet_after_withdraw, 100);

    // Re-favorite and have admin approve -> creates subscription; subsequent unfavorite does NOT delete subscription.
    let refav = client
        .post(format!(
            "{base_url}/Users/{viewer_uid}/FavoriteItems/{tv_emby_id}"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?;
    assert_eq!(refav.status(), StatusCode::OK);
    let req_row = hexgate
        .state()
        .store
        .find_active_media_request("tv", 91001)
        .await?
        .ok_or("expected active request")?;
    assert_eq!(req_row.status, "pending");

    let (approved, sub_id) = hexgate_server::routes::media_requests::approve_media_request(
        hexgate.state(),
        req_row.id,
        &admin.username_normalized,
        None,
        None,
        "批准追更",
    )
    .await
    .map_err(|e| format!("approve failed: {e}"))?;
    assert_eq!(approved.status, "subscribed");
    assert!(sub_id > 0);

    // Unfavorite after subscribed keeps the subscription intact!
    let unfav_after_sub = client
        .delete(format!(
            "{base_url}/Users/{viewer_uid}/FavoriteItems/{tv_emby_id}"
        ))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await?;
    assert_eq!(unfav_after_sub.status(), StatusCode::OK);
    let sub_still_exists = hexgate.state().store.get_subscription(sub_id).await?;
    assert!(
        sub_still_exists.is_some(),
        "unfavoriting a subscribed virtual item must never delete the subscription"
    );

    // 6. Admin favorites virtual movie -> auto-approved immediately.
    let admin_fav = client
        .post(format!(
            "{base_url}/Users/{admin_uid}/FavoriteItems/{movie_emby_id}"
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await?;
    assert_eq!(admin_fav.status(), StatusCode::OK);
    let movie_req = hexgate
        .state()
        .store
        .find_active_media_request("movie", 81001)
        .await?
        .ok_or("expected admin auto-approved movie request")?;
    assert_eq!(movie_req.status, "subscribed");

    // 7. Fulfillment reconciliation: insert real Lux movie with TMDB 81001, then trigger reconcile
    // via favorites query -> request becomes fulfilled & admin's favorite migrates to real item!
    let movie_lib = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             identity_key, has_available_source
         ) VALUES ('real-movie-81001', ?, 'MOVIE', '庆余年大电影', '庆余年大电影',
                   'ONLINE_CONFIRMED', 'tmdb:movie:81001', 1)",
    )
    .bind(movie_lib.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_provider_ids (media_item_id, item_type, provider, provider_id)
         VALUES ('real-movie-81001', 'MOVIE', 'tmdb', '81001')",
    )
    .execute(database.pool())
    .await?;

    // Run fulfillment reconciliation directly (bypassing the 60s background throttle).
    let fulfilled_count = state.reconcile_virtual_catalog_requests().await;
    assert_eq!(fulfilled_count, 1);

    let updated_req = hexgate
        .state()
        .store
        .get_media_request(movie_req.id)
        .await?
        .ok_or("movie request missing")?;
    assert_eq!(updated_req.status, "fulfilled");
    assert_eq!(updated_req.fulfilled_lux_item_id, "real-movie-81001");

    let real_fav: Option<i64> = sqlx::query_scalar(
        "SELECT is_favorite FROM user_item_state WHERE user_id = ? AND item_id = ?",
    )
    .bind(admin.id.to_string())
    .bind("real-movie-81001")
    .fetch_optional(database.pool())
    .await?;
    assert_eq!(
        real_fav,
        Some(1),
        "favorite must be automatically migrated to the newly ingested Lux item"
    );

    server.abort();
    state.shutdown_background_workers().await;
    Ok(())
}

async fn login_lux_web(
    client: &reqwest::Client,
    base_url: &str,
    username: &str,
    password: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": username, "password": password }))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut session = None;
    let mut csrf = None;
    for value in resp.headers().get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        let pair = raw.split(';').next().unwrap_or("");
        if let Some(v) = pair.strip_prefix("lux_session=") {
            session = Some(v.to_owned());
        } else if let Some(v) = pair.strip_prefix("lux_csrf=") {
            csrf = Some(v.to_owned());
        }
    }
    let session = session.ok_or("missing lux_session cookie")?;
    let csrf = csrf.ok_or("missing lux_csrf cookie")?;
    Ok((format!("lux_session={session}; lux_csrf={csrf}"), csrf))
}

#[tokio::test]
async fn lux_v1_virtual_catalog_search_detail_favorite_and_guards()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let _admin = setup.complete("Admin", "Admin", "correct password").await?;
    let viewer = UserStore::new(database.clone())?
        .create_user("viewer", "Viewer", "viewer password", false)
        .await?;

    // Seed owned TMDB 91002 so search deduplication is verified.
    let libraries = LibraryService::new(database.clone());
    let tv_lib = libraries
        .create_library("TV Shows", LibraryKind::Series, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             identity_key, has_available_source
         ) VALUES ('owned-tv-91002', ?, 'SERIES', '已在库剧集', '已在库剧集',
                   'ONLINE_CONFIRMED', 'tmdb:tv:91002', 1)",
    )
    .bind(tv_lib.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_provider_ids (media_item_id, item_type, provider, provider_id)
         VALUES ('owned-tv-91002', 'SERIES', 'tmdb', '91002')",
    )
    .execute(database.pool())
    .await?;

    let mock_tmdb_url = spawn_mock_tmdb_server().await?;
    let hex_dir = config_dir.join("hexgate");
    let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
        config_path: hex_dir.join("config.yaml"),
        db_path: hex_dir.join("hexgate.db"),
        playback_listen_addr: None,
    })
    .await
    .map_err(std::io::Error::other)?;

    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state = AppState::ready(config, database.clone(), setup, web_auth, emby_auth)
        .with_hexgate(hexgate.clone());

    {
        let mut cfg = hexgate.state().config.write();
        cfg.organizer.tmdb_api_key = "test-tmdb-key".to_owned();
        cfg.organizer.tmdb_language = "zh-CN".to_owned();
        cfg.organizer.region = "CN".to_owned();
    }
    let mock_client = Arc::new(
        TmdbClient::with_options("test-tmdb-key", "zh-CN", "CN", None)
            .with_base_urls(vec![mock_tmdb_url]),
    );
    hexgate
        .state()
        .set_override_tmdb_client_for_tests(mock_client);

    sqlx::query(
        "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, granules, created_at, updated_at)
         VALUES (?, 'viewer', 100, datetime('now'), datetime('now'))",
    )
    .bind(viewer.id.to_string())
    .execute(hexgate.state().store.pool())
    .await?;

    let app = app_with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::builder().no_proxy().build()?;

    let (admin_cookie, admin_csrf) =
        login_lux_web(&client, &base_url, "Admin", "correct password").await?;
    let (viewer_cookie, viewer_csrf) =
        login_lux_web(&client, &base_url, "viewer", "viewer password").await?;

    let tv_vid = VirtualItemId::tmdb_series(91001).ok_or("tv vid")?.to_emby_id();
    let movie_vid = VirtualItemId::tmdb_movie(81001)
        .ok_or("movie vid")?
        .to_emby_id();
    let owned_vid = VirtualItemId::tmdb_series(91002)
        .ok_or("owned vid")?
        .to_emby_id();

    // 1. Disabled by default: /api/v1/search has no virtual entries; detail/favorite/playback -> 404.
    let disabled_search: Value = client
        .get(format!("{base_url}/api/v1/search?q=%E5%BA%86%E4%BD%99%E5%B9%B4"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(disabled_search["items"].as_array().map(Vec::len), Some(0));

    assert_eq!(
        client
            .get(format!("{base_url}/api/v1/items/{tv_vid}"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .put(format!("{base_url}/api/v1/items/{tv_vid}/favorite"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .json(&json!({ "favorite": true }))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    // 2. Enable virtual catalog + request_review policy (series cost 50 granules).
    hexgate
        .state()
        .store
        .save_virtual_catalog_settings(&VirtualCatalogSettings {
            enabled: true,
            search_timeout_ms: 2000,
            max_virtual_results: 10,
            ..VirtualCatalogSettings::default()
        })
        .await?;
    hexgate
        .state()
        .store
        .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
            group_id: hexgate_db::DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned(),
            mode: "request_review".to_owned(),
            max_pending_requests: 5,
            max_requests_per_day: 5,
            max_requests_per_week: 20,
            granules_cost_movie: 0,
            granules_cost_series: 50,
            default_rule_set_id: None,
            updated_at: String::new(),
        })
        .await?;

    // 3. /api/v1/search returns deduplicated virtual items with Lux native schema.
    let search_res: Value = client
        .get(format!("{base_url}/api/v1/search?q=%E5%BA%86%E4%BD%99%E5%B9%B4"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    let items = search_res["items"].as_array().ok_or("items array")?;
    let tv_hit = items
        .iter()
        .find(|i| i["id"].as_str() == Some(&tv_vid))
        .ok_or("expected virtual TV in /api/v1/search")?;
    assert_eq!(tv_hit["itemType"].as_str(), Some("SERIES"));
    assert_eq!(tv_hit["libraryId"].as_str(), Some("virtual"));
    assert_eq!(tv_hit["isVirtual"].as_bool(), Some(true));
    assert_eq!(tv_hit["providerIds"]["tmdb"].as_str(), Some("91001"));
    assert!(tv_hit["imageTags"]["poster"].is_string());
    assert!(tv_hit["imageTags"]["fanart"].is_string());

    assert!(
        items.iter().any(|i| i["id"].as_str() == Some(&movie_vid)),
        "expected virtual movie in /api/v1/search"
    );
    assert!(
        !items.iter().any(|i| i["id"].as_str() == Some(&owned_vid)),
        "owned TMDB 91002 must be deduplicated"
    );

    // 4. Detail, children (seasons & episodes), similar, playback state & write/streaming guards.
    let detail_res: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(detail_res["id"].as_str(), Some(tv_vid.as_str()));
    assert_eq!(detail_res["itemType"].as_str(), Some("SERIES"));
    assert_eq!(detail_res["isVirtual"].as_bool(), Some(true));
    assert!(
        detail_res["overview"]
            .as_str()
            .unwrap_or("")
            .contains("未入库")
    );
    assert!(
        detail_res["actors"]
            .as_array()
            .is_some_and(|p| !p.is_empty())
    );

    let seasons_res: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}/children"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(seasons_res["total"].as_i64(), Some(2));
    let s1_id = seasons_res["items"][0]["id"]
        .as_str()
        .ok_or("season 1 id")?
        .to_owned();
    assert_eq!(seasons_res["items"][0]["itemType"].as_str(), Some("SEASON"));
    assert_eq!(seasons_res["items"][0]["isVirtual"].as_bool(), Some(true));

    let episodes_res: Value = client
        .get(format!("{base_url}/api/v1/items/{s1_id}/children"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(episodes_res["total"].as_i64(), Some(2));
    assert_eq!(
        episodes_res["items"][0]["itemType"].as_str(),
        Some("EPISODE")
    );
    assert_eq!(episodes_res["items"][0]["isVirtual"].as_bool(), Some(true));

    let similar_res: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}/similar"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(similar_res["total"].as_i64(), Some(0));

    let pb_before: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}/playback"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pb_before["isFavorite"].as_bool(), Some(false));
    assert_eq!(pb_before["isPlayed"].as_bool(), Some(false));

    // Write/playback guards.
    assert_eq!(
        client
            .put(format!("{base_url}/api/v1/items/{tv_vid}/played"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .json(&json!({ "played": true }))
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/items/{tv_vid}/progress"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .json(&json!({ "positionTicks": 0 }))
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        client
            .delete(format!("{base_url}/api/v1/continue-watching/{tv_vid}"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .send()
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        client
            .get(format!("{base_url}/api/v1/items/{movie_vid}/stream"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!(
                "{base_url}/api/v1/items/{movie_vid}/external-play-url"
            ))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .json(&json!({}))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{base_url}/api/v1/items/{movie_vid}/download"))
            .header(reqwest::header::COOKIE, &viewer_cookie)
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    // 5. Viewer favorites virtual TV via Lux /api/v1 -> creates pending request + deducts 50 granules.
    let fav_resp = client
        .put(format!("{base_url}/api/v1/items/{tv_vid}/favorite"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .header("x-csrf-token", &viewer_csrf)
        .json(&json!({ "favorite": true }))
        .send()
        .await?;
    assert_eq!(fav_resp.status(), StatusCode::NO_CONTENT);

    let req_row = hexgate
        .state()
        .store
        .find_active_media_request("tv", 91001)
        .await?
        .ok_or("expected active request after Lux favorite")?;
    assert_eq!(req_row.status, "pending");
    let vote_channel: String = sqlx::query_scalar(
        "SELECT source_channel FROM media_request_votes WHERE request_id = ? AND lux_user_id = ?",
    )
    .bind(req_row.id)
    .bind(viewer.id.to_string())
    .fetch_one(hexgate.state().store.pool())
    .await?;
    assert_eq!(vote_channel, "lux_favorite");

    let wallet_after: i64 =
        sqlx::query_scalar("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(viewer.id.to_string())
            .fetch_one(hexgate.state().store.pool())
            .await?;
    assert_eq!(wallet_after, 50);

    // Playback state, detail banner, and /api/v1/favorites all reflect the favorite immediately.
    let pb_after: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}/playback"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pb_after["isFavorite"].as_bool(), Some(true));

    let detail_after: Value = client
        .get(format!("{base_url}/api/v1/items/{tv_vid}"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        detail_after["overview"]
            .as_str()
            .unwrap_or("")
            .contains("已求片")
    );
    assert_eq!(detail_after["userData"]["isFavorite"].as_bool(), Some(true));

    let fav_list: Value = client
        .get(format!("{base_url}/api/v1/favorites"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        fav_list["items"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|i| i["id"].as_str() == Some(&tv_vid)
                && i["isVirtual"].as_bool() == Some(true)))
    );

    // Unfavorite withdraws pending request and refunds granules.
    let unfav_resp = client
        .put(format!("{base_url}/api/v1/items/{tv_vid}/favorite"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .header("x-csrf-token", &viewer_csrf)
        .json(&json!({ "favorite": false }))
        .send()
        .await?;
    assert_eq!(unfav_resp.status(), StatusCode::NO_CONTENT);

    let wallet_refunded: i64 =
        sqlx::query_scalar("SELECT granules FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(viewer.id.to_string())
            .fetch_one(hexgate.state().store.pool())
            .await?;
    assert_eq!(wallet_refunded, 100);

    // 6. Admin favorites virtual movie -> auto-approved to subscribed.
    let admin_fav = client
        .put(format!("{base_url}/api/v1/items/{movie_vid}/favorite"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header("x-csrf-token", &admin_csrf)
        .json(&json!({ "favorite": true }))
        .send()
        .await?;
    assert_eq!(admin_fav.status(), StatusCode::NO_CONTENT);
    let movie_req = hexgate
        .state()
        .store
        .find_active_media_request("movie", 81001)
        .await?
        .ok_or("expected admin auto-approved movie request")?;
    assert_eq!(movie_req.status, "subscribed");

    let movie_detail: Value = client
        .get(format!("{base_url}/api/v1/items/{movie_vid}"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        movie_detail["overview"]
            .as_str()
            .unwrap_or("")
            .contains("已加入订阅")
    );

    // 7. View-only policy rejects viewer favorite with 403.
    hexgate
        .state()
        .store
        .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
            group_id: hexgate_db::DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned(),
            mode: "view_only".to_owned(),
            max_pending_requests: 5,
            max_requests_per_day: 5,
            max_requests_per_week: 20,
            granules_cost_movie: 0,
            granules_cost_series: 0,
            default_rule_set_id: None,
            updated_at: String::new(),
        })
        .await?;
    let forbidden_fav = client
        .put(format!("{base_url}/api/v1/items/{tv_vid}/favorite"))
        .header(reqwest::header::COOKIE, &viewer_cookie)
        .header("x-csrf-token", &viewer_csrf)
        .json(&json!({ "favorite": true }))
        .send()
        .await?;
    assert_eq!(forbidden_fav.status(), StatusCode::FORBIDDEN);

    server.abort();
    state.shutdown_background_workers().await;
    Ok(())
}
