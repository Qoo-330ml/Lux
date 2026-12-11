use luxd::{
    api::{AppState, app_with_state},
    application::{libraries::LibraryService, scanner::LibraryScanner, setup::SetupService},
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::StatusCode;
use reqwest::header::AUTHORIZATION;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::net::TcpListener;

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn emby_public_id(id: &str) -> String {
    uuid::Uuid::parse_str(id)
        .map(|uuid| uuid.as_u128().to_string())
        .unwrap_or_else(|_| id.to_owned())
}

async fn start_server(
    config: Config,
    database: Database,
    setup: SetupService,
) -> Result<(String, AbortOnDrop), Box<dyn std::error::Error>> {
    let app = app_with_state(AppState::ready(
        config,
        database.clone(),
        setup,
        WebAuthService::new(database.clone())?,
        EmbyAuthService::new(database)?,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{address}"), AbortOnDrop(task)))
}

async fn get_json(
    client: &reqwest::Client,
    token: &str,
    url: &str,
    query: &[(&str, &str)],
) -> Result<Value, Box<dyn std::error::Error>> {
    let response = client
        .get(url)
        .query(query)
        .header("X-Emby-Token", token)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    assert_eq!(status, StatusCode::OK, "GET {url} failed: {body}");
    Ok(serde_json::from_str(&body)?)
}

async fn emby_login(
    client: &reqwest::Client,
    base_url: &str,
    username: &str,
    password: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="StrmPathTest", Device="Mac", DeviceId="strm-series-season-path", Version="1""#,
        )
        .json(&json!({ "Username": username, "Pw": password }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    Ok(body["AccessToken"]
        .as_str()
        .ok_or("missing access token")?
        .to_owned())
}

#[tokio::test]
async fn emby_series_and_seasons_expose_strm_directory_paths_without_leaking_local_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup
        .complete("Admin", "Administrator", "correct password")
        .await?;
    let user_id = admin.id.to_string();

    let libraries = LibraryService::new(database.clone());
    let shows_library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let bare_library = libraries
        .create_library("Bare Shows", LibraryKind::Series, false)
        .await?;

    let shows_root = temp_dir.path().join("shows");
    let nested_show_dir = shows_root
        .join("2019")
        .join("Ling Cage (2019) {tmdb-91097}");
    let nested_season_2_dir = nested_show_dir.join("Season 02");
    let standard_show_dir = shows_root.join("Standard Show");
    let standard_season_1_dir = standard_show_dir.join("Season 01");
    let standard_specials_dir = standard_show_dir.join("Specials");
    let flat_show_dir = shows_root.join("Flat Show");
    let local_show_dir = shows_root.join("Local Show");
    let local_season_1_dir = local_show_dir.join("Season 01");
    let bare_root = temp_dir.path().join("bare-shows");

    for directory in [
        &nested_season_2_dir,
        &standard_season_1_dir,
        &standard_specials_dir,
        &flat_show_dir,
        &local_season_1_dir,
        &bare_root,
    ] {
        tokio::fs::create_dir_all(directory).await?;
    }

    tokio::fs::write(
        nested_season_2_dir.join("Ling Cage S02E01.strm"),
        "https://cdn.example.invalid/ling-cage/s02e01.mkv\n",
    )
    .await?;
    tokio::fs::write(
        nested_season_2_dir.join("Ling Cage S02E02.strm"),
        "https://cdn.example.invalid/ling-cage/s02e02.mkv\n",
    )
    .await?;
    tokio::fs::write(
        standard_season_1_dir.join("Standard Show.S01E01.strm"),
        "https://cdn.example.invalid/standard/s01e01.mkv\n",
    )
    .await?;
    tokio::fs::write(
        standard_specials_dir.join("Standard Show.S00E01.strm"),
        "https://cdn.example.invalid/standard/s00e01.mkv\n",
    )
    .await?;
    tokio::fs::write(
        flat_show_dir.join("Flat Show.S01E01.strm"),
        "https://cdn.example.invalid/flat/s01e01.mkv\n",
    )
    .await?;
    tokio::fs::write(
        local_season_1_dir.join("Local Show.S01E01.mkv"),
        b"local video bytes",
    )
    .await?;
    tokio::fs::write(
        bare_root.join("Bare.S01E01.strm"),
        "https://cdn.example.invalid/bare/s01e01.mkv\n",
    )
    .await?;

    libraries
        .add_root(shows_library.id, shows_root.to_str().ok_or("utf8 root")?)
        .await?;
    libraries
        .add_root(bare_library.id, bare_root.to_str().ok_or("utf8 bare root")?)
        .await?;
    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_series_library(shows_library.id).await?;
    scanner.scan_series_library(bare_library.id).await?;

    let canonical_shows_root = tokio::fs::canonicalize(&shows_root).await?;
    let canonical_bare_root = tokio::fs::canonicalize(&bare_root).await?;
    let expected_nested_series = canonical_shows_root
        .join("2019")
        .join("Ling Cage (2019) {tmdb-91097}")
        .to_string_lossy()
        .into_owned();
    let expected_nested_season_2 = canonical_shows_root
        .join("2019")
        .join("Ling Cage (2019) {tmdb-91097}")
        .join("Season 02")
        .to_string_lossy()
        .into_owned();
    let expected_standard_series = canonical_shows_root
        .join("Standard Show")
        .to_string_lossy()
        .into_owned();
    let expected_standard_season_1 = canonical_shows_root
        .join("Standard Show")
        .join("Season 01")
        .to_string_lossy()
        .into_owned();
    let expected_standard_specials = canonical_shows_root
        .join("Standard Show")
        .join("Specials")
        .to_string_lossy()
        .into_owned();
    let expected_flat_series = canonical_shows_root
        .join("Flat Show")
        .to_string_lossy()
        .into_owned();

    // Seed a truly empty SERIES (`has_available_source = 0`, hidden by catalog visibility) and a
    // visible empty SERIES (`has_available_source = 1`, 0 episodes) to verify placeholder fallback.
    let hidden_empty_series_id = uuid::Uuid::now_v7().to_string();
    let visible_empty_series_id = uuid::Uuid::now_v7().to_string();
    let shows_library_id = shows_library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             identity_key, has_available_source
         ) VALUES
             (?, ?, 'SERIES', 'Hidden Empty Show', 'hidden empty show', 'LOCAL_CONFIRMED',
              'series:hidden-empty-show', 0),
             (?, ?, 'SERIES', 'Empty Show', 'empty show', 'LOCAL_CONFIRMED',
              'series:empty-show', 1)",
    )
    .bind(&hidden_empty_series_id)
    .bind(&shows_library_id)
    .bind(&visible_empty_series_id)
    .bind(&shows_library_id)
    .execute(database.pool())
    .await?;

    let (base_url, _server) = start_server(config, database.clone(), setup).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let token = emby_login(&client, &base_url, "Admin", "correct password").await?;

    // 1. Series list via /Users/{id}/Items?IncludeItemTypes=Series&Fields=Path
    let list_body = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items"),
        &[
            ("ParentId", emby_public_id(&shows_library_id).as_str()),
            ("IncludeItemTypes", "Series"),
            ("Fields", "Path"),
        ],
    )
    .await?;
    let series_by_name: HashMap<String, Value> = list_body["Items"]
        .as_array()
        .ok_or("missing Items array")?
        .iter()
        .filter_map(|item| Some((item["Name"].as_str()?.to_owned(), item.clone())))
        .collect();

    let nested_series = series_by_name
        .get("Ling Cage")
        .ok_or("missing Ling Cage series")?;
    assert_eq!(nested_series["Path"], expected_nested_series);

    let standard_series = series_by_name
        .get("Standard Show")
        .ok_or("missing Standard Show series")?;
    assert_eq!(standard_series["Path"], expected_standard_series);

    let flat_series = series_by_name
        .get("Flat Show")
        .ok_or("missing Flat Show series")?;
    assert_eq!(flat_series["Path"], expected_flat_series);

    let local_series = series_by_name
        .get("Local Show")
        .ok_or("missing Local Show series")?;
    assert_eq!(
        local_series["Path"],
        format!("/media/{shows_library_id}/Local Show")
    );

    // /Items?IncludeItemTypes=Series&Fields=Path returns the same paths.
    let global_list_body = get_json(
        &client,
        &token,
        &format!("{base_url}/Items"),
        &[
            ("ParentId", emby_public_id(&shows_library_id).as_str()),
            ("IncludeItemTypes", "Series"),
            ("Fields", "Path"),
        ],
    )
    .await?;
    let global_nested = global_list_body["Items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["Name"] == "Ling Cage"))
        .ok_or("missing Ling Cage in /Items")?;
    assert_eq!(global_nested["Path"], expected_nested_series);

    // 2. Series detail via /Users/{id}/Items/{series_id} (default & Fields=Path) and /Items/{series_id}
    let nested_series_id = nested_series["Id"].as_str().ok_or("series id")?;
    for url in [
        format!("{base_url}/Users/{user_id}/Items/{nested_series_id}"),
        format!("{base_url}/Users/{user_id}/Items/{nested_series_id}?Fields=Path"),
        format!("{base_url}/Items/{nested_series_id}"),
    ] {
        let detail = get_json(&client, &token, &url, &[]).await?;
        assert_eq!(detail["Path"], expected_nested_series, "url={url}");
    }

    let local_series_id = local_series["Id"].as_str().ok_or("local series id")?;
    let local_series_detail = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items/{local_series_id}"),
        &[],
    )
    .await?;
    assert_eq!(
        local_series_detail["Path"],
        format!("/media/{shows_library_id}/Local Show")
    );

    // 3. Seasons via /Shows/{id}/Seasons?Fields=Path and /Users/{id}/Items?ParentId={series_id}&Fields=Path
    let nested_seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{nested_series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    let nested_s2 = nested_seasons["Items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["IndexNumber"] == 2))
        .ok_or("missing nested Season 02")?;
    assert_eq!(nested_s2["Path"], expected_nested_season_2);

    let nested_seasons_via_items = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items"),
        &[("ParentId", nested_series_id), ("Fields", "Path")],
    )
    .await?;
    assert_eq!(
        nested_seasons_via_items["Items"][0]["Path"],
        expected_nested_season_2
    );

    let nested_s2_id = nested_s2["Id"].as_str().ok_or("season 2 id")?;
    for url in [
        format!("{base_url}/Users/{user_id}/Items/{nested_s2_id}"),
        format!("{base_url}/Users/{user_id}/Items/{nested_s2_id}?Fields=Path"),
        format!("{base_url}/Items/{nested_s2_id}"),
    ] {
        let season_detail = get_json(&client, &token, &url, &[]).await?;
        assert_eq!(season_detail["Path"], expected_nested_season_2, "url={url}");
    }

    // Standard Season 01 + Specials
    let standard_series_id = standard_series["Id"].as_str().ok_or("standard series id")?;
    let standard_seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{standard_series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    let standard_season_paths: HashMap<i64, String> = standard_seasons["Items"]
        .as_array()
        .ok_or("standard seasons array")?
        .iter()
        .filter_map(|item| {
            Some((
                item["IndexNumber"].as_i64()?,
                item["Path"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(
        standard_season_paths.get(&1).map(String::as_str),
        Some(expected_standard_season_1.as_str())
    );
    assert_eq!(
        standard_season_paths.get(&0).map(String::as_str),
        Some(expected_standard_specials.as_str())
    );

    // Flat show season falls back to the show directory (not root)
    let flat_series_id = flat_series["Id"].as_str().ok_or("flat series id")?;
    let flat_seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{flat_series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    assert_eq!(flat_seasons["Items"][0]["Path"], expected_flat_series);

    // Local .mkv season keeps placeholder path
    let local_seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{local_series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    let local_s1 = &local_seasons["Items"][0];
    assert_eq!(
        local_s1["Path"],
        format!("/media/{shows_library_id}/Season 01")
    );
    let local_s1_id = local_s1["Id"].as_str().ok_or("local season id")?;
    let local_s1_detail = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items/{local_s1_id}"),
        &[],
    )
    .await?;
    assert_eq!(
        local_s1_detail["Path"],
        format!("/media/{shows_library_id}/Season 01")
    );

    // Ancestors of a nested episode resolve Season and Series real STRM directories as well.
    let nested_episodes = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{nested_series_id}/Episodes"),
        &[("Fields", "Path")],
    )
    .await?;
    let nested_ep_id = nested_episodes["Items"][0]["Id"]
        .as_str()
        .ok_or("nested episode id")?;
    let ancestors = get_json(
        &client,
        &token,
        &format!("{base_url}/Items/{nested_ep_id}/Ancestors"),
        &[("Fields", "Path")],
    )
    .await?;
    let ancestor_items = ancestors.as_array().ok_or("ancestors array")?;
    assert_eq!(ancestor_items[0]["Type"], "Season");
    assert_eq!(ancestor_items[0]["Path"], expected_nested_season_2);
    assert_eq!(ancestor_items[1]["Type"], "Series");
    assert_eq!(ancestor_items[1]["Path"], expected_nested_series);

    // 4. Empty series without episodes never leaks a path: hidden empty series stays 404, while
    // a catalog-visible empty series retains the `/media/{library_id}/{title}` placeholder Path.
    let hidden_empty_response = client
        .get(format!(
            "{base_url}/Users/{user_id}/Items/{}",
            emby_public_id(&hidden_empty_series_id)
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await?;
    assert_eq!(hidden_empty_response.status(), StatusCode::NOT_FOUND);

    let empty_public_id = emby_public_id(&visible_empty_series_id);
    let empty_detail = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items/{empty_public_id}"),
        &[],
    )
    .await?;
    assert_eq!(
        empty_detail["Path"],
        format!("/media/{shows_library_id}/Empty Show")
    );
    let empty_lookup = get_json(
        &client,
        &token,
        &format!("{base_url}/Items"),
        &[("Ids", empty_public_id.as_str()), ("Fields", "Path")],
    )
    .await?;
    assert_eq!(
        empty_lookup["Items"][0]["Path"],
        format!("/media/{shows_library_id}/Empty Show")
    );

    // 5. Bare episode directly under <root> never leaks <root> on SERIES or SEASON.
    let bare_library_id = bare_library.id.to_string();
    let bare_list = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items"),
        &[
            ("ParentId", emby_public_id(&bare_library_id).as_str()),
            ("IncludeItemTypes", "Series"),
            ("Fields", "Path"),
        ],
    )
    .await?;
    let bare_series = &bare_list["Items"][0];
    let bare_series_name = bare_series["Name"]
        .as_str()
        .ok_or("missing bare series name")?;
    assert_eq!(
        bare_series["Path"],
        format!("/media/{bare_library_id}/{bare_series_name}")
    );
    assert_ne!(
        bare_series["Path"],
        canonical_bare_root.to_string_lossy().as_ref()
    );
    let bare_series_id = bare_series["Id"].as_str().ok_or("missing bare series id")?;
    let bare_seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{bare_series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    let bare_season = &bare_seasons["Items"][0];
    let bare_season_name = bare_season["Name"]
        .as_str()
        .ok_or("missing bare season name")?;
    assert_eq!(
        bare_season["Path"],
        format!("/media/{bare_library_id}/{bare_season_name}")
    );
    assert_ne!(
        bare_season["Path"],
        canonical_bare_root.to_string_lossy().as_ref()
    );
    Ok(())
}

#[tokio::test]
async fn emby_mixed_mkv_and_strm_seasons_only_expose_strm_season_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup
        .complete("Admin", "Administrator", "correct password")
        .await?;
    let user_id = admin.id.to_string();

    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Mixed Shows", LibraryKind::Series, false)
        .await?;
    let library_id = library.id.to_string();
    let root = temp_dir.path().join("mixed-shows");
    let show_dir = root.join("Mixed Show");
    let s1_dir = show_dir.join("Season 01");
    let s2_dir = show_dir.join("Season 02");
    tokio::fs::create_dir_all(&s1_dir).await?;
    tokio::fs::create_dir_all(&s2_dir).await?;
    tokio::fs::write(s1_dir.join("Mixed Show.S01E01.mkv"), b"local mkv").await?;
    tokio::fs::write(
        s2_dir.join("Mixed Show.S02E01.strm"),
        "https://cdn.example.invalid/mixed/s02e01.mkv\n",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;

    let canonical_root = tokio::fs::canonicalize(&root).await?;
    let expected_series_path = canonical_root
        .join("Mixed Show")
        .to_string_lossy()
        .into_owned();
    let expected_s2_path = canonical_root
        .join("Mixed Show")
        .join("Season 02")
        .to_string_lossy()
        .into_owned();

    let (base_url, _server) = start_server(config, database.clone(), setup).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let token = emby_login(&client, &base_url, "Admin", "correct password").await?;

    let list_body = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items"),
        &[
            ("ParentId", emby_public_id(&library_id).as_str()),
            ("IncludeItemTypes", "Series"),
            ("Fields", "Path"),
        ],
    )
    .await?;
    let series = &list_body["Items"][0];
    assert_eq!(series["Path"], expected_series_path);
    let series_id = series["Id"].as_str().ok_or("missing series id")?;

    let seasons = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{series_id}/Seasons"),
        &[("Fields", "Path")],
    )
    .await?;
    let seasons_by_index: HashMap<i64, Value> = seasons["Items"]
        .as_array()
        .ok_or("seasons array")?
        .iter()
        .filter_map(|item| Some((item["IndexNumber"].as_i64()?, item.clone())))
        .collect();
    assert_eq!(
        seasons_by_index[&1]["Path"],
        format!("/media/{library_id}/Season 01")
    );
    assert_eq!(seasons_by_index[&2]["Path"], expected_s2_path);

    let without_path = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items"),
        &[
            ("ParentId", emby_public_id(&library_id).as_str()),
            ("IncludeItemTypes", "Series"),
            ("Fields", "Overview"),
        ],
    )
    .await?;
    assert!(without_path["Items"][0].get("Path").is_none());

    // Local episodes must expose a non-null synthetic MediaSources[].Path
    // without leaking the host filesystem root, while STRM episodes keep
    // their raw external target URL.
    let episodes = get_json(
        &client,
        &token,
        &format!("{base_url}/Shows/{series_id}/Episodes"),
        &[
            ("UserId", user_id.as_str()),
            ("Fields", "Path,MediaSources"),
        ],
    )
    .await?;
    let episodes_by_season: HashMap<i64, Value> = episodes["Items"]
        .as_array()
        .ok_or("episodes array")?
        .iter()
        .filter_map(|item| Some((item["ParentIndexNumber"].as_i64()?, item.clone())))
        .collect();
    let local_episode = &episodes_by_season[&1];
    let strm_episode = &episodes_by_season[&2];
    let expected_local_source_path = format!("/media/{library_id}/Mixed Show.S01E01.mkv");
    let canonical_root_str = canonical_root.to_string_lossy();
    assert_eq!(
        local_episode["MediaSources"][0]["Path"],
        expected_local_source_path
    );
    assert!(
        !local_episode["MediaSources"][0]["Path"]
            .as_str()
            .unwrap_or("")
            .contains(canonical_root_str.as_ref())
    );
    assert_eq!(
        strm_episode["MediaSources"][0]["Path"],
        "https://cdn.example.invalid/mixed/s02e01.mkv"
    );

    let local_episode_id = local_episode["Id"].as_str().ok_or("local episode id")?;
    let local_episode_detail = get_json(
        &client,
        &token,
        &format!("{base_url}/Users/{user_id}/Items/{local_episode_id}"),
        &[],
    )
    .await?;
    assert_eq!(
        local_episode_detail["MediaSources"][0]["Path"],
        expected_local_source_path
    );

    let playback_response = client
        .post(format!(
            "{base_url}/Items/{local_episode_id}/PlaybackInfo?UserId={user_id}"
        ))
        .header("X-Emby-Token", &token)
        .json(&serde_json::json!({}))
        .send()
        .await?;
    assert_eq!(playback_response.status(), reqwest::StatusCode::OK);
    let playback_body: Value = playback_response.json().await?;
    assert_eq!(
        playback_body["MediaSources"][0]["Path"],
        expected_local_source_path
    );
    Ok(())
}
