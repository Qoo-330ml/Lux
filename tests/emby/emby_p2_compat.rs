//! End-to-end tests for the Emby P2 compatibility batch (P2-A + P2-B, Slices 1–5):
//! - Slice 1: `/Items` & `/Users/{Id}/Items` extra filters (`Tags`, `TagIds`, `OfficialRatings`,
//!   `GenreIds`, `StudioIds`, `PersonIds`, `Person`, `NameStartsWith`, `NameStartsWithOrGreater`,
//!   `NameLessThan`, camelCase parity, library ACL)
//! - Slice 2: `DELETE /Collections/{Id}/Items`, `POST /Videos/MergeVersions`,
//!   `DELETE /Videos/{Id}/AlternateSources` (and `POST .../AlternateSources/Delete`)
//! - Slice 3: `GET /Items/{Id}/ExternalIdInfos`, `GET /Genres/{Name}`, `GET /Studios/{Name}`,
//!   `GET /Tags/{Name}`, `GET /Years/{Year}`
//! - Slice 4: `GET /System/Logs`, `GET /System/Logs/{Name}`, `GET /System/Logs/{Name}/Lines`,
//!   `GET /System/ActivityLog/Entries`
//! - Slice 5: `GET /ScheduledTasks/{Id}`, `DELETE /ScheduledTasks/Running/{Id}`,
//!   `GET`/`POST /Auth/Keys`, `DELETE /Auth/Keys/{Key}`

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
use uuid::Uuid;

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
                r#"Emby Client="P2CompatTest", Device="Mac", DeviceId="{device_id}", Version="1.0""#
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
    config_dir: std::path::PathBuf,
    database: Database,
    client: reqwest::Client,
    admin_token: String,
    viewer_token: String,
    viewer_id: String,
    public_movie_library_id: String,
    public_movie_root_id: String,
    private_movie_library_id: String,
    public_tv_library_id: String,
    media_root: std::path::PathBuf,
    _server: AbortOnDrop,
    _temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let media_root = temp_dir.path().join("media");
        let movie_dir = media_root.join("movies");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let config_dir = temp_dir.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: config_dir.clone(),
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
        let movie_root = libraries
            .add_root(public_movies.id, &movie_dir.to_string_lossy())
            .await?;

        sqlx::query(
            "INSERT INTO user_library_access (user_id, library_id, can_view)
             VALUES (?, ?, 1), (?, ?, 0), (?, ?, 1)",
        )
        .bind(viewer.id.to_string())
        .bind(public_movies.id.to_string())
        .bind(viewer.id.to_string())
        .bind(private_movies.id.to_string())
        .bind(viewer.id.to_string())
        .bind(public_tv.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query("UPDATE users SET library_access_mode = 'SELECTED' WHERE id = ?")
            .bind(viewer.id.to_string())
            .execute(database.pool())
            .await?;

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
        let server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        }));
        let client = test_client();
        let (admin_token, _admin_id) =
            emby_login(&client, &base_url, "Admin", "admin password", "p2-admin").await?;
        let (viewer_token, viewer_id) =
            emby_login(&client, &base_url, "viewer", "viewer password", "p2-viewer").await?;

        Ok(Self {
            base_url,
            config_dir,
            database,
            client,
            admin_token,
            viewer_token,
            viewer_id,
            public_movie_library_id: public_movies.id.to_string(),
            public_movie_root_id: movie_root.root.id.to_string(),
            private_movie_library_id: private_movies.id.to_string(),
            public_tv_library_id: public_tv.id.to_string(),
            media_root,
            _server: server,
            _temp: temp_dir,
        })
    }

    async fn insert_item(
        &self,
        library_id: &str,
        item_type: &str,
        title: &str,
        sort_title: &str,
        year: Option<i32>,
    ) -> Result<String, sqlx::Error> {
        let id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, production_year,
              identification_status, identity_key, has_available_source)
             VALUES (?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(&id)
        .bind(library_id)
        .bind(item_type)
        .bind(title)
        .bind(sort_title)
        .bind(year)
        .bind(format!("p2:{id}"))
        .execute(self.database.pool())
        .await?;
        Ok(id)
    }

    async fn insert_local_source(
        &self,
        item_id: &str,
        filename: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let file_path = self.media_root.join("movies").join(filename);
        tokio::fs::write(&file_path, b"fake video bytes").await?;
        let fs_entry_id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES (?, ?, ?, 'FILE', 16, 1735000100, 'p2-compat', 0)",
        )
        .bind(&fs_entry_id)
        .bind(&self.public_movie_root_id)
        .bind(filename)
        .execute(self.database.pool())
        .await?;
        let source_id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, container, size, is_default,
                 probe_status
             ) VALUES (?, ?, 'LOCAL_FILE', ?, 'mkv', 16, 1, 'DONE')",
        )
        .bind(&source_id)
        .bind(item_id)
        .bind(&fs_entry_id)
        .execute(self.database.pool())
        .await?;
        Ok(source_id)
    }

    async fn insert_facet(&self, item_id: &str, kind: &str, name: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name) VALUES (?, ?, ?, ?)",
        )
        .bind(item_id)
        .bind(kind)
        .bind(name.to_lowercase())
        .bind(name)
        .execute(self.database.pool())
        .await?;
        Ok(())
    }

    async fn insert_rating(&self, item_id: &str, cert: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES (?, ?)",
        )
        .bind(item_id)
        .bind(cert)
        .execute(self.database.pool())
        .await?;
        Ok(())
    }
}

fn item_names(body: &Value) -> Vec<String> {
    body["Items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["Name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn slice1_items_extra_filters_and_acl() -> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;
    let alpha = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Alpha",
            "Alpha",
            Some(2020),
        )
        .await?;
    let beta = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Beta",
            "Beta",
            Some(2021),
        )
        .await?;
    let charlie = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Charlie",
            "Charlie",
            Some(2022),
        )
        .await?;
    let numeric = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "2001 Space",
            "2001 Space",
            Some(1968),
        )
        .await?;
    let cjk = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "流浪地球",
            "流浪地球",
            Some(2019),
        )
        .await?;
    let hidden = fx
        .insert_item(
            &fx.private_movie_library_id,
            "MOVIE",
            "Secret",
            "Secret",
            Some(2023),
        )
        .await?;

    fx.insert_facet(&alpha, "GENRE", "Sci-Fi").await?;
    fx.insert_facet(&alpha, "STUDIO", "A24").await?;
    fx.insert_facet(&alpha, "TAG", "Cyberpunk").await?;
    fx.insert_facet(&beta, "TAG", "Classic").await?;
    fx.insert_facet(&hidden, "TAG", "Cyberpunk").await?;
    fx.insert_facet(&hidden, "GENRE", "Sci-Fi").await?;

    fx.insert_rating(&alpha, "PG-13").await?;
    fx.insert_rating(&beta, "R").await?;
    fx.insert_rating(&hidden, "PG-13").await?;

    // Seed canonical person + identity + person_credits for Alpha.
    let person_key = "person-keanu-reeves";
    sqlx::query(
        "INSERT INTO people
         (id, display_name, directory_name, normalized_name, status, created_at, updated_at)
         VALUES (?, 'Keanu Reeves', 'Keanu Reeves', 'keanu reeves', 'ACTIVE', 1735000000, 1735000000)",
    )
    .bind(person_key)
    .execute(fx.database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO person_identities
         (person_id, provider, provider_id, match_method, created_at, updated_at)
         VALUES (?, 'TMDB', '6384', 'EXACT_ID', 1735000000, 1735000000)",
    )
    .bind(person_key)
    .execute(fx.database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO person_credits
         (item_id, person_id, person_type, person_name, provider, role, sort_order, lux_person_id)
         VALUES (?, '6384', 'Actor', 'Keanu Reeves', 'TMDB', 'Neo', 0, ?)",
    )
    .bind(&alpha)
    .bind(person_key)
    .execute(fx.database.pool())
    .await?;

    // 1. Tags & TagIds (viewer must not see private library's `hidden`).
    let by_tag: Value = fx
        .client
        .get(format!("{}/emby/Users/{}/Items", fx.base_url, fx.viewer_id))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("Tags", "Cyberpunk"), ("IncludeItemTypes", "Movie")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_tag), vec!["Alpha"]);
    assert_eq!(by_tag["TotalRecordCount"], 1);

    let by_tag_camel: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("tagIds", "Cyberpunk"), ("includeItemTypes", "Movie")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_tag_camel), vec!["Alpha"]);

    // 2. OfficialRatings (viewer only sees Alpha, not hidden).
    let by_rating: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("OfficialRatings", "PG-13")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_rating), vec!["Alpha"]);

    let by_rating_camel: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("officialRatings", "R")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_rating_camel), vec!["Beta"]);

    // 3. GenreIds & StudioIds (read actual IDs from /Genres and /Studios first).
    let genres: Value = fx
        .client
        .get(format!("{}/emby/Genres", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    let scifi_id = genres["Items"][0]["Id"]
        .as_str()
        .ok_or("missing genre id")?;
    let by_genre_id: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("GenreIds", scifi_id)])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_genre_id), vec!["Alpha"]);

    // Invalid GenreIds must match nothing (never silently drop the filter).
    let invalid_genre: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("GenreIds", "not-a-valid-genre-id")])
        .send()
        .await?
        .json()
        .await?;
    assert!(item_names(&invalid_genre).is_empty());
    assert_eq!(invalid_genre["TotalRecordCount"], 0);

    let studios: Value = fx
        .client
        .get(format!("{}/emby/Studios", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    let studio_id = studios["Items"][0]["Id"]
        .as_str()
        .ok_or("missing studio id")?;
    let by_studio_id: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("studioIds", studio_id)])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_studio_id), vec!["Alpha"]);

    // 4. PersonIds & Person.
    let by_person_id: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("PersonIds", person_key)])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_person_id), vec!["Alpha"]);

    let by_person_name: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("person", "Keanu Reeves")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&by_person_name), vec!["Alpha"]);

    // 5. NameStartsWith (letter and `#` non-A-Z bucket), NameStartsWithOrGreater, NameLessThan.
    let starts_b: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("NameStartsWith", "B")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&starts_b), vec!["Beta"]);

    let starts_hash: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("nameStartsWith", "#")])
        .send()
        .await?
        .json()
        .await?;
    let mut hash_names = item_names(&starts_hash);
    hash_names.sort();
    assert_eq!(hash_names, vec!["2001 Space", "流浪地球"]);

    let range: Value = fx
        .client
        .get(format!("{}/emby/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[
            ("NameStartsWithOrGreater", "B"),
            ("NameLessThan", "D"),
            ("SortBy", "SortName"),
        ])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&range), vec!["Beta", "Charlie"]);

    let _ = (charlie, numeric, cjk);
    Ok(())
}

#[tokio::test]
async fn slice2_collection_delete_and_merge_split_versions()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;
    let m1 = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Dune 1080p",
            "Dune 1080p",
            Some(2021),
        )
        .await?;
    let m2 = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Dune 4K",
            "Dune 4K",
            Some(2021),
        )
        .await?;
    fx.insert_local_source(&m1, "dune-1080p.mkv").await?;
    fx.insert_local_source(&m2, "dune-4k.mkv").await?;
    let m1_pub = emby_public_id(&m1);
    let m2_pub = emby_public_id(&m2);

    // 1. Collection creation + DELETE /Collections/{Id}/Items.
    let created_col: Value = fx
        .client
        .post(format!("{}/emby/Collections", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[
            ("Name", "SciFi Box"),
            ("Ids", &format!("{m1_pub},{m2_pub}")),
        ])
        .send()
        .await?
        .json()
        .await?;
    let col_id = created_col["Id"]
        .as_str()
        .ok_or("missing collection id")?
        .to_owned();

    // Non-admin forbidden.
    let forbidden_del = fx
        .client
        .delete(format!("{}/emby/Collections/{col_id}/Items", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("Ids", &m2_pub)])
        .send()
        .await?;
    assert_eq!(forbidden_del.status(), StatusCode::FORBIDDEN);

    // Admin DELETE succeeds with 204.
    let del_ok = fx
        .client
        .delete(format!("{}/emby/Collections/{col_id}/Items", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Ids", &m2_pub)])
        .send()
        .await?;
    assert_eq!(del_ok.status(), StatusCode::NO_CONTENT);

    let children: Value = fx
        .client
        .get(format!("{}/emby/Items/{col_id}/Children", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item_names(&children), vec!["Dune 1080p"]);

    // 2. POST /Videos/MergeVersions guards & execution.
    let virtual_id = VirtualItemId::tmdb_movie(438631)
        .expect("valid virtual id")
        .to_emby_id();
    let merge_forbidden = fx
        .client
        .post(format!("{}/emby/Videos/MergeVersions", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("Ids", &format!("{m1_pub},{m2_pub}"))])
        .send()
        .await?;
    assert_eq!(merge_forbidden.status(), StatusCode::FORBIDDEN);

    let merge_virtual = fx
        .client
        .post(format!("{}/emby/Videos/MergeVersions", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Ids", &format!("{m1_pub},{virtual_id}"))])
        .send()
        .await?;
    assert_eq!(merge_virtual.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let merge_single = fx
        .client
        .post(format!("{}/emby/Videos/MergeVersions", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Ids", &m1_pub)])
        .send()
        .await?;
    assert_eq!(merge_single.status(), StatusCode::BAD_REQUEST);

    let missing_pub = emby_public_id(&Uuid::now_v7().to_string());
    let merge_missing = fx
        .client
        .post(format!("{}/emby/Videos/MergeVersions", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Ids", &format!("{m1_pub},{missing_pub}"))])
        .send()
        .await?;
    assert_eq!(merge_missing.status(), StatusCode::NOT_FOUND);

    let merge_ok = fx
        .client
        .post(format!("{}/emby/Videos/MergeVersions", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Ids", &format!("{m1_pub},{m2_pub}"))])
        .send()
        .await?;
    assert_eq!(merge_ok.status(), StatusCode::NO_CONTENT);

    let merged_detail: Value = fx
        .client
        .get(format!("{}/emby/Items/{m1_pub}", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Fields", "MediaSources")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        merged_detail["MediaSources"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        2
    );

    // 3. DELETE /Videos/{Id}/AlternateSources guards & execution.
    let split_forbidden = fx
        .client
        .delete(format!(
            "{}/emby/Videos/{m1_pub}/AlternateSources",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(split_forbidden.status(), StatusCode::FORBIDDEN);

    let split_virtual = fx
        .client
        .delete(format!(
            "{}/emby/Videos/{virtual_id}/AlternateSources",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(split_virtual.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let split_ok = fx
        .client
        .delete(format!(
            "{}/emby/Videos/{m1_pub}/AlternateSources",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(split_ok.status(), StatusCode::NO_CONTENT);

    // Idempotent second split via legacy POST .../AlternateSources/Delete alias.
    let split_again = fx
        .client
        .post(format!(
            "{}/emby/Videos/{m1_pub}/AlternateSources/Delete",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(split_again.status(), StatusCode::NO_CONTENT);

    let restored_detail: Value = fx
        .client
        .get(format!("{}/emby/Items/{m1_pub}", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("Fields", "MediaSources")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        restored_detail["MediaSources"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        1
    );
    Ok(())
}

#[tokio::test]
async fn slice3_external_id_infos_and_facet_details() -> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;
    let movie = fx
        .insert_item(
            &fx.public_movie_library_id,
            "MOVIE",
            "Arrival",
            "Arrival",
            Some(2016),
        )
        .await?;
    let series = fx
        .insert_item(
            &fx.public_tv_library_id,
            "SERIES",
            "Dark",
            "Dark",
            Some(2017),
        )
        .await?;
    let secret = fx
        .insert_item(
            &fx.private_movie_library_id,
            "MOVIE",
            "SecretFilm",
            "SecretFilm",
            Some(1999),
        )
        .await?;

    fx.insert_facet(&movie, "GENRE", "Sci-Fi").await?;
    fx.insert_facet(&movie, "STUDIO", "Paramount").await?;
    fx.insert_facet(&movie, "TAG", "Aliens").await?;
    fx.insert_facet(&secret, "GENRE", "HiddenOnly").await?;
    fx.insert_facet(&secret, "TAG", "SecretTag").await?;

    let movie_pub = emby_public_id(&movie);
    let series_pub = emby_public_id(&series);
    let secret_pub = emby_public_id(&secret);

    // ExternalIdInfos for movie, series, virtual movie, and ACL-hidden movie.
    let movie_ext: Value = fx
        .client
        .get(format!(
            "{}/emby/Items/{movie_pub}/ExternalIdInfos",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    let movie_ext_arr = movie_ext.as_array().ok_or("expected array")?;
    assert!(movie_ext_arr.iter().any(|entry| {
        entry["Key"] == "Tmdb" && entry["UrlFormatString"] == "https://www.themoviedb.org/movie/{0}"
    }));
    assert!(movie_ext_arr.iter().any(|entry| entry["Key"] == "Imdb"));

    let series_ext: Value = fx
        .client
        .get(format!(
            "{}/emby/Items/{series_pub}/ExternalIdInfos",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        series_ext
            .as_array()
            .ok_or("expected array")?
            .iter()
            .any(|entry| {
                entry["Key"] == "Tmdb"
                    && entry["UrlFormatString"] == "https://www.themoviedb.org/tv/{0}"
            })
    );

    let virtual_id = VirtualItemId::tmdb_movie(329865)
        .expect("valid virtual id")
        .to_emby_id();
    let virtual_ext: Value = fx
        .client
        .get(format!(
            "{}/emby/Items/{virtual_id}/ExternalIdInfos",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(virtual_ext.as_array().map(Vec::len), Some(3));

    let hidden_ext = fx
        .client
        .get(format!(
            "{}/emby/Items/{secret_pub}/ExternalIdInfos",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(hidden_ext.status(), StatusCode::NOT_FOUND);

    // Single facet details: Genres, Studios, Tags, Years + ACL isolation.
    let genre_detail: Value = fx
        .client
        .get(format!("{}/emby/Genres/Sci-Fi", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(genre_detail["Name"], "Sci-Fi");
    assert_eq!(genre_detail["Type"], "Genre");
    assert_eq!(genre_detail["ChildCount"], 1);
    assert_eq!(genre_detail["IsFolder"], true);

    let hidden_genre = fx
        .client
        .get(format!("{}/emby/Genres/HiddenOnly", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(hidden_genre.status(), StatusCode::NOT_FOUND);

    let studio_detail: Value = fx
        .client
        .get(format!("{}/emby/Studios/Paramount", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(studio_detail["Type"], "Studio");
    assert_eq!(studio_detail["ChildCount"], 1);

    let tag_detail: Value = fx
        .client
        .get(format!("{}/emby/Tags/Aliens", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tag_detail["Type"], "Tag");
    assert_eq!(tag_detail["Id"], "Aliens");
    assert_eq!(tag_detail["ChildCount"], 1);

    let hidden_tag = fx
        .client
        .get(format!("{}/emby/Tags/SecretTag", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(hidden_tag.status(), StatusCode::NOT_FOUND);

    let year_detail: Value = fx
        .client
        .get(format!("{}/emby/Years/2016", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(year_detail["Name"], "2016");
    assert_eq!(year_detail["Type"], "Year");
    assert_eq!(year_detail["ChildCount"], 1);

    let hidden_year = fx
        .client
        .get(format!("{}/emby/Years/1999", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(hidden_year.status(), StatusCode::NOT_FOUND);

    let bad_year = fx
        .client
        .get(format!("{}/emby/Years/not-a-year", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(bad_year.status(), StatusCode::BAD_REQUEST);

    Ok(())
}

#[tokio::test]
async fn slice4_system_logs_and_activity_log() -> Result<(), Box<dyn std::error::Error>> {
    let fx = Fixture::new().await?;

    // Non-admin receives 403 across all System/Logs and ActivityLog routes.
    for path in [
        "/emby/System/Logs",
        "/emby/System/Logs/embyserver.txt",
        "/emby/System/Logs/embyserver.txt/Lines",
        "/emby/System/ActivityLog/Entries",
    ] {
        let resp = fx
            .client
            .get(format!("{}{path}", fx.base_url))
            .header("X-Emby-Token", &fx.viewer_token)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    }

    // Trigger an admin audit event via POST /Auth/Keys so the daily log file is non-empty and has
    // at least one audit record.
    let create_key = fx
        .client
        .post(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("App", "AuditSeedApp")])
        .send()
        .await?;
    assert_eq!(create_key.status(), StatusCode::NO_CONTENT);

    // Append a sensitive line to the active daily log to verify redaction on read.
    let logs: Value = fx
        .client
        .get(format!("{}/emby/System/Logs", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?
        .json()
        .await?;
    let log_arr = logs.as_array().ok_or("expected log array")?;
    assert!(log_arr.len() >= 2);
    assert_eq!(log_arr[0]["Name"], "embyserver.txt");
    let daily_name = log_arr[1]["Name"]
        .as_str()
        .ok_or("missing daily log name")?
        .to_owned();
    assert!(daily_name.starts_with("lux.") && daily_name.ends_with(".log"));
    assert!(!daily_name.contains('/'));

    let daily_path = fx.config_dir.join("logs").join(&daily_name);
    let mut existing = tokio::fs::read_to_string(&daily_path).await?;
    existing.push_str(
        "{\"message\":\"leak check\",\"apiKey\":\"super-secret-value-999\",\"url\":\"https://secret.example/x\"}\n",
    );
    tokio::fs::write(&daily_path, existing).await?;

    // Read raw text via virtual alias `embyserver.txt` and verify redaction.
    let text_resp = fx
        .client
        .get(format!("{}/emby/System/Logs/embyserver.txt", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(text_resp.status(), StatusCode::OK);
    let content_type = text_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("text/plain"));
    let body_text = text_resp.text().await?;
    assert!(!body_text.contains("super-secret-value-999"));
    assert!(!body_text.contains("https://secret.example/x"));
    assert!(body_text.contains("[REDACTED]"));

    // Read paginated lines.
    let lines_resp: Value = fx
        .client
        .get(format!(
            "{}/emby/System/Logs/{daily_name}/Lines",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("StartIndex", "0"), ("Limit", "5")])
        .send()
        .await?
        .json()
        .await?;
    let total_lines = lines_resp["TotalRecordCount"].as_u64().unwrap_or(0);
    assert!(total_lines >= 2);
    assert!(
        !lines_resp["Items"]
            .to_string()
            .contains("super-secret-value-999")
    );

    // Path traversal / invalid names -> 400, missing valid date -> 404.
    let bad_name = fx
        .client
        .get(format!("{}/emby/System/Logs/config.json", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(bad_name.status(), StatusCode::BAD_REQUEST);

    let missing_date = fx
        .client
        .get(format!(
            "{}/emby/System/Logs/lux.1999-01-01.log",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(missing_date.status(), StatusCode::NOT_FOUND);

    // ActivityLog/Entries.
    let activity: Value = fx
        .client
        .get(format!("{}/emby/System/ActivityLog/Entries", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("StartIndex", "0"), ("Limit", "20")])
        .send()
        .await?
        .json()
        .await?;
    let items = activity["Items"].as_array().ok_or("expected items")?;
    assert!(!items.is_empty());
    assert!(items.iter().any(|entry| {
        entry["Type"] == "ADMIN_API_TOKEN_CREATED"
            && entry["Id"].as_i64().is_some_and(|id| id > 0)
            && entry["Severity"] == "Info"
    }));

    let bad_min_date = fx
        .client
        .get(format!("{}/emby/System/ActivityLog/Entries", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("MinDate", "not-rfc3339")])
        .send()
        .await?;
    assert_eq!(bad_min_date.status(), StatusCode::BAD_REQUEST);

    let future_min_date: Value = fx
        .client
        .get(format!("{}/emby/System/ActivityLog/Entries", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("MinDate", "2099-01-01T00:00:00Z")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(future_min_date["TotalRecordCount"], 0);

    Ok(())
}

#[tokio::test]
async fn slice5_scheduled_task_detail_stop_and_auth_keys() -> Result<(), Box<dyn std::error::Error>>
{
    let fx = Fixture::new().await?;

    // 1. GET /ScheduledTasks/{taskId}
    let task_forbidden = fx
        .client
        .get(format!(
            "{}/emby/ScheduledTasks/lux-refresh-media-library",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(task_forbidden.status(), StatusCode::FORBIDDEN);

    let task_unknown = fx
        .client
        .get(format!("{}/emby/ScheduledTasks/unknown-task", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(task_unknown.status(), StatusCode::NOT_FOUND);

    let task_detail: Value = fx
        .client
        .get(format!(
            "{}/emby/ScheduledTasks/RefreshLibrary",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(task_detail["Id"], "lux-refresh-media-library");
    assert_eq!(task_detail["Key"], "RefreshLibrary");
    assert_eq!(task_detail["State"], "Idle");

    // 2. DELETE /ScheduledTasks/Running/{taskId}
    let stop_forbidden = fx
        .client
        .delete(format!(
            "{}/emby/ScheduledTasks/Running/lux-refresh-media-library",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(stop_forbidden.status(), StatusCode::FORBIDDEN);

    let stop_unknown = fx
        .client
        .delete(format!(
            "{}/emby/ScheduledTasks/Running/unknown-task",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(stop_unknown.status(), StatusCode::NOT_FOUND);

    // Idle stop is idempotent 204.
    let stop_idle = fx
        .client
        .delete(format!(
            "{}/emby/ScheduledTasks/Running/lux-refresh-media-library",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(stop_idle.status(), StatusCode::NO_CONTENT);

    // Seed a PENDING scan job and verify DELETE cancels it.
    let job_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO scan_jobs
         (id, library_id, job_type, status, generation, total_count, processed_count, created_at, updated_at)
         VALUES (?, ?, 'RECONCILE_LIBRARY', 'PENDING', 'p2-gen', 10, 0, 1700000000, 1700000000)",
    )
    .bind(&job_id)
    .bind(&fx.public_movie_library_id)
    .execute(fx.database.pool())
    .await?;

    let stop_active = fx
        .client
        .delete(format!(
            "{}/emby/ScheduledTasks/Running/lux-refresh-media-library",
            fx.base_url
        ))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(stop_active.status(), StatusCode::NO_CONTENT);

    let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job_id)
        .fetch_one(fx.database.pool())
        .await?;
    assert_eq!(status, "CANCELLED");

    // 3. POST / GET / DELETE /Auth/Keys
    let create_forbidden = fx
        .client
        .post(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .query(&[("App", "ViewerAttempt")])
        .send()
        .await?;
    assert_eq!(create_forbidden.status(), StatusCode::FORBIDDEN);

    let create_empty = fx
        .client
        .post(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(create_empty.status(), StatusCode::BAD_REQUEST);

    let create_ok = fx
        .client
        .post(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .query(&[("App", "YambyAdmin")])
        .send()
        .await?;
    assert_eq!(create_ok.status(), StatusCode::NO_CONTENT);

    // Non-admin still gets empty list (backward-compatible proxy/user contract).
    let viewer_keys: Value = fx
        .client
        .get(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(viewer_keys["TotalRecordCount"], 0);
    assert_eq!(viewer_keys["Items"], json!([]));

    // Admin sees the newly created key and can authenticate with it.
    let admin_keys: Value = fx
        .client
        .get(format!("{}/emby/Auth/Keys", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?
        .json()
        .await?;
    let key_entry = admin_keys["Items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["AppName"] == "YambyAdmin"))
        .ok_or("missing YambyAdmin key")?;
    let access_token = key_entry["AccessToken"]
        .as_str()
        .ok_or("missing AccessToken")?
        .to_owned();
    assert_eq!(key_entry["IsActive"], true);

    let info_with_key = fx
        .client
        .get(format!("{}/emby/System/Info", fx.base_url))
        .header("X-Emby-Token", &access_token)
        .send()
        .await?;
    assert_eq!(info_with_key.status(), StatusCode::OK);

    // Non-admin cannot delete keys.
    let del_forbidden = fx
        .client
        .delete(format!("{}/emby/Auth/Keys/{access_token}", fx.base_url))
        .header("X-Emby-Token", &fx.viewer_token)
        .send()
        .await?;
    assert_eq!(del_forbidden.status(), StatusCode::FORBIDDEN);

    // Admin deletes the key -> 204; second delete -> 404; token stops working.
    let del_ok = fx
        .client
        .delete(format!("{}/emby/Auth/Keys/{access_token}", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(del_ok.status(), StatusCode::NO_CONTENT);

    let del_again = fx
        .client
        .delete(format!("{}/emby/Auth/Keys/{access_token}", fx.base_url))
        .header("X-Emby-Token", &fx.admin_token)
        .send()
        .await?;
    assert_eq!(del_again.status(), StatusCode::NOT_FOUND);

    let info_after_delete = fx
        .client
        .get(format!("{}/emby/System/Info", fx.base_url))
        .header("X-Emby-Token", &access_token)
        .send()
        .await?;
    assert_eq!(info_after_delete.status(), StatusCode::UNAUTHORIZED);

    Ok(())
}
