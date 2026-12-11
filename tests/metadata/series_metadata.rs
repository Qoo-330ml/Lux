use std::collections::BTreeMap;

use luxd::{
    application::{
        image_repairs::repair_episode_image_path_conflicts,
        libraries::LibraryService,
        metadata::{MetadataEnricher, NfoMetadata},
        nfo::{LocalNfoMetadataStore, NfoWriteService},
        people::PeopleService,
        scanner::LibraryScanner,
    },
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use uuid::Uuid;

async fn prepared_episode_with_legacy_image() -> Result<
    (
        tempfile::TempDir,
        Database,
        luxd::domain::ids::LibraryId,
        std::path::PathBuf,
        String,
    ),
    Box<dyn std::error::Error>,
> {
    let temp_dir = tempfile::tempdir()?;
    let root = temp_dir.path().join("Shows");
    let season_dir = root.join("Example Show (2024)").join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(season_dir.join("Example.Show.S01E01.mkv"), b"episode").await?;
    tokio::fs::write(
        season_dir.join("Example.Show.S01E01-thumb.jpg"),
        b"legacy-fanart",
    )
    .await?;
    let season_dir = tokio::fs::canonicalize(&season_dir).await?;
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
    let episode_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    Ok((temp_dir, database, library.id, season_dir, episode_id))
}

#[tokio::test]
async fn series_metadata_reads_tvshow_season_episode_nfo_and_images()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root = temp_dir.path().join("Shows");
    let series_dir = root.join("Example Show");
    let season_dir = series_dir.join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(
        series_dir.join("tvshow.nfo"),
        "<tvshow><title>本地剧集</title><plot>剧集简介</plot><rating>8.7</rating><votes>456</votes><tagline>剧集标语</tagline><premiered>2020-01-01</premiered><status>Ended</status><language>zh</language><genre>剧情</genre><studio>示例剧厂</studio><tmdbid>60625</tmdbid><imdbid>tt1234567</imdbid><director tmdbid=\"88\">导演甲</director><actor><name>演员甲</name><role>角色甲</role><tmdbid>9</tmdbid><order>0</order></actor><custom>keep</custom></tvshow>",
    )
    .await?;
    tokio::fs::write(series_dir.join("poster.jpg"), b"series-poster").await?;
    tokio::fs::write(series_dir.join("fanart.png"), b"series-fanart").await?;
    tokio::fs::write(
        season_dir.join("season.nfo"),
        "<season><title>本地第一季</title><plot>季简介</plot><aired>2020-01-05</aired><seasonnumber>1</seasonnumber><genre>剧情</genre></season>",
    )
    .await?;
    tokio::fs::write(season_dir.join("poster.jpg"), b"season-poster").await?;
    tokio::fs::write(season_dir.join("fanart.jpg"), b"season-fanart").await?;
    tokio::fs::write(
        season_dir.join("Example.Show.S01E01.nfo"),
        "<episodedetails><title>本地第一集</title><plot>集简介</plot><aired>2020-01-05</aired><runtime>45</runtime><episodenumber>1</episodenumber><writer tmdbid=\"99\">编剧甲</writer></episodedetails>",
    )
    .await?;
    tokio::fs::write(season_dir.join("Example.Show.S01E01.mkv"), b"episode").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_series_library(library.id).await?;

    let series_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SERIES'")
            .fetch_one(database.pool())
            .await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"tmdb":"preexisting-tmdb","tvdb":"existing-tvdb"}"#)
        .bind(&series_id)
        .execute(database.pool())
        .await?;

    let report = MetadataEnricher::new(database.clone())
        .with_people(PeopleService::new(config.config_dir.clone()))
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .enrich_series_library(library.id)
        .await?;
    assert_eq!(report.nfo_loaded, 3);
    assert_eq!(report.nfo_failed, 0);
    assert_eq!(report.images_found, 4);

    let series_title: String =
        sqlx::query_scalar("SELECT title FROM media_items WHERE item_type = 'SERIES'")
            .fetch_one(database.pool())
            .await?;
    let season_title: String =
        sqlx::query_scalar("SELECT title FROM media_items WHERE item_type = 'SEASON'")
            .fetch_one(database.pool())
            .await?;
    let episode_title: String =
        sqlx::query_scalar("SELECT title FROM media_items WHERE item_type = 'EPISODE'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(series_title, "本地剧集");
    assert_eq!(season_title, "本地第一季");
    assert_eq!(episode_title, "本地第一集");
    let series_provider_ids: String =
        sqlx::query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
            .bind(&series_id)
            .fetch_one(database.pool())
            .await?;
    let series_provider_ids =
        serde_json::from_str::<BTreeMap<String, String>>(&series_provider_ids)?;
    assert_eq!(
        series_provider_ids.get("tmdb"),
        Some(&"preexisting-tmdb".to_owned())
    );
    assert_eq!(
        series_provider_ids.get("tvdb"),
        Some(&"existing-tvdb".to_owned())
    );
    assert_eq!(
        series_provider_ids.get("imdb"),
        Some(&"tt1234567".to_owned())
    );
    let rich_nfo: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT item.item_type, cache.json
         FROM media_items item
         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
         WHERE item.item_type IN ('SERIES', 'SEASON', 'EPISODE')
         ORDER BY item.item_type",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(rich_nfo.len(), 3);
    assert!(rich_nfo.iter().all(|(_, value)| value.is_some()));
    assert!(
        rich_nfo
            .iter()
            .filter_map(|(_, value)| value.as_deref())
            .any(|value| value.contains("2020-01-05"))
    );
    assert!(
        rich_nfo
            .iter()
            .filter_map(|(_, value)| value.as_deref())
            .any(|value| value.contains("剧集标语"))
    );
    assert!(
        rich_nfo
            .iter()
            .filter_map(|(_, value)| value.as_deref())
            .any(|value| value.contains("编剧甲"))
    );
    let image_rows: Vec<(String, String)> =
        sqlx::query_as("SELECT image_type, source FROM item_images ORDER BY item_id, image_type")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(image_rows.len(), 4);
    assert!(image_rows.iter().all(|row| row.1 == "LOCAL"));

    let second = MetadataEnricher::new(database.clone())
        .enrich_series_library(library.id)
        .await?;
    assert_eq!(second.nfo_loaded, 0);
    assert_eq!(second.nfo_skipped, 3);
    assert_eq!(second.images_found, 0);

    sqlx::query("UPDATE media_items SET provider_ids_json = NULL WHERE id = ?")
        .bind(&series_id)
        .execute(database.pool())
        .await?;
    let third = MetadataEnricher::new(database.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .enrich_series_library(library.id)
        .await?;
    assert_eq!(third.nfo_loaded, 0);
    assert_eq!(third.nfo_skipped, 3);
    let restored_provider_ids: Option<String> =
        sqlx::query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
            .bind(&series_id)
            .fetch_one(database.pool())
            .await?;
    let restored_provider_ids = serde_json::from_str::<BTreeMap<String, String>>(
        restored_provider_ids
            .as_deref()
            .ok_or("provider IDs were not restored")?,
    )?;
    assert_eq!(restored_provider_ids.get("tmdb"), Some(&"60625".to_owned()));
    assert_eq!(
        restored_provider_ids.get("imdb"),
        Some(&"tt1234567".to_owned())
    );
    let actors = PeopleService::new(config.config_dir.clone())
        .list_item_actors(&series_id)
        .await?;
    assert_eq!(actors[0].name, "演员甲");
    let season_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SEASON'")
            .fetch_one(database.pool())
            .await?;
    let episode_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'EPISODE'")
            .fetch_one(database.pool())
            .await?;
    let writer = NfoWriteService::new(database.clone());
    writer
        .write_item_nfo(
            &series_id,
            &NfoMetadata {
                title: Some("改写剧集".to_owned()),
                ..NfoMetadata::default()
            },
        )
        .await?;
    writer
        .write_item_nfo(
            &season_id,
            &NfoMetadata {
                title: Some("改写季度".to_owned()),
                ..NfoMetadata::default()
            },
        )
        .await?;
    writer
        .write_item_nfo(
            &episode_id,
            &NfoMetadata {
                title: Some("改写单集".to_owned()),
                ..NfoMetadata::default()
            },
        )
        .await?;
    assert!(
        tokio::fs::read_to_string(series_dir.join("tvshow.nfo"))
            .await?
            .contains("<custom>keep</custom>")
    );
    assert!(
        tokio::fs::read_to_string(season_dir.join("season.nfo"))
            .await?
            .contains("<title>改写季度</title>")
    );
    assert!(
        tokio::fs::read_to_string(season_dir.join("Example.Show.S01E01.nfo"))
            .await?
            .contains("<title>改写单集</title>")
    );
    Ok(())
}

#[tokio::test]
async fn metadata_does_not_claim_a_legacy_episode_fanart_path_as_thumbnail()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, library_id, season_dir, episode_id) =
        prepared_episode_with_legacy_image().await?;
    let legacy_path = season_dir.join("Example.Show.S01E01-thumb.jpg");
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, source
         ) VALUES (?, ?, 'FANART', 0, ?, ?, 'TMDB')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&episode_id)
    .bind(legacy_path.to_string_lossy().as_ref())
    .bind(i64::try_from(b"legacy-fanart".len())?)
    .execute(database.pool())
    .await?;

    MetadataEnricher::new(database.clone())
        .enrich_series_library(library_id)
        .await?;

    let thumbnail_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'THUMB'",
    )
    .bind(&episode_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(thumbnail_count, 0);
    Ok(())
}

#[tokio::test]
async fn metadata_rescan_keeps_repaired_episode_thumbnail_on_its_canonical_path()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, library_id, season_dir, episode_id) =
        prepared_episode_with_legacy_image().await?;
    let legacy_path = season_dir.join("Example.Show.S01E01-thumb.jpg");
    MetadataEnricher::new(database.clone())
        .enrich_series_library(library_id)
        .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, source
         ) VALUES (?, ?, 'FANART', 0, ?, ?, 'TMDB')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&episode_id)
    .bind(legacy_path.to_string_lossy().as_ref())
    .bind(i64::try_from(b"legacy-fanart".len())?)
    .execute(database.pool())
    .await?;
    let repair = repair_episode_image_path_conflicts(&database).await?;
    assert_eq!(repair.repaired, 1);

    let canonical_path = season_dir.join("Example.Show.S01E01-thumbnail.jpg");
    let _ = MetadataEnricher::new(database.clone())
        .enrich_series_library(library_id)
        .await?;
    let thumbnail_path: String = sqlx::query_scalar(
        "SELECT local_path
         FROM item_images
         WHERE item_id = ? AND image_type = 'THUMB' AND image_index = 0",
    )
    .bind(&episode_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(thumbnail_path, canonical_path.to_string_lossy());
    Ok(())
}

#[tokio::test]
async fn series_directory_tmdb_tag_blocks_conflicting_tvshow_nfo_pollution()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root = temp_dir.path().join("Shows");
    let series_dir = root.join("中国动漫/2019/灵笼 (2019) {tmdb-91097}");
    let season_dir = series_dir.join("Season 2");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(
        season_dir.join("灵笼-S02E06.strm"),
        "https://example.invalid/ep6",
    )
    .await?;
    tokio::fs::write(
        series_dir.join("tvshow.nfo"),
        r#"<tvshow>
  <title>夏威夷特勤组</title>
  <year>2010</year>
  <plot>错误的剧集简介</plot>
  <tmdbid>32798</tmdbid>
  <imdbid>tt0118480</imdbid>
  <tvdbid>73068</tvdbid>
  <actor><name>错配演员甲</name><tmdbid>999001</tmdbid></actor>
</tvshow>"#,
    )
    .await?;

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

    let people = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let report = MetadataEnricher::new(database.clone())
        .with_people(people.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .enrich_series_library(library.id)
        .await?;
    assert_eq!(report.nfo_loaded, 0);
    assert_eq!(report.nfo_skipped, 1);

    let (series_id, title, production_year, provider_ids_json): (
        String,
        String,
        Option<i64>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT id, title, production_year, provider_ids_json
         FROM media_items WHERE item_type = 'SERIES' LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(title, "灵笼");
    assert_eq!(production_year, Some(2019));
    let provider_ids: BTreeMap<String, String> =
        serde_json::from_str(provider_ids_json.as_deref().unwrap_or("{}"))?;
    assert!(
        provider_ids
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("tmdb") && v == "91097"),
        "{provider_ids:?}"
    );
    assert!(
        !provider_ids
            .values()
            .any(|v| v == "32798" || v == "tt0118480" || v == "73068"),
        "{provider_ids:?}"
    );
    let actors = people.list_item_actors(&series_id).await?;
    assert!(actors.is_empty(), "{actors:?}");
    Ok(())
}
