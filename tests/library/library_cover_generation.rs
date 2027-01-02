use std::{fs, io::Cursor, path::Path, time::Duration};

use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};

use luxd::{
    application::{
        libraries::LibraryService,
        library_covers::{
            AUTO_LIBRARY_COVER_POSTER_COUNT, AutoLibraryCoverResult, LibraryCoverService,
        },
        scanner::ScanJobService,
        thumbnails::ThumbnailService,
    },
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use uuid::Uuid;

fn png_1x1() -> Result<Vec<u8>, image::ImageError> {
    let image = RgbaImage::from_pixel(1, 1, Rgba([32, 96, 160, 255]));
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(image).write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)?;
    Ok(bytes)
}

fn config(root: &Path) -> Config {
    Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address is valid"),
        config_dir: root.join("config"),
    }
}

async fn add_typed_posters(
    database: &Database,
    library_id: &str,
    item_type: &str,
    directory: &Path,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(directory)?;
    let png = png_1x1()?;
    for index in 0..count {
        let item_id = Uuid::now_v7().to_string();
        let poster_path = directory.join(format!("{item_type}-poster-{index}-{item_id}.png"));
        fs::write(&poster_path, &png)?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, ?, ?, ?, 'PENDING')",
        )
        .bind(&item_id)
        .bind(library_id)
        .bind(item_type)
        .bind(format!("{item_type} {index}"))
        .bind(format!("{item_type} {index}"))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (
                id, item_id, image_type, image_index, local_path, file_size, source
             ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'LOCAL')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&item_id)
        .bind(poster_path.to_string_lossy().as_ref())
        .bind(i64::try_from(png.len())?)
        .execute(database.pool())
        .await?;
    }
    Ok(())
}

async fn add_posters(
    database: &Database,
    library_id: &str,
    directory: &Path,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    add_typed_posters(database, library_id, "MOVIE", directory, count).await
}

#[tokio::test]
async fn auto_cover_waits_for_nine_posters_then_runs_only_once()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&config(temp_dir.path())).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("中文媒体库", LibraryKind::Movie, true)
        .await?;
    let scan_root = temp_dir.path().join("Movies");
    fs::create_dir_all(&scan_root)?;
    libraries
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let poster_dir = scan_root.join("posters");
    add_posters(&database, &library.id.to_string(), &poster_dir, 8).await?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::BelowThreshold
    );
    let registered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_task_configs
         WHERE owner_type = 'LIBRARY' AND owner_id = ? AND task_type = 'AUTO_LIBRARY_COVER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(registered, 0);

    add_posters(&database, &library.id.to_string(), &poster_dir, 1).await?;
    let jobs = ScanJobService::new(database.clone()).with_library_covers(covers.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let generated_path = LibraryService::new(database.clone())
        .list_libraries()
        .await?
        .into_iter()
        .find(|view| view.library.id == library.id)
        .and_then(|view| view.library.cover_image_path)
        .expect("generated cover path");
    assert!(generated_path.contains("auto"));
    assert!(
        temp_dir
            .path()
            .join("config/library-covers")
            .join(&generated_path)
            .is_file()
    );
    let generated = fs::read(
        temp_dir
            .path()
            .join("config/library-covers")
            .join(&generated_path),
    )?;
    let generated_image = image::load_from_memory(&generated)?;
    assert_eq!(generated_image.dimensions(), (1280, 720));

    assert_eq!(
        covers.run_manually(library.id).await?,
        AutoLibraryCoverResult::Generated
    );
    let cover_jobs: Vec<(i64, String, i64, i64)> = sqlx::query_as(
        "SELECT is_manual, status, processed_count, total_count
         FROM library_cover_jobs WHERE library_id = ? ORDER BY created_at, id",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        cover_jobs,
        vec![
            (0, "COMPLETED".to_owned(), 1, 1),
            (1, "COMPLETED".to_owned(), 1, 1),
        ]
    );

    let manual_png = png_1x1()?;
    let manual = covers.store(library.id, "image/png", &manual_png).await?;
    assert_eq!(fs::read(manual.path)?, manual_png);
    assert!(
        !temp_dir
            .path()
            .join("config/library-covers")
            .join(generated_path)
            .exists()
    );

    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::ExistingCover
    );
    let registered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_task_configs
         WHERE owner_type = 'LIBRARY' AND owner_id = ? AND task_type = 'AUTO_LIBRARY_COVER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(registered, 1);
    let task: (Option<String>, i64, String) = sqlx::query_as(
        "SELECT cron_or_interval, is_enabled, resource_limit_json
         FROM scheduled_task_configs
         WHERE owner_type = 'LIBRARY' AND owner_id = ? AND task_type = 'AUTO_LIBRARY_COVER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(task, (None, 0, r#"{}"#.to_owned()));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn auto_cover_runs_before_unrelated_postprocessing_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = config(temp_dir.path());
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("中文电视剧", LibraryKind::Series, true)
        .await?;
    let scan_root = temp_dir.path().join("Shows");
    fs::create_dir_all(&scan_root)?;
    LibraryService::new(database.clone())
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;
    add_typed_posters(
        &database,
        &library.id.to_string(),
        "SERIES",
        &scan_root.join("posters"),
        AUTO_LIBRARY_COVER_POSTER_COUNT,
    )
    .await?;
    fs::write(scan_root.join("Broken.Show.S01E01.mkv"), b"fixture")?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    let thumbnails =
        ThumbnailService::with_runner(database.clone(), "false", Duration::from_secs(5));
    let jobs = ScanJobService::new(database.clone()).with_library_covers(covers);
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    jobs.run_to_completion_with_metadata_and_thumbnails(&job.id, 100, None, None, Some(thumbnails))
        .await?;

    let scan_status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(scan_status, "COMPLETED");

    let cover_path: Option<String> =
        sqlx::query_scalar("SELECT cover_image_path FROM libraries WHERE id = ?")
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    let poster_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT ii.item_id) FROM item_images ii
         JOIN media_items mi ON mi.id = ii.item_id
         WHERE mi.library_id = ? AND ii.image_type = 'POSTER' AND ii.image_index = 0",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let cover_jobs: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT status, error FROM library_cover_jobs WHERE library_id = ?")
            .bind(library.id.to_string())
            .fetch_all(database.pool())
            .await?;
    assert!(
        cover_path.is_some(),
        "cover generation must not depend on thumbnails; posters={poster_count}, jobs={cover_jobs:?}"
    );

    let registered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_task_configs
         WHERE owner_type = 'LIBRARY' AND owner_id = ? AND task_type = 'AUTO_LIBRARY_COVER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(registered, 1);
    Ok(())
}

#[tokio::test]
async fn auto_cover_reconciles_existing_eligible_libraries()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = config(temp_dir.path());
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("已有海报的电视剧", LibraryKind::Series, true)
        .await?;
    let scan_root = temp_dir.path().join("Shows");
    fs::create_dir_all(&scan_root)?;
    libraries
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;
    add_typed_posters(
        &database,
        &library.id.to_string(),
        "SERIES",
        &scan_root.join("posters"),
        AUTO_LIBRARY_COVER_POSTER_COUNT,
    )
    .await?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    assert_eq!(covers.reconcile_auto_library_covers().await?, 1);

    let cover_path: Option<String> =
        sqlx::query_scalar("SELECT cover_image_path FROM libraries WHERE id = ?")
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert!(cover_path.is_some());
    Ok(())
}

#[tokio::test]
async fn auto_cover_reads_posters_from_metadata_library() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = config(temp_dir.path());
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("中文媒体库", LibraryKind::Movie, true)
        .await?;
    let scan_root = temp_dir.path().join("Movies");
    fs::create_dir_all(&scan_root)?;
    libraries
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let metadata_library = config.config_dir.join("metadata/library/aa");
    add_posters(
        &database,
        &library.id.to_string(),
        &metadata_library,
        AUTO_LIBRARY_COVER_POSTER_COUNT,
    )
    .await?;
    let covers =
        LibraryCoverService::new(database.clone(), config.config_dir.join("library-covers"))
            .with_metadata_directory(config.config_dir.join("metadata"));

    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::Generated
    );
    let generated_path = LibraryService::new(database)
        .list_libraries()
        .await?
        .into_iter()
        .find(|view| view.library.id == library.id)
        .and_then(|view| view.library.cover_image_path)
        .ok_or("generated cover path")?;
    assert!(
        config
            .config_dir
            .join("library-covers")
            .join(generated_path)
            .is_file()
    );
    Ok(())
}

#[tokio::test]
async fn uploaded_cover_prevents_auto_registration_and_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&config(temp_dir.path())).await?;
    let library = LibraryService::new(database.clone())
        .create_library("中文媒体库", LibraryKind::Movie, true)
        .await?;
    let poster_dir = temp_dir.path().join("posters");
    add_posters(&database, &library.id.to_string(), &poster_dir, 9).await?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    let png = png_1x1()?;
    let manual = covers.store(library.id, "image/png", &png).await?;
    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::ExistingCover
    );
    assert_eq!(fs::read(manual.path)?, png);

    let registered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scheduled_task_configs
         WHERE owner_type = 'LIBRARY' AND owner_id = ? AND task_type = 'AUTO_LIBRARY_COVER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(registered, 0);
    Ok(())
}

#[tokio::test]
async fn series_auto_cover_uses_only_unique_series_posters_not_seasons_or_episodes()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&config(temp_dir.path())).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("动漫", LibraryKind::Series, true)
        .await?;
    let scan_root = temp_dir.path().join("Anime");
    fs::create_dir_all(&scan_root)?;
    libraries
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let poster_dir = scan_root.join("posters");
    fs::create_dir_all(&poster_dir)?;
    let png = png_1x1()?;
    let library_id = library.id.to_string();

    // 1 series with 5 seasons and 20 episodes (all with POSTER rows) must count as only 1 show.
    let first_series_id = Uuid::now_v7().to_string();
    let first_series_poster = poster_dir.join("series-0.png");
    fs::write(&first_series_poster, &png)?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'SERIES', 'Show 0', 'show 0', 'LOCAL_CONFIRMED')",
    )
    .bind(&first_series_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'series-tag-0', 'LOCAL')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&first_series_id)
    .bind(first_series_poster.to_string_lossy().as_ref())
    .bind(i64::try_from(png.len())?)
    .execute(database.pool())
    .await?;

    for season_index in 1..=5_i64 {
        let season_id = Uuid::now_v7().to_string();
        let season_poster = poster_dir.join(format!("season-{season_index}.png"));
        fs::write(&season_poster, &png)?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, parent_id, series_id, season_number,
                title, sort_title, identification_status
             ) VALUES (?, ?, 'SEASON', ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&season_id)
        .bind(&library_id)
        .bind(&first_series_id)
        .bind(&first_series_id)
        .bind(season_index)
        .bind(format!("Season {season_index}"))
        .bind(format!("season {season_index}"))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (
                id, item_id, image_type, image_index, local_path, file_size, content_tag, source
             ) VALUES (?, ?, 'POSTER', 0, ?, ?, ?, 'LOCAL')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&season_id)
        .bind(season_poster.to_string_lossy().as_ref())
        .bind(i64::try_from(png.len())?)
        .bind(format!("season-tag-{season_index}"))
        .execute(database.pool())
        .await?;

        for ep_index in 1..=4_i64 {
            let ep_id = Uuid::now_v7().to_string();
            let ep_poster = poster_dir.join(format!("ep-{season_index}-{ep_index}.png"));
            fs::write(&ep_poster, &png)?;
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, parent_id, series_id, season_number, episode_number,
                    title, sort_title, identification_status
                 ) VALUES (?, ?, 'EPISODE', ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(&ep_id)
            .bind(&library_id)
            .bind(&season_id)
            .bind(&first_series_id)
            .bind(season_index)
            .bind(ep_index)
            .bind(format!("Ep {season_index}-{ep_index}"))
            .bind(format!("ep {season_index}-{ep_index}"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, file_size, content_tag, source
                 ) VALUES (?, ?, 'POSTER', 0, ?, ?, ?, 'LOCAL')",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(&ep_id)
            .bind(ep_poster.to_string_lossy().as_ref())
            .bind(i64::try_from(png.len())?)
            .bind(format!("ep-tag-{season_index}-{ep_index}"))
            .execute(database.pool())
            .await?;
        }
    }

    // Add 7 more unique series (total 8 unique series so far).
    for index in 1..8_usize {
        let series_id = Uuid::now_v7().to_string();
        let poster_path = poster_dir.join(format!("series-{index}.png"));
        fs::write(&poster_path, &png)?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'SERIES', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&series_id)
        .bind(&library_id)
        .bind(format!("Show {index}"))
        .bind(format!("show {index}"))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (
                id, item_id, image_type, image_index, local_path, file_size, content_tag, source
             ) VALUES (?, ?, 'POSTER', 0, ?, ?, ?, 'LOCAL')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&series_id)
        .bind(poster_path.to_string_lossy().as_ref())
        .bind(i64::try_from(png.len())?)
        .bind(format!("series-tag-{index}"))
        .execute(database.pool())
        .await?;
    }

    // Add 3 duplicate candidates that must NOT count as a 9th unique show:
    // 1) A merged duplicate series row (`merged_into_item_id` set)
    let merged_series_id = Uuid::now_v7().to_string();
    let merged_poster = poster_dir.join("series-merged.png");
    fs::write(&merged_poster, &png)?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status, merged_into_item_id
         ) VALUES (?, ?, 'SERIES', 'Show 0 Merged', 'show 0 merged', 'LOCAL_CONFIRMED', ?)",
    )
    .bind(&merged_series_id)
    .bind(&library_id)
    .bind(&first_series_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'series-merged-tag', 'LOCAL')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&merged_series_id)
    .bind(merged_poster.to_string_lossy().as_ref())
    .bind(i64::try_from(png.len())?)
    .execute(database.pool())
    .await?;

    // 2) An unmerged series pointing to the exact same poster file path as Show 0
    let shared_path_series_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'SERIES', 'Show Shared Path', 'show shared path', 'LOCAL_CONFIRMED')",
    )
    .bind(&shared_path_series_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, source
         ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'LOCAL')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&shared_path_series_id)
    .bind(first_series_poster.to_string_lossy().as_ref())
    .bind(i64::try_from(png.len())?)
    .execute(database.pool())
    .await?;

    // 3) An unmerged series with a separate file that has the same content_tag as Show 0
    let same_tag_series_id = Uuid::now_v7().to_string();
    let same_tag_poster = poster_dir.join("series-same-tag.png");
    fs::write(&same_tag_poster, &png)?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'SERIES', 'Show Same Tag', 'show same tag', 'LOCAL_CONFIRMED')",
    )
    .bind(&same_tag_series_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'series-tag-0', 'LOCAL')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&same_tag_series_id)
    .bind(same_tag_poster.to_string_lossy().as_ref())
    .bind(i64::try_from(png.len())?)
    .execute(database.pool())
    .await?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::BelowThreshold,
        "seasons, episodes, merged duplicates, shared paths, and duplicate content_tags must not reach the 9-poster threshold"
    );

    // Adding the 9th unique series reaches the threshold and generates the cover.
    let ninth_series_id = Uuid::now_v7().to_string();
    let ninth_poster = poster_dir.join("series-8.png");
    fs::write(&ninth_poster, &png)?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'SERIES', 'Show 8', 'show 8', 'LOCAL_CONFIRMED')",
    )
    .bind(&ninth_series_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (
            id, item_id, image_type, image_index, local_path, file_size, content_tag, source
         ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'series-tag-8', 'LOCAL')",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&ninth_series_id)
    .bind(ninth_poster.to_string_lossy().as_ref())
    .bind(i64::try_from(png.len())?)
    .execute(database.pool())
    .await?;

    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::Generated
    );
    Ok(())
}

#[tokio::test]
async fn mixed_auto_cover_uses_movie_and_series_posters_only()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&config(temp_dir.path())).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("综艺、纪录片", LibraryKind::Mixed, true)
        .await?;
    let scan_root = temp_dir.path().join("Mixed");
    fs::create_dir_all(&scan_root)?;
    libraries
        .add_root(library.id, scan_root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let poster_dir = scan_root.join("posters");
    let library_id = library.id.to_string();

    add_typed_posters(&database, &library_id, "MOVIE", &poster_dir, 4).await?;
    add_typed_posters(&database, &library_id, "SERIES", &poster_dir, 4).await?;
    add_typed_posters(&database, &library_id, "SEASON", &poster_dir, 6).await?;
    add_typed_posters(&database, &library_id, "EPISODE", &poster_dir, 12).await?;

    let covers = LibraryCoverService::new(
        database.clone(),
        temp_dir.path().join("config/library-covers"),
    );
    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::BelowThreshold,
        "4 movies + 4 series = 8 top-level posters; seasons and episodes must not count"
    );

    add_typed_posters(&database, &library_id, "SERIES", &poster_dir, 1).await?;
    assert_eq!(
        covers.generate_if_eligible(library.id).await?,
        AutoLibraryCoverResult::Generated
    );
    Ok(())
}
