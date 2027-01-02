//! End-to-end tests for Emby P1 Slice 4 (`Playlists`):
//! - `POST /Playlists` (query & JSON body), `POST /Playlists/{Id}`, `POST /Items/{Id}` (`Type=Playlist`)
//! - `GET /Playlists/{Id}/Items` (with `PlaylistItemId` + pagination + ACL filtering)
//! - `POST /Playlists/{Id}/Items` (direct playable items + `Series`/`Season` container expansion)
//! - `DELETE /Playlists/{Id}/Items` and `POST|DELETE /Playlists/{Id}/Items/Delete`
//! - `POST /Playlists/{Id}/Items/{ItemId}/Move/{NewIndex}`
//! - `DELETE /Items/{Id}` (owner & admin playlist deletion without bypassing media item admin checks)
//! - Virtual `playlists` view in `/Users/{Id}/Views`, `/Items?ParentId=...`,
//!   `/Items?IncludeItemTypes=Playlist`, `/Items/{Id}`, `/Items/{Id}/Ancestors`, and ADR-058 `VirtualItemId` rejection.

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

use crate::test_http::emby_public_id;

const GLOBAL_PLAYLIST_LIBRARY_ID: &str = "00000000-0000-7000-8000-000000000539";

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
                r#"Emby Client="P1PlaylistsTest", Device="Mac", DeviceId="{device_id}", Version="1.0""#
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
    viewer_token: String,
    viewer_id: String,
    other_viewer_token: String,
    other_viewer_id: String,
    public_movie_library_id: String,
    private_movie_library_id: String,
    public_tv_library_id: String,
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
        let public_movies = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let private_movies = libraries
            .create_library("PrivateMovies", LibraryKind::Movie, false)
            .await?;
        let public_tv = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;

        for uid in [viewer.id, other_viewer.id] {
            sqlx::query(
                "INSERT INTO user_library_access (user_id, library_id, can_view)
                 VALUES (?, ?, 1), (?, ?, 0), (?, ?, 1)",
            )
            .bind(uid.to_string())
            .bind(public_movies.id.to_string())
            .bind(uid.to_string())
            .bind(private_movies.id.to_string())
            .bind(uid.to_string())
            .bind(public_tv.id.to_string())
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
        let server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        }));

        let client = test_client();
        let (admin_token, _) = emby_login(
            &client,
            &base_url,
            "admin",
            "admin password",
            "pl-admin-dev",
        )
        .await?;
        let (viewer_token, viewer_id) = emby_login(
            &client,
            &base_url,
            "viewer",
            "viewer password",
            "pl-viewer-dev",
        )
        .await?;
        let (other_viewer_token, other_viewer_id) = emby_login(
            &client,
            &base_url,
            "other",
            "other password",
            "pl-other-dev",
        )
        .await?;

        Ok(Self {
            base_url,
            database,
            client,
            admin_token,
            viewer_token,
            viewer_id,
            other_viewer_token,
            other_viewer_id,
            public_movie_library_id: public_movies.id.to_string(),
            private_movie_library_id: private_movies.id.to_string(),
            public_tv_library_id: public_tv.id.to_string(),
            _server: server,
            _temp: temp_dir,
        })
    }

    async fn insert_movie(
        &self,
        library_id: &str,
        title: &str,
        runtime_ticks: i64,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 rating, runtime_ticks, identification_status, identity_key,
                 has_available_source, added_at
             ) VALUES (?, ?, 'MOVIE', ?, ?, 2024, 8.0, ?, 'LOCAL_CONFIRMED', ?, 1, 1735000000)",
        )
        .bind(&id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .bind(runtime_ticks)
        .bind(format!("p1-pl:{id}"))
        .execute(self.database.pool())
        .await?;
        Ok(id)
    }

    async fn insert_series_with_episodes(
        &self,
        library_id: &str,
        show_title: &str,
        episodes: &[(&str, i64)],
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
        .bind(format!("p1-pl:{series_id}"))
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
        .bind(format!("p1-pl:{season_id}"))
        .execute(self.database.pool())
        .await?;

        let mut episode_ids = Vec::with_capacity(episodes.len());
        for (title, ep_num) in episodes {
            let ep_id = uuid::Uuid::now_v7().to_string();
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, runtime_ticks, identification_status,
                     identity_key, has_available_source, added_at
                 ) VALUES (?, ?, 'EPISODE', ?, ?, 1, ?, ?, ?, 24000000000, 'LOCAL_CONFIRMED', ?, 1, 1735000002)",
            )
            .bind(&ep_id)
            .bind(library_id)
            .bind(&season_id)
            .bind(&series_id)
            .bind(*ep_num)
            .bind(*title)
            .bind(title.to_lowercase())
            .bind(format!("p1-pl:{ep_id}"))
            .execute(self.database.pool())
            .await?;
            episode_ids.push(ep_id);
        }
        Ok((series_id, episode_ids))
    }
}

#[tokio::test]
async fn slice4_playlist_crud_container_expansion_move_delete_and_cascade()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let movie_a = fixture
        .insert_movie(
            &fixture.public_movie_library_id,
            "Alpha Movie",
            60_000_000_000,
        )
        .await?;
    let movie_b = fixture
        .insert_movie(
            &fixture.public_movie_library_id,
            "Beta Movie",
            90_000_000_000,
        )
        .await?;
    let (series_id, ep_ids) = fixture
        .insert_series_with_episodes(
            &fixture.public_tv_library_id,
            "Playlist Show",
            &[("Ep 1", 1), ("Ep 2", 2)],
        )
        .await?;
    let pub_a = emby_public_id(&movie_a);
    let pub_b = emby_public_id(&movie_b);
    let pub_series = emby_public_id(&series_id);
    let pub_ep1 = emby_public_id(&ep_ids[0]);
    let pub_ep2 = emby_public_id(&ep_ids[1]);

    // 1. Viewer creates a private playlist via query params with duplicate movie_a entries.
    let create_res = fixture
        .client
        .post(format!(
            "{}/emby/Playlists?Name=Weekend+Queue&Ids={pub_a},{pub_b},{pub_a}&MediaType=Video",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(create_res.status(), StatusCode::OK);
    let created: Value = create_res.json().await?;
    let playlist_id = created["Id"]
        .as_str()
        .ok_or("missing playlist id")?
        .to_owned();
    assert_eq!(created["Name"], "Weekend Queue");

    // 2. Read items: duplicates preserved with distinct PlaylistItemId values.
    let items_res = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(items_res.status(), StatusCode::OK);
    let items_body: Value = items_res.json().await?;
    assert_eq!(items_body["TotalRecordCount"], 3);
    assert_eq!(items_body["StartIndex"], 0);
    let items = items_body["Items"].as_array().ok_or("missing items")?;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["Id"], pub_a);
    assert_eq!(items[1]["Id"], pub_b);
    assert_eq!(items[2]["Id"], pub_a);
    let entry0 = items[0]["PlaylistItemId"]
        .as_str()
        .ok_or("missing entry0")?
        .to_owned();
    let entry1 = items[1]["PlaylistItemId"]
        .as_str()
        .ok_or("missing entry1")?
        .to_owned();
    let entry2 = items[2]["PlaylistItemId"]
        .as_str()
        .ok_or("missing entry2")?
        .to_owned();
    assert_ne!(
        entry0, entry2,
        "duplicate items must have distinct EntryIds"
    );

    // Pagination & bounds check.
    let paged_res = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items?StartIndex=1&Limit=1",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(paged_res.status(), StatusCode::OK);
    let paged_body: Value = paged_res.json().await?;
    assert_eq!(paged_body["TotalRecordCount"], 3);
    assert_eq!(paged_body["StartIndex"], 1);
    assert_eq!(paged_body["Items"].as_array().map(Vec::len), Some(1));
    assert_eq!(paged_body["Items"][0]["PlaylistItemId"], entry1);

    let bad_page = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items?StartIndex=-1",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(bad_page.status(), StatusCode::BAD_REQUEST);

    // 3. Append a SERIES container -> expands into ordered playable episodes [Ep 1, Ep 2].
    let add_series_res = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{playlist_id}/Items?Ids={pub_series}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(add_series_res.status(), StatusCode::NO_CONTENT);

    let after_add: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(after_add["TotalRecordCount"], 5);
    let ids_after_add: Vec<&str> = after_add["Items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter_map(|v| v["Id"].as_str())
        .collect();
    assert_eq!(
        ids_after_add,
        vec![
            pub_a.as_str(),
            pub_b.as_str(),
            pub_a.as_str(),
            pub_ep1.as_str(),
            pub_ep2.as_str()
        ]
    );
    let ep1_entry = after_add["Items"][3]["PlaylistItemId"]
        .as_str()
        .ok_or("ep1 entry")?
        .to_owned();

    // 4. Move Ep 1 entry to index 0; negative index rejected with 400.
    let bad_move = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{playlist_id}/Items/{ep1_entry}/Move/-1",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(bad_move.status(), StatusCode::BAD_REQUEST);

    let move_res = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{playlist_id}/Items/{ep1_entry}/Move/0",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(move_res.status(), StatusCode::NO_CONTENT);

    let after_move: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(after_move["Items"][0]["PlaylistItemId"], ep1_entry);
    assert_eq!(after_move["Items"][1]["PlaylistItemId"], entry0);

    // 5. Remove only the first duplicate movie_a via DELETE /Items and remove ep1 via POST /Items/Delete.
    let del_entry0 = fixture
        .client
        .delete(format!(
            "{}/emby/Playlists/{playlist_id}/Items?EntryIds={entry0}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(del_entry0.status(), StatusCode::NO_CONTENT);

    let del_ep1_compat = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{playlist_id}/Items/Delete?EntryIds={ep1_entry}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(del_ep1_compat.status(), StatusCode::NO_CONTENT);

    let after_remove: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(after_remove["TotalRecordCount"], 3);
    let remaining_entries: Vec<&str> = after_remove["Items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter_map(|v| v["PlaylistItemId"].as_str())
        .collect();
    assert_eq!(remaining_entries[0], entry1);
    assert_eq!(remaining_entries[1], entry2);

    // 6. Update playlist metadata via POST /Playlists/{id} and via POST /Items/{id} (Type=Playlist).
    let update_res = fixture
        .client
        .post(format!("{}/emby/Playlists/{playlist_id}", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .json(&json!({
            "Name": "Weekend Queue v2",
            "Overview": "Curated watchlist"
        }))
        .send()
        .await?;
    assert_eq!(update_res.status(), StatusCode::NO_CONTENT);

    let detail_res = fixture
        .client
        .get(format!(
            "{}/emby/Users/{}/Items/{playlist_id}",
            fixture.base_url, fixture.viewer_id
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(detail_res.status(), StatusCode::OK);
    let detail: Value = detail_res.json().await?;
    assert_eq!(detail["Type"], "Playlist");
    assert_eq!(detail["Name"], "Weekend Queue v2");
    assert_eq!(detail["Overview"], "Curated watchlist");
    assert_eq!(detail["IsFolder"], true);
    assert_eq!(detail["ChildCount"], 3);
    assert_eq!(detail["CanDelete"], true);
    assert_eq!(
        detail["CumulativeRunTimeTicks"],
        90_000_000_000i64 + 60_000_000_000 + 24_000_000_000
    );

    let update_via_items = fixture
        .client
        .post(format!("{}/emby/Items/{playlist_id}", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .json(&json!({
            "Type": "Playlist",
            "Name": "Weekend Queue v3"
        }))
        .send()
        .await?;
    assert_eq!(update_via_items.status(), StatusCode::NO_CONTENT);

    let single_id_lookup: Value = fixture
        .client
        .get(format!("{}/emby/Items?Ids={playlist_id}", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(single_id_lookup["TotalRecordCount"], 1);
    assert_eq!(single_id_lookup["Items"][0]["Name"], "Weekend Queue v3");

    // 7. Deleting an underlying media item cascades out of playlist_items automatically.
    sqlx::query("DELETE FROM media_items WHERE id = ?")
        .bind(&movie_b)
        .execute(fixture.database.pool())
        .await?;
    let after_cascade: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(after_cascade["TotalRecordCount"], 2);

    // 8. Owner deletes own playlist via DELETE /Items/{playlist_id}, but still gets 403 deleting a movie.
    let forbid_movie_del = fixture
        .client
        .delete(format!("{}/emby/Items/{pub_a}", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(forbid_movie_del.status(), StatusCode::FORBIDDEN);

    let delete_pl = fixture
        .client
        .delete(format!("{}/emby/Items/{playlist_id}", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(delete_pl.status(), StatusCode::NO_CONTENT);

    let gone = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{playlist_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn slice4_playlist_permissions_acl_views_ancestors_and_virtual_id()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new().await?;
    let public_movie = fixture
        .insert_movie(
            &fixture.public_movie_library_id,
            "Public Film",
            50_000_000_000,
        )
        .await?;
    let private_movie = fixture
        .insert_movie(
            &fixture.private_movie_library_id,
            "Secret Film",
            70_000_000_000,
        )
        .await?;
    let pub_public = emby_public_id(&public_movie);
    let pub_private = emby_public_id(&private_movie);
    let playlists_root_public_id = emby_public_id(GLOBAL_PLAYLIST_LIBRARY_ID);

    // 1. Before any playlist exists, virtual playlists view is absent from /Users/{uid}/Views.
    let initial_views: Value = fixture
        .client
        .get(format!(
            "{}/emby/Users/{}/Views",
            fixture.base_url, fixture.viewer_id
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert!(
        !initial_views["Items"]
            .as_array()
            .ok_or("views")?
            .iter()
            .any(|v| v["CollectionType"] == "playlists")
    );

    // 2. Non-admin cannot create a public playlist (403); VirtualItemId rejected with 422.
    let forbid_public = fixture
        .client
        .post(format!("{}/emby/Playlists", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .json(&json!({
            "Name": "Not Allowed Public",
            "IsPublic": true
        }))
        .send()
        .await?;
    assert_eq!(forbid_public.status(), StatusCode::FORBIDDEN);

    let virtual_id = VirtualItemId::tmdb_movie(91001)
        .ok_or("virtual movie id")?
        .to_emby_id();
    let reject_virtual_create = fixture
        .client
        .post(format!(
            "{}/emby/Playlists?Name=BadVirtual&Ids={virtual_id}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(
        reject_virtual_create.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // 3. Viewer creates a private playlist; other_viewer cannot see or mutate it.
    let viewer_pl_body: Value = fixture
        .client
        .post(format!("{}/emby/Playlists", fixture.base_url))
        .header("X-Emby-Token", &fixture.viewer_token)
        .json(&json!({
            "Name": "Viewer Private",
            "Ids": [pub_public]
        }))
        .send()
        .await?
        .json()
        .await?;
    let viewer_pl_id = viewer_pl_body["Id"]
        .as_str()
        .ok_or("viewer pl id")?
        .to_owned();

    // VirtualItemId rejected on POST /Playlists/{id}/Items too.
    let reject_virtual_add = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{viewer_pl_id}/Items?Ids={virtual_id}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?;
    assert_eq!(
        reject_virtual_add.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Non-admin cannot escalate own private playlist to public (403).
    let forbid_escalate = fixture
        .client
        .post(format!(
            "{}/emby/Playlists/{viewer_pl_id}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .json(&json!({ "IsPublic": true }))
        .send()
        .await?;
    assert_eq!(forbid_escalate.status(), StatusCode::FORBIDDEN);

    // other_viewer gets 404 on read and 403 on write/delete.
    let other_read = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{viewer_pl_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.other_viewer_token)
        .send()
        .await?;
    assert_eq!(other_read.status(), StatusCode::NOT_FOUND);

    let other_detail = fixture
        .client
        .get(format!(
            "{}/emby/Users/{}/Items/{viewer_pl_id}",
            fixture.base_url, fixture.other_viewer_id
        ))
        .header("X-Emby-Token", &fixture.other_viewer_token)
        .send()
        .await?;
    assert_eq!(other_detail.status(), StatusCode::NOT_FOUND);

    let other_delete = fixture
        .client
        .delete(format!("{}/emby/Items/{viewer_pl_id}", fixture.base_url))
        .header("X-Emby-Token", &fixture.other_viewer_token)
        .send()
        .await?;
    assert_eq!(other_delete.status(), StatusCode::FORBIDDEN);

    // 4. Admin creates a public playlist containing both public_movie and private_movie.
    let admin_pl_res = fixture
        .client
        .post(format!("{}/emby/Playlists", fixture.base_url))
        .header("X-Emby-Token", &fixture.admin_token)
        .json(&json!({
            "Name": "Staff Picks",
            "Overview": "Shared across users",
            "Ids": [pub_public, pub_private],
            "IsPublic": true
        }))
        .send()
        .await?;
    assert_eq!(admin_pl_res.status(), StatusCode::OK);
    let admin_pl: Value = admin_pl_res.json().await?;
    let public_pl_id = admin_pl["Id"].as_str().ok_or("public pl id")?.to_owned();

    // Admin sees both items; viewer sees only public_movie (no count/runtime leak).
    let admin_items: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{public_pl_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.admin_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(admin_items["TotalRecordCount"], 2);
    let admin_entry0 = admin_items["Items"][0]["PlaylistItemId"]
        .as_str()
        .ok_or("admin entry0")?
        .to_owned();

    let viewer_items: Value = fixture
        .client
        .get(format!(
            "{}/emby/Playlists/{public_pl_id}/Items",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(viewer_items["TotalRecordCount"], 1);
    assert_eq!(viewer_items["Items"][0]["Id"], pub_public);
    assert!(viewer_items["Items"][0]["PlaylistItemId"].is_string());

    // Browsing playlist children via /Items?ParentId={public_pl_id} matches /Playlists/{id}/Items.
    let via_parent: Value = fixture
        .client
        .get(format!(
            "{}/emby/Items?ParentId={public_pl_id}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(via_parent["TotalRecordCount"], 1);
    assert_eq!(via_parent["Items"][0]["Id"], pub_public);

    // 5. /Users/{uid}/Views now exposes the playlists virtual folder; /Items?ParentId and IncludeItemTypes=Playlist list visible playlists.
    let views_after: Value = fixture
        .client
        .get(format!(
            "{}/emby/Users/{}/Views",
            fixture.base_url, fixture.viewer_id
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    let pl_view = views_after["Items"]
        .as_array()
        .ok_or("views")?
        .iter()
        .find(|v| v["CollectionType"] == "playlists")
        .ok_or("missing playlists view")?;
    assert_eq!(pl_view["Id"], playlists_root_public_id);
    assert_eq!(pl_view["ChildCount"], 2);

    let root_items: Value = fixture
        .client
        .get(format!(
            "{}/emby/Items?ParentId={playlists_root_public_id}",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(root_items["TotalRecordCount"], 2);

    let by_type: Value = fixture
        .client
        .get(format!(
            "{}/emby/Items?IncludeItemTypes=Playlist",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.other_viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(by_type["TotalRecordCount"], 1);
    assert_eq!(by_type["Items"][0]["Id"], public_pl_id);
    assert_eq!(by_type["Items"][0]["ChildCount"], 1);
    assert_eq!(
        by_type["Items"][0]["CumulativeRunTimeTicks"],
        50_000_000_000i64
    );
    assert_eq!(by_type["Items"][0]["CanDelete"], false);

    // 6. Ancestors for playlist & playlists root folder.
    let pl_ancestors: Value = fixture
        .client
        .get(format!(
            "{}/emby/Items/{public_pl_id}/Ancestors",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pl_ancestors.as_array().map(Vec::len), Some(1));
    assert_eq!(pl_ancestors[0]["Id"], playlists_root_public_id);
    assert_eq!(pl_ancestors[0]["CollectionType"], "playlists");

    let root_ancestors: Value = fixture
        .client
        .get(format!(
            "{}/emby/Items/{playlists_root_public_id}/Ancestors",
            fixture.base_url
        ))
        .header("X-Emby-Token", &fixture.viewer_token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(root_ancestors.as_array().map(Vec::len), Some(0));

    // 7. Viewer cannot modify, add, remove, move, or delete admin's public playlist (all 403).
    assert_eq!(
        fixture
            .client
            .post(format!(
                "{}/emby/Playlists/{public_pl_id}",
                fixture.base_url
            ))
            .header("X-Emby-Token", &fixture.viewer_token)
            .json(&json!({ "Name": "Hijacked" }))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .client
            .post(format!(
                "{}/emby/Playlists/{public_pl_id}/Items?Ids={pub_public}",
                fixture.base_url
            ))
            .header("X-Emby-Token", &fixture.viewer_token)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .client
            .delete(format!(
                "{}/emby/Playlists/{public_pl_id}/Items?EntryIds={admin_entry0}",
                fixture.base_url
            ))
            .header("X-Emby-Token", &fixture.viewer_token)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .client
            .post(format!(
                "{}/emby/Playlists/{public_pl_id}/Items/{admin_entry0}/Move/0",
                fixture.base_url
            ))
            .header("X-Emby-Token", &fixture.viewer_token)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .client
            .delete(format!("{}/emby/Items/{public_pl_id}", fixture.base_url))
            .header("X-Emby-Token", &fixture.viewer_token)
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    Ok(())
}
