//! End-to-end tests for the P0 Emby compatibility slices (Slices 1–5):
//! - Slice 1: `POST /Sessions/Capabilities(/Full)`, `POST /Sessions/Playing/Ping`,
//!   `DELETE /Videos/ActiveEncodings`, `POST /Videos/ActiveEncodings/Delete`
//! - Slice 2: `SpecialFeatures`, `LocalTrailers`, `Intros`, `AdditionalParts`,
//!   `ThemeMedia`, `ThemeSongs`, `ThemeVideos`
//! - Slice 3: `GET /Items/Filters`, `GET /Items/Filters2`, `GET /Items/Prefixes`
//! - Slice 4: `GET /Items/{Id}/Images`
//! - Slice 5: `POST /Users/{Id}/Configuration`, `GET /Users/{Id}/GroupingOptions`,
//!   persistent `GET`/`POST /DisplayPreferences/{Id}`

use crate::test_http::emby_public_id;
use luxd::{
    api::{AppState, app_with_state},
    application::{
        libraries::LibraryService, scanner::ScanJobService, setup::SetupService,
        virtual_catalog::VirtualItemId,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService, users::UserStore},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::{StatusCode, header::AUTHORIZATION};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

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
                r#"Emby Client="P0CompatTest", Device="Mac", DeviceId="{device_id}", Version="1.0""#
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
    database: Database,
    client: reqwest::Client,
    admin_token: String,
    admin_id: String,
    viewer_token: String,
    viewer_id: String,
    other_viewer_token: String,
    public_library_id: String,
    private_library_id: String,
    _server: AbortOnDrop,
    _temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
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
        let public_library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let private_library = libraries
            .create_library("Private", LibraryKind::Movie, false)
            .await?;

        for uid in [viewer.id, other_viewer.id] {
            sqlx::query(
                "INSERT INTO user_library_access (user_id, library_id, can_view)
                 VALUES (?, ?, 1), (?, ?, 0)",
            )
            .bind(uid.to_string())
            .bind(public_library.id.to_string())
            .bind(uid.to_string())
            .bind(private_library.id.to_string())
            .execute(database.pool())
            .await?;
            sqlx::query("UPDATE users SET library_access_mode = 'SELECTED' WHERE id = ?")
                .bind(uid.to_string())
                .execute(database.pool())
                .await?;
        }

        let app = app_with_state(AppState::ready(
            config,
            database.clone(),
            setup,
            WebAuthService::new(database.clone())?,
            EmbyAuthService::new(database.clone())?,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));
        let base_url = format!("http://{address}");
        let client = test_client();
        let (admin_token, admin_id) =
            emby_login(&client, &base_url, "Admin", "admin password", "dev-admin").await?;
        let (viewer_token, viewer_id) = emby_login(
            &client,
            &base_url,
            "viewer",
            "viewer password",
            "dev-viewer",
        )
        .await?;
        let (other_viewer_token, _) =
            emby_login(&client, &base_url, "other", "other password", "dev-other").await?;

        Ok(Self {
            base_url,
            database,
            client,
            admin_token,
            admin_id,
            viewer_token,
            viewer_id,
            other_viewer_token,
            public_library_id: public_library.id.to_string(),
            private_library_id: private_library.id.to_string(),
            _server: server,
            _temp: temp_dir,
        })
    }
}

async fn insert_movie(
    database: &Database,
    library_id: &str,
    title: &str,
    sort_title: &str,
    production_year: Option<i64>,
) -> Result<String, sqlx::Error> {
    let id = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items
         (id, library_id, item_type, title, sort_title, production_year,
          identification_status, identity_key, has_available_source)
         VALUES (?, ?, 'MOVIE', ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
    )
    .bind(&id)
    .bind(library_id)
    .bind(title)
    .bind(sort_title)
    .bind(production_year)
    .bind(format!("p0-compat:{id}"))
    .execute(database.pool())
    .await?;
    Ok(id)
}

#[tokio::test]
async fn slice1_capabilities_ping_and_active_encodings() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let base = &fixture.base_url;

    // 1. POST /Sessions/Capabilities (query-only) & /Sessions/Capabilities/Full (JSON body)
    let caps_query = fixture
        .client
        .post(format!(
            "{base}/Sessions/Capabilities?PlayableMediaTypes=Video&SupportsMediaControl=true&api_key={}",
            fixture.viewer_token
        ))
        .header(
            AUTHORIZATION,
            r#"Emby Client="Infuse", Device="AppleTV", DeviceId="dev-viewer", Version="8.0""#,
        )
        .send()
        .await?;
    assert_eq!(caps_query.status(), StatusCode::NO_CONTENT);

    let caps_full = fixture
        .client
        .post(format!(
            "{base}/emby/Sessions/Capabilities/Full?api_key={}",
            fixture.viewer_token
        ))
        .header(
            AUTHORIZATION,
            r#"Emby Client="Infuse", Device="AppleTV", DeviceId="dev-viewer", Version="8.0""#,
        )
        .json(&json!({
            "PlayableMediaTypes": ["Video", "Audio"],
            "SupportedCommands": ["DisplayMessage"],
            "SupportsMediaControl": true,
            "SupportsPersistentIdentifier": true,
        }))
        .send()
        .await?;
    assert_eq!(caps_full.status(), StatusCode::NO_CONTENT);

    let caps_bad_json = fixture
        .client
        .post(format!(
            "{base}/emby/Sessions/Capabilities/Full?api_key={}",
            fixture.viewer_token
        ))
        .header("content-type", "application/json")
        .body("not valid json")
        .send()
        .await?;
    assert_eq!(caps_bad_json.status(), StatusCode::BAD_REQUEST);

    let caps_non_object = fixture
        .client
        .post(format!(
            "{base}/emby/Sessions/Capabilities/Full?api_key={}",
            fixture.viewer_token
        ))
        .json(&json!(["Video"]))
        .send()
        .await?;
    assert_eq!(caps_non_object.status(), StatusCode::BAD_REQUEST);

    // 2. POST /Sessions/Playing/Ping (query, body, empty, and mixed-case /emby)
    for (url, body) in [
        (
            format!(
                "{base}/Sessions/Playing/Ping?PlaySessionId=nonexistent&api_key={}",
                fixture.viewer_token
            ),
            None,
        ),
        (
            format!(
                "{base}/eMbY/sEsSiOnS/pLaYiNg/pInG?api_key={}",
                fixture.viewer_token
            ),
            Some(json!({ "PlaySessionId": "nonexistent" })),
        ),
    ] {
        let mut req = fixture.client.post(url);
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        let resp = req.send().await?;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // 3. DELETE /Videos/ActiveEncodings & POST /Videos/ActiveEncodings/Delete
    // Ensure unmatched-video-path middleware allows both endpoints (204 when no active session).
    let idle_delete = fixture
        .client
        .delete(format!(
            "{base}/Videos/ActiveEncodings?DeviceId=dev-viewer&PlaySessionId=missing&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(idle_delete.status(), StatusCode::NO_CONTENT);

    let idle_post = fixture
        .client
        .post(format!(
            "{base}/eMbY/vIdEoS/aCtIvEeNcOdInGs/dElEtE?DeviceId=dev-viewer&PlaySessionId=missing&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(idle_post.status(), StatusCode::NO_CONTENT);

    // Seed active SERVER_HLS web_playback_sessions owned by viewer to verify Ping heartbeat,
    // cross-user isolation, owner stop, and admin stop.
    let movie_id = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "Encoding Movie",
        "encoding movie",
        Some(2024),
    )
    .await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let sid_viewer = uuid::Uuid::now_v7().to_string();
    let sid_admin = uuid::Uuid::now_v7().to_string();
    for sid in [&sid_viewer, &sid_admin] {
        sqlx::query(
            "INSERT INTO web_playback_sessions
             (id, user_id, item_id, media_source_id, play_session_id,
              tier, plan, state, expires_at, last_heartbeat_at)
             VALUES (?, ?, ?, NULL, ?, 1, 'SERVER_HLS', 'ACTIVE', ?, ?)",
        )
        .bind(sid)
        .bind(&fixture.viewer_id)
        .bind(&movie_id)
        .bind(format!("lux-emby:{sid}"))
        .bind(now + 60)
        .bind(now - 60)
        .execute(fixture.database.pool())
        .await?;
    }

    // POST /Sessions/Playing/Ping refreshes the owner's active HLS session heartbeat.
    let ping_refresh = fixture
        .client
        .post(format!(
            "{base}/emby/Sessions/Playing/Ping?PlaySessionId=lux-emby:{sid_viewer}&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(ping_refresh.status(), StatusCode::NO_CONTENT);
    let refreshed_heartbeat: i64 =
        sqlx::query_scalar("SELECT last_heartbeat_at FROM web_playback_sessions WHERE id = ?")
            .bind(&sid_viewer)
            .fetch_one(fixture.database.pool())
            .await?;
    assert!(refreshed_heartbeat >= now);

    // Another non-admin calling DELETE /Videos/ActiveEncodings cannot stop viewer's encoding
    // (returns idempotent 204 without leaking existence, leaving viewer's session ACTIVE).
    let cross_user = fixture
        .client
        .delete(format!(
            "{base}/emby/Videos/ActiveEncodings?PlaySessionId=lux-emby:{sid_viewer}&api_key={}",
            fixture.other_viewer_token
        ))
        .send()
        .await?;
    assert_eq!(cross_user.status(), StatusCode::NO_CONTENT);
    let still_active: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = ?")
            .bind(&sid_viewer)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(still_active, "ACTIVE");

    // Viewer can stop their own active encoding via DELETE /Videos/ActiveEncodings.
    let owner_stop = fixture
        .client
        .delete(format!(
            "{base}/Videos/ActiveEncodings?PlaySessionId=lux-emby:{sid_viewer}&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(owner_stop.status(), StatusCode::NO_CONTENT);
    let stopped_status: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = ?")
            .bind(&sid_viewer)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(stopped_status, "STOPPED");

    // Admin can stop viewer's active encoding via POST /emby/Videos/ActiveEncodings/Delete.
    let admin_stop = fixture
        .client
        .post(format!(
            "{base}/emby/Videos/ActiveEncodings/Delete?PlaySessionId=lux-emby:{sid_admin}&api_key={}",
            fixture.admin_token
        ))
        .send()
        .await?;
    assert_eq!(admin_stop.status(), StatusCode::NO_CONTENT);
    let admin_stopped_status: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = ?")
            .bind(&sid_admin)
            .fetch_one(fixture.database.pool())
            .await?;
    assert_eq!(admin_stopped_status, "STOPPED");

    Ok(())
}

#[tokio::test]
async fn slice2_detail_auxiliary_endpoints_acl_and_virtual_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let base = &fixture.base_url;

    let visible_id = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "Visible Movie",
        "visible movie",
        Some(2023),
    )
    .await?;
    let hidden_id = insert_movie(
        &fixture.database,
        &fixture.private_library_id,
        "Hidden Movie",
        "hidden movie",
        Some(2023),
    )
    .await?;
    let public_visible = emby_public_id(&visible_id);
    let public_hidden = emby_public_id(&hidden_id);
    let virtual_id = VirtualItemId::tmdb_movie(81001)
        .ok_or("virtual movie id")?
        .to_emby_id();

    // Visible movie: bare arrays for SpecialFeatures & LocalTrailers.
    for suffix in ["SpecialFeatures", "LocalTrailers"] {
        let resp = fixture
            .client
            .get(format!(
                "{base}/emby/Users/{}/Items/{public_visible}/{suffix}?api_key={}",
                fixture.viewer_id, fixture.viewer_token
            ))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "{suffix} should succeed");
        let body: Value = resp.json().await?;
        assert_eq!(body, json!([]));
    }

    // Visible movie: paged envelopes for Intros & AdditionalParts.
    for path in [
        format!(
            "/emby/Users/{}/Items/{public_visible}/Intros",
            fixture.viewer_id
        ),
        format!("/emby/Videos/{public_visible}/AdditionalParts"),
    ] {
        let resp = fixture
            .client
            .get(format!("{base}{path}?api_key={}", fixture.viewer_token))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "{path} should succeed");
        let body: Value = resp.json().await?;
        assert_eq!(
            body,
            json!({ "Items": [], "TotalRecordCount": 0, "StartIndex": 0 })
        );
    }

    // Visible movie: ThemeSongs, ThemeVideos, ThemeMedia.
    for suffix in ["ThemeSongs", "ThemeVideos"] {
        let resp = fixture
            .client
            .get(format!(
                "{base}/emby/Items/{public_visible}/{suffix}?api_key={}",
                fixture.viewer_token
            ))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await?;
        assert_eq!(
            body,
            json!({
                "Items": [],
                "TotalRecordCount": 0,
                "StartIndex": 0,
                "OwnerId": public_visible,
            })
        );
    }

    let theme_media = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{public_visible}/ThemeMedia?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(theme_media.status(), StatusCode::OK);
    let theme_media_body: Value = theme_media.json().await?;
    for key in [
        "ThemeVideosResult",
        "ThemeSongsResult",
        "SoundtrackSongsResult",
    ] {
        assert_eq!(
            theme_media_body[key],
            json!({
                "Items": [],
                "TotalRecordCount": 0,
                "StartIndex": 0,
                "OwnerId": public_visible,
            })
        );
    }

    // ACL: viewer gets 404 on hidden library item across all 7 endpoints.
    let hidden_paths = [
        format!(
            "/emby/Users/{}/Items/{public_hidden}/SpecialFeatures",
            fixture.viewer_id
        ),
        format!(
            "/emby/Users/{}/Items/{public_hidden}/LocalTrailers",
            fixture.viewer_id
        ),
        format!(
            "/emby/Users/{}/Items/{public_hidden}/Intros",
            fixture.viewer_id
        ),
        format!("/emby/Videos/{public_hidden}/AdditionalParts"),
        format!("/emby/Items/{public_hidden}/ThemeSongs"),
        format!("/emby/Items/{public_hidden}/ThemeVideos"),
        format!("/emby/Items/{public_hidden}/ThemeMedia"),
    ];
    for path in hidden_paths {
        let resp = fixture
            .client
            .get(format!("{base}{path}?api_key={}", fixture.viewer_token))
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "hidden item should 404 on {path}"
        );
    }

    // Cross-user access on user-scoped auxiliary routes is forbidden for non-admin.
    let cross_user = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}/Items/{public_visible}/SpecialFeatures?api_key={}",
            fixture.admin_id, fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(cross_user.status(), StatusCode::FORBIDDEN);

    // Virtual item ID returns clean empty 200 shapes without touching media_items.
    let virtual_sf = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}/Items/{virtual_id}/SpecialFeatures?api_key={}",
            fixture.viewer_id, fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(virtual_sf.status(), StatusCode::OK);
    assert_eq!(virtual_sf.json::<Value>().await?, json!([]));

    let virtual_tm = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{virtual_id}/ThemeMedia?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(virtual_tm.status(), StatusCode::OK);
    assert_eq!(
        virtual_tm.json::<Value>().await?["ThemeSongsResult"]["OwnerId"],
        json!(virtual_id)
    );

    Ok(())
}

#[tokio::test]
async fn slice3_filters_filters2_and_prefixes() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let base = &fixture.base_url;

    let m_num = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "99 Ways",
        "99 ways",
        Some(2020),
    )
    .await?;
    let m_alpha = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "Alpha",
        "alpha",
        Some(2024),
    )
    .await?;
    let m_beta = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "beta",
        "beta",
        Some(2024),
    )
    .await?;
    let m_cjk = insert_movie(
        &fixture.database,
        &fixture.public_library_id,
        "星际穿越",
        "星际穿越",
        Some(2014),
    )
    .await?;
    let m_secret = insert_movie(
        &fixture.database,
        &fixture.private_library_id,
        "Secret",
        "secret",
        Some(1999),
    )
    .await?;

    // Seed genres, tags, and official ratings.
    for (item_id, kind, key, name) in [
        (&m_alpha, "GENRE", "sci-fi", "Sci-Fi"),
        (&m_beta, "GENRE", "drama", "Drama"),
        (&m_secret, "GENRE", "horror", "Horror"),
        (&m_alpha, "TAG", "cyberpunk", "Cyberpunk"),
        (&m_beta, "TAG", "cyberpunk", "cyberpunk"),
        (&m_secret, "TAG", "hiddentag", "HiddenTag"),
    ] {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name) VALUES (?, ?, ?, ?)",
        )
        .bind(item_id)
        .bind(kind)
        .bind(key)
        .bind(name)
        .execute(fixture.database.pool())
        .await?;
    }
    for (item_id, rating) in [
        (&m_alpha, "PG-13"),
        (&m_beta, "R"),
        (&m_num, "PG-13"),
        (&m_cjk, "PG-13"),
        (&m_secret, "NC-17"),
    ] {
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code) VALUES (?, ?)",
        )
        .bind(item_id)
        .bind(rating)
        .execute(fixture.database.pool())
        .await?;
    }

    // 1. GET /emby/Items/Filters as viewer (no leakage from private library).
    let filters_viewer: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/Filters?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(filters_viewer["Genres"], json!(["Drama", "Sci-Fi"]));
    assert_eq!(filters_viewer["OfficialRatings"], json!(["PG-13", "R"]));
    assert_eq!(filters_viewer["Years"], json!([2024, 2020, 2014]));
    let viewer_tags = filters_viewer["Tags"]
        .as_array()
        .ok_or("Tags should be array")?;
    assert_eq!(viewer_tags.len(), 1);
    assert_eq!(
        viewer_tags[0].as_str().map(str::to_ascii_lowercase),
        Some("cyberpunk".to_owned())
    );

    // 2. GET /emby/Items/Filters2 matches /emby/Genres IDs.
    let genres_resp: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Genres?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let expected_genre_pairs: Vec<Value> = genres_resp["Items"]
        .as_array()
        .ok_or("Genres Items")?
        .iter()
        .map(|item| json!({ "Name": item["Name"], "Id": item["Id"] }))
        .collect();

    let filters2_viewer: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/Filters2?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        filters2_viewer["Genres"],
        Value::Array(expected_genre_pairs)
    );
    assert_eq!(filters2_viewer["OfficialRatings"], json!(["PG-13", "R"]));
    assert_eq!(filters2_viewer["Years"], json!([2024, 2020, 2014]));

    // 3. Admin sees private library filters too.
    let filters_admin: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/Filters?api_key={}",
            fixture.admin_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        filters_admin["Genres"],
        json!(["Drama", "Horror", "Sci-Fi"])
    );
    assert_eq!(
        filters_admin["OfficialRatings"],
        json!(["NC-17", "PG-13", "R"])
    );
    assert_eq!(filters_admin["Years"], json!([2024, 2020, 2014, 1999]));

    // 4. GET /emby/Items/Prefixes respects ACL and folds digits/CJK into "#".
    let prefixes_viewer: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/Prefixes?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        prefixes_viewer,
        json!([{ "Name": "#" }, { "Name": "A" }, { "Name": "B" }])
    );

    let prefixes_admin: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/Prefixes?api_key={}",
            fixture.admin_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        prefixes_admin,
        json!([{ "Name": "#" }, { "Name": "A" }, { "Name": "B" }, { "Name": "S" }])
    );

    // 5. Inaccessible ParentId returns 404 on Filters, Filters2, and Prefixes.
    let private_parent = emby_public_id(&fixture.private_library_id);
    for endpoint in ["Filters", "Filters2", "Prefixes"] {
        let resp = fixture
            .client
            .get(format!(
                "{base}/emby/Items/{endpoint}?ParentId={private_parent}&api_key={}",
                fixture.viewer_token
            ))
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{endpoint} must 404 for inaccessible ParentId"
        );
    }

    Ok(())
}

#[tokio::test]
async fn slice4_item_images_inventory() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let base = &fixture.base_url;

    // Scan a real movie root so image upload writes under a valid library root.
    let root = fixture._temp.path().join("MoviesRoot");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(
        root.join("Image.Test.2022.strm"),
        "https://example.invalid/image-test",
    )
    .await?;
    let libraries = LibraryService::new(fixture.database.clone());
    let pub_lib_uuid = fixture.public_library_id.parse()?;
    libraries
        .add_root(pub_lib_uuid, root.to_str().ok_or("utf8 root")?)
        .await?;
    let jobs = ScanJobService::new(fixture.database.clone());
    let job = jobs.create_movie_scan_job(pub_lib_uuid).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;
    let item_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE library_id = ? LIMIT 1")
            .bind(&fixture.public_library_id)
            .fetch_one(fixture.database.pool())
            .await?;
    let public_item_id = emby_public_id(&item_id);

    // Upload Primary and Backdrop/0 images as admin.
    let upload_primary = fixture
        .client
        .post(format!(
            "{base}/emby/Items/{public_item_id}/Images/Primary?api_key={}",
            fixture.admin_token
        ))
        .header("content-type", "image/png")
        .body(PNG_1X1.to_vec())
        .send()
        .await?;
    assert_eq!(upload_primary.status(), StatusCode::NO_CONTENT);

    let upload_backdrop = fixture
        .client
        .post(format!(
            "{base}/emby/Items/{public_item_id}/Images/Backdrop/0?api_key={}",
            fixture.admin_token
        ))
        .header("content-type", "image/png")
        .body(PNG_1X1.to_vec())
        .send()
        .await?;
    assert_eq!(upload_backdrop.status(), StatusCode::NO_CONTENT);

    // GET /emby/Items/{id}/Images returns both entries without leaking Path.
    let images_body: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{public_item_id}/Images?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let entries = images_body.as_array().ok_or("images array")?;
    assert_eq!(entries.len(), 2);

    let primary = entries
        .iter()
        .find(|entry| entry["ImageType"] == "Primary")
        .ok_or("missing Primary image")?;
    assert!(
        primary["ImageTag"]
            .as_str()
            .is_some_and(|tag| !tag.is_empty())
    );
    assert_eq!(primary["Width"], json!(1));
    assert_eq!(primary["Height"], json!(1));
    assert!(primary["Size"].as_i64().is_some_and(|size| size > 0));
    assert!(primary.get("Path").is_none(), "Path must not be exposed");

    let backdrop = entries
        .iter()
        .find(|entry| entry["ImageType"] == "Backdrop")
        .ok_or("missing Backdrop image")?;
    assert_eq!(backdrop["ImageIndex"], json!(0));
    assert!(
        backdrop["ImageTag"]
            .as_str()
            .is_some_and(|tag| !tag.is_empty())
    );
    assert!(backdrop.get("Path").is_none(), "Path must not be exposed");

    // ImageTag must match GET /emby/Items/{id}.
    let item_detail: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{public_item_id}?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(item_detail["ImageTags"]["Primary"], primary["ImageTag"]);

    // Hidden item -> 404 for viewer; virtual item -> 200 [].
    let hidden_id = insert_movie(
        &fixture.database,
        &fixture.private_library_id,
        "Hidden Images",
        "hidden images",
        Some(2022),
    )
    .await?;
    let hidden_resp = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{}/Images?api_key={}",
            emby_public_id(&hidden_id),
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(hidden_resp.status(), StatusCode::NOT_FOUND);

    let virtual_id = VirtualItemId::tmdb_movie(81002)
        .ok_or("virtual movie id")?
        .to_emby_id();
    let virtual_resp = fixture
        .client
        .get(format!(
            "{base}/emby/Items/{virtual_id}/Images?api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(virtual_resp.status(), StatusCode::OK);
    assert_eq!(virtual_resp.json::<Value>().await?, json!([]));

    Ok(())
}

#[tokio::test]
async fn slice5_user_configuration_grouping_options_and_display_preferences()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let base = &fixture.base_url;

    // 1. POST /Users/{id}/Configuration
    let self_update = fixture
        .client
        .post(format!(
            "{base}/emby/Users/{}/Configuration?api_key={}",
            fixture.viewer_id, fixture.viewer_token
        ))
        .json(&json!({
            "AudioLanguagePreference": "jpn",
            "SubtitleLanguagePreference": "chi",
            "SubtitleMode": "Always"
        }))
        .send()
        .await?;
    assert_eq!(self_update.status(), StatusCode::NO_CONTENT);

    let viewer_profile: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}?api_key={}",
            fixture.viewer_id, fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        viewer_profile["Configuration"]["AudioLanguagePreference"],
        json!("jpn")
    );
    assert_eq!(
        viewer_profile["Configuration"]["SubtitleLanguagePreference"],
        json!("chi")
    );
    assert_eq!(
        viewer_profile["Configuration"]["SubtitleMode"],
        json!("Always")
    );
    assert_eq!(
        viewer_profile["Configuration"]["PlayDefaultAudioTrack"],
        json!(true)
    );

    // Non-admin cannot update admin's configuration.
    let cross_config = fixture
        .client
        .post(format!(
            "{base}/emby/Users/{}/Configuration?api_key={}",
            fixture.admin_id, fixture.viewer_token
        ))
        .json(&json!({ "AudioLanguagePreference": "eng" }))
        .send()
        .await?;
    assert_eq!(cross_config.status(), StatusCode::FORBIDDEN);

    // Admin can update viewer's configuration.
    let admin_update = fixture
        .client
        .post(format!(
            "{base}/emby/Users/{}/Configuration?api_key={}",
            fixture.viewer_id, fixture.admin_token
        ))
        .json(&json!({ "AudioLanguagePreference": "eng" }))
        .send()
        .await?;
    assert_eq!(admin_update.status(), StatusCode::NO_CONTENT);

    // Invalid body (array) -> 400; unknown user -> 404.
    let invalid_config = fixture
        .client
        .post(format!(
            "{base}/emby/Users/{}/Configuration?api_key={}",
            fixture.viewer_id, fixture.viewer_token
        ))
        .json(&json!(["bad"]))
        .send()
        .await?;
    assert_eq!(invalid_config.status(), StatusCode::BAD_REQUEST);

    let unknown_user = uuid::Uuid::now_v7().to_string();
    let missing_user = fixture
        .client
        .post(format!(
            "{base}/emby/Users/{unknown_user}/Configuration?api_key={}",
            fixture.admin_token
        ))
        .json(&json!({ "AudioLanguagePreference": "eng" }))
        .send()
        .await?;
    assert_eq!(missing_user.status(), StatusCode::NOT_FOUND);

    // 2. GET /Users/{id}/GroupingOptions respects library ACL.
    let viewer_groups: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}/GroupingOptions?api_key={}",
            fixture.viewer_id, fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        viewer_groups,
        json!([{
            "Id": emby_public_id(&fixture.public_library_id),
            "Name": "Movies",
        }])
    );

    let admin_groups: Value = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}/GroupingOptions?api_key={}",
            fixture.admin_id, fixture.admin_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(admin_groups.as_array().map(Vec::len), Some(2));

    let cross_groups = fixture
        .client
        .get(format!(
            "{base}/emby/Users/{}/GroupingOptions?api_key={}",
            fixture.admin_id, fixture.viewer_token
        ))
        .send()
        .await?;
    assert_eq!(cross_groups.status(), StatusCode::FORBIDDEN);

    // 3. Persistent GET / POST /DisplayPreferences/{id}
    let default_prefs: Value = fixture
        .client
        .get(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=emby&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(default_prefs["ViewType"], json!("Poster"));
    assert_eq!(default_prefs["SortBy"], json!("SortName"));
    assert_eq!(default_prefs["CustomPrefs"], json!({}));

    let save_prefs = fixture
        .client
        .post(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=emby&api_key={}",
            fixture.viewer_token
        ))
        .json(&json!({
            "ViewType": "List",
            "SortBy": "DateCreated",
            "SortOrder": "Descending",
            "CustomPrefs": {
                "homeSection0": "smalllibrarytiles",
                "enableNextVideoInfoOverlay": "true"
            }
        }))
        .send()
        .await?;
    assert_eq!(save_prefs.status(), StatusCode::NO_CONTENT);

    // Read back with different Client casing — matches same persisted document.
    let loaded_prefs: Value = fixture
        .client
        .get(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=EMBY&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(loaded_prefs["Id"], json!("usersettings"));
    assert_eq!(loaded_prefs["Client"], json!("EMBY"));
    assert_eq!(loaded_prefs["ViewType"], json!("List"));
    assert_eq!(loaded_prefs["SortBy"], json!("DateCreated"));
    assert_eq!(loaded_prefs["SortOrder"], json!("Descending"));
    assert_eq!(
        loaded_prefs["CustomPrefs"]["homeSection0"],
        json!("smalllibrarytiles")
    );
    // Untouched defaults remain intact.
    assert_eq!(loaded_prefs["PrimaryImageHeight"], json!(250));

    // Different Client or different user remains isolated.
    let other_client_prefs: Value = fixture
        .client
        .get(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=hills&api_key={}",
            fixture.viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(other_client_prefs["ViewType"], json!("Poster"));

    let other_user_prefs: Value = fixture
        .client
        .get(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=emby&api_key={}",
            fixture.other_viewer_token
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(other_user_prefs["ViewType"], json!("Poster"));

    // Cross-user write/read denied for non-admin; missing Client -> 400.
    let cross_pref_post = fixture
        .client
        .post(format!(
            "{base}/emby/DisplayPreferences/usersettings?Client=emby&UserId={}&api_key={}",
            fixture.admin_id, fixture.viewer_token
        ))
        .json(&json!({ "ViewType": "List" }))
        .send()
        .await?;
    assert_eq!(cross_pref_post.status(), StatusCode::FORBIDDEN);

    let missing_client_post = fixture
        .client
        .post(format!(
            "{base}/emby/DisplayPreferences/usersettings?api_key={}",
            fixture.viewer_token
        ))
        .json(&json!({ "ViewType": "List" }))
        .send()
        .await?;
    assert_eq!(missing_client_post.status(), StatusCode::BAD_REQUEST);

    Ok(())
}
