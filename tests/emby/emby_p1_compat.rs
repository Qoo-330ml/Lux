//! End-to-end tests for the zero-migration P1 Emby compatibility batch (Slices 1, 2, 3, 5):
//! - Slice 1: `GET`/`HEAD /Playback/BitrateTest`, `GET /System/Endpoint`,
//!   `GET /Branding/Configuration`, `GET /Branding/Css`, `GET /Branding/Css.css`
//! - Slice 2: `GET /Items/Latest`, `GET /Users/{Id}/Suggestions`,
//!   `GET /Movies/Recommendations`, `GET /Shows/Upcoming`
//! - Slice 3: `GET`/`POST /Users/{Id}/Items/{ItemId}/UserData`,
//!   `GET /Devices`, `GET /Devices/Info`, `DELETE /Devices`, `POST /Devices/Delete`,
//!   `POST /Sessions/{Id}/Message` (over live `/embywebsocket`)
//! - Slice 5: `GET /Localization/{Cultures,Countries,ParentalRatings,Options}`,
//!   `GET`/`HEAD /Items/{Id}/Subtitles/{Index}/Stream.{format}`,
//!   `GET`/`POST /Items/{Id}/RemoteSearch/Subtitles/{Key}`,
//!   `POST /Videos/{Id}/Subtitles`, `GET /FallbackFont/Fonts(/{Name})`

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use futures_util::StreamExt;
use luxd::{
    api::{AppState, app_with_state},
    application::{libraries::LibraryService, setup::SetupService, virtual_catalog::VirtualItemId},
    auth::{emby::EmbyAuthService, sessions::WebAuthService, users::UserStore},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::{StatusCode, header::AUTHORIZATION};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::test_http::emby_public_id;

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client")
}

async fn emby_login(
    client: &reqwest::Client,
    base_url: &str,
    username: &str,
    password: &str,
    device_id: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = client
        .post(format!("{base_url}/emby/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            format!(
                r#"Emby Client="P1CompatTest", Device="Mac", DeviceId="{device_id}", Version="1.0""#
            ),
        )
        .json(&json!({ "Username": username, "Pw": password }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    let token = body["AccessToken"]
        .as_str()
        .ok_or("missing access token")?
        .to_owned();
    let user_id = body["User"]["Id"]
        .as_str()
        .ok_or("missing user id")?
        .to_owned();
    Ok((token, user_id))
}

struct Fixture {
    base_url: String,
    ws_url: String,
    database: Database,
    client: reqwest::Client,
    admin_token: String,
    admin_id: String,
    viewer_token: String,
    viewer_id: String,
    other_viewer_token: String,
    other_viewer_id: String,
    public_movie_library_id: String,
    public_movie_root_id: String,
    private_movie_library_id: String,
    public_tv_library_id: String,
    private_tv_library_id: String,
    media_root: std::path::PathBuf,
    _server: AbortOnDrop,
    _temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let media_root = temp_dir.path().join("media");
        tokio::fs::create_dir_all(&media_root).await?;
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        setup
            .complete("Admin", "Administrator", "admin password")
            .await?;
        let users = UserStore::new(database.clone())?;
        let viewer = users
            .create_user("viewer", "Viewer", "viewer password", false)
            .await?;
        let other_viewer = users
            .create_user("other", "Other", "other password", false)
            .await?;

        let libraries = LibraryService::new(database.clone());
        let public_movies = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let private_movies = libraries
            .create_library("PrivateMovies", LibraryKind::Movie, false)
            .await?;
        let public_tv = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        let private_tv = libraries
            .create_library("PrivateShows", LibraryKind::Series, false)
            .await?;

        let movie_dir = media_root.join("movies");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let movie_root = libraries
            .add_root(public_movies.id, &movie_dir.to_string_lossy())
            .await?;

        for uid in [viewer.id, other_viewer.id] {
            sqlx::query(
                "INSERT INTO user_library_access (user_id, library_id, can_view)
                 VALUES (?, ?, 1), (?, ?, 0), (?, ?, 1), (?, ?, 0)",
            )
            .bind(uid.to_string())
            .bind(public_movies.id.to_string())
            .bind(uid.to_string())
            .bind(private_movies.id.to_string())
            .bind(uid.to_string())
            .bind(public_tv.id.to_string())
            .bind(uid.to_string())
            .bind(private_tv.id.to_string())
            .execute(database.pool())
            .await?;
            sqlx::query("UPDATE users SET library_access_mode = 'SELECTED' WHERE id = ?")
                .bind(uid.to_string())
                .execute(database.pool())
                .await?;
        }

        let state = AppState::ready(
            config,
            database.clone(),
            setup,
            WebAuthService::new(database.clone())?,
            EmbyAuthService::new(database.clone())?,
        );
        let app = app_with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let ws_url = format!("ws://{addr}");
        let server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        }));

        let client = test_client();
        let (admin_token, admin_id) = emby_login(
            &client,
            &base_url,
            "admin",
            "admin password",
            "p1-admin-dev",
        )
        .await?;
        let (viewer_token, viewer_id) = emby_login(
            &client,
            &base_url,
            "viewer",
            "viewer password",
            "p1-viewer-dev",
        )
        .await?;
        let (other_viewer_token, other_viewer_id) = emby_login(
            &client,
            &base_url,
            "other",
            "other password",
            "p1-other-dev",
        )
        .await?;

        Ok(Self {
            base_url,
            ws_url,
            database,
            client,
            admin_token,
            admin_id,
            viewer_token,
            viewer_id,
            other_viewer_token,
            other_viewer_id,
            public_movie_library_id: public_movies.id.to_string(),
            public_movie_root_id: movie_root.root.id.to_string(),
            private_movie_library_id: private_movies.id.to_string(),
            public_tv_library_id: public_tv.id.to_string(),
            private_tv_library_id: private_tv.id.to_string(),
            media_root,
            _server: server,
            _temp: temp_dir,
        })
    }

    async fn insert_movie(
        &self,
        library_id: &str,
        title: &str,
        rating: f64,
        added_at: i64,
        genre: Option<&str>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 rating, runtime_ticks, identification_status, identity_key,
                 has_available_source, added_at
             ) VALUES (?, ?, 'MOVIE', ?, ?, 2024, ?, 60000000000, 'LOCAL_CONFIRMED', ?, 1, ?)",
        )
        .bind(&id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .bind(rating)
        .bind(format!("p1-compat:{id}"))
        .bind(added_at)
        .execute(self.database.pool())
        .await?;
        if let Some(genre) = genre {
            sqlx::query(
                "INSERT INTO media_item_facets (item_id, kind, name, name_key)
                 VALUES (?, 'GENRE', ?, ?)",
            )
            .bind(&id)
            .bind(genre)
            .bind(genre.to_lowercase())
            .execute(self.database.pool())
            .await?;
        }
        Ok(id)
    }

    async fn insert_movie_with_local_file(
        &self,
        library_id: &str,
        title: &str,
        file_name: &str,
    ) -> Result<(String, String, std::path::PathBuf), Box<dyn std::error::Error>> {
        let item_id = self
            .insert_movie(library_id, title, 8.2, 1_735_000_100, Some("Drama"))
            .await?;
        let video_path = self.media_root.join("movies").join(file_name);
        tokio::fs::write(&video_path, b"fake video bytes").await?;
        let canonical = tokio::fs::canonicalize(&video_path).await?;
        let fs_entry_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES (?, ?, ?, 'FILE', 16, 1735000100, 'p1-compat', 0)",
        )
        .bind(&fs_entry_id)
        .bind(&self.public_movie_root_id)
        .bind(file_name)
        .execute(self.database.pool())
        .await?;
        let source_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, container, size, is_default,
                 probe_status
             ) VALUES (?, ?, 'LOCAL_FILE', ?, 'mkv', 16, 1, 'DONE')",
        )
        .bind(&source_id)
        .bind(&item_id)
        .bind(&fs_entry_id)
        .execute(self.database.pool())
        .await?;
        Ok((item_id, source_id, canonical))
    }

    async fn insert_show_with_episodes(
        &self,
        library_id: &str,
        show_title: &str,
        episodes: &[(&str, i64, &str)],
    ) -> Result<(String, Vec<String>), Box<dyn std::error::Error>> {
        let series_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 identity_key, has_available_source, added_at
             ) VALUES (?, ?, 'SERIES', ?, ?, 'LOCAL_CONFIRMED', ?, 1, 1735000000)",
        )
        .bind(&series_id)
        .bind(library_id)
        .bind(show_title)
        .bind(show_title.to_lowercase())
        .bind(format!("p1-compat:{series_id}"))
        .execute(self.database.pool())
        .await?;

        let season_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number,
                 title, sort_title, identification_status, identity_key,
                 has_available_source, added_at
             ) VALUES (?, ?, 'SEASON', ?, ?, 1, 'Season 1', 'season 1', 'LOCAL_CONFIRMED', ?, 1, 1735000001)",
        )
        .bind(&season_id)
        .bind(library_id)
        .bind(&series_id)
        .bind(&series_id)
        .bind(format!("p1-compat:{season_id}"))
        .execute(self.database.pool())
        .await?;

        let mut episode_ids = Vec::with_capacity(episodes.len());
        for (title, ep_num, premiere_date) in episodes {
            let ep_id = uuid::Uuid::now_v7().to_string();
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, premiere_date, identification_status,
                     identity_key, has_available_source, added_at
                 ) VALUES (?, ?, 'EPISODE', ?, ?, 1, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1, 1735000002)",
            )
            .bind(&ep_id)
            .bind(library_id)
            .bind(&season_id)
            .bind(&series_id)
            .bind(*ep_num)
            .bind(*title)
            .bind(title.to_lowercase())
            .bind(*premiere_date)
            .bind(format!("p1-compat:{ep_id}"))
            .execute(self.database.pool())
            .await?;
            episode_ids.push(ep_id);
        }
        Ok((series_id, episode_ids))
    }
}

#[tokio::test]
async fn slice1_bitrate_test_system_endpoint_and_branding() -> Result<(), Box<dyn std::error::Error>>
{
    let fx = Fixture::new().await?;

    // Branding endpoints are public (no token required).
    let brand_cfg = fx
        .client
        .get(format!("{}/emby/Branding/Configuration", fx.base_url))
        .send()
        .await?;
    assert_eq!(brand_cfg.status(), StatusCode::OK);
    let brand_json: Value = brand_cfg.json().await?;
    assert_eq!(brand_json["LoginDisclaimer"], "");
    assert_eq!(brand_json["CustomCss"], "");
    assert_eq!(brand_json["SplashscreenEnabled"], false);

    for css_path in ["/Branding/Css", "/emby/Branding/Css.css"] {
        let css = fx
            .client
            .get(format!("{}{css_path}", fx.base_url))
            .send()
            .await?;
        assert_eq!(css.status(), StatusCode::OK);
        assert!(
            css.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/css"))
        );
        assert!(css.text().await?.is_empty());
    }

    // BitrateTest requires authentication.
    let unauth = fx
        .client
        .get(format!("{}/emby/Playback/BitrateTest", fx.base_url))
        .send()
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Custom Size GET & HEAD.
    let bitrate_get = fx
        .client
        .get(format!(
            "{}/emby/Playback/BitrateTest?Size=4096",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(bitrate_get.status(), StatusCode::OK);
    assert_eq!(
        bitrate_get
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("4096")
    );
    let bytes = bitrate_get.bytes().await?;
    assert_eq!(bytes.len(), 4096);
    assert!(bytes.iter().all(|b| *b == 0x55));

    let bitrate_head = fx
        .client
        .head(format!("{}/Playback/BitrateTest?size=1024", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(bitrate_head.status(), StatusCode::OK);
    assert_eq!(
        bitrate_head
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("1024")
    );
    assert!(bitrate_head.bytes().await?.is_empty());

    // Out-of-bounds sizes return 400.
    for bad in ["0", "-10", "10000001"] {
        let resp = fx
            .client
            .get(format!(
                "{}/emby/Playback/BitrateTest?Size={bad}",
                fx.base_url
            ))
            .header("X-Emby-Token", &fx.viewer_token)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "Size={bad}");
    }

    // System/Endpoint requires auth, reports direct loopback as local+in-network, and resolves
    // trusted-proxy X-Forwarded-For consistently with Lux's access-IP resolver.
    let endpoint_unauth = fx
        .client
        .get(format!("{}/emby/System/Endpoint", fx.base_url))
        .send()
        .await?;
    assert_eq!(endpoint_unauth.status(), StatusCode::UNAUTHORIZED);

    let endpoint_local = fx
        .client
        .get(format!("{}/emby/System/Endpoint", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(endpoint_local.status(), StatusCode::OK);
    let endpoint_local_json: Value = endpoint_local.json().await?;
    assert_eq!(endpoint_local_json["IsLocal"], true);
    assert_eq!(endpoint_local_json["IsInNetwork"], true);

    let endpoint_forwarded_public = fx
        .client
        .get(format!("{}/emby/System/Endpoint", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .header("X-Forwarded-For", "8.8.8.8")
        .send()
        .await?;
    assert_eq!(endpoint_forwarded_public.status(), StatusCode::OK);
    let endpoint_public_json: Value = endpoint_forwarded_public.json().await?;
    assert_eq!(endpoint_public_json["IsLocal"], false);
    assert_eq!(endpoint_public_json["IsInNetwork"], false);

    Ok(())
}

#[tokio::test]
async fn slice2_latest_alias_suggestions_recommendations_and_upcoming()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;

    let m1 = fx
        .insert_movie(
            &fx.public_movie_library_id,
            "Public Alpha",
            8.8,
            1_735_000_200,
            Some("Sci-Fi"),
        )
        .await?;
    let m2 = fx
        .insert_movie(
            &fx.public_movie_library_id,
            "Public Beta",
            8.5,
            1_735_000_300,
            Some("Sci-Fi"),
        )
        .await?;
    let private_movie = fx
        .insert_movie(
            &fx.private_movie_library_id,
            "Secret Movie",
            9.9,
            1_735_000_999,
            Some("Sci-Fi"),
        )
        .await?;

    // Mark m1 as favorite for viewer so Movies/Recommendations has a clear seed.
    let fav_resp = fx
        .client
        .post(format!(
            "{}/emby/Users/{}/FavoriteItems/{}",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&m1)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(fav_resp.status(), StatusCode::OK);

    // 1. GET /Items/Latest alias respects library ACL and rejects cross-user for non-admin.
    let latest_resp = fx
        .client
        .get(format!("{}/emby/Items/Latest", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(latest_resp.status(), StatusCode::OK);
    let latest_items: Vec<Value> = latest_resp.json().await?;
    let latest_ids: Vec<&str> = latest_items
        .iter()
        .filter_map(|item| item["Id"].as_str())
        .collect();
    assert!(latest_ids.contains(&emby_public_id(&m1).as_str()));
    assert!(latest_ids.contains(&emby_public_id(&m2).as_str()));
    assert!(!latest_ids.contains(&emby_public_id(&private_movie).as_str()));

    let cross_latest = fx
        .client
        .get(format!(
            "{}/emby/Items/Latest?UserId={}",
            fx.base_url, fx.admin_id
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(cross_latest.status(), StatusCode::FORBIDDEN);

    // 2. GET /Users/{user_id}/Suggestions returns public movies, never leaks private library.
    let sugg_resp = fx
        .client
        .get(format!(
            "{}/emby/Users/{}/Suggestions?Type=Movie&Limit=5",
            fx.base_url, fx.viewer_id
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(sugg_resp.status(), StatusCode::OK);
    let sugg_json: Value = sugg_resp.json().await?;
    let sugg_items = sugg_json["Items"].as_array().ok_or("missing Items")?;
    assert!(!sugg_items.is_empty());
    let sugg_ids: Vec<&str> = sugg_items
        .iter()
        .filter_map(|item| item["Id"].as_str())
        .collect();
    assert!(!sugg_ids.contains(&emby_public_id(&private_movie).as_str()));

    // Unsupported MediaType=Audio returns empty page gracefully.
    let audio_sugg = fx
        .client
        .get(format!(
            "{}/emby/Users/{}/Suggestions?MediaType=Audio",
            fx.base_url, fx.viewer_id
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(audio_sugg.status(), StatusCode::OK);
    let audio_json: Value = audio_sugg.json().await?;
    assert_eq!(audio_json["TotalRecordCount"], 0);

    // 3. GET /Movies/Recommendations returns bare array of RecommendationDto with ACL.
    let rec_resp = fx
        .client
        .get(format!(
            "{}/emby/Movies/Recommendations?CategoryLimit=3&ItemLimit=5",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(rec_resp.status(), StatusCode::OK);
    let recs: Vec<Value> = rec_resp.json().await?;
    assert!(!recs.is_empty());
    assert_eq!(recs[0]["BaselineItemName"], "Public Alpha");
    assert_eq!(recs[0]["RecommendationType"], "SimilarToLikedItem");
    let rec_items = recs[0]["Items"].as_array().ok_or("missing rec Items")?;
    let rec_ids: Vec<&str> = rec_items
        .iter()
        .filter_map(|item| item["Id"].as_str())
        .collect();
    assert!(rec_ids.contains(&emby_public_id(&m2).as_str()));
    assert!(!rec_ids.contains(&emby_public_id(&private_movie).as_str()));

    // Private ParentId is denied for viewer.
    let private_rec = fx
        .client
        .get(format!(
            "{}/emby/Movies/Recommendations?ParentId={}",
            fx.base_url,
            emby_public_id(&fx.private_movie_library_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(private_rec.status(), StatusCode::NOT_FOUND);

    // 4. GET /Shows/Upcoming returns only unplayed future episodes ordered soonest-first.
    let (_pub_show, pub_eps) = fx
        .insert_show_with_episodes(
            &fx.public_tv_library_id,
            "Future Show",
            &[
                ("Past Episode", 1, "2020-01-01"),
                ("Later Future", 2, "2099-06-15"),
                ("Soonest Future", 3, "2099-01-10"),
                ("Played Future", 4, "2099-02-01"),
            ],
        )
        .await?;
    let (_priv_show, priv_eps) = fx
        .insert_show_with_episodes(
            &fx.private_tv_library_id,
            "Secret Show",
            &[("Secret Future", 1, "2099-01-05")],
        )
        .await?;

    // Mark "Played Future" as played for viewer.
    let mark_played = fx
        .client
        .post(format!(
            "{}/emby/Users/{}/PlayedItems/{}",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&pub_eps[3])
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(mark_played.status(), StatusCode::OK);

    let upcoming_resp = fx
        .client
        .get(format!("{}/emby/Shows/Upcoming", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(upcoming_resp.status(), StatusCode::OK);
    let upcoming: Value = upcoming_resp.json().await?;
    assert_eq!(upcoming["TotalRecordCount"], 2);
    let upcoming_items = upcoming["Items"]
        .as_array()
        .ok_or("missing upcoming Items")?;
    assert_eq!(upcoming_items[0]["Id"], emby_public_id(&pub_eps[2]));
    assert_eq!(upcoming_items[1]["Id"], emby_public_id(&pub_eps[1]));
    let upcoming_ids: Vec<&str> = upcoming_items
        .iter()
        .filter_map(|i| i["Id"].as_str())
        .collect();
    assert!(!upcoming_ids.contains(&emby_public_id(&priv_eps[0]).as_str()));

    Ok(())
}

#[tokio::test]
async fn slice3_userdata_devices_and_session_message() -> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;
    let movie_id = fx
        .insert_movie(
            &fx.public_movie_library_id,
            "State Test Movie",
            8.0,
            1_735_000_000,
            None,
        )
        .await?;
    let private_movie_id = fx
        .insert_movie(
            &fx.private_movie_library_id,
            "Private State Movie",
            8.0,
            1_735_000_000,
            None,
        )
        .await?;

    // 1. Generic UserData GET + POST roundtrip.
    let get_initial = fx
        .client
        .get(format!(
            "{}/emby/Users/{}/Items/{}/UserData",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&movie_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(get_initial.status(), StatusCode::OK);
    let initial_json: Value = get_initial.json().await?;
    assert_eq!(initial_json["Played"], false);
    assert_eq!(initial_json["IsFavorite"], false);
    assert_eq!(initial_json["PlaybackPositionTicks"], 0);

    let post_update = fx
        .client
        .post(format!(
            "{}/emby/Users/{}/Items/{}/UserData",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&movie_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .json(&json!({
            "Played": true,
            "IsFavorite": true,
            "PlaybackPositionTicks": 1234560000i64,
            "PlayCount": 3,
            "LastPlayedDate": "2026-05-01T12:30:00Z",
            "HideFromResume": true
        }))
        .send()
        .await?;
    assert_eq!(post_update.status(), StatusCode::OK);
    let updated: Value = post_update.json().await?;
    assert_eq!(updated["Played"], true);
    assert_eq!(updated["IsFavorite"], true);
    assert_eq!(updated["PlaybackPositionTicks"], 1234560000i64);
    assert_eq!(updated["PlayCount"], 3);
    assert_eq!(updated["HideFromResume"], true);
    assert_eq!(updated["LastPlayedDate"], "2026-05-01T12:30:00.0000000Z");

    // Cross-user non-admin -> 403; private item -> 404; negative ticks -> 400; VirtualItemId -> 422.
    let cross_user = fx
        .client
        .get(format!(
            "{}/emby/Users/{}/Items/{}/UserData",
            fx.base_url,
            fx.other_viewer_id,
            emby_public_id(&movie_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(cross_user.status(), StatusCode::FORBIDDEN);

    let private_get = fx
        .client
        .get(format!(
            "{}/emby/Users/{}/Items/{}/UserData",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&private_movie_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(private_get.status(), StatusCode::NOT_FOUND);

    let negative_ticks = fx
        .client
        .post(format!(
            "{}/emby/Users/{}/Items/{}/UserData",
            fx.base_url,
            fx.viewer_id,
            emby_public_id(&movie_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .json(&json!({ "PlaybackPositionTicks": -5 }))
        .send()
        .await?;
    assert_eq!(negative_ticks.status(), StatusCode::BAD_REQUEST);

    let virtual_id = VirtualItemId::tmdb_movie(99887)
        .ok_or("virtual id")?
        .to_emby_id();
    let virtual_played = fx
        .client
        .post(format!(
            "{}/emby/Users/{}/Items/{virtual_id}/UserData",
            fx.base_url, fx.viewer_id
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .json(&json!({ "Played": true }))
        .send()
        .await?;
    assert_eq!(virtual_played.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Devices (admin-only): list, info, delete + immediate token revocation.
    let non_admin_devices = fx
        .client
        .get(format!("{}/emby/Devices", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(non_admin_devices.status(), StatusCode::FORBIDDEN);

    let admin_devices = fx
        .client
        .get(format!("{}/emby/Devices", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(admin_devices.status(), StatusCode::OK);
    let devices_json: Value = admin_devices.json().await?;
    let device_items = devices_json["Items"]
        .as_array()
        .ok_or("missing device Items")?;
    assert!(
        device_items
            .iter()
            .any(|dev| dev["Id"] == "p1-other-dev" && dev["AppName"] == "P1CompatTest")
    );

    let info_resp = fx
        .client
        .get(format!("{}/emby/Devices/Info?Id=p1-other-dev", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(info_resp.status(), StatusCode::OK);
    let info_json: Value = info_resp.json().await?;
    assert_eq!(info_json["Id"], "p1-other-dev");
    assert_eq!(info_json["LastUserId"], fx.other_viewer_id);

    // Delete other_viewer's device -> 204 and its token is immediately revoked (401).
    let del_resp = fx
        .client
        .delete(format!("{}/emby/Devices?Id=p1-other-dev", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    let after_revoke = fx
        .client
        .get(format!("{}/emby/Users/Me", fx.base_url))
        .header("X-Emby-Token", &fx.other_viewer_token)
        .send()
        .await?;
    assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);

    let del_again = fx
        .client
        .post(format!(
            "{}/emby/Devices/Delete?Id=p1-other-dev",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(del_again.status(), StatusCode::NOT_FOUND);

    // 3. POST /Sessions/{id}/Message: non-admin 403, disconnected 204, live WS GeneralCommand.
    let non_admin_msg = fx
        .client
        .post(format!(
            "{}/emby/Sessions/p1-viewer-dev/Message",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .json(&json!({ "Header": "Hi", "Text": "Hello" }))
        .send()
        .await?;
    assert_eq!(non_admin_msg.status(), StatusCode::FORBIDDEN);

    let disconnected_msg = fx
        .client
        .post(format!(
            "{}/emby/Sessions/no-such-device/Message",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .json(&json!({ "Header": "Notice", "Text": "Offline check" }))
        .send()
        .await?;
    assert_eq!(disconnected_msg.status(), StatusCode::NO_CONTENT);

    // Open a real WebSocket as viewer with deviceId=p1-viewer-dev.
    let ws_endpoint = format!(
        "{}/embywebsocket?api_key={}&deviceId=p1-viewer-dev",
        fx.ws_url, fx.viewer_token
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_endpoint).await?;

    let send_msg = fx
        .client
        .post(format!(
            "{}/emby/Sessions/p1-viewer-dev/Message",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .json(&json!({
            "Header": "Server Maintenance",
            "Text": "Restarting in 5 minutes",
            "TimeoutMs": 5000
        }))
        .send()
        .await?;
    assert_eq!(send_msg.status(), StatusCode::NO_CONTENT);

    let incoming = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
        .await?
        .ok_or("websocket closed unexpectedly")??;
    let WsMessage::Text(text) = incoming else {
        panic!("expected text websocket frame, got {incoming:?}");
    };
    let frame: Value = serde_json::from_str(&text)?;
    assert_eq!(frame["MessageType"], "GeneralCommand");
    assert_eq!(frame["Data"]["Name"], "DisplayMessage");
    assert_eq!(frame["Data"]["Arguments"]["Header"], "Server Maintenance");
    assert_eq!(
        frame["Data"]["Arguments"]["Text"],
        "Restarting in 5 minutes"
    );
    assert_eq!(frame["Data"]["Arguments"]["TimeoutMs"], "5000");

    Ok(())
}

#[tokio::test]
async fn slice5_localization_subtitles_upload_remote_and_fallback_fonts()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;
    let (item_id, _source_id, video_path) = fx
        .insert_movie_with_local_file(&fx.public_movie_library_id, "Subtitled Film", "film.mkv")
        .await?;

    // 1. Localization endpoints (auth required, non-empty static tables).
    for path in [
        "/emby/Localization/Cultures",
        "/emby/Localization/Countries",
        "/emby/Localization/ParentalRatings",
        "/emby/Localization/Options",
    ] {
        let unauth = fx
            .client
            .get(format!("{}{path}", fx.base_url))
            .send()
            .await?;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{path}");

        let ok = fx
            .client
            .get(format!("{}{path}", fx.base_url))
            .header("X-Emby-Token", &fx.viewer_token)
            .send()
            .await?;
        assert_eq!(ok.status(), StatusCode::OK, "{path}");
        let items: Vec<Value> = ok.json().await?;
        assert!(!items.is_empty(), "{path} should be non-empty");
    }

    // 2. FallbackFont/Fonts returns [] and FallbackFont/Fonts/{name} returns 404.
    let fonts = fx
        .client
        .get(format!("{}/emby/FallbackFont/Fonts", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(fonts.status(), StatusCode::OK);
    let fonts_json: Vec<Value> = fonts.json().await?;
    assert!(fonts_json.is_empty());

    let font_file = fx
        .client
        .get(format!("{}/emby/FallbackFont/Fonts/Arial.ttf", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(font_file.status(), StatusCode::NOT_FOUND);

    // 3. RemoteSearch/Subtitles: non-admin 403, admin returns [] when no subtitle plugin enabled.
    let non_admin_remote = fx
        .client
        .get(format!(
            "{}/emby/Items/{}/RemoteSearch/Subtitles/chi",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(non_admin_remote.status(), StatusCode::FORBIDDEN);

    let admin_remote = fx
        .client
        .get(format!(
            "{}/emby/Items/{}/RemoteSearch/Subtitles/chi",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(admin_remote.status(), StatusCode::OK);
    let remote_list: Vec<Value> = admin_remote.json().await?;
    assert!(remote_list.is_empty());

    let bad_download_id = fx
        .client
        .post(format!(
            "{}/emby/Items/{}/RemoteSearch/Subtitles/not-valid-base64!!!",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(bad_download_id.status(), StatusCode::BAD_REQUEST);

    // 4. POST /Videos/{id}/Subtitles (admin-only Base64 upload -> sidecar inside library root).
    let srt_body = "1\n00:00:01,000 --> 00:00:03,000\nHello Lux Subtitle\n";
    let encoded_srt = BASE64_STANDARD.encode(srt_body.as_bytes());

    let non_admin_upload = fx
        .client
        .post(format!(
            "{}/emby/Videos/{}/Subtitles",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .json(&json!({
            "Language": "zh",
            "Format": "srt",
            "IsForced": false,
            "Data": encoded_srt
        }))
        .send()
        .await?;
    assert_eq!(non_admin_upload.status(), StatusCode::FORBIDDEN);

    let upload_ok = fx
        .client
        .post(format!(
            "{}/emby/Videos/{}/Subtitles",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .json(&json!({
            "Language": "zh",
            "Format": "srt",
            "IsForced": false,
            "Data": encoded_srt
        }))
        .send()
        .await?;
    assert_eq!(upload_ok.status(), StatusCode::NO_CONTENT);

    let expected_sidecar = video_path.with_file_name("film.zh.srt");
    assert!(
        tokio::fs::try_exists(&expected_sidecar).await?,
        "sidecar subtitle file should be written next to media file"
    );

    // Lookup stream index created in DB and fetch via GET & HEAD /Items/{id}/Subtitles/{idx}/Stream.srt.
    let stream_index: i64 = sqlx::query_scalar(
        "SELECT stream_index FROM media_streams
         WHERE media_source_id IN (SELECT id FROM media_sources WHERE item_id = ?)
           AND stream_type = 'SUBTITLE'
         LIMIT 1",
    )
    .bind(&item_id)
    .fetch_one(fx.database.pool())
    .await?;

    let sub_get = fx
        .client
        .get(format!(
            "{}/emby/Items/{}/Subtitles/{stream_index}/Stream.srt",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(sub_get.status(), StatusCode::OK);
    assert_eq!(sub_get.text().await?, srt_body);

    let sub_head = fx
        .client
        .head(format!(
            "{}/Items/{}/Subtitles/{stream_index}/Stream.srt",
            fx.base_url,
            emby_public_id(&item_id)
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(sub_head.status(), StatusCode::OK);
    assert!(sub_head.bytes().await?.is_empty());

    Ok(())
}
