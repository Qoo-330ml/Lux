use std::{path::Path, sync::Arc, time::Duration};

use crate::common::{TestScraper, TestScraperConfig};
use luxd::{
    application::{
        access::{AccessPrincipal, MediaAccessService},
        admin_events::{UserEventHub, UserEventScope},
        catalog::{CatalogFilter, CatalogService},
        libraries::LibraryService,
        nfo::LocalNfoMetadataStore,
        probe::{FfprobeRunner, MediaProbeService},
        reidentify::{MetadataReidentifyError, MetadataReidentifyService},
        scanner::{
            BACKGROUND_SCAN_BATCH_SIZE, IncrementalScanChange, ScanJobError, ScanJobService,
        },
        scraper::ScraperProvider,
        thumbnails::ThumbnailService,
        watch::ChangeKind,
        webhooks::WebhookService,
    },
    config::Config,
    domain::ids::UserId,
    library::LibraryKind,
    observability::logs::{LogStore, ScanJobLogEvent},
    storage::Database,
};
use tokio::sync::Semaphore;

async fn scan_job_log_events(
    config_dir: &Path,
    job_id: &str,
) -> Result<Vec<ScanJobLogEvent>, Box<dyn std::error::Error>> {
    let (_, events) = LogStore::new(config_dir)
        .list_scan_job_events(job_id, None, None, 0, 1_000)
        .await?;
    Ok(events)
}

async fn wait_for_local_metadata_batches(
    database: &Database,
    job_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (pending, failed): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*) FILTER (WHERE status IN ('PENDING', 'RUNNING')),
                        COUNT(*) FILTER (WHERE status = 'FAILED')
                 FROM scan_local_metadata_batches WHERE job_id = ?",
            )
            .bind(job_id)
            .fetch_one(database.pool())
            .await?;
            if failed > 0 {
                return Err(sqlx::Error::Protocol(format!(
                    "{failed} local metadata batch(es) failed"
                )));
            }
            if pending == 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn lite_manifest_movie_provider_ids_are_inherited_and_file_tags_take_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let folder = root.join("Provider Folder [tmdbid-123] [imdbid-tt1234567]");
    tokio::fs::create_dir_all(&folder).await?;
    tokio::fs::write(folder.join("Folder Inheritance 2020.mkv"), b"movie-a").await?;
    tokio::fs::write(
        folder.join("File Override 2021 [tmdbid-456].mkv"),
        b"movie-b",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let discovery_mode: String =
        sqlx::query_scalar("SELECT discovery_mode FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovery_mode, "LITE");
    jobs.run_to_completion(&job.id, 100, None).await?;
    let root_id: String = sqlx::query_scalar("SELECT id FROM library_roots WHERE library_id = ?")
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;

    let inherited_provider_ids: String = sqlx::query_scalar(
        "SELECT item.provider_ids_json
         FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.library_root_id = ?
           AND entry.relative_path = ?
           AND item.item_type = 'MOVIE'",
    )
    .bind(&root_id)
    .bind("Provider Folder [tmdbid-123] [imdbid-tt1234567]/Folder Inheritance 2020.mkv")
    .fetch_one(database.pool())
    .await?;
    let overridden_provider_ids: String = sqlx::query_scalar(
        "SELECT item.provider_ids_json
         FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.library_root_id = ?
           AND entry.relative_path = ?
           AND item.item_type = 'MOVIE'",
    )
    .bind(&root_id)
    .bind("Provider Folder [tmdbid-123] [imdbid-tt1234567]/File Override 2021 [tmdbid-456].mkv")
    .fetch_one(database.pool())
    .await?;
    let inherited_provider_ids = serde_json::from_str::<std::collections::BTreeMap<String, String>>(
        &inherited_provider_ids,
    )?;
    let overridden_provider_ids = serde_json::from_str::<std::collections::BTreeMap<String, String>>(
        &overridden_provider_ids,
    )?;
    assert_eq!(inherited_provider_ids.get("Tmdb"), Some(&"123".to_owned()));
    assert_eq!(
        inherited_provider_ids.get("Imdb"),
        Some(&"tt1234567".to_owned())
    );
    assert_eq!(overridden_provider_ids.get("Tmdb"), Some(&"456".to_owned()));
    assert_eq!(
        overridden_provider_ids.get("Imdb"),
        Some(&"tt1234567".to_owned())
    );
    Ok(())
}

#[tokio::test]
async fn homevideos_manifest_scans_keep_folders_and_skip_filename_classification()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Other videos", LibraryKind::HomeVideos, false)
        .await?;
    let root = temp_dir.path().join("Other videos");
    tokio::fs::create_dir_all(root.join("Trips/2024")).await?;
    tokio::fs::create_dir_all(root.join("Trips/Season 01")).await?;
    tokio::fs::write(
        root.join("Trips/2024/Movie (2024).mkv"),
        b"movie-shaped clip",
    )
    .await?;
    tokio::fs::write(
        root.join("Trips/Season 01/Show S01E01.mkv"),
        b"episode-shaped clip",
    )
    .await?;
    tokio::fs::write(
        root.join("Trips/2024/External clip.strm"),
        "https://example.invalid/media.mkv\n",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let videos: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE library_id = ? AND item_type = 'VIDEO'
           AND identification_status = 'LOCAL_CONFIRMED'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let folders: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'FOLDER'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let unresolved: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'UNRESOLVED'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(videos, 3);
    assert_eq!(folders, 3);
    assert_eq!(unresolved, 0);
    let unclassified_video_metadata: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE library_id = ? AND item_type = 'VIDEO'
           AND identification_status = 'LOCAL_CONFIRMED'
           AND production_year IS NULL AND season_number IS NULL
           AND episode_number IS NULL AND provider_ids_json IS NULL
           AND metadata_scraper_id IS NULL",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unclassified_video_metadata, 3);

    let hierarchy: (String, String, String, String) = sqlx::query_as(
        "SELECT parent.item_type, parent.title, grandparent.item_type, grandparent.title
         FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         JOIN media_items parent ON parent.id = item.parent_id
         JOIN media_items grandparent ON grandparent.id = parent.parent_id
         WHERE entry.relative_path = 'Trips/2024/Movie (2024).mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        hierarchy,
        (
            "FOLDER".to_owned(),
            "2024".to_owned(),
            "FOLDER".to_owned(),
            "Trips".to_owned()
        )
    );

    let strm: (String, String, String, String) = sqlx::query_as(
        "SELECT item.item_type, source.source_kind, source.external_url,
                source.strm_target_kind
         FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path = 'Trips/2024/External clip.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        strm,
        (
            "VIDEO".to_owned(),
            "STRM_URL".to_owned(),
            "https://example.invalid/media.mkv".to_owned(),
            "URL".to_owned(),
        )
    );

    tokio::fs::remove_file(root.join("Trips/Season 01/Show S01E01.mkv")).await?;
    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &reconciliation.id, 2).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;
    let after_reconciliation: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE library_id = ? AND item_type = 'VIDEO' AND removed_at IS NULL",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(after_reconciliation, 2);
    let removed_video: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path = 'Trips/Season 01/Show S01E01.mkv'
           AND item.item_type = 'VIDEO' AND item.removed_at IS NOT NULL",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_video, 1);
    Ok(())
}

#[tokio::test]
async fn homevideos_scan_imports_same_name_nfo_without_reclassifying_or_queueing_online_match()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Other videos", LibraryKind::HomeVideos, false)
        .await?;
    let root = temp_dir.path().join("Other videos");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Movie (2024).mkv"), b"home video").await?;
    tokio::fs::write(
        root.join("Movie (2024).nfo"),
        "<movie><title>手动整理的视频</title><year>2024</year></movie>",
    )
    .await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    sqlx::query(
        "UPDATE libraries
         SET scraper_id = 'tmdb', realtime_metadata_auto_match_enabled = 1
         WHERE id = ?",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;
    wait_for_local_metadata_batches(&database, &job.id).await?;

    let item: (String, String, Option<i64>, String, Option<String>) = sqlx::query_as(
        "SELECT item_type, title, production_year, identification_status, metadata_scraper_id
         FROM media_items WHERE library_id = ? AND item_type = 'VIDEO' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    let initial_metadata_jobs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(initial_metadata_jobs, 0);
    assert_eq!(item.0, "VIDEO");
    assert_eq!(item.1, "手动整理的视频");
    assert_eq!(item.2, Some(2024));
    assert_eq!(item.3, "LOCAL_CONFIRMED");
    assert_eq!(item.4, None);

    let video_item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'VIDEO' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let scraper = TestScraper::new(TestScraperConfig::default())?;
    let reidentify =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(scraper));

    tokio::fs::write(
        root.join("Movie (2024).nfo"),
        "<tvshow><title>增量更新的普通视频</title><year>2025</year><season>1</season></tvshow>",
    )
    .await?;
    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Movie (2024).nfo".to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion_with_metadata(&incremental.id, 100, None, Some(reidentify.clone()))
        .await?;
    let incremental_item: (String, String, Option<i64>) =
        sqlx::query_as("SELECT item_type, title, production_year FROM media_items WHERE id = ?")
            .bind(&video_item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        incremental_item,
        (
            "VIDEO".to_owned(),
            "增量更新的普通视频".to_owned(),
            Some(2025)
        )
    );

    let candidate_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
            .bind(&video_item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(candidate_count, 0);
    let metadata_jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(metadata_jobs, 0);
    let auto_match_events = scan_job_log_events(&config.config_dir, &incremental.id)
        .await?
        .iter()
        .filter(|event| {
            matches!(
                event.event_code.as_str(),
                "METADATA_AUTO_MATCH_QUEUED" | "METADATA_AUTO_MATCH_QUEUE_FAILED"
            )
        })
        .count();
    assert_eq!(auto_match_events, 0);

    assert!(matches!(
        reidentify
            .create_fill_missing_job(vec![video_item_id])
            .await,
        Err(MetadataReidentifyError::InvalidItemCount)
    ));
    Ok(())
}

#[tokio::test]
async fn homevideos_incremental_scan_creates_plain_videos_and_validates_strm_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Other videos", LibraryKind::HomeVideos, false)
        .await?;
    let root = temp_dir.path().join("Other videos");
    tokio::fs::create_dir_all(root.join("Family/Trips")).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let video_path = "Family/Trips/S01E01.mkv";
    tokio::fs::write(root.join(video_path), b"first clip").await?;
    let strm_path = "Family/Trips/Remote clip.strm";
    tokio::fs::write(
        root.join(strm_path),
        "https://example.invalid/private-video.mkv\n",
    )
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![video_path, strm_path]
                .into_iter()
                .map(|relative_path| IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: relative_path.to_owned(),
                    kind: ChangeKind::Create,
                })
                .collect(),
        )
        .await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let indexed_types: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             SUM(CASE WHEN item.item_type = 'VIDEO' THEN 1 ELSE 0 END),
             SUM(CASE WHEN item.item_type = 'UNRESOLVED' THEN 1 ELSE 0 END),
             SUM(CASE WHEN item.item_type = 'FOLDER' THEN 1 ELSE 0 END)
         FROM media_items item
         WHERE item.library_id = ?",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_types, (2, 0, 2));
    let strm_target: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT source.source_kind, source.external_url, source.strm_target_kind
         FROM media_sources source
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path = ?",
    )
    .bind(strm_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        strm_target,
        (
            "STRM_URL".to_owned(),
            Some("https://example.invalid/private-video.mkv".to_owned()),
            Some("URL".to_owned()),
        )
    );
    Ok(())
}

#[tokio::test]
async fn lite_manifest_duplicate_movie_sources_keep_last_folder_and_merge_provider_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let first_folder = root.join("A");
    let last_folder = root.join("B");
    tokio::fs::create_dir_all(&first_folder).await?;
    tokio::fs::create_dir_all(&last_folder).await?;
    tokio::fs::write(
        first_folder.join("Duplicate.Movie.2020.1080p.mkv"),
        b"first source",
    )
    .await?;
    tokio::fs::write(
        last_folder.join("Duplicate.Movie.2020.2160p.[tmdbid-123].mkv"),
        b"second source",
    )
    .await?;
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let movie: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT item.id, item.parent_id, item.provider_ids_json
         FROM media_items item
         WHERE item.library_id = ? AND item.item_type = 'MOVIE'
           AND item.sort_title = 'duplicate movie' AND item.production_year = 2020",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let expected_parent: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE identity_key = ? AND item_type = 'FOLDER'",
    )
    .bind(format!("folder:{root_id}:B"))
    .fetch_one(database.pool())
    .await?;
    assert_eq!(movie.1.as_deref(), Some(expected_parent.as_str()));
    let source_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_sources WHERE item_id = ?")
            .bind(&movie.0)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(source_count, 2);
    let provider_ids = serde_json::from_str::<std::collections::BTreeMap<String, String>>(
        movie
            .2
            .as_deref()
            .ok_or("movie provider IDs were not stored")?,
    )?;
    assert_eq!(provider_ids.get("Tmdb"), Some(&"123".to_owned()));
    Ok(())
}

async fn seed_legacy_reconciliation_work(
    database: &Database,
    job_id: &str,
    root_id: &str,
    entries: &[(&str, &str)],
    total_count: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(job_id)
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE scan_jobs SET discovery_completed = 1, total_count = ? WHERE id = ?")
        .bind(total_count)
        .bind(job_id)
        .execute(database.pool())
        .await?;
    for (relative_path, entry_type) in entries {
        sqlx::query(
            "INSERT INTO reconciliation_scan_entries (
                 job_id, library_root_id, relative_path, entry_type
             ) VALUES (?, ?, ?, ?)",
        )
        .bind(job_id)
        .bind(root_id)
        .bind(relative_path)
        .bind(entry_type)
        .execute(database.pool())
        .await?;
    }
    Ok(())
}

async fn set_manifest_discovery_format_version(
    database: &Database,
    job_id: &str,
    version: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE scan_manifests
         SET discovery_format_version = ?, discovery_mode = 'PERSISTED'
         WHERE job_id = ?",
    )
    .bind(version)
    .bind(job_id)
    .execute(database.pool())
    .await?;
    Ok(())
}

async fn set_manifest_discovery_mode(
    database: &Database,
    job_id: &str,
    mode: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scan_manifests SET discovery_mode = ? WHERE job_id = ?")
        .bind(mode)
        .bind(job_id)
        .execute(database.pool())
        .await?;
    Ok(())
}

#[tokio::test]
async fn full_scan_manifest_persists_discovery_and_reobservations_without_directory_work_queue()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let child = root.join("Nested");
    tokio::fs::create_dir_all(&child).await?;
    tokio::fs::write(root.join("Top.Movie.2024.mkv"), b"top").await?;
    tokio::fs::write(child.join("Nested.Movie.2025.mkv"), b"nested").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &job.id, 2).await?;
    let initial_directory_frontier: Vec<(String, String)> = sqlx::query_as(
        "SELECT library_root_id, relative_path FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(initial_directory_frontier.len(), 1);
    assert_eq!(initial_directory_frontier[0].1, "");
    let legacy_directory_work: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND entry_type = 'DIRECTORY'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(legacy_directory_work, 0);

    let root_batch = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(root_batch.status, "RUNNING");
    let committed_discovery_total: i64 =
        sqlx::query_scalar("SELECT total_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(committed_discovery_total, 1);
    let directory_states: Vec<(String, String)> = sqlx::query_as(
        "SELECT relative_path, state FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
         ORDER BY relative_path",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        directory_states,
        vec![
            ("".to_owned(), "COMPLETE".to_owned()),
            ("Nested".to_owned(), "PENDING".to_owned())
        ]
    );

    let manifest_file_observation: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT observation_sequence, size, modified_at, LENGTH(fingerprint)
         FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = 'Top.Movie.2024.mkv' AND entry_kind = 'FILE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert!(manifest_file_observation.0 > 0);
    assert_eq!(manifest_file_observation.1, 3);
    assert!(manifest_file_observation.2 > 0);
    assert_eq!(manifest_file_observation.3, 25);

    sqlx::query(
        "UPDATE scan_manifest_directories SET state = 'PENDING'
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = ''",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE scan_manifest_roots SET state = 'SCANNING',
             completed_directory_count = completed_directory_count - 1
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE scan_manifests SET completed_directory_count = completed_directory_count - 1
         WHERE job_id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    jobs.run_batch(&job.id, 1).await?;
    let observation_sequences: Vec<i64> = sqlx::query_scalar(
        "SELECT observation_sequence FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = 'Top.Movie.2024.mkv' AND entry_kind = 'FILE'
         ORDER BY observation_sequence",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(observation_sequences.len(), 2);
    assert!(observation_sequences[0] > 0);
    assert!(observation_sequences[1] > observation_sequences[0]);
    let observation_sequence_high_watermark: i64 = sqlx::query_scalar(
        "SELECT next_observation_sequence FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let maximum_observation_sequence: i64 = sqlx::query_scalar(
        "SELECT MAX(observation_sequence) FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        observation_sequence_high_watermark,
        maximum_observation_sequence
    );
    let legacy_directory_work: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND entry_type = 'DIRECTORY'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(legacy_directory_work, 0);
    jobs.run_to_completion(&job.id, 1, None).await?;
    let final_manifest_state: (String, String, i64, i64) = sqlx::query_as(
        "SELECT m.state, r.state, m.observed_file_count, r.completed_directory_count
         FROM scan_manifests m
         JOIN scan_manifest_roots r ON r.manifest_id = m.id
         WHERE m.job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        final_manifest_state,
        ("COMPLETED".to_owned(), "COMPLETE".to_owned(), 2, 2)
    );
    let manifest_file_work: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND entry_type = 'FILE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(manifest_file_work, 0);
    Ok(())
}

#[tokio::test]
async fn full_scan_manifest_persists_and_applies_path_deltas_without_rewriting_unchanged_entries()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for path in [
        "Changed.Movie.2023.mkv",
        "Unchanged.Movie.2022.mkv",
        "Reappeared.Movie.2021.mkv",
        "Removed.Movie.2020.mkv",
    ] {
        tokio::fs::write(root.join(path), b"original file").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    tokio::fs::write(root.join("Added.Movie.2024.mkv"), b"new file").await?;
    tokio::fs::write(root.join("Changed.Movie.2023.mkv"), b"changed contents").await?;
    tokio::fs::remove_file(root.join("Removed.Movie.2020.mkv")).await?;
    sqlx::query(
        "UPDATE filesystem_entries SET is_missing = 1
         WHERE relative_path = 'Reappeared.Movie.2021.mkv'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER fail_unchanged_manifest_rewrite
         BEFORE UPDATE ON filesystem_entries
         WHEN OLD.relative_path = 'Unchanged.Movie.2022.mkv'
         BEGIN SELECT RAISE(ABORT, 'unchanged manifest entry was rewritten'); END",
    )
    .execute(database.pool())
    .await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &reconciliation.id, 2).await?;
    while !jobs.run_batch(&reconciliation.id, 100).await?.completed {}

    let deltas: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT relative_path, delta_kind, state FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
         ORDER BY relative_path",
    )
    .bind(&reconciliation.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        deltas,
        vec![(
            "Removed.Movie.2020.mkv".to_owned(),
            "REMOVE".to_owned(),
            "APPLIED".to_owned()
        )]
    );
    let manifest_counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT unchanged_count, add_count, change_count, remove_count, reappeared_count
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(manifest_counts, (1, 1, 1, 1, 1));
    let path_states: Vec<(String, i64)> = sqlx::query_as(
        "SELECT relative_path, is_missing FROM filesystem_entries
         WHERE relative_path IN (
             'Added.Movie.2024.mkv', 'Reappeared.Movie.2021.mkv',
             'Removed.Movie.2020.mkv'
         ) ORDER BY relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        path_states,
        vec![
            ("Added.Movie.2024.mkv".to_owned(), 0),
            ("Reappeared.Movie.2021.mkv".to_owned(), 0),
            ("Removed.Movie.2020.mkv".to_owned(), 1),
        ]
    );
    let removed_target_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_targets
         WHERE job_id = ? AND change_kind = 'REMOVED'",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_target_count, 2);
    Ok(())
}

#[tokio::test]
async fn manifest_uses_latest_directory_observation_when_diffing_file_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let relative_path = "Replaced.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"original file").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &reconciliation.id, 2).await?;
    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        let report = jobs.run_batch(&reconciliation.id, 100).await?;
        assert!(!report.completed, "discovery must pause before diffing");
    }

    let observed_sequence: i64 = sqlx::query_scalar(
        "SELECT MAX(observation_sequence) FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND library_root_id = ? AND relative_path = ?",
    )
    .bind(&reconciliation.id)
    .bind(root_record.id.to_string())
    .bind(relative_path)
    .fetch_one(database.pool())
    .await?;
    tokio::fs::remove_file(root.join(relative_path)).await?;
    tokio::fs::create_dir(root.join(relative_path)).await?;
    sqlx::query(
        "INSERT INTO scan_manifest_entries (
             manifest_id, library_root_id, relative_path, observation_sequence,
             entry_kind, size, modified_at, fingerprint
         ) VALUES (
             (SELECT id FROM scan_manifests WHERE job_id = ?), ?, ?, ?,
             'DIRECTORY', 0, 0, NULL
         )",
    )
    .bind(&reconciliation.id)
    .bind(root_record.id.to_string())
    .bind(relative_path)
    .bind(observed_sequence + 1)
    .execute(database.pool())
    .await?;

    while !jobs.run_batch(&reconciliation.id, 100).await?.completed {}

    let removal_state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = ? AND delta_kind = 'REMOVE'",
    )
    .bind(&reconciliation.id)
    .bind(relative_path)
    .fetch_optional(database.pool())
    .await?;
    let missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(relative_path)
    .fetch_one(database.pool())
    .await?;

    assert_eq!(removal_state.as_deref(), Some("UNSTABLE"));
    assert_eq!(
        missing, 0,
        "a path now occupied by a directory is not a safe file removal"
    );
    Ok(())
}

#[tokio::test]
async fn manifest_confirms_missing_file_when_its_parent_directory_is_gone()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let nested = root.join("Removed");
    tokio::fs::create_dir_all(&nested).await?;
    let relative_path = "Removed/Removed.Movie.2020.mkv";
    tokio::fs::write(root.join(relative_path), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::remove_dir_all(&nested).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;
    let missing: i64 =
        sqlx::query_scalar("SELECT is_missing FROM filesystem_entries WHERE relative_path = ?")
            .bind(relative_path)
            .fetch_one(database.pool())
            .await?;
    let manifest_summary: (String, i64, i64) = sqlx::query_as(
        "SELECT state, remove_count,
                (SELECT COUNT(*) FROM scan_manifest_deltas WHERE manifest_id = scan_manifests.id)
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;

    assert_eq!(missing, 1);
    assert_eq!(manifest_summary, ("COMPLETED".to_owned(), 1, 0));
    Ok(())
}

#[tokio::test]
async fn manifest_apply_does_not_overwrite_a_newer_incremental_filesystem_entry()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let path = root.join("Race.Movie.2024.mkv");
    tokio::fs::write(&path, b"before").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(&path, b"after incremental write").await?;

    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &job.id, 2).await?;
    advance_manifest_to_applying(&database, &jobs, &job.id).await?;
    let observed_fingerprint: Vec<u8> = sqlx::query_scalar(
        "SELECT fingerprint FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = 'Race.Movie.2024.mkv' AND entry_kind = 'FILE'
         ORDER BY observation_sequence DESC LIMIT 1",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "UPDATE filesystem_entries
         SET size = 999, modified_at = 123, fingerprint = ?,
             last_seen_generation = 'incremental-generation'
         WHERE relative_path = 'Race.Movie.2024.mkv'",
    )
    .bind(&observed_fingerprint)
    .execute(database.pool())
    .await?;

    loop {
        if jobs.run_batch(&job.id, 100).await?.completed {
            break;
        }
    }
    let persisted_entry: (i64, i64, Vec<u8>, String) = sqlx::query_as(
        "SELECT size, modified_at, fingerprint, last_seen_generation
         FROM filesystem_entries WHERE relative_path = 'Race.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(persisted_entry.0, 999);
    assert_eq!(persisted_entry.1, 123);
    assert_eq!(persisted_entry.2, observed_fingerprint);
    assert_eq!(persisted_entry.3, "incremental-generation");
    let delta_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = 'Race.Movie.2024.mkv'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(delta_state, "CONFLICT");
    Ok(())
}

#[tokio::test]
async fn manifest_add_conflicts_with_incremental_entry_claimed_after_diff()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Race.Movie.2024.mkv"), b"racing add").await?;
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let manifest = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &manifest.id, 2).await?;
    advance_manifest_to_applying(&database, &jobs, &manifest.id).await?;

    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id,
                relative_path: "Race.Movie.2024.mkv".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&incremental.id, 100, None).await?;
    let incremental_status: String =
        sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
            .bind(&incremental.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(incremental_status, "COMPLETED");
    let filesystem_entry_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE relative_path = 'Race.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        filesystem_entry_count, 1,
        "incremental scan did not claim the path"
    );
    let before_manifest_apply: (String, String, i64) = sqlx::query_as(
        "SELECT entry.id, entry.last_seen_generation, COUNT(source.id)
         FROM filesystem_entries entry
         LEFT JOIN media_sources source ON source.filesystem_entry_id = entry.id
         WHERE entry.relative_path = 'Race.Movie.2024.mkv'
         GROUP BY entry.id, entry.last_seen_generation",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(before_manifest_apply.2, 1);

    while !jobs.run_batch(&manifest.id, 100).await?.completed {}

    let delta_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path = 'Race.Movie.2024.mkv'",
    )
    .bind(&manifest.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(delta_state, "CONFLICT");

    jobs.run_to_completion(&manifest.id, 100, None).await?;

    let after_manifest_apply: (String, String, i64) = sqlx::query_as(
        "SELECT entry.id, entry.last_seen_generation, COUNT(source.id)
         FROM filesystem_entries entry
         LEFT JOIN media_sources source ON source.filesystem_entry_id = entry.id
         WHERE entry.relative_path = 'Race.Movie.2024.mkv'
         GROUP BY entry.id, entry.last_seen_generation",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(after_manifest_apply, before_manifest_apply);
    Ok(())
}

#[tokio::test]
async fn failed_manifest_delta_batch_rolls_back_index_targets_delta_and_progress()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Existing.Movie.2023.mkv"), b"existing").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(root.join("Atomic.Movie.2024.mkv"), b"must rollback").await?;

    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &job.id, 2).await?;
    advance_manifest_to_applying(&database, &jobs, &job.id).await?;
    let progress_before: (i64, i64) =
        sqlx::query_as("SELECT processed_count, total_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    let trigger_sql = format!(
        "CREATE TRIGGER reject_manifest_target
         BEFORE INSERT ON scan_job_targets
         WHEN NEW.job_id = '{}'
         BEGIN SELECT RAISE(ABORT, 'injected manifest target failure'); END",
        job.id
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    assert!(jobs.run_batch(&job.id, 100).await.is_err());
    let state: (i64, i64, String) = sqlx::query_as(
        "SELECT job.processed_count, job.total_count, delta.state
         FROM scan_jobs job
         JOIN scan_manifest_deltas delta ON delta.manifest_id = (
             SELECT id FROM scan_manifests WHERE job_id = job.id
         )
         WHERE job.id = ? AND delta.relative_path = 'Atomic.Movie.2024.mkv'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        state,
        (progress_before.0, progress_before.1, "PENDING".to_owned())
    );
    let rolled_back_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE relative_path = 'Atomic.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(rolled_back_rows, 0);
    let rolled_back_sources: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_sources source
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path = 'Atomic.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(rolled_back_sources, 0);
    Ok(())
}

#[tokio::test]
async fn manifest_apply_uses_requested_bounded_transaction_batch()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for index in 0..450 {
        tokio::fs::write(
            root.join(format!("Batch.Movie.{index:03}.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &job.id, 2).await?;
    advance_manifest_to_applying(&database, &jobs, &job.id).await?;

    let report = jobs.run_batch(&job.id, 500).await?;

    assert_eq!(report.processed, 450);
    let applied_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND state = 'APPLIED'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(applied_count, 450);
    let target_counts: (i64, i64) = sqlx::query_as(
        "SELECT SUM(CASE WHEN target_type = 'SOURCE' THEN 1 ELSE 0 END),
                SUM(CASE WHEN target_type = 'ITEM' THEN 1 ELSE 0 END)
         FROM scan_job_targets WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(target_counts.0, 450);
    // Numbers 264, 265, and 266 in 000..450 are stripped as H.264/H.265/H.266 codec tokens and
    // collapse into one movie item ("Batch Movie", 2024), leaving 448 distinct items.
    assert!((448..=450).contains(&target_counts.1));
    Ok(())
}

#[tokio::test]
async fn manifest_cancellation_preserves_committed_frontier_and_observations()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let child = root.join("NotVisited");
    tokio::fs::create_dir_all(&child).await?;
    tokio::fs::write(root.join("Committed.Movie.2024.mkv"), b"fixture").await?;
    tokio::fs::write(child.join("Pending.Movie.2025.mkv"), b"fixture").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &job.id, "PERSISTED").await?;
    jobs.run_batch(&job.id, 1).await?;
    jobs.cancel(&job.id).await?;
    let cancelled = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(cancelled.status, "CANCELLED");

    let manifest: (String, i64, i64) = sqlx::query_as(
        "SELECT state, discovered_directory_count, completed_directory_count
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(manifest, ("CANCELLED".to_owned(), 2, 1));
    let directory_states: Vec<(String, String)> = sqlx::query_as(
        "SELECT relative_path, state FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
         ORDER BY relative_path",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        directory_states,
        vec![
            ("".to_owned(), "COMPLETE".to_owned()),
            ("NotVisited".to_owned(), "PENDING".to_owned())
        ]
    );
    let retained_payload_counts: (i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_manifest_entries
              WHERE manifest_id = scan_manifests.id),
             (SELECT COUNT(*) FROM scan_manifest_seen_paths
              WHERE manifest_id = scan_manifests.id)
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(retained_payload_counts, (2, 0));
    let root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND library_root_id = ?",
    )
    .bind(&job.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(root_state, "INCOMPLETE");
    Ok(())
}

#[tokio::test]
async fn failed_manifest_discovery_retries_its_pending_frontier_safely()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let failed = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &failed.id, "PERSISTED").await?;
    sqlx::query(
        "UPDATE scan_manifest_directories SET relative_path = '../invalid'
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&failed.id)
    .execute(database.pool())
    .await?;
    assert!(jobs.run_batch(&failed.id, 1).await.is_err());
    let failed_state: (String, String, i64) = sqlx::query_as(
        "SELECT m.state, r.state, sj.discovery_completed
         FROM scan_manifests m
         JOIN scan_manifest_roots r ON r.manifest_id = m.id
         JOIN scan_jobs sj ON sj.id = m.job_id
         WHERE sj.id = ?",
    )
    .bind(&failed.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        failed_state,
        ("FAILED".to_owned(), "INCOMPLETE".to_owned(), 0)
    );

    sqlx::query(
        "UPDATE scan_manifest_directories SET relative_path = ''
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&failed.id)
    .execute(database.pool())
    .await?;

    let retried = jobs.retry(&failed.id).await?;
    assert_eq!(retried.id, failed.id);
    let manifests: Vec<(String, String)> = sqlx::query_as(
        "SELECT job_id, state FROM scan_manifests
         WHERE library_id = ? ORDER BY created_at, id",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        manifests,
        vec![(failed.id.clone(), "DISCOVERING".to_owned())]
    );
    let resumed_root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&failed.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(resumed_root_state, "SCANNING");
    let pending_frontiers: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND state = 'PENDING'",
    )
    .bind(&retried.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pending_frontiers, 1);
    jobs.run_to_completion(&failed.id, 1, None).await?;
    Ok(())
}

#[tokio::test]
async fn shutdown_cancelled_manifest_resumes_the_persisted_discovery_frontier()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let child = root.join("Nested");
    tokio::fs::create_dir_all(&child).await?;
    tokio::fs::write(root.join("Root.Movie.2024.mkv"), b"root").await?;
    tokio::fs::write(child.join("Nested.Movie.2025.mkv"), b"nested").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 root path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &job.id, "PERSISTED").await?;
    assert_eq!(jobs.run_batch(&job.id, 1).await?.status, "RUNNING");
    let before_restart: (String, i64, i64, i64, String) = sqlx::query_as(
        "SELECT manifest.state, manifest.observed_file_count,
                (SELECT COUNT(*) FROM scan_manifest_directories directory
                 WHERE directory.manifest_id = manifest.id AND directory.state = 'PENDING'),
                (SELECT COUNT(*) FROM scan_manifest_seen_paths seen
                 WHERE seen.manifest_id = manifest.id),
                root.state
         FROM scan_manifests manifest
         JOIN scan_manifest_roots root ON root.manifest_id = manifest.id
         WHERE manifest.job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        before_restart,
        ("DISCOVERING".to_owned(), 1, 1, 0, "SCANNING".to_owned())
    );

    database.cancel_incomplete_jobs_for_shutdown().await?;
    let retried = jobs.retry(&job.id).await?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");
    let after_resume: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT manifest.state, manifest.observed_file_count,
                (SELECT COUNT(*) FROM scan_manifest_directories directory
                 WHERE directory.manifest_id = manifest.id AND directory.state = 'PENDING'),
                (SELECT COUNT(*) FROM scan_manifest_seen_paths seen
                 WHERE seen.manifest_id = manifest.id)
         FROM scan_manifests manifest WHERE manifest.job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(after_resume, ("DISCOVERING".to_owned(), 1, 1, 0));

    jobs.run_to_completion(&job.id, 1, None).await?;
    let completed: (String, i64, i64) = sqlx::query_as(
        "SELECT state, observed_file_count,
                (SELECT COUNT(*) FROM scan_manifest_entries entry
                 WHERE entry.manifest_id = scan_manifests.id)
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed, ("COMPLETED".to_owned(), 2, 0));
    Ok(())
}

#[tokio::test]
async fn cancelled_manifest_apply_resumes_pending_deltas_without_rediscovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for path in ["First.Movie.2024.mkv", "Second.Movie.2025.mkv"] {
        tokio::fs::write(root.join(path), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 root path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_format_version(&database, &job.id, 2).await?;
    sqlx::query(
        "UPDATE scan_manifests
         SET workflow_version = 1, discovery_mode = 'PERSISTED'
         WHERE job_id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    assert_eq!(jobs.run_batch(&job.id, 100).await?.status, "RUNNING");
    assert_eq!(jobs.run_batch(&job.id, 100).await?.status, "RUNNING");
    let first_apply = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(first_apply.status, "RUNNING");
    assert_eq!(first_apply.processed, 1);

    jobs.cancel(&job.id).await?;
    let cancelled = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(cancelled.status, "CANCELLED");
    let checkpoint: (String, String, i64, i64) = sqlx::query_as(
        "SELECT state, resume_state,
                (SELECT COUNT(*) FROM scan_manifest_deltas d
                 WHERE d.manifest_id = scan_manifests.id AND d.state = 'APPLIED'),
                (SELECT COUNT(*) FROM scan_manifest_deltas d
                 WHERE d.manifest_id = scan_manifests.id AND d.state = 'PENDING')
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        checkpoint,
        ("CANCELLED".to_owned(), "APPLYING".to_owned(), 1, 1)
    );

    let retried = jobs.retry(&job.id).await?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");
    let resumed_state: String =
        sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(resumed_state, "APPLYING");
    while !jobs.run_batch(&job.id, 100).await?.completed {}
    let indexed_counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                (SELECT COUNT(*) FROM media_sources),
                (SELECT COUNT(*) FROM scan_manifests WHERE library_id = ?)
         FROM filesystem_entries WHERE library_root_id = (
             SELECT id FROM library_roots WHERE library_id = ?
         )",
    )
    .bind(library.id.to_string())
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_counts, (2, 2, 1));
    jobs.run_to_completion(&job.id, 100, None).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn manifest_discovery_rejects_directory_replaced_by_symlink_outside_root()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let queued_directory = root.join("Redirected");
    let outside = temp_dir.path().join("Outside");
    tokio::fs::create_dir_all(&queued_directory).await?;
    tokio::fs::create_dir_all(&outside).await?;
    tokio::fs::write(outside.join("Outside.Movie.2025.mkv"), b"outside").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_batch(&job.id, 1).await?;
    tokio::fs::remove_dir(&queued_directory).await?;
    std::os::unix::fs::symlink(&outside, &queued_directory)?;

    jobs.run_batch(&job.id, 1).await?;
    let escaped_observations: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path LIKE 'Redirected/%'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(escaped_observations, 0);
    let escaped_work_items: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND relative_path LIKE 'Redirected/%'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(escaped_work_items, 0);
    let root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_ne!(root_state, "COMPLETE");
    Ok(())
}

#[tokio::test]
async fn full_scan_manifest_indexes_safe_positive_batches_during_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for index in 0..64 {
        let directory = root.join(format!("Movie {index:03} (2024)"));
        tokio::fs::create_dir_all(&directory).await?;
        tokio::fs::write(
            directory.join(format!("Movie.{index:03}.2024.mkv")),
            b"fixture",
        )
        .await?;
        tokio::fs::write(directory.join("poster.jpg"), b"poster").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let user_events = UserEventHub::new();
    let mut user_event_receiver = user_events.subscribe_for("viewer");
    let jobs = ScanJobService::new(database.clone()).with_user_events(user_events);
    let job = jobs.create_movie_scan_job(library.id).await?;
    let discovery_mode: String =
        sqlx::query_scalar("SELECT discovery_mode FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovery_mode, "LITE");
    let workflow_version: i64 =
        sqlx::query_scalar("SELECT workflow_version FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        workflow_version, 3,
        "new jobs use the progressive local metadata workflow"
    );
    let discovery_format_version: i64 =
        sqlx::query_scalar("SELECT discovery_format_version FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        discovery_format_version, 3,
        "new jobs use compact presence observations"
    );
    let targets_ready: i64 = sqlx::query_scalar(
        "SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        targets_ready, 0,
        "new v3 manifests require target materialization"
    );
    let target_stage: String = sqlx::query_scalar(
        "SELECT postprocessing_target_stage FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?) LIMIT 1",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(target_stage, "NEW");
    let mut visible_items = 0_i64;
    for _ in 0..100 {
        let manifest_state: String =
            sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
                .bind(&job.id)
                .fetch_one(database.pool())
                .await?;
        if manifest_state != "DISCOVERING" {
            break;
        }
        jobs.run_batch(&job.id, 1).await?;
        visible_items = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items
             WHERE item_type = 'MOVIE' AND has_available_source = 1 AND removed_at IS NULL",
        )
        .fetch_one(database.pool())
        .await?;
        if visible_items > 0 {
            assert_eq!(manifest_state, "DISCOVERING");
            assert!(
                visible_items < 64,
                "indexing should remain bounded per batch"
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), user_event_receiver.recv())
                    .await??
                    .scope(),
                UserEventScope::Home,
                "a committed positive batch notifies home before discovery ends"
            );
            break;
        }
    }
    assert!(
        visible_items > 0,
        "the discovery worker should commit safe positive indexes before discovery finishes"
    );
    let discovery_state: String =
        sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    let early_local_batches: (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(source_count), 0),
                COALESCE(SUM(CASE WHEN status = 'PENDING' THEN 1 ELSE 0 END), 0)
         FROM scan_local_metadata_batches WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(discovery_state, "DISCOVERING");
    assert!(early_local_batches.0 > 0);
    assert_eq!(early_local_batches.0, early_local_batches.2);
    assert!(early_local_batches.1 > 0);
    let mut manifest_state = String::new();
    for _ in 0..100 {
        manifest_state = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
        if manifest_state != "DISCOVERING" {
            break;
        }
        jobs.run_batch(&job.id, 1).await?;
    }
    assert_eq!(manifest_state, "READY_TO_DIFF");
    let lite_child_frontier_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path <> ''",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        lite_child_frontier_count, 0,
        "Lite discovery keeps directory work in memory"
    );
    let file_observation_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND entry_kind = 'FILE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let seen_path_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let indexed_generation_path_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries entry
         JOIN scan_jobs job ON job.id = ?
         WHERE entry.library_root_id = (
             SELECT library_root_id FROM scan_manifest_roots
             WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
         ) AND entry.last_seen_generation = job.generation",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let manifest_remove_count: i64 =
        sqlx::query_scalar("SELECT remove_count FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(file_observation_count, 0);
    assert_eq!(seen_path_count, 0);
    assert_eq!(indexed_generation_path_count, 128);
    assert_eq!(manifest_remove_count, 0);
    let batches_before_target_materialization: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_local_metadata_batches WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    jobs.run_to_completion(&job.id, 1, None).await?;
    let visible_items: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE item_type = 'MOVIE' AND has_available_source = 1 AND removed_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(visible_items, 64);
    let batches_after_target_materialization: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_local_metadata_batches WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        batches_after_target_materialization, batches_before_target_materialization,
        "final target materialization must not republish early local work"
    );
    Ok(())
}

#[tokio::test]
async fn full_scan_counts_unique_movies_and_whole_series_during_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let movie_library = libraries
        .create_library("Progress movies", LibraryKind::Movie, false)
        .await?;
    let movie_root = temp_dir.path().join("Progress movies");
    for directory in ["A", "B", "C"] {
        tokio::fs::create_dir_all(movie_root.join(directory)).await?;
    }
    tokio::fs::write(
        movie_root.join("A/Duplicate.Movie.2020.1080p.mkv"),
        b"first version",
    )
    .await?;
    tokio::fs::write(movie_root.join("A/poster.jpg"), b"poster").await?;
    tokio::fs::write(
        movie_root.join("B/Duplicate.Movie.2020.2160p.mkv"),
        b"second version",
    )
    .await?;
    tokio::fs::write(
        movie_root.join("C/Another.Movie.2021.mkv"),
        b"another movie",
    )
    .await?;
    tokio::fs::write(movie_root.join("C/movie.nfo"), b"sidecar").await?;
    libraries
        .add_root(
            movie_library.id,
            movie_root.to_str().ok_or("non-UTF-8 path")?,
        )
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let movie_job = jobs.create_movie_scan_job(movie_library.id).await?;
    let mut movie_count_observed_while_running = false;
    for _ in 0..100 {
        jobs.run_batch(&movie_job.id, 1).await?;
        let (status, count): (String, i64) =
            sqlx::query_as("SELECT status, processed_media_count FROM scan_jobs WHERE id = ?")
                .bind(&movie_job.id)
                .fetch_one(database.pool())
                .await?;
        if count > 0 {
            assert_eq!(status, "RUNNING");
            movie_count_observed_while_running = true;
            break;
        }
        if status != "RUNNING" {
            break;
        }
    }
    assert!(movie_count_observed_while_running);
    jobs.run_to_completion(&movie_job.id, 1, None).await?;

    let movie_progress: (i64, i64, i64) = sqlx::query_as(
        "SELECT processed_media_count, processed_count, total_count
         FROM scan_jobs WHERE id = ?",
    )
    .bind(&movie_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(movie_progress.0, 2, "versions of one movie count once");
    assert!(movie_progress.1 > movie_progress.0);
    assert_eq!(movie_progress.1, movie_progress.2);
    let movie_ledger_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_processed_media_items WHERE job_id = ?")
            .bind(&movie_job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(movie_ledger_count, 2);

    let series_library = libraries
        .create_library("Progress series", LibraryKind::Series, false)
        .await?;
    let series_root = temp_dir.path().join("Progress series");
    let season_one = series_root.join("Example Show (2024)/Season 01");
    let season_two = series_root.join("Example Show (2024)/Season 02");
    tokio::fs::create_dir_all(&season_one).await?;
    tokio::fs::create_dir_all(&season_two).await?;
    for (directory, name) in [
        (&season_one, "Example.Show.S01E01.1080p.mkv"),
        (&season_one, "Example.Show.S01E01.2160p.mkv"),
        (&season_one, "Example.Show.S01E02.mkv"),
        (&season_two, "Example.Show.S02E01.mkv"),
    ] {
        tokio::fs::write(directory.join(name), b"episode").await?;
    }
    tokio::fs::write(season_one.join("poster.jpg"), b"poster").await?;
    tokio::fs::write(season_one.join("Example.Show.nfo"), b"sidecar").await?;
    libraries
        .add_root(
            series_library.id,
            series_root.to_str().ok_or("non-UTF-8 path")?,
        )
        .await?;

    let series_job = jobs.create_movie_scan_job(series_library.id).await?;
    let mut series_count_observed_while_running = false;
    for _ in 0..100 {
        jobs.run_batch(&series_job.id, 1).await?;
        let (status, count): (String, i64) =
            sqlx::query_as("SELECT status, processed_media_count FROM scan_jobs WHERE id = ?")
                .bind(&series_job.id)
                .fetch_one(database.pool())
                .await?;
        if count > 0 {
            assert_eq!(status, "RUNNING");
            series_count_observed_while_running = true;
            break;
        }
        if status != "RUNNING" {
            break;
        }
    }
    assert!(series_count_observed_while_running);
    let resumed_jobs = ScanJobService::new(database.clone());
    resumed_jobs
        .run_to_completion(&series_job.id, 1, None)
        .await?;

    let series_progress: (i64, i64, i64) = sqlx::query_as(
        "SELECT processed_media_count, processed_count, total_count
         FROM scan_jobs WHERE id = ?",
    )
    .bind(&series_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        series_progress.0, 1,
        "all episodes and seasons count as one series"
    );
    assert!(series_progress.1 > series_progress.0);
    assert_eq!(series_progress.1, series_progress.2);
    let series_ledger_matches: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_processed_media_items progress
         JOIN media_items series ON series.id = progress.media_item_id
         WHERE progress.job_id = ? AND series.library_id = ?
           AND series.item_type = 'SERIES'",
    )
    .bind(&series_job.id)
    .bind(series_library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(series_ledger_matches, 1);

    let unchanged_series_job = jobs.create_movie_scan_job(series_library.id).await?;
    jobs.run_to_completion(&unchanged_series_job.id, 1, None)
        .await?;
    let unchanged_series_progress: (i64, i64, i64) = sqlx::query_as(
        "SELECT processed_media_count, processed_count, total_count
         FROM scan_jobs WHERE id = ?",
    )
    .bind(&unchanged_series_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unchanged_series_progress.0, 1);
    assert!(unchanged_series_progress.1 > unchanged_series_progress.0);
    assert_eq!(unchanged_series_progress.1, unchanged_series_progress.2);
    Ok(())
}

#[tokio::test]
async fn streamed_manifest_rolls_back_local_outbox_with_positive_index()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_directory = root.join("Atomic Movie (2024)");
    tokio::fs::create_dir_all(&movie_directory).await?;
    tokio::fs::write(movie_directory.join("Atomic.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let user_events = UserEventHub::new();
    let mut user_event_receiver = user_events.subscribe_for("viewer");
    let jobs = ScanJobService::new(database.clone()).with_user_events(user_events);
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_batch(&job.id, 100).await?;
    while user_event_receiver.try_recv().is_ok() {}
    let manifest_checkpoint_before: (i64, i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT discovered_directory_count, completed_directory_count,
                    observed_file_count, unchanged_count, add_count, change_count,
                    remove_count, reappeared_count, applied_delta_count
             FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let job_checkpoint_before: (i64, i64) =
        sqlx::query_as("SELECT total_count, processed_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    sqlx::query(
        "CREATE TRIGGER reject_scan_local_metadata_batch
         BEFORE INSERT ON scan_local_metadata_batches
         BEGIN SELECT RAISE(ABORT, 'injected local metadata outbox failure'); END",
    )
    .execute(database.pool())
    .await?;
    assert!(jobs.run_batch(&job.id, 100).await.is_err());
    assert!(user_event_receiver.try_recv().is_err());
    sqlx::query("DROP TRIGGER reject_scan_local_metadata_batch")
        .execute(database.pool())
        .await?;

    let root_id: String = sqlx::query_scalar("SELECT id FROM library_roots WHERE library_id = ?")
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
    let rolled_back: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM media_items
              WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL),
             (SELECT COUNT(*) FROM filesystem_entries WHERE library_root_id = ?),
             (SELECT COUNT(*) FROM scan_local_metadata_batches WHERE job_id = ?)",
    )
    .bind(library.id.to_string())
    .bind(root_id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(rolled_back, (0, 0, 0));
    let manifest_checkpoint_after: (i64, i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT discovered_directory_count, completed_directory_count,
                    observed_file_count, unchanged_count, add_count, change_count,
                    remove_count, reappeared_count, applied_delta_count
             FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let job_checkpoint_after: (i64, i64) =
        sqlx::query_as("SELECT total_count, processed_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(manifest_checkpoint_after, manifest_checkpoint_before);
    assert_eq!(job_checkpoint_after, job_checkpoint_before);
    Ok(())
}

#[tokio::test]
async fn persisted_workflow_two_manifest_keeps_its_scan_semantics()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Workflow.Two.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    jobs.run_to_completion(&job.id, 100, None).await?;
    let job_status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    let persisted_state: (i64, String) =
        sqlx::query_as("SELECT workflow_version, state FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    let indexed_movies: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let local_batch_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_local_metadata_batches WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(job_status, "COMPLETED");
    assert_eq!(persisted_state, (2, "COMPLETED".to_owned()));
    assert_eq!(indexed_movies, 1);
    assert_eq!(local_batch_count, 0);
    Ok(())
}

#[tokio::test]
async fn full_scan_completion_refreshes_sqlite_query_statistics()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Stats.Refresh.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(status, "COMPLETED");

    // The refresh runs in a background task so it never delays the scan response.
    let mut described = false;
    for _ in 0..100 {
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1'",
        )
        .fetch_one(database.pool())
        .await?;
        if tables == 1 {
            described = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        described,
        "a completed full scan must refresh optimizer statistics"
    );
    let described_catalog: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'media_items'")
            .fetch_one(database.pool())
            .await?;
    assert!(described_catalog > 0);
    Ok(())
}

#[tokio::test]
async fn lite_scan_uses_the_manifest_root_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let first_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&first_root).await?;
    tokio::fs::write(first_root.join("Before.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, first_root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let late_root = temp_dir.path().join("Movies-late");
    tokio::fs::create_dir_all(&late_root).await?;
    tokio::fs::write(late_root.join("After.Movie.2025.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, late_root.to_str().ok_or("non-utf8 path")?)
        .await?;

    jobs.run_to_completion(&job.id, 100, None).await?;

    let indexed_paths: Vec<String> =
        sqlx::query_scalar("SELECT relative_path FROM filesystem_entries ORDER BY relative_path")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(indexed_paths, vec!["Before.Movie.2024.mkv".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn postprocessing_targets_materialize_after_index_and_keep_new_item_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let changed = root.join("Example.Movie.2024.1080p.mkv");
    let changed_only = root.join("Different.Movie.2023.1080p.mkv");
    tokio::fs::write(&changed, b"before").await?;
    tokio::fs::write(root.join("Example.Movie.2024.2160p.mkv"), b"stable").await?;
    tokio::fs::write(&changed_only, b"before").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    tokio::fs::write(&changed, b"after-with-a-new-size").await?;
    tokio::fs::write(&changed_only, b"after-with-a-new-size").await?;
    tokio::fs::write(root.join("Example.Movie.2024.720p.mkv"), b"new version").await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&second.id, 100).await?.completed {
            break;
        }
    }
    let targets_before_materialization: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&second.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(targets_before_materialization, 0);

    jobs.materialize_manifest_postprocessing_targets(&second.id)
        .await?;
    let source_kinds: Vec<String> = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'SOURCE' ORDER BY change_kind",
    )
    .bind(&second.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(source_kinds, vec!["CHANGED", "CHANGED", "NEW"]);
    let item_kinds: Vec<String> = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'ITEM' ORDER BY change_kind",
    )
    .bind(&second.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_kinds, vec!["CHANGED", "NEW"]);
    let ready: i64 = sqlx::query_scalar(
        "SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&second.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(ready, 1);
    Ok(())
}

#[tokio::test]
async fn compact_manifest_removes_a_path_only_after_complete_root_and_absence_check()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Compact manifest", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let media_path = root.join("Compact.Movie.2024.mkv");
    tokio::fs::write(&media_path, b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 root")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first_scan = jobs.create_movie_scan_job(library.id).await?;
    for _ in 0..100 {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&first_scan.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        jobs.run_batch(&first_scan.id, 100).await?;
    }
    let seen_before_delete: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths seen
         JOIN scan_manifests manifest ON manifest.id = seen.manifest_id
         WHERE manifest.job_id = ? AND seen.relative_path = 'Compact.Movie.2024.mkv'",
    )
    .bind(&first_scan.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(seen_before_delete, 0);
    let manifest_format: i64 =
        sqlx::query_scalar("SELECT discovery_format_version FROM scan_manifests WHERE job_id = ?")
            .bind(&first_scan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(manifest_format, 3);
    jobs.run_to_completion(&first_scan.id, 100, None).await?;

    tokio::fs::remove_file(&media_path).await?;
    let second_scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second_scan.id, 100, None).await?;

    let source_state: Option<(i64, i64)> = sqlx::query_as(
        "SELECT entry.is_missing, item.removed_at IS NOT NULL
         FROM filesystem_entries entry
         JOIN media_sources source ON source.filesystem_entry_id = entry.id
         JOIN media_items item ON item.id = source.item_id
         WHERE entry.library_root_id = (
             SELECT id FROM library_roots WHERE library_id = ? LIMIT 1
         ) AND entry.relative_path = 'Compact.Movie.2024.mkv'",
    )
    .bind(library.id.to_string())
    .fetch_optional(database.pool())
    .await?;
    let source_state = source_state.ok_or("missing indexed media source after remove")?;
    assert_eq!(source_state, (1, 1));
    let removal_counts: Option<(i64, i64)> = sqlx::query_as(
        "SELECT remove_count, applied_delta_count
         FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&second_scan.id)
    .fetch_optional(database.pool())
    .await?;
    let removal_counts = removal_counts.ok_or("missing completed removal manifest")?;
    assert_eq!(removal_counts, (1, 1));
    Ok(())
}

#[tokio::test]
async fn compact_manifest_removal_checks_each_completed_directory_without_prefix_overlap()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Nested movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let alpha = root.join("A");
    let nested = alpha.join("Nested");
    let alpha_sibling = root.join("AB");
    tokio::fs::create_dir_all(&nested).await?;
    tokio::fs::create_dir_all(&alpha_sibling).await?;
    let removed = alpha.join("Removed.Movie.2024.mkv");
    let retained = alpha.join("Retained.Movie.2024.mkv");
    let nested_retained = nested.join("Nested.Movie.2024.mkv");
    let sibling_retained = alpha_sibling.join("Sibling.Movie.2024.mkv");
    for path in [&removed, &retained, &nested_retained, &sibling_retained] {
        tokio::fs::write(path, b"fixture").await?;
    }
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::remove_file(&removed).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let states: Vec<(String, i64)> = sqlx::query_as(
        "SELECT relative_path, is_missing
         FROM filesystem_entries
         WHERE library_root_id = ?
         ORDER BY relative_path",
    )
    .bind(root_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        states,
        vec![
            ("A/Nested/Nested.Movie.2024.mkv".to_owned(), 0),
            ("A/Removed.Movie.2024.mkv".to_owned(), 1),
            ("A/Retained.Movie.2024.mkv".to_owned(), 0),
            ("AB/Sibling.Movie.2024.mkv".to_owned(), 0),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn streamed_manifest_bulk_insert_avoids_redundant_availability_trigger_update()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    assert!(database.schema_version().await? >= 190);
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Availability.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    let availability_trigger_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'trigger'
         AND name = 'trg_media_sources_availability_insert'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(
        availability_trigger_sql.contains("COALESCE"),
        "unexpected availability trigger: {availability_trigger_sql}"
    );
    sqlx::query(
        "CREATE TABLE availability_trigger_updates (
             item_id TEXT NOT NULL, previous_value INTEGER NOT NULL, new_value INTEGER NOT NULL
         )",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER track_availability_trigger_update
         AFTER UPDATE OF has_available_source ON media_items
         BEGIN INSERT INTO availability_trigger_updates(item_id, previous_value, new_value)
               VALUES (NEW.id, OLD.has_available_source, NEW.has_available_source); END",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("CREATE TABLE availability_before_source_insert (value INTEGER NOT NULL)")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "CREATE TRIGGER track_availability_before_source_insert
         BEFORE INSERT ON media_sources
         BEGIN
             INSERT INTO availability_before_source_insert(value)
             SELECT has_available_source FROM media_items WHERE id = NEW.item_id;
         END",
    )
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let available_items: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE item_type = 'MOVIE' AND has_available_source = 1 AND removed_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(available_items, 1);
    let redundant_updates: Vec<(i64, i64)> =
        sqlx::query_as("SELECT previous_value, new_value FROM availability_trigger_updates")
            .fetch_all(database.pool())
            .await?;
    assert!(
        redundant_updates.is_empty(),
        "availability trigger updates: {redundant_updates:?}; trigger SQL: {availability_trigger_sql}"
    );
    let initial_available_values: Vec<i64> =
        sqlx::query_scalar("SELECT value FROM availability_before_source_insert")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(initial_available_values, vec![1]);
    Ok(())
}

#[tokio::test]
async fn streamed_manifest_add_does_not_claim_a_concurrent_filesystem_entry()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Raced.Movie.2024.mkv"), b"scanned version").await?;
    tokio::fs::write(root.join("Clear.Movie.2023.mkv"), b"uncontested version").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let trigger_sql = format!(
        "CREATE TRIGGER claim_manifest_add_after_observation
         AFTER UPDATE ON scan_manifest_roots
         WHEN NEW.state = 'SCANNING'
           AND OLD.completed_directory_count = 0
           AND NEW.completed_directory_count > 0
           AND NEW.manifest_id = (
               SELECT id FROM scan_manifests WHERE job_id = '{}'
           )
         BEGIN
             INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 inode, fingerprint, last_seen_generation, is_missing
             ) VALUES (
                 'incremental-entry', NEW.library_root_id, 'Raced.Movie.2024.mkv', 'FILE',
                 777, 888, NULL, X'09080706', 'incremental-generation', 0
             ) ON CONFLICT(library_root_id, relative_path) DO NOTHING;
         END",
        job.id
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    jobs.run_to_completion(&job.id, 100, None).await?;

    let filesystem_entry: (String, i64, Vec<u8>, String) = sqlx::query_as(
        "SELECT id, size, fingerprint, last_seen_generation FROM filesystem_entries
         WHERE relative_path = 'Raced.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        filesystem_entry,
        (
            "incremental-entry".to_owned(),
            777,
            vec![9, 8, 7, 6],
            "incremental-generation".to_owned()
        )
    );
    let media_source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_sources WHERE filesystem_entry_id = 'incremental-entry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(media_source_count, 0);
    let uncontested_source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM media_sources source
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path = 'Clear.Movie.2023.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(uncontested_source_count, 1);
    Ok(())
}

#[tokio::test]
async fn streamed_manifest_change_cas_does_not_overwrite_a_newer_incremental_entry()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let relative_path = "Raced.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"original").await?;
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(root.join(relative_path), b"changed on disk").await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = ?")
        .bind(&reconciliation.id)
        .fetch_one(database.pool())
        .await?;
    let trigger_sql = format!(
        "CREATE TRIGGER advance_manifest_baseline_after_observation
         AFTER UPDATE ON scan_manifest_roots
         WHEN NEW.state = 'SCANNING'
           AND OLD.completed_directory_count = 0
           AND NEW.completed_directory_count > 0
           AND NEW.manifest_id = '{}'
         BEGIN
             UPDATE filesystem_entries
             SET size = 777, modified_at = 888, fingerprint = X'09080706',
                 last_seen_generation = 'incremental-generation'
             WHERE library_root_id = NEW.library_root_id
               AND relative_path = 'Raced.Movie.2024.mkv';
         END",
        manifest_id
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        assert!(!jobs.run_batch(&reconciliation.id, 100).await?.completed);
    }
    let seen_path_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(seen_path_count, 1);
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let entry: (i64, i64, Vec<u8>, String) = sqlx::query_as(
        "SELECT size, modified_at, fingerprint, last_seen_generation
         FROM filesystem_entries WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_id)
    .bind(relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        entry,
        (
            777,
            888,
            vec![9, 8, 7, 6],
            "incremental-generation".to_owned()
        )
    );
    let changed_target_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_targets
         WHERE job_id = ? AND change_kind = 'CHANGED'",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_target_count, 0);
    Ok(())
}

#[tokio::test]
async fn unstable_manifest_observation_that_disappears_is_not_removed_in_same_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let relative_path = "Raced.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"original").await?;
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(root.join(relative_path), b"changed on disk").await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = ?")
        .bind(&reconciliation.id)
        .fetch_one(database.pool())
        .await?;
    let trigger_sql = format!(
        "CREATE TRIGGER advance_manifest_baseline_before_discovery_diff
         AFTER UPDATE ON scan_manifest_roots
         WHEN NEW.state = 'SCANNING'
           AND OLD.completed_directory_count = 0
           AND NEW.completed_directory_count > 0
           AND NEW.manifest_id = '{}'
         BEGIN
             UPDATE filesystem_entries
             SET size = 777, modified_at = 888, fingerprint = X'09080706',
                 last_seen_generation = 'incremental-generation'
             WHERE library_root_id = NEW.library_root_id
               AND relative_path = '{}';
         END",
        manifest_id, relative_path
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        assert!(!jobs.run_batch(&reconciliation.id, 100).await?.completed);
    }
    let seen_path_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(seen_path_count, 1);

    tokio::fs::remove_file(root.join(relative_path)).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let entry: (i64, i64, Vec<u8>, String) = sqlx::query_as(
        "SELECT is_missing, size, fingerprint, last_seen_generation
         FROM filesystem_entries WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_id)
    .bind(relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        entry.0, 0,
        "residual ledger must suppress same-scan removal"
    );
    assert_eq!(entry.1, 777);
    assert_eq!(entry.2, vec![9, 8, 7, 6]);
    assert_eq!(entry.3, "incremental-generation");
    let remove_count: i64 =
        sqlx::query_scalar("SELECT remove_count FROM scan_manifests WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remove_count, 0);
    Ok(())
}

#[tokio::test]
async fn unchanged_manifest_observation_uses_fingerprint_cas_before_advancing_generation()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let relative_path = "Stable.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"original").await?;
    let root_id = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root
        .id
        .to_string();

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = ?")
        .bind(&reconciliation.id)
        .fetch_one(database.pool())
        .await?;
    let trigger_sql = format!(
        "CREATE TRIGGER advance_unchanged_manifest_baseline_after_observation
         AFTER UPDATE ON scan_manifest_roots
         WHEN NEW.state = 'SCANNING'
           AND OLD.completed_directory_count = 0
           AND NEW.completed_directory_count > 0
           AND NEW.manifest_id = '{}'
         BEGIN
             UPDATE filesystem_entries
             SET size = 777, modified_at = 888, fingerprint = X'09080706',
                 last_seen_generation = 'incremental-generation',
                 last_seen_change_kind = 'CHANGED'
             WHERE library_root_id = NEW.library_root_id
               AND relative_path = '{}';
         END",
        manifest_id, relative_path
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        assert!(!jobs.run_batch(&reconciliation.id, 100).await?.completed);
    }
    let seen_path_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(seen_path_count, 1);

    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let entry: (i64, i64, Vec<u8>, String, Option<String>) = sqlx::query_as(
        "SELECT size, modified_at, fingerprint, last_seen_generation, last_seen_change_kind
         FROM filesystem_entries WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_id)
    .bind(relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        entry,
        (
            777,
            888,
            vec![9, 8, 7, 6],
            "incremental-generation".to_owned(),
            Some("CHANGED".to_owned()),
        )
    );
    Ok(())
}

#[tokio::test]
async fn manifest_postprocessing_target_batch_rolls_back_targets_and_cursor_together()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Atomic.Movie.2024.mkv"), b"atomic index").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&job.id, 100).await?.completed {
            break;
        }
    }
    let indexed_rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM filesystem_entries
              WHERE relative_path = 'Atomic.Movie.2024.mkv'),
             (SELECT COUNT(*) FROM media_sources source
              JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
              WHERE entry.relative_path = 'Atomic.Movie.2024.mkv'),
             (SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_rows, (1, 1, 0));

    let trigger_sql = format!(
        "CREATE TRIGGER reject_streamed_manifest_target
         BEFORE INSERT ON scan_job_targets WHEN NEW.job_id = '{}'
         BEGIN SELECT RAISE(ABORT, 'injected streamed target failure'); END",
        job.id
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await?;

    assert!(
        jobs.materialize_manifest_postprocessing_targets(&job.id)
            .await
            .is_err()
    );
    let rolled_back: (i64, i64, i64, String, Option<String>) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?),
             (SELECT COUNT(*) FROM filesystem_entries WHERE relative_path = 'Atomic.Movie.2024.mkv'),
             (SELECT postprocessing_target_stage FROM scan_manifest_roots
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)),
             (SELECT postprocessing_target_cursor FROM scan_manifest_roots
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?))",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(rolled_back, (0, 0, 1, "NEW".to_owned(), None));
    sqlx::query("DROP TRIGGER reject_streamed_manifest_target")
        .execute(database.pool())
        .await?;
    jobs.materialize_manifest_postprocessing_targets(&job.id)
        .await?;
    let completed_targets: (i64, i64, String) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?),
             (SELECT postprocessing_target_stage FROM scan_manifest_roots
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?))",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed_targets, (2, 1, "DONE".to_owned()));
    Ok(())
}

#[tokio::test]
async fn postprocessing_target_materialization_waits_for_the_indexed_root_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Identity.Movie.2024.mkv"), b"indexed root").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&job.id, 100).await?.completed {
            break;
        }
    }
    let backup = temp_dir.path().join("Movies-original");
    tokio::fs::rename(&root, &backup).await?;
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Identity.Movie.2024.mkv"), b"replacement root").await?;

    assert!(
        jobs.materialize_manifest_postprocessing_targets(&job.id)
            .await
            .is_err()
    );
    let paused: (i64, i64, String, Option<String>) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?),
             root.postprocessing_target_stage, root.postprocessing_target_cursor
         FROM scan_manifest_roots root
         WHERE root.manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(paused, (0, 0, "NEW".to_owned(), None));

    tokio::fs::remove_dir_all(&root).await?;
    tokio::fs::rename(&backup, &root).await?;
    jobs.materialize_manifest_postprocessing_targets(&job.id)
        .await?;
    let resumed: (i64, i64, String) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?),
             root.postprocessing_target_stage
         FROM scan_manifest_roots root
         WHERE root.manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(resumed, (2, 1, "DONE".to_owned()));
    let root_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE id = ?")
            .bind(root_record.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        root_available, 1,
        "restoring the indexed root clears unavailable state"
    );
    Ok(())
}

#[tokio::test]
async fn incremental_scan_registers_local_metadata_target_after_each_file()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let relative_path = "Incremental.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"fixture").await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: relative_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    let report = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(report.processed, 1);

    let target: (i64, String) = sqlx::query_as(
        "SELECT COUNT(*), metadata_state FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(target, (1, "PENDING".to_owned()));
    Ok(())
}

#[tokio::test]
async fn full_scan_clamps_an_unbounded_requested_batch_size()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for index in 0..=BACKGROUND_SCAN_BATCH_SIZE {
        tokio::fs::write(root.join(format!("Movie.{index:03}.2024.mkv")), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    loop {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        jobs.run_batch(&job.id, usize::MAX).await?;
    }
    let discovery_progress: i64 =
        sqlx::query_scalar("SELECT processed_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovery_progress, 101);
    Ok(())
}

#[tokio::test]
async fn unchanged_incremental_media_and_sidecar_skip_postprocessing_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let media_path = root.join("Stable.Movie.2024.mkv");
    let sidecar_path = root.join("Stable.Movie.2024.nfo");
    tokio::fs::write(&media_path, b"fixture").await?;
    tokio::fs::write(&sidecar_path, b"<movie />").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Stable.Movie.2024.mkv".to_owned(),
                    kind: ChangeKind::Modify,
                },
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Stable.Movie.2024.nfo".to_owned(),
                    kind: ChangeKind::Modify,
                },
            ],
        )
        .await?;
    let report = jobs.run_batch(&incremental.id, 2).await?;
    assert_eq!(report.processed, 2);

    let target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&incremental.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(target_count, 0);
    Ok(())
}

#[tokio::test]
async fn incremental_attachment_additions_only_record_changed_file_events()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Indexed Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Indexed.Movie.2024.mkv"), b"video").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let (source_id, item_id): (String, String) = sqlx::query_as(
        "SELECT ms.id, ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Indexed Movie (2024)/Indexed.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    sqlx::query("UPDATE media_sources SET probe_status = 'READY' WHERE id = ?")
        .bind(&source_id)
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec)
         VALUES ('existing-video-stream', ?, 0, 'VIDEO', 'h264')",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;

    let subtitle_path = "Indexed Movie (2024)/Indexed.Movie.2024.en.srt";
    let media_info_path = "Indexed Movie (2024)/Indexed.Movie.2024-mediainfo.json";
    let edl_path = "Indexed Movie (2024)/Indexed.Movie.2024.edl";
    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    )
    .await?;
    tokio::fs::write(root.join(media_info_path), br#"{"streams":[]}"#).await?;
    tokio::fs::write(root.join(edl_path), b"0.0 1.0 0\n").await?;
    tokio::fs::write(root.join("notes.json"), br#"{"unrelated":true}"#).await?;

    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: subtitle_path.to_owned(),
                    kind: ChangeKind::Create,
                },
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: media_info_path.to_owned(),
                    kind: ChangeKind::Create,
                },
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: edl_path.to_owned(),
                    kind: ChangeKind::Create,
                },
                IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "notes.json".to_owned(),
                    kind: ChangeKind::Create,
                },
            ],
        )
        .await?;
    let report = jobs.run_batch(&incremental.id, 3).await?;
    assert_eq!(report.processed, 3);

    let file_changes: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT relative_path, change_kind, revision
         FROM scan_job_file_changes WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&incremental.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        file_changes,
        vec![
            (media_info_path.to_owned(), "ADD".to_owned(), 1),
            (edl_path.to_owned(), "ADD".to_owned(), 1),
            (subtitle_path.to_owned(), "ADD".to_owned(), 1),
        ]
    );
    let target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&incremental.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(target_count, 0);
    let source_state: String =
        sqlx::query_scalar("SELECT probe_status FROM media_sources WHERE id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(source_state, "READY");
    let metadata_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(metadata_state, "LOCAL_CONFIRMED");
    let embedded_stream_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND stream_type = 'VIDEO' AND is_external = 0",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(embedded_stream_count, 1);
    jobs.run_to_completion(&incremental.id, 100, None).await?;
    let edl_state: (String, Option<String>) = sqlx::query_as(
        "SELECT processing_state, error FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&incremental.id)
    .bind(edl_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(edl_state, ("DONE".to_owned(), None));
    let indexed_subtitle: (String, i64, String, Option<String>) = sqlx::query_as(
        "SELECT id, stream_index, codec, language FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_subtitle.1, 1);
    assert_eq!(indexed_subtitle.2, "srt");
    assert_eq!(indexed_subtitle.3.as_deref(), Some("eng"));
    let subtitle_event_state: String = sqlx::query_scalar(
        "SELECT processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&incremental.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(subtitle_event_state, "DONE");

    let vtt_path = "Indexed Movie (2024)/Indexed.Movie.2024.fr.vtt";
    tokio::fs::write(
        root.join(vtt_path),
        b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nBonjour\n",
    )
    .await?;
    let directory_scan = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Indexed Movie (2024)".to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion(&directory_scan.id, 100, None)
        .await?;
    let directory_file_changes: Vec<(String, String)> = sqlx::query_as(
        "SELECT relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&directory_scan.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        directory_file_changes,
        vec![(vtt_path.to_owned(), "ADD".to_owned())]
    );
    let directory_target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&directory_scan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(directory_target_count, 0);
    let directory_subtitle_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(vtt_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(directory_subtitle_count, 1);

    let unchanged = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: subtitle_path.to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion(&unchanged.id, 100, None).await?;
    let unchanged_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&unchanged.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(unchanged_count, 0);

    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nChanged\n",
    )
    .await?;
    let modified = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: subtitle_path.to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion(&modified.id, 100, None).await?;
    let modified_kind: String = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&modified.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(modified_kind, "CHANGE");
    let modified_subtitle: (String, i64) = sqlx::query_as(
        "SELECT id, stream_index FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        modified_subtitle,
        (indexed_subtitle.0.clone(), indexed_subtitle.1)
    );

    tokio::fs::remove_file(root.join(subtitle_path)).await?;
    let removed = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: subtitle_path.to_owned(),
                kind: ChangeKind::Remove,
            }],
        )
        .await?;
    jobs.run_to_completion(&removed.id, 100, None).await?;
    let removed_change: (String, i64) = sqlx::query_as(
        "SELECT change_kind, revision FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&removed.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_change, ("REMOVE".to_owned(), 1));
    let removed_track_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_track_count, 0);

    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nChanged\n",
    )
    .await?;
    let reappeared = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: subtitle_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&reappeared.id, 100, None).await?;
    let reappeared_kind: String = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&reappeared.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(reappeared_kind, "ADD");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn manifest_scan_queues_attachment_changes_without_reprobing_unchanged_video()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Manifest Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Manifest.Movie.2024.mkv"), b"video").await?;
    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
printf called > "$0.called"
printf '%s' '{"format":{"format_name":"matroska","duration":"30","bit_rate":"128000"},"streams":[]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;
    let ffprobe_marker = fake_ffprobe.with_file_name("fake-ffprobe.called");
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let (source_id, item_id): (String, String) = sqlx::query_as(
        "SELECT ms.id, ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Manifest Movie (2024)/Manifest.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_sources
         SET probe_status = 'PENDING', container = 'mkv', duration_ticks = 300000000,
             bitrate = 128000
         WHERE id = ?",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec)
         VALUES ('manifest-existing-video-stream', ?, 0, 'VIDEO', 'h264')",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_streams (
             id, media_source_id, stream_index, stream_type, codec,
             external_path, is_external
         ) VALUES ('manifest-existing-external-track', ?, 7, 'SUBTITLE', 'ass', ?, 1)",
    )
    .bind(&source_id)
    .bind("Manifest Movie (2024)/Manifest.Movie.2024.existing.ass")
    .execute(database.pool())
    .await?;

    let subtitle_path = "Manifest Movie (2024)/Manifest.Movie.2024.en.srt";
    let media_info_path = "Manifest Movie (2024)/Manifest.Movie.2024-mediainfo.json";
    let unrelated_path = "Manifest Movie (2024)/notes.json";
    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    )
    .await?;
    tokio::fs::write(root.join(media_info_path), br#"{"streams":[]}"#).await?;
    tokio::fs::write(root.join(unrelated_path), br#"{"unrelated":true}"#).await?;

    let added = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&added.id, 100, Some(probe.clone()))
        .await?;
    let added_events: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT library_root_id, relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&added.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        added_events,
        vec![
            (
                root_record.id.to_string(),
                media_info_path.to_owned(),
                "ADD".to_owned(),
            ),
            (
                root_record.id.to_string(),
                subtitle_path.to_owned(),
                "ADD".to_owned(),
            ),
        ]
    );
    let unrelated_entry_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(unrelated_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unrelated_entry_count, 0);
    let added_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&added.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(added_targets, 0);
    let subtitle_track: (String, i64, String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT id, stream_index, codec, language, title FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        subtitle_track.1, 8,
        "a new subtitle gets the next stream index without probing the video"
    );
    assert_eq!(subtitle_track.2, "srt");
    assert_eq!(subtitle_track.3.as_deref(), Some("eng"));
    let subtitle_stream_id = subtitle_track.0.clone();
    let existing_external_track: (String, i64) = sqlx::query_as(
        "SELECT id, stream_index FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind("Manifest Movie (2024)/Manifest.Movie.2024.existing.ass")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        existing_external_track,
        ("manifest-existing-external-track".to_owned(), 7)
    );
    let subtitle_change_state: String = sqlx::query_scalar(
        "SELECT processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&added.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(subtitle_change_state, "DONE");

    let unchanged = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&unchanged.id, 100, Some(probe.clone()))
        .await?;
    let unchanged_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&unchanged.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(unchanged_events, 0);

    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nChanged subtitle\n",
    )
    .await?;
    let changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&changed.id, 100, Some(probe.clone()))
        .await?;
    let changed_kind: String = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&changed.id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_kind, "CHANGE");
    let changed_subtitle_track: (String, i64) = sqlx::query_as(
        "SELECT id, stream_index FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_subtitle_track, (subtitle_stream_id, 8));

    tokio::fs::remove_file(root.join(subtitle_path)).await?;
    let removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&removed.id, 100, Some(probe.clone()))
        .await?;
    let removed_external_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND external_path = ? AND is_external = 1",
    )
    .bind(&source_id)
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_external_count, 0);

    let source_state: (String, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT probe_status, container, duration_ticks, bitrate FROM media_sources WHERE id = ?",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        source_state,
        (
            "PENDING".to_owned(),
            Some("mkv".to_owned()),
            Some(300000000),
            Some(128000)
        )
    );
    let video_stream_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND stream_type = 'VIDEO' AND is_external = 0",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(video_stream_count, 1);
    let item_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(item_state, "LOCAL_CONFIRMED");
    assert!(
        !ffprobe_marker.exists(),
        "ffprobe must not run for sidecar-only changes"
    );
    Ok(())
}

#[tokio::test]
async fn incremental_scan_syncs_only_the_changed_danmaku_xml_result()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Danmaku Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Danmaku.Movie.2024.mkv"), b"video").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let (source_id, item_id): (String, String) = sqlx::query_as(
        "SELECT ms.id, ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Danmaku Movie (2024)/Danmaku.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec)
         VALUES ('danmaku-unchanged-video', ?, 0, 'VIDEO', 'h264')",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;

    let xml_path = "Danmaku Movie (2024)/Danmaku.Movie.2024.xml";
    let valid_xml = br#"<i><d p="1,1,25,16777215,0,0,0,0">hello</d></i>"#;
    tokio::fs::write(root.join(xml_path), valid_xml).await?;
    let added = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: xml_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&added.id, 100, None).await?;
    let added_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&added.id)
    .bind(xml_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(added_event, ("ADD".to_owned(), "DONE".to_owned()));
    let added_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&added.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(added_targets, 0);
    let indexed_track: (String, Option<Vec<u8>>, String) = sqlx::query_as(
        "SELECT relative_path, fingerprint, status FROM danmaku_tracks
         WHERE media_source_id = ?",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_track.0, xml_path);
    assert!(indexed_track.1.is_some());
    assert_eq!(indexed_track.2, "READY");

    tokio::fs::write(root.join(xml_path), b"<html>invalid</html>").await?;
    let invalid = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: xml_path.to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion(&invalid.id, 100, None).await?;
    let invalid_state: (String, Option<String>) = sqlx::query_as(
        "SELECT processing_state, error FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&invalid.id)
    .bind(xml_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        invalid_state,
        ("FAILED".to_owned(), Some("INVALID_DANMAKU_XML".to_owned()))
    );
    let preserved_fingerprint: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT fingerprint FROM danmaku_tracks WHERE media_source_id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(preserved_fingerprint, indexed_track.1);

    tokio::fs::remove_file(root.join(xml_path)).await?;
    let removed = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: xml_path.to_owned(),
                kind: ChangeKind::Remove,
            }],
        )
        .await?;
    jobs.run_to_completion(&removed.id, 100, None).await?;
    let removed_state: (String, String) = sqlx::query_as(
        "SELECT processing_state, change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&removed.id)
    .bind(xml_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_state, ("DONE".to_owned(), "REMOVE".to_owned()));
    let removed_track_state: String =
        sqlx::query_scalar("SELECT status FROM danmaku_tracks WHERE media_source_id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(removed_track_state, "MISSING");
    let source_streams: Vec<(String, i64)> =
        sqlx::query_as("SELECT id, stream_index FROM media_streams WHERE media_source_id = ?")
            .bind(&source_id)
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        source_streams,
        vec![("danmaku-unchanged-video".to_owned(), 0)]
    );
    let metadata_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(metadata_state, "LOCAL_CONFIRMED");

    tokio::fs::write(root.join(xml_path), valid_xml).await?;
    let full_rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&full_rescan.id, 100, None).await?;
    let full_rescan_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&full_rescan.id)
    .bind(xml_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(full_rescan_event, ("ADD".to_owned(), "DONE".to_owned()));
    let full_rescan_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&full_rescan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(full_rescan_targets, 0);
    let full_rescan_track: (Option<Vec<u8>>, String) =
        sqlx::query_as("SELECT fingerprint, status FROM danmaku_tracks WHERE media_source_id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert!(full_rescan_track.0.is_some());
    assert_eq!(full_rescan_track.1, "READY");
    let final_metadata_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_metadata_state, "LOCAL_CONFIRMED");
    Ok(())
}

#[tokio::test]
async fn manifest_scan_updates_only_the_changed_nfo_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("NFO Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("NFO.Movie.2024.mkv"), b"video").await?;
    let mut fanart_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([0, 255, 0, 255]),
    ))
    .write_to(&mut fanart_bytes, image::ImageFormat::Png)?;
    tokio::fs::write(movie_dir.join("fanart.png"), fanart_bytes.get_ref()).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let local_nfo = LocalNfoMetadataStore::new(database.clone());
    let jobs = ScanJobService::new(database.clone()).with_nfo_store(local_nfo);
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("NFO Movie (2024)/NFO.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    let original_fanart: (String, i64, String, Option<String>) = sqlx::query_as(
        "SELECT id, image_index, local_path, content_tag FROM item_images
         WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;

    let nfo_path = "NFO Movie (2024)/movie.nfo";
    tokio::fs::write(
        root.join(nfo_path),
        "<movie><title>来自新 NFO 的标题</title></movie>",
    )
    .await?;
    let added = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&added.id, 100, None).await?;

    let event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&added.id)
    .bind(nfo_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(event, ("ADD".to_owned(), "DONE".to_owned()));
    let item_state: (String, String) =
        sqlx::query_as("SELECT title, identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        item_state,
        ("来自新 NFO 的标题".to_owned(), "LOCAL_CONFIRMED".to_owned())
    );
    let targets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
        .bind(&added.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(targets, 0);
    let metadata_batches: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_local_metadata_batches WHERE job_id = ?")
            .bind(&added.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(metadata_batches, 0);

    let poster_path = "NFO Movie (2024)/NFO.Movie.2024-poster.png";
    let mut poster_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([255, 0, 0, 255]),
    ))
    .write_to(&mut poster_bytes, image::ImageFormat::Png)?;
    tokio::fs::write(root.join(poster_path), poster_bytes.get_ref()).await?;
    let image_added = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&image_added.id, 100, None).await?;
    let image_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&image_added.id)
    .bind(poster_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(image_event, ("ADD".to_owned(), "DONE".to_owned()));
    let poster: (String, i64, String) = sqlx::query_as(
        "SELECT image_type, image_index, local_path FROM item_images
         WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(poster.0, "POSTER");
    assert_eq!(poster.1, 0);
    assert!(poster.2.ends_with(poster_path));
    let retained_fanart: (String, i64, String, Option<String>) = sqlx::query_as(
        "SELECT id, image_index, local_path, content_tag FROM item_images
         WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(retained_fanart, original_fanart);
    let image_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&image_added.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(image_targets, 0);
    let image_metadata_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(image_metadata_state, "LOCAL_CONFIRMED");

    let valid_poster_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    let mut changed_poster_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        1,
        image::Rgba([0, 0, 255, 255]),
    ))
    .write_to(&mut changed_poster_bytes, image::ImageFormat::Png)?;
    tokio::fs::write(root.join(poster_path), changed_poster_bytes.get_ref()).await?;
    let image_changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&image_changed.id, 100, None).await?;
    let changed_image_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&image_changed.id)
    .bind(poster_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        changed_image_event,
        ("CHANGE".to_owned(), "DONE".to_owned())
    );
    let changed_poster_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_ne!(changed_poster_tag, valid_poster_tag);

    tokio::fs::write(root.join(poster_path), b"changed image bytes").await?;
    let opaque_image = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&opaque_image.id, 100, None).await?;
    let opaque_image_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&opaque_image.id)
    .bind(poster_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(opaque_image_event, ("CHANGE".to_owned(), "DONE".to_owned()));
    let opaque_poster_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_ne!(opaque_poster_tag, changed_poster_tag);

    tokio::fs::remove_file(root.join(poster_path)).await?;
    let image_removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&image_removed.id, 100, None).await?;
    let removed_image_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&image_removed.id)
    .bind(poster_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        removed_image_event,
        ("REMOVE".to_owned(), "DONE".to_owned())
    );
    let remaining_posters: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_posters, 0);
    let remaining_fanart: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_fanart, 1);
    Ok(())
}

#[tokio::test]
async fn manifest_scan_indexes_extrafanart_image_add_change_and_remove()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await?;
    let root = temp_dir.path().join("Mixed");
    let movie_dir = root.join("Extrafanart Movie (2024)");
    let extrafanart_dir = movie_dir.join("extrafanart");
    tokio::fs::create_dir_all(&extrafanart_dir).await?;
    tokio::fs::write(movie_dir.join("Extrafanart.Movie.2024.mkv"), b"video").await?;
    tokio::fs::write(movie_dir.join("fanart.jpg"), b"existing fanart").await?;
    tokio::fs::write(movie_dir.join("fanart1.jpg"), b"numbered fanart one").await?;
    tokio::fs::write(movie_dir.join("fanart2.webp"), b"numbered fanart two").await?;
    tokio::fs::write(movie_dir.join("fanart-3.jpeg"), b"dash numbered fanart").await?;
    let poster_named_extrafanart = extrafanart_dir.join("Extrafanart.Movie.2024-poster.jpg");
    tokio::fs::write(
        &poster_named_extrafanart,
        b"extra fanart with poster-like name",
    )
    .await?;
    tokio::fs::write(extrafanart_dir.join("2.JPEG"), b"extra jpeg fanart").await?;
    tokio::fs::write(extrafanart_dir.join("3.png"), b"extra png fanart").await?;
    tokio::fs::write(extrafanart_dir.join("4.webp"), b"extra webp fanart").await?;

    let series_dir = root.join("Extrafanart Series (2024)");
    let season_dir = series_dir.join("Season 01");
    let series_extrafanart_dir = series_dir.join("extrafanart");
    let nested_extrafanart_dir = extrafanart_dir.join("nested");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::create_dir_all(&series_extrafanart_dir).await?;
    tokio::fs::create_dir_all(&nested_extrafanart_dir).await?;
    tokio::fs::write(season_dir.join("Extrafanart.Series.S01E01.mkv"), b"episode").await?;
    tokio::fs::write(series_dir.join("fanart.jpg"), b"series fanart").await?;
    tokio::fs::write(series_dir.join("fanart1.jpg"), b"series numbered fanart").await?;
    tokio::fs::write(series_extrafanart_dir.join("1.jpg"), b"series extra fanart").await?;
    tokio::fs::write(series_extrafanart_dir.join("2.jpeg"), b"series extra jpeg").await?;
    tokio::fs::write(series_extrafanart_dir.join("3.png"), b"series extra png").await?;
    tokio::fs::write(series_extrafanart_dir.join("4.webp"), b"series extra webp").await?;
    tokio::fs::write(nested_extrafanart_dir.join("3.jpg"), b"nested extra image").await?;
    #[cfg(unix)]
    {
        let outside_image = movie_dir.join("outside.jpg");
        tokio::fs::write(&outside_image, b"outside image").await?;
        std::os::unix::fs::symlink(&outside_image, extrafanart_dir.join("linked.jpg"))?;

        let symlink_movie_dir = root.join("Symlink Extra Movie (2024)");
        let outside_extrafanart = temp_dir.path().join("external-extrafanart");
        tokio::fs::create_dir_all(&outside_extrafanart).await?;
        tokio::fs::write(outside_extrafanart.join("external.jpg"), b"external image").await?;
        tokio::fs::create_dir_all(&symlink_movie_dir).await?;
        tokio::fs::write(
            symlink_movie_dir.join("Symlink.Extra.Movie.2024.mkv"),
            b"video",
        )
        .await?;
        std::os::unix::fs::symlink(&outside_extrafanart, symlink_movie_dir.join("extrafanart"))?;
    }
    let extrafanart_relative_path = "Extrafanart Movie (2024)/extrafanart/1.jpg";
    let series_extrafanart_relative_path = "Extrafanart Series (2024)/extrafanart/1.jpg";
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    wait_for_local_metadata_batches(&database, &initial.id).await?;

    let item_id: String = sqlx::query_scalar(
        "SELECT ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Extrafanart Movie (2024)/Extrafanart.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    let series_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'SERIES'")
            .fetch_one(database.pool())
            .await?;
    let initial_movie_fanart: Vec<(i64, String)> = sqlx::query_as(
        "SELECT image_index, local_path FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' ORDER BY image_index",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(initial_movie_fanart.len(), 8);
    assert!(
        initial_movie_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart.jpg"))
    );
    assert!(
        initial_movie_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart1.jpg"))
    );
    assert!(
        initial_movie_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart2.webp"))
    );
    assert!(
        initial_movie_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart-3.jpeg"))
    );
    assert!(
        initial_movie_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/extrafanart/Extrafanart.Movie.2024-poster.jpg"))
    );
    for path in ["2.JPEG", "3.png", "4.webp"] {
        assert!(
            initial_movie_fanart
                .iter()
                .any(|(_, indexed_path)| indexed_path.ends_with(&format!("/extrafanart/{path}")))
        );
    }
    let initial_poster_named_extrafanart_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .bind("%/extrafanart/Extrafanart.Movie.2024-poster.jpg")
    .fetch_one(database.pool())
    .await?;
    let initial_series_fanart: Vec<(i64, String)> = sqlx::query_as(
        "SELECT image_index, local_path FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' ORDER BY image_index",
    )
    .bind(&series_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(initial_series_fanart.len(), 6);
    assert!(initial_series_fanart[0].1.ends_with("/extrafanart/1.jpg"));
    for path in ["2.jpeg", "3.png", "4.webp"] {
        assert!(
            initial_series_fanart
                .iter()
                .any(|(_, indexed_path)| indexed_path.ends_with(&format!("/extrafanart/{path}")))
        );
    }
    assert!(
        initial_series_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart.jpg"))
    );
    assert!(
        initial_series_fanart
            .iter()
            .any(|(_, path)| path.ends_with("/fanart1.jpg"))
    );
    let misplaced_extrafanart: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images
         WHERE local_path LIKE '%/Extrafanart Series (2024)/extrafanart/%'
           AND image_type = 'FANART' AND item_id != ?",
    )
    .bind(&series_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(misplaced_extrafanart, 0);
    #[cfg(unix)]
    {
        let symlink_movie_id: String = sqlx::query_scalar(
            "SELECT ms.item_id FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.library_root_id = ?
               AND fe.relative_path = 'Symlink Extra Movie (2024)/Symlink.Extra.Movie.2024.mkv'",
        )
        .bind(root_record.id.to_string())
        .fetch_one(database.pool())
        .await?;
        let symlink_extra_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND local_path LIKE '%/extrafanart/%'",
        )
        .bind(symlink_movie_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(symlink_extra_count, 0);
    }
    let initial_series_identification: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&series_id)
            .fetch_one(database.pool())
            .await?;
    let initial_identification: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;

    tokio::fs::write(root.join(extrafanart_relative_path), b"first extra image").await?;
    let added = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&added.id, 100, None).await?;
    let added_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&added.id)
    .bind(extrafanart_relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(added_event, ("ADD".to_owned(), "DONE".to_owned()));
    let added_fanart: Vec<(i64, String)> = sqlx::query_as(
        "SELECT image_index, local_path FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' ORDER BY image_index",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(added_fanart.len(), 9);
    let added_image = added_fanart
        .iter()
        .find(|(_, path)| path.ends_with(extrafanart_relative_path))
        .ok_or("incremental extrafanart image was not indexed")?;
    assert_eq!(added_image.0, 8);
    let added_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ?",
    )
    .bind(&item_id)
    .bind(format!("%{extrafanart_relative_path}"))
    .fetch_one(database.pool())
    .await?;

    tokio::fs::write(root.join(extrafanart_relative_path), b"changed extra image").await?;
    let changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&changed.id, 100, None).await?;
    let changed_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&changed.id)
    .bind(extrafanart_relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_event, ("CHANGE".to_owned(), "DONE".to_owned()));
    let changed_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ?",
    )
    .bind(&item_id)
    .bind(format!("%{extrafanart_relative_path}"))
    .fetch_one(database.pool())
    .await?;
    assert!(changed_tag.is_some());
    assert_ne!(changed_tag, added_tag);

    tokio::fs::remove_file(root.join(extrafanart_relative_path)).await?;
    let removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&removed.id, 100, None).await?;
    let removed_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&removed.id)
    .bind(extrafanart_relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_event, ("REMOVE".to_owned(), "DONE".to_owned()));
    let remaining_fanart: Vec<String> = sqlx::query_scalar(
        "SELECT local_path FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(remaining_fanart.len(), 8);
    assert!(
        remaining_fanart
            .iter()
            .any(|path| path.ends_with("/fanart.jpg"))
    );
    assert!(
        remaining_fanart
            .iter()
            .any(|path| path.ends_with("/fanart1.jpg"))
    );
    assert!(
        remaining_fanart
            .iter()
            .any(|path| path.ends_with("/fanart2.webp"))
    );
    assert!(
        remaining_fanart
            .iter()
            .any(|path| path.ends_with("/fanart-3.jpeg"))
    );

    tokio::fs::write(
        &poster_named_extrafanart,
        b"changed extra fanart with poster-like name",
    )
    .await?;
    let poster_named_changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&poster_named_changed.id, 100, None)
        .await?;
    let changed_poster_named_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ? AND image_type = 'FANART'",
    )
    .bind(&item_id)
    .bind("%/extrafanart/Extrafanart.Movie.2024-poster.jpg")
    .fetch_one(database.pool())
    .await?;
    assert!(changed_poster_named_tag.is_some());
    assert_ne!(
        changed_poster_named_tag,
        initial_poster_named_extrafanart_tag
    );
    let poster_named_indexed_as_poster: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND local_path LIKE ? AND image_type = 'POSTER'",
    )
    .bind(&item_id)
    .bind("%/extrafanart/Extrafanart.Movie.2024-poster.jpg")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(poster_named_indexed_as_poster, 0);

    let initial_series_extrafanart_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ?",
    )
    .bind(&series_id)
    .bind(format!("%{series_extrafanart_relative_path}"))
    .fetch_one(database.pool())
    .await?;
    tokio::fs::write(
        root.join(series_extrafanart_relative_path),
        b"changed series extra fanart",
    )
    .await?;
    let series_changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&series_changed.id, 100, None)
        .await?;
    let series_change_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&series_changed.id)
    .bind(series_extrafanart_relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        series_change_event,
        ("CHANGE".to_owned(), "DONE".to_owned())
    );
    let series_fanart_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&series_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(series_fanart_count, 6);
    let changed_series_extrafanart_tag: Option<String> = sqlx::query_scalar(
        "SELECT content_tag FROM item_images WHERE item_id = ? AND local_path LIKE ?",
    )
    .bind(&series_id)
    .bind(format!("%{series_extrafanart_relative_path}"))
    .fetch_one(database.pool())
    .await?;
    assert!(changed_series_extrafanart_tag.is_some());
    assert_ne!(
        changed_series_extrafanart_tag,
        initial_series_extrafanart_tag
    );
    let updated_series_identification: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&series_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(updated_series_identification, initial_series_identification);
    let misplaced_movie_extrafanart: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images
         WHERE local_path LIKE '%/Extrafanart Series (2024)/extrafanart/%'
           AND item_id = ?",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(misplaced_movie_extrafanart, 0);

    tokio::fs::remove_file(root.join(series_extrafanart_relative_path)).await?;
    let series_removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&series_removed.id, 100, None)
        .await?;
    let series_remove_event: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&series_removed.id)
    .bind(series_extrafanart_relative_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        series_remove_event,
        ("REMOVE".to_owned(), "DONE".to_owned())
    );
    let remaining_series_fanart: Vec<String> = sqlx::query_scalar(
        "SELECT local_path FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
    )
    .bind(&series_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(remaining_series_fanart.len(), 5);
    assert!(
        remaining_series_fanart
            .iter()
            .all(|path| !path.ends_with(series_extrafanart_relative_path))
    );
    let final_series_identification: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&series_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_series_identification, initial_series_identification);
    let final_identification: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_identification, initial_identification);
    Ok(())
}

#[tokio::test]
async fn manifest_scan_queues_attachment_removal_only_after_root_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Removal Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Removal.Movie.2024.mkv"), b"video").await?;
    let subtitle_path = "Removal Movie (2024)/Removal.Movie.2024.en.srt";
    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    )
    .await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let moved_root = temp_dir.path().join("Movies-unmounted");
    tokio::fs::rename(&root, &moved_root).await?;
    let unavailable = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&unavailable.id, 100, None).await?;
    let unavailable_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&unavailable.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(unavailable_events, 0);
    let root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&unavailable.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(root_state, "UNAVAILABLE");

    tokio::fs::rename(&moved_root, &root).await?;
    tokio::fs::remove_file(root.join(subtitle_path)).await?;
    let removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&removed.id, 100, None).await?;
    let removed_event: (String, String) = sqlx::query_as(
        "SELECT relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND library_root_id = ?",
    )
    .bind(&removed.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        removed_event,
        (subtitle_path.to_owned(), "REMOVE".to_owned())
    );
    let missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(missing, 1);
    let removal_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&removed.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(removal_targets, 0);
    Ok(())
}

#[tokio::test]
async fn reconciliation_queues_attachment_changes_without_directory_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Reconcile Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Reconcile.Movie.2024.mkv"), b"video").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let (source_id, item_id): (String, String) = sqlx::query_as(
        "SELECT ms.id, ms.item_id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.library_root_id = ? AND fe.relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Reconcile Movie (2024)/Reconcile.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_sources
         SET probe_status = 'READY', container = 'mkv', duration_ticks = 300000000,
             bitrate = 128000
         WHERE id = ?",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec)
         VALUES ('reconciliation-existing-video-stream', ?, 0, 'VIDEO', 'h264')",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;

    let subtitle_path = "Reconcile Movie (2024)/Reconcile.Movie.2024.en.srt";
    let media_info_path = "Reconcile Movie (2024)/Reconcile.Movie.2024-mediainfo.json";
    let unrelated_path = "Reconcile Movie (2024)/notes.json";
    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
    )
    .await?;
    tokio::fs::write(root.join(media_info_path), br#"{"streams":[]}"#).await?;
    tokio::fs::write(root.join(unrelated_path), br#"{"unrelated":true}"#).await?;

    let added = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&added.id)
        .execute(database.pool())
        .await?;
    queue_legacy_reconciliation_root(&database, &added.id, &root_record.id.to_string()).await?;
    jobs.run_to_completion(&added.id, 100, None).await?;
    let added_events: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT library_root_id, relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&added.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        added_events,
        vec![
            (
                root_record.id.to_string(),
                media_info_path.to_owned(),
                "ADD".to_owned(),
            ),
            (
                root_record.id.to_string(),
                subtitle_path.to_owned(),
                "ADD".to_owned(),
            ),
        ]
    );
    let unrelated_entry_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(unrelated_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unrelated_entry_count, 0);
    let added_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&added.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(added_targets, 0);

    let unchanged = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&unchanged.id)
        .execute(database.pool())
        .await?;
    queue_legacy_reconciliation_root(&database, &unchanged.id, &root_record.id.to_string()).await?;
    jobs.run_to_completion(&unchanged.id, 100, None).await?;
    let unchanged_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&unchanged.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(unchanged_events, 0);

    tokio::fs::write(
        root.join(subtitle_path),
        b"1\n00:00:01,000 --> 00:00:02,000\nChanged subtitle\n",
    )
    .await?;
    let changed = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&changed.id)
        .execute(database.pool())
        .await?;
    queue_legacy_reconciliation_root(&database, &changed.id, &root_record.id.to_string()).await?;
    jobs.run_to_completion(&changed.id, 100, None).await?;
    let changed_kind: String = sqlx::query_scalar(
        "SELECT change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND library_root_id = ? AND relative_path = ?",
    )
    .bind(&changed.id)
    .bind(root_record.id.to_string())
    .bind(subtitle_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_kind, "CHANGE");

    let moved_root = temp_dir.path().join("Movies-unmounted");
    tokio::fs::rename(&root, &moved_root).await?;
    let unavailable = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&unavailable.id)
        .execute(database.pool())
        .await?;
    queue_legacy_reconciliation_root(&database, &unavailable.id, &root_record.id.to_string())
        .await?;
    jobs.run_to_completion(&unavailable.id, 100, None).await?;
    let unavailable_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&unavailable.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(unavailable_events, 0);

    tokio::fs::rename(&moved_root, &root).await?;
    tokio::fs::remove_file(root.join(subtitle_path)).await?;
    tokio::fs::remove_file(root.join(media_info_path)).await?;
    let removed = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&removed.id)
        .execute(database.pool())
        .await?;
    queue_legacy_reconciliation_root(&database, &removed.id, &root_record.id.to_string()).await?;
    jobs.run_to_completion(&removed.id, 100, None).await?;
    let removed_events: Vec<(String, String)> = sqlx::query_as(
        "SELECT relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&removed.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        removed_events,
        vec![
            (media_info_path.to_owned(), "REMOVE".to_owned()),
            (subtitle_path.to_owned(), "REMOVE".to_owned()),
        ]
    );
    let removal_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&removed.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(removal_targets, 0);

    let source_state: (String, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT probe_status, container, duration_ticks, bitrate FROM media_sources WHERE id = ?",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        source_state,
        (
            "READY".to_owned(),
            Some("mkv".to_owned()),
            Some(300000000),
            Some(128000)
        )
    );
    let video_stream_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         WHERE media_source_id = ? AND stream_type = 'VIDEO' AND is_external = 0",
    )
    .bind(&source_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(video_stream_count, 1);
    let item_state: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(item_state, "LOCAL_CONFIRMED");
    Ok(())
}

async fn queue_legacy_reconciliation_root(
    database: &Database,
    job_id: &str,
    root_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO reconciliation_scan_entries (
             job_id, library_root_id, relative_path, entry_type
         ) VALUES (?, ?, '', 'DIRECTORY')",
    )
    .bind(job_id)
    .bind(root_id)
    .execute(database.pool())
    .await?;
    Ok(())
}

#[tokio::test]
async fn scan_job_commits_positive_manifest_indexes_during_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (title, year) in [("Alpha", 2020), ("Beta", 2021), ("Gamma", 2022)] {
        let directory = root.join(format!("{title} Movie ({year})"));
        tokio::fs::create_dir_all(&directory).await?;
        tokio::fs::write(
            directory.join(format!("{title}.Movie.{year}.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    assert_eq!(job.status, "PENDING");
    assert_eq!(job.total_count, 0);
    assert!(matches!(
        jobs.create_movie_scan_job(library.id).await,
        Err(ScanJobError::AlreadyActive(_))
    ));

    let root_discovery = jobs.run_batch(&job.id, 100).await?;
    assert_eq!(root_discovery.processed, 0);
    let child_discovery = jobs.run_batch(&job.id, 100).await?;
    assert_eq!(child_discovery.processed, 3);
    let discovered_total: i64 =
        sqlx::query_scalar("SELECT total_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        discovered_total, 3,
        "discovery persists observed-file progress"
    );

    let visible_items: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE has_available_source = 1 AND removed_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(visible_items, 3, "positive indexes commit with discovery");
    let persisted: (String, i64, Option<String>) =
        sqlx::query_as("SELECT status, processed_count, cursor FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(persisted.0, "RUNNING");
    assert_eq!(persisted.1, 3);
    assert_eq!(
        persisted.2, None,
        "Manifest directory checkpoints replace the legacy cursor"
    );
    let positive_delta_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(positive_delta_count, 0);

    let next_worker = ScanJobService::new(database.clone());
    assert!(
        next_worker
            .active_job_ids()
            .await?
            .iter()
            .any(|id| id == &job.id)
    );
    let removal_diff = next_worker.run_batch(&job.id, 1).await?;
    assert_eq!(removal_diff.status, "RUNNING");
    let index_complete = next_worker.run_batch(&job.id, 1).await?;
    assert!(index_complete.completed);
    let pre_postprocessing_target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        pre_postprocessing_target_count, 0,
        "v3 SOURCE/ITEM targets are materialized only after indexing completes"
    );
    let completed = next_worker.run_batch(&job.id, 10).await?;
    assert_eq!(completed.status, "COMPLETED");
    assert!(completed.completed);
    let final_status: (String, i64, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT status, processed_count, cursor, finished_at FROM scan_jobs WHERE id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(final_status.0, "COMPLETED");
    assert_eq!(final_status.1, 3);
    assert_eq!(final_status.2, None);
    assert!(final_status.3.is_some());
    let completed_activity: (Option<String>, String) =
        sqlx::query_as("SELECT current_item, scan_phase FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(completed_activity, (None, "POSTPROCESSING".to_owned()));
    assert!(
        next_worker
            .active_job_ids()
            .await?
            .iter()
            .any(|id| id == &job.id)
    );
    next_worker.run_to_completion(&job.id, 10, None).await?;
    let final_status: (String, Option<i64>, String) =
        sqlx::query_as("SELECT status, finished_at, scan_phase FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_status.0, "COMPLETED");
    assert!(final_status.1.is_some());
    assert_eq!(final_status.2, "IDLE");
    assert!(
        !next_worker
            .active_job_ids()
            .await?
            .iter()
            .any(|id| id == &job.id)
    );
    let item_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_items WHERE item_type <> 'FOLDER'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(item_count, 3);
    let root_cursor: Option<String> =
        sqlx::query_scalar("SELECT scan_cursor FROM library_roots WHERE library_id = ?")
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(root_cursor, None);
    let scan_events = scan_job_log_events(&config.config_dir, &job.id).await?;
    assert!(
        scan_events
            .iter()
            .any(|event| event.event_code == "JOB_CREATED")
    );

    let cancel_job = next_worker.create_movie_scan_job(library.id).await?;
    next_worker.cancel(&cancel_job.id).await?;
    let cancelled = next_worker.run_batch(&cancel_job.id, 1).await?;
    assert_eq!(cancelled.status, "CANCELLED");
    assert!(cancelled.completed);
    let cancel_events = scan_job_log_events(&config.config_dir, &cancel_job.id).await?;
    assert!(
        cancel_events
            .iter()
            .any(|event| event.event_code == "JOB_CANCELLED")
    );
    let cancelled_work: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM reconciliation_scan_entries WHERE job_id = ?")
            .bind(&cancel_job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(cancelled_work, 0);
    Ok(())
}

#[tokio::test]
async fn series_reconciliation_batches_hierarchy_and_versions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let season = root.join("Example Show (2024)").join("Season 01");
    tokio::fs::create_dir_all(&season).await?;
    for name in [
        "Example.Show.S01E01.1080p.mkv",
        "Example.Show.S01E01.2160p.mkv",
        "Example.Show.S01E02.mkv",
    ] {
        tokio::fs::write(season.join(name), b"episode").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let hierarchy_counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT item_type, COUNT(*) FROM media_items
         WHERE library_id = ? GROUP BY item_type ORDER BY item_type",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        hierarchy_counts,
        vec![
            ("EPISODE".to_owned(), 2),
            ("SEASON".to_owned(), 1),
            ("SERIES".to_owned(), 1),
        ]
    );
    let source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_sources ms
         JOIN media_items mi ON mi.id = ms.item_id
         WHERE mi.library_id = ?",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(source_count, 3);
    Ok(())
}

#[tokio::test]
async fn mixed_reconciliation_batches_known_media_and_keeps_unresolved()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await?;
    let root = temp_dir.path().join("Mixed");
    let movie_dir = root.join("Known Movie (2020)");
    let episode_dir = root.join("Known Show").join("Season 01");
    let unresolved_dir = root.join("Unclear");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::create_dir_all(&episode_dir).await?;
    tokio::fs::create_dir_all(&unresolved_dir).await?;
    tokio::fs::write(movie_dir.join("movie.nfo"), "<movie />").await?;
    tokio::fs::write(movie_dir.join("Known.Movie.2020.mkv"), b"movie").await?;
    tokio::fs::write(episode_dir.join("Known.Show.S01E01.mkv"), b"episode").await?;
    tokio::fs::write(unresolved_dir.join("Mystery File.mkv"), b"unknown").await?;
    tokio::fs::write(root.join("Known Show").join("tvshow.nfo"), "<tvshow />").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let counts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT item_type, COUNT(*) FROM media_items
         WHERE library_id = ? GROUP BY item_type ORDER BY item_type",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        counts,
        vec![
            ("EPISODE".to_owned(), 1),
            ("FOLDER".to_owned(), 2),
            ("MOVIE".to_owned(), 1),
            ("SEASON".to_owned(), 1),
            ("SERIES".to_owned(), 1),
            ("UNRESOLVED".to_owned(), 1),
        ]
    );
    let movie_year: Option<i64> = sqlx::query_scalar(
        "SELECT production_year FROM media_items
         WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(movie_year, Some(2020));
    let source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_sources ms
         JOIN media_items mi ON mi.id = ms.item_id
         WHERE mi.library_id = ?",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(source_count, 3);
    Ok(())
}

#[tokio::test]
async fn series_reconciliation_updates_changed_episode_without_duplicate_source()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let episode = root
        .join("Example Show")
        .join("Season 01")
        .join("Example.Show.S01E01.mkv");
    if let Some(parent) = episode.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&episode, b"before").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    tokio::fs::write(&episode, b"after with a different size").await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second.id, 100, None).await?;
    let source_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_sources")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(source_count, 1);
    let missing_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM filesystem_entries WHERE is_missing = 1")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(missing_count, 0);
    Ok(())
}

#[tokio::test]
async fn cancelling_after_indexing_completion_does_not_cancel_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Cancel.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&job.id, 100).await?.completed {
            break;
        }
    }
    let index_status: (String, String) =
        sqlx::query_as("SELECT status, scan_phase FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        index_status,
        ("COMPLETED".to_owned(), "POSTPROCESSING".to_owned())
    );
    jobs.cancel(&job.id).await?;
    let post_cancel_status: (String, String) =
        sqlx::query_as("SELECT status, scan_phase FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        post_cancel_status,
        ("COMPLETED".to_owned(), "POSTPROCESSING".to_owned())
    );
    let target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(target_count, 0, "targets are staged after index completion");

    jobs.run_to_completion(&job.id, 100, None).await?;
    let final_target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_target_count, 0);
    Ok(())
}

#[tokio::test]
async fn completed_scan_enqueues_new_media_once_for_webhook_destinations()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Alpha.Movie.2020.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    let event_types = vec!["MEDIA_ADDED".to_owned(), "SCAN_COMPLETED".to_owned()];
    webhooks
        .create_destination(
            "Test destination",
            "https://example.com/lux-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-1234"),
        )
        .await?;
    let jobs = ScanJobService::new(database.clone()).with_webhooks(webhooks);
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;

    let media_added: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE event_type = 'MEDIA_ADDED'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(media_added, 1);
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM notification_events WHERE event_type = 'MEDIA_ADDED'",
    )
    .fetch_one(database.pool())
    .await?;
    let media_added_payload = serde_json::from_str::<serde_json::Value>(&payload)?;
    assert_eq!(media_added_payload["addedCount"], 1);
    assert_eq!(
        media_added_payload["title"],
        "🎬 新片入库 · Alpha Movie（2020）"
    );
    assert_eq!(
        media_added_payload["sampleTitles"],
        serde_json::json!(["Alpha Movie（2020）"])
    );
    assert!(
        media_added_payload["content"]
            .as_str()
            .is_some_and(|content| {
                content.contains("电影 · 2020")
                    && content.contains("媒体库：Movies")
                    && !content.contains("总耗时：")
                    && !content.contains("新增清单：")
            })
    );
    let scan_completed_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM notification_events WHERE event_type = 'SCAN_COMPLETED'",
    )
    .fetch_one(database.pool())
    .await?;
    let scan_completed_payload =
        serde_json::from_str::<serde_json::Value>(&scan_completed_payload)?;
    assert_eq!(scan_completed_payload["status"], "COMPLETED");
    assert_eq!(scan_completed_payload["processedCount"], 1);
    assert_eq!(scan_completed_payload["libraryName"], "Movies");
    assert!(
        scan_completed_payload["durationSeconds"]
            .as_i64()
            .is_some_and(|duration| duration >= 0)
    );

    let second = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second.id, 100, None).await?;
    let media_added_after_rescan: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE event_type = 'MEDIA_ADDED'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(media_added_after_rescan, 1);
    Ok(())
}

#[tokio::test]
async fn completed_scan_enqueues_per_item_emby_library_new_while_keeping_lux_summary()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let local_dir = root.join("Inception (2010)");
    let strm_dir = root.join("Interstellar (2014)");
    tokio::fs::create_dir_all(&local_dir).await?;
    tokio::fs::create_dir_all(&strm_dir).await?;
    tokio::fs::write(local_dir.join("Inception.2010.mkv"), b"fixture").await?;
    tokio::fs::write(
        local_dir.join("Inception.2010.nfo"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<movie>
  <title>盗梦空间</title>
  <year>2010</year>
  <plot>梦境盗窃</plot>
  <tmdbid>27205</tmdbid>
  <imdbid>tt1375666</imdbid>
</movie>"#,
    )
    .await?;
    tokio::fs::write(
        strm_dir.join("Interstellar.2014.strm"),
        "https://cdn.example.invalid/secret/interstellar.mkv?token=abc123\n",
    )
    .await?;
    tokio::fs::write(
        strm_dir.join("Interstellar.2014.nfo"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<movie>
  <title>星际穿越</title>
  <year>2014</year>
  <tmdbid>157336</tmdbid>
</movie>"#,
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    let event_types = vec!["MEDIA_ADDED".to_owned()];
    let (lux_dest, _) = webhooks
        .create_destination_with_format(
            "Lux summary",
            "https://example.com/lux-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-1234"),
            "LUX",
        )
        .await?;
    let (emby_dest, _) = webhooks
        .create_destination_with_format(
            "MoviePilot Emby",
            "https://example.com/mp-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-5678"),
            "EMBY",
        )
        .await?;

    let jobs = ScanJobService::new(database.clone()).with_webhooks(webhooks);
    let scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan.id, 100, None).await?;

    let lux_payloads: Vec<String> = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ? AND e.event_type = 'MEDIA_ADDED'
         ORDER BY d.id ASC",
    )
    .bind(&lux_dest.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(lux_payloads.len(), 1);
    let lux_json: serde_json::Value = serde_json::from_str(&lux_payloads[0])?;
    assert_eq!(lux_json["addedCount"], 2);
    assert!(lux_json.get("itemPath").is_none());
    assert!(!lux_payloads[0].contains("cdn.example.invalid"));

    let emby_payloads: Vec<String> = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ? AND e.event_type = 'MEDIA_ADDED'
         ORDER BY d.id ASC",
    )
    .bind(&emby_dest.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(emby_payloads.len(), 2);
    let parsed_emby: Vec<serde_json::Value> = emby_payloads
        .iter()
        .map(|raw| serde_json::from_str(raw))
        .collect::<Result<_, _>>()?;
    for raw in &emby_payloads {
        assert!(!raw.contains("cdn.example.invalid"));
        assert!(!raw.contains("token=abc123"));
    }
    let inception = parsed_emby
        .iter()
        .find(|payload| payload["Item"]["ProviderIds"]["Tmdb"] == "27205")
        .ok_or("expected Inception per-item library.new payload")?;
    assert_eq!(inception["Event"], "library.new");
    assert_eq!(inception["Item"]["Type"], "Movie");
    assert_eq!(inception["Item"]["Name"], "盗梦空间");
    assert_eq!(inception["Item"]["ProductionYear"], 2010);
    assert_eq!(inception["Item"]["ProviderIds"]["Imdb"], "tt1375666");
    assert_eq!(inception["Item"]["FileName"], "Inception.2010.mkv");
    assert!(
        inception["Item"]["Path"]
            .as_str()
            .is_some_and(|path| path.ends_with("Inception.2010.mkv"))
    );

    let interstellar = parsed_emby
        .iter()
        .find(|payload| payload["Item"]["ProviderIds"]["Tmdb"] == "157336")
        .ok_or("expected Interstellar .strm per-item library.new payload")?;
    assert_eq!(interstellar["Event"], "library.new");
    assert_eq!(interstellar["Item"]["Type"], "Movie");
    assert_eq!(interstellar["Item"]["Name"], "星际穿越");
    assert_eq!(interstellar["Item"]["FileName"], "Interstellar.2014.strm");
    assert!(
        interstellar["Item"]["Path"]
            .as_str()
            .is_some_and(|path| path.ends_with("Interstellar.2014.strm"))
    );
    Ok(())
}

#[tokio::test]
async fn completed_series_scan_enqueues_episode_library_new_with_series_provider_ids_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("TV Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("TV");
    let show_dir = root.join("Breaking Bad (2008)");
    let season_dir = show_dir.join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::write(
        show_dir.join("tvshow.nfo"),
        r#"<?xml version="1.0" encoding="utf-8"?>
<tvshow>
  <title>绝命毒师</title>
  <year>2008</year>
  <tmdbid>1396</tmdbid>
  <tvdbid>81189</tvdbid>
</tvshow>"#,
    )
    .await?;
    tokio::fs::write(season_dir.join("Breaking.Bad.S01E01.mkv"), b"ep1").await?;
    tokio::fs::write(season_dir.join("Breaking.Bad.S01E02.mkv"), b"ep2").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    let event_types = vec!["MEDIA_ADDED".to_owned()];
    let (emby_dest, _) = webhooks
        .create_destination_with_format(
            "MoviePilot TV",
            "https://example.com/mp-tv-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-9999"),
            "EMBY",
        )
        .await?;

    let jobs = ScanJobService::new(database.clone()).with_webhooks(webhooks);
    let scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan.id, 100, None).await?;

    let emby_payloads: Vec<String> = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ? AND e.event_type = 'MEDIA_ADDED'
         ORDER BY d.id ASC",
    )
    .bind(&emby_dest.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(emby_payloads.len(), 2);
    let mut episode_numbers = Vec::new();
    for raw in emby_payloads {
        let payload: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(payload["Event"], "library.new");
        assert_eq!(payload["Item"]["Type"], "Episode");
        assert_eq!(payload["Item"]["SeriesName"], "绝命毒师");
        assert!(
            payload["Item"]["SeriesId"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        );
        assert!(
            payload["Item"]["SeasonId"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        );
        assert_eq!(payload["Item"]["ParentIndexNumber"], 1);
        assert_eq!(payload["Item"]["ProviderIds"]["Tmdb"], "1396");
        assert_eq!(payload["Item"]["ProviderIds"]["Tvdb"], "81189");
        assert!(
            payload["Item"]["FileName"]
                .as_str()
                .is_some_and(|name| name.starts_with("Breaking.Bad.S01E0"))
        );
        episode_numbers.push(payload["Item"]["IndexNumber"].as_i64());
    }
    episode_numbers.sort();
    assert_eq!(episode_numbers, vec![Some(1), Some(2)]);
    Ok(())
}

#[tokio::test]
async fn completed_scan_falls_back_to_summary_library_new_above_per_item_cap()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Bulk Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("BulkMovies");
    tokio::fs::create_dir_all(&root).await?;
    for index in 1..=51 {
        tokio::fs::write(
            root.join(format!("Bulk.Movie.{index:03}.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    let event_types = vec!["MEDIA_ADDED".to_owned()];
    let (emby_dest, _) = webhooks
        .create_destination_with_format(
            "MoviePilot Bulk",
            "https://example.com/mp-bulk-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-bulk"),
            "EMBY",
        )
        .await?;

    let jobs = ScanJobService::new(database.clone()).with_webhooks(webhooks);
    let scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan.id, 100, None).await?;

    let emby_payloads: Vec<String> = sqlx::query_scalar(
        "SELECT e.payload_json
         FROM notification_deliveries d
         JOIN notification_events e ON e.id = d.event_id
         WHERE d.destination_id = ? AND e.event_type = 'MEDIA_ADDED'
         ORDER BY d.id ASC",
    )
    .bind(&emby_dest.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(emby_payloads.len(), 1);
    let summary: serde_json::Value = serde_json::from_str(&emby_payloads[0])?;
    assert_eq!(summary["Event"], "library.new");
    assert!(summary.get("Item").is_none());
    assert!(
        summary["Title"]
            .as_str()
            .is_some_and(|title| title.contains("51"))
    );
    Ok(())
}

#[tokio::test]
async fn unchanged_reconciliation_skips_index_targets() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let stable_directory = root.join("Stable Movie (2024)");
    tokio::fs::create_dir_all(&stable_directory).await?;
    tokio::fs::write(stable_directory.join("Stable.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&first.id, 100).await?.completed {
            break;
        }
    }
    let first_target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&first.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(first_target_count, 0);
    jobs.run_to_completion(&first.id, 100, None).await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second.id, 100, None).await?;
    let second_target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&second.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(second_target_count, 0);

    let movie_item_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    sqlx::query("UPDATE media_items SET parent_id = NULL WHERE id = ?")
        .bind(&movie_item_id)
        .execute(database.pool())
        .await?;
    let third = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&third.id, 100, None).await?;
    let parent_after_unchanged_rescan: Option<String> =
        sqlx::query_scalar("SELECT parent_id FROM media_items WHERE id = ?")
            .bind(&movie_item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        parent_after_unchanged_rescan, None,
        "an unchanged reconciliation must not enter the index repair path"
    );
    Ok(())
}

#[tokio::test]
async fn unchanged_reconciliation_does_not_rewrite_filesystem_presence_state()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let media_path = root.join("Stable.Movie.2024.mkv");
    tokio::fs::write(&media_path, b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    sqlx::query(
        "UPDATE filesystem_entries
         SET updated_at = 1234
         WHERE relative_path = 'Stable.Movie.2024.mkv'",
    )
    .execute(database.pool())
    .await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second.id, 100, None).await?;

    let state: (i64, i64) = sqlx::query_as(
        "SELECT updated_at, is_missing
         FROM filesystem_entries
         WHERE relative_path = 'Stable.Movie.2024.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(state, (1234, 0));
    Ok(())
}

#[tokio::test]
async fn reconciliation_persists_removed_media_and_sidecar_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let kept = root.join("Kept.Movie.2024.mkv");
    let kept_nfo = root.join("Kept.Movie.2024.nfo");
    let removed = root.join("Removed.Movie.2023.mkv");
    tokio::fs::write(&kept, b"kept").await?;
    tokio::fs::write(&kept_nfo, b"<movie />").await?;
    tokio::fs::write(&removed, b"removed").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    tokio::fs::remove_file(&kept_nfo).await?;
    tokio::fs::remove_file(&removed).await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&second.id, 100).await?.completed {
            break;
        }
    }
    let targets: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT target_type, target_id, change_kind, metadata_state, thumbnail_state
         FROM scan_job_targets WHERE job_id = ? ORDER BY target_type, target_id",
    )
    .bind(&second.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(targets.len(), 2);
    assert_eq!(
        targets
            .iter()
            .filter(|target| target.0 == "ITEM" && target.2 == "SIDECAR")
            .count(),
        0
    );
    assert_eq!(
        targets
            .iter()
            .filter(|target| target.0 == "SOURCE" && target.2 == "REMOVED")
            .count(),
        1
    );
    assert_eq!(
        targets
            .iter()
            .filter(|target| target.0 == "ITEM" && target.2 == "REMOVED")
            .count(),
        1
    );
    assert!(
        targets
            .iter()
            .all(|target| target.3 == "SKIPPED" && target.4 == "SKIPPED")
    );
    let removed_sidecar: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = 'Kept.Movie.2024.nfo'",
    )
    .bind(&second.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_sidecar, ("REMOVE".to_owned(), "PENDING".to_owned()));
    Ok(())
}

#[tokio::test]
async fn reconciliation_nfo_changes_use_file_queue_without_directory_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (directory, stem) in [
        ("A", "Alpha.Movie.2020"),
        ("A2", "Beta.Movie.2021"),
        ("中文", "Chinese.Movie.2022"),
        ("中文2", "Other.Movie.2023"),
    ] {
        tokio::fs::create_dir_all(root.join(directory)).await?;
        tokio::fs::write(root.join(directory).join(format!("{stem}.mkv")), b"fixture").await?;
        tokio::fs::write(
            root.join(directory).join(format!("{stem}.nfo")),
            b"<movie />",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    tokio::fs::write(
        root.join("A/Alpha.Movie.2020.nfo"),
        b"<movie><title>A</title></movie>",
    )
    .await?;
    tokio::fs::write(
        root.join("中文/Chinese.Movie.2022.nfo"),
        b"<movie><title>Chinese</title></movie>",
    )
    .await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&second.id, 100).await?.completed {
            break;
        }
    }
    let nfo_changes: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT relative_path, change_kind, processing_state
         FROM scan_job_file_changes WHERE job_id = ? ORDER BY relative_path",
    )
    .bind(&second.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        nfo_changes,
        vec![
            (
                "A/Alpha.Movie.2020.nfo".to_owned(),
                "CHANGE".to_owned(),
                "PENDING".to_owned()
            ),
            (
                "中文/Chinese.Movie.2022.nfo".to_owned(),
                "CHANGE".to_owned(),
                "PENDING".to_owned()
            ),
        ]
    );
    let target_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&second.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(target_count, 0);
    Ok(())
}

#[tokio::test]
async fn completed_scan_enqueues_media_removed_for_missing_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let media = root.join("Alpha.Movie.2020.mkv");
    tokio::fs::write(&media, b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    let event_types = vec!["MEDIA_REMOVED".to_owned()];
    webhooks
        .create_destination(
            "Removal receiver",
            "https://example.com/lux-hook",
            true,
            false,
            &event_types,
            Some("webhook-test-secret-1234"),
        )
        .await?;
    let jobs = ScanJobService::new(database.clone()).with_webhooks(webhooks);
    let first = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&first.id, 100, None).await?;
    tokio::fs::remove_file(media).await?;

    let second = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second.id, 100, None).await?;
    let removed_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE event_type = 'MEDIA_REMOVED'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_events, 1);
    let payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM notification_events WHERE event_type = 'MEDIA_REMOVED'",
    )
    .fetch_one(database.pool())
    .await?;
    let removed_payload = serde_json::from_str::<serde_json::Value>(&payload)?;
    assert_eq!(removed_payload["removedCount"], 1);
    assert_eq!(removed_payload["removedSource"], "SCAN");
    assert_eq!(
        removed_payload["title"],
        "🗑️ 媒体已移除 · Alpha Movie（2020）"
    );
    assert_eq!(
        removed_payload["sampleTitles"],
        serde_json::json!(["Alpha Movie（2020）"])
    );
    assert!(removed_payload["content"].as_str().is_some_and(|content| {
        content.contains("扫描清理")
            && content.contains("移除 1 项")
            && content.contains("媒体库：Movies")
    }));
    Ok(())
}

#[tokio::test]
async fn manifest_persists_observed_file_count_before_discovery_finishes()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Alpha.Movie.2020.mkv"), b"fixture").await?;
    tokio::fs::write(root.join("Beta.Movie.2021.mkv"), b"fixture").await?;
    tokio::fs::create_dir(root.join("Nested.Movie.2022")).await?;
    tokio::fs::write(
        root.join("Nested.Movie.2022").join("Nested.Movie.2022.mkv"),
        b"fixture",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let first_discovery = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(first_discovery.status, "RUNNING");

    let discovered_count: i64 =
        sqlx::query_scalar("SELECT observed_file_count FROM scan_manifests WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovered_count, 2);

    let discovery_completed: i64 =
        sqlx::query_scalar("SELECT discovery_completed FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovery_completed, 0);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_pending_scan_finishes_immediately_and_cleans_work()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.cancel(&job.id).await?;

    let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(status, "CANCELLED");
    let cancel_requested: i64 =
        sqlx::query_scalar("SELECT cancel_requested FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(cancel_requested, 1);
    let events = scan_job_log_events(&config.config_dir, &job.id).await?;
    assert!(events.iter().any(|event| event.event_code == "JOB_CREATED"));
    assert!(
        events
            .iter()
            .any(|event| event.event_code == "JOB_CANCELLED")
    );
    Ok(())
}

#[tokio::test]
async fn deleted_library_scan_worker_exits_as_cancelled_without_touching_media_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let media_file = root.join("Movie.2024.mkv");
    tokio::fs::write(&media_file, b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let _deletion_guard = jobs.prepare_library_deletion(library.id).await?;
    libraries.delete_library(library.id).await?;

    jobs.run_to_completion(&job.id, 1, None).await?;
    assert!(
        media_file.exists(),
        "library deletion must not delete media files"
    );
    Ok(())
}

#[tokio::test]
async fn incremental_scan_waits_until_manifest_targets_are_materialized()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let movie = root.join("Wait.Movie.2024.mkv");
    tokio::fs::write(&movie, b"first version").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let full_scan = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&full_scan.id, 100).await?.completed {
            break;
        }
    }
    let generation: String = sqlx::query_scalar("SELECT generation FROM scan_jobs WHERE id = ?")
        .bind(&full_scan.id)
        .fetch_one(database.pool())
        .await?;
    tokio::fs::write(&movie, b"second version with another size").await?;
    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Wait.Movie.2024.mkv".to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    let incremental_worker = jobs.clone();
    let incremental_id = incremental.id.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let mut incremental_task = tokio::spawn(async move {
        let _ = started_tx.send(());
        incremental_worker.run_batch(&incremental_id, 1).await
    });
    started_rx.await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut incremental_task)
            .await
            .is_err(),
        "incremental scan must wait behind the unready full-scan target checkpoint"
    );
    let persisted_generation: String = sqlx::query_scalar(
        "SELECT last_seen_generation FROM filesystem_entries WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Wait.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(persisted_generation, generation);

    jobs.materialize_manifest_postprocessing_targets(&full_scan.id)
        .await?;
    let report = tokio::time::timeout(Duration::from_secs(5), incremental_task).await???;
    assert_eq!(report.processed, 1);
    let latest_generation: String = sqlx::query_scalar(
        "SELECT last_seen_generation FROM filesystem_entries WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind("Wait.Movie.2024.mkv")
    .fetch_one(database.pool())
    .await?;
    assert_ne!(latest_generation, generation);
    Ok(())
}

#[tokio::test]
async fn active_full_scan_allows_incremental_scan_enqueue() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let full_scan = jobs.create_movie_scan_job(library.id).await?;
    let incremental_scan = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "New.Movie.2024.mkv".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    assert_ne!(incremental_scan.id, full_scan.id);
    assert_eq!(incremental_scan.job_type, "INCREMENTAL_SCAN");

    jobs.run_to_completion(&incremental_scan.id, 100, None)
        .await?;
    jobs.run_to_completion(&full_scan.id, 100, None).await?;
    let active_incremental_scan = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Another.Movie.2024.mkv".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    let error = jobs
        .create_movie_scan_job(library.id)
        .await
        .expect_err("an active incremental scan must exclude full index work");
    assert!(matches!(
        error,
        ScanJobError::AlreadyActive(id) if id == active_incremental_scan.id
    ));
    Ok(())
}

#[tokio::test]
async fn realtime_incremental_scan_preempts_running_full_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let scan_lock = Arc::new(Semaphore::new(1));
    let jobs = ScanJobService::new(database.clone()).with_scan_lock(scan_lock.clone());
    let full_scan = jobs.create_movie_scan_job(library.id).await?;
    let first_batch = jobs.run_batch(&full_scan.id, 1).await?;
    assert!(!first_batch.completed);
    let full_status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&full_scan.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(full_status, "RUNNING");

    let held_permit = scan_lock.clone().acquire_owned().await?;
    let full_job_id = full_scan.id.clone();
    let full_jobs = jobs.clone();
    let full_worker =
        tokio::spawn(async move { full_jobs.run_to_completion(&full_job_id, 1, None).await });

    tokio::time::sleep(Duration::from_millis(20)).await;
    let incremental_scan = ScanJobService::new(database.clone())
        .with_scan_lock(scan_lock.clone())
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Realtime.Movie.2024.mkv".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    let incremental_job_id = incremental_scan.id.clone();
    let incremental_jobs = ScanJobService::new(database.clone()).with_scan_lock(scan_lock);
    let incremental_worker = tokio::spawn(async move {
        incremental_jobs
            .run_to_completion(&incremental_job_id, 1, None)
            .await
    });

    drop(held_permit);
    tokio::time::timeout(Duration::from_secs(3), async {
        full_worker.await??;
        incremental_worker.await??;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;

    let statuses: Vec<(String, String)> =
        sqlx::query_as("SELECT id, status FROM scan_jobs WHERE id IN (?, ?) ORDER BY id")
            .bind(&full_scan.id)
            .bind(&incremental_scan.id)
            .fetch_all(database.pool())
            .await?;
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().all(|(_, status)| status == "COMPLETED"));
    Ok(())
}

#[tokio::test]
async fn incremental_scan_seen_before_manifest_diff_is_not_marked_missing()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("A.Movie.2020.mkv"), b"a").await?;
    tokio::fs::write(root.join("B.Movie.2021.mkv"), b"b").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    while sqlx::query_scalar::<_, String>("SELECT state FROM scan_manifests WHERE job_id = ?")
        .bind(&reconciliation.id)
        .fetch_one(database.pool())
        .await?
        == "DISCOVERING"
    {
        jobs.run_batch(&reconciliation.id, 100).await?;
    }

    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "A.Movie.2020.mkv".to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion(&incremental.id, 1, None).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let missing: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries WHERE library_root_id = ? AND is_missing = 1",
    )
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(missing, 0);
    Ok(())
}

#[tokio::test]
async fn file_deleted_after_manifest_observation_waits_for_next_scan_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let retained_path = "Retained.Movie.2020.mkv";
    let deleted_path = "Deleted.Movie.2021.mkv";
    tokio::fs::write(root.join(retained_path), b"retained").await?;
    tokio::fs::write(root.join(deleted_path), b"deleted").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    let discovery = jobs.run_batch(&reconciliation.id, 100).await?;
    assert_eq!(discovery.processed, 2);
    tokio::fs::remove_file(root.join(deleted_path)).await?;

    while !jobs.run_batch(&reconciliation.id, 100).await?.completed {}

    let missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(deleted_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        missing, 0,
        "the observed snapshot became unstable during indexing"
    );

    let confirmation = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&confirmation.id, 100, None).await?;
    let missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(deleted_path)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(missing, 1, "a later complete snapshot confirms the removal");
    Ok(())
}

#[tokio::test]
async fn item_scan_only_reconciles_the_source_folder() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let alpha = root.join("Alpha");
    let beta = root.join("Beta");
    tokio::fs::create_dir_all(&alpha).await?;
    tokio::fs::create_dir_all(&beta).await?;
    tokio::fs::write(alpha.join("Alpha.Movie.2020.mkv"), b"fixture").await?;
    tokio::fs::write(beta.join("Beta.Movie.2021.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    let alpha_item_id: String = sqlx::query_scalar(
        "SELECT ms.item_id
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Alpha/Alpha.Movie.2020.mkv'",
    )
    .fetch_one(database.pool())
    .await?;

    tokio::fs::write(alpha.join("Alpha.New.Movie.2022.mkv"), b"fixture").await?;
    tokio::fs::write(beta.join("Beta.New.Movie.2023.mkv"), b"fixture").await?;

    let item_scan = jobs.create_item_folder_scan_job(&alpha_item_id).await?;
    assert_eq!(item_scan.job_type, "INCREMENTAL_SCAN");
    let queued_path: String =
        sqlx::query_scalar("SELECT relative_path FROM scan_job_paths WHERE job_id = ?")
            .bind(&item_scan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(queued_path, "Alpha");
    let auto_metadata_match: i64 =
        sqlx::query_scalar("SELECT auto_metadata_match FROM scan_jobs WHERE id = ?")
            .bind(&item_scan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(auto_metadata_match, 0);

    jobs.run_to_completion(&item_scan.id, 100, None).await?;
    let alpha_new_entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries WHERE relative_path = 'Alpha/Alpha.New.Movie.2022.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    let beta_new_entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries WHERE relative_path = 'Beta/Beta.New.Movie.2023.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(alpha_new_entries, 1);
    assert_eq!(beta_new_entries, 0);
    Ok(())
}

#[tokio::test]
async fn failed_legacy_scan_retry_creates_a_new_manifest_job()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for (title, year) in [("Alpha", 2020), ("Beta", 2021), ("Gamma", 2022)] {
        tokio::fs::write(root.join(format!("{title}.Movie.{year}.mkv")), b"fixture").await?;
    }
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    // Model a pre-Manifest active job so the legacy checkpoint path remains covered.
    let legacy_entries = [
        ("Alpha.Movie.2020.mkv", "FILE"),
        ("Beta.Movie.2021.mkv", "FILE"),
        ("Gamma.Movie.2022.mkv", "FILE"),
    ];
    seed_legacy_reconciliation_work(
        &database,
        &job.id,
        &root_record.id.to_string(),
        &legacy_entries,
        3,
    )
    .await?;
    jobs.run_batch(&job.id, 1).await?;

    let before_failure: (i64, i64) = sqlx::query_as(
        "SELECT processed_count,
                (SELECT COUNT(*) FROM reconciliation_scan_entries
                 WHERE job_id = scan_jobs.id AND status = 'PENDING')
         FROM scan_jobs WHERE id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(before_failure, (1, 2));
    sqlx::query(
        "UPDATE scan_jobs
         SET status = 'FAILED', error = 'simulated failure', finished_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;

    let retried = jobs.retry(&job.id).await?;
    assert_ne!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");
    let pending_old_entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND status = 'PENDING'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pending_old_entries, 0, "legacy queue is retired atomically");
    let retry_manifest_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifests WHERE job_id = ? AND state = 'DISCOVERING'",
    )
    .bind(&retried.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(retry_manifest_count, 1);

    jobs.run_to_completion(&retried.id, 100, None).await?;
    let completed: (String, i64, i64) =
        sqlx::query_as("SELECT status, processed_count, total_count FROM scan_jobs WHERE id = ?")
            .bind(&retried.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(completed, ("COMPLETED".to_owned(), 3, 3));
    Ok(())
}

#[tokio::test]
async fn reconciliation_batch_rolls_back_index_and_retries_all_pending_files()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for (title, year) in [("Alpha", 2020), ("Beta", 2021), ("Gamma", 2022)] {
        tokio::fs::write(root.join(format!("{title}.Movie.{year}.mkv")), b"fixture").await?;
    }
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let legacy_entries = [
        ("Alpha.Movie.2020.mkv", "FILE"),
        ("Beta.Movie.2021.mkv", "FILE"),
        ("Gamma.Movie.2022.mkv", "FILE"),
    ];
    seed_legacy_reconciliation_work(
        &database,
        &job.id,
        &root_record.id.to_string(),
        &legacy_entries,
        3,
    )
    .await?;
    sqlx::query(
        "CREATE TRIGGER fail_reconciliation_target_insert
         BEFORE INSERT ON scan_job_targets
         BEGIN SELECT RAISE(ABORT, 'injected target failure'); END",
    )
    .execute(database.pool())
    .await?;
    let failure = jobs.run_batch(&job.id, 100).await;
    assert!(failure.is_err());

    let rolled_back: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM filesystem_entries),
             (SELECT COUNT(*) FROM media_sources),
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT COUNT(*) FROM reconciliation_scan_entries
              WHERE job_id = ? AND entry_type = 'FILE' AND status = 'PENDING')",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(rolled_back, (0, 0, 0, 3));

    sqlx::query("DROP TRIGGER fail_reconciliation_target_insert")
        .execute(database.pool())
        .await?;
    let retried = jobs.retry(&job.id).await?;
    assert_ne!(retried.id, job.id);
    jobs.run_to_completion(&retried.id, 100, None).await?;

    let completed: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT status FROM scan_jobs WHERE id = ?),
             (SELECT processed_count FROM scan_jobs WHERE id = ?),
             (SELECT total_count FROM scan_jobs WHERE id = ?),
             (SELECT COUNT(*) FROM media_sources)",
    )
    .bind(&retried.id)
    .bind(&retried.id)
    .bind(&retried.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed, ("COMPLETED".to_owned(), 3, 3, 3));
    Ok(())
}

#[tokio::test]
async fn reconciliation_retry_recovers_target_after_index_commit_precedes_target_commit()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let movie_name = "Retry.Movie.2024.mkv";
    tokio::fs::write(root.join(movie_name), b"before").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(root.join(movie_name), b"after-with-a-new-size").await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    seed_legacy_reconciliation_work(
        &database,
        &reconciliation.id,
        &root_record.id.to_string(),
        &[(movie_name, "FILE")],
        1,
    )
    .await?;
    sqlx::query(
        "CREATE TRIGGER fail_changed_target_insert
         BEFORE INSERT ON scan_job_targets
         BEGIN SELECT RAISE(ABORT, 'injected changed target failure'); END",
    )
    .execute(database.pool())
    .await?;
    assert!(jobs.run_batch(&reconciliation.id, 100).await.is_err());
    sqlx::query("DROP TRIGGER fail_changed_target_insert")
        .execute(database.pool())
        .await?;

    let retried = jobs.retry(&reconciliation.id).await?;
    assert_ne!(retried.id, reconciliation.id);
    let mut target = None;
    for _ in 0..8 {
        target = sqlx::query_as::<_, (String, String)>(
            "SELECT change_kind, probe_state
             FROM scan_job_targets
             WHERE job_id = ? AND target_type = 'SOURCE'",
        )
        .bind(&retried.id)
        .fetch_optional(database.pool())
        .await?;
        if target.is_some() {
            break;
        }
        if jobs.run_batch(&retried.id, 100).await?.completed {
            break;
        }
    }
    let target = target.ok_or("manifest retry should persist its changed-source target")?;
    assert_eq!(target, ("CHANGED".to_owned(), "PENDING".to_owned()));
    Ok(())
}

#[tokio::test]
async fn manifest_removal_delta_rolls_back_missing_state_and_targets_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let movie_name = "Removed.Movie.2024.mkv";
    tokio::fs::write(root.join(movie_name), b"fixture").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::remove_file(root.join(movie_name)).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    advance_manifest_to_applying(&database, &jobs, &reconciliation.id).await?;
    sqlx::query(
        "CREATE TRIGGER fail_missing_entry_update
         BEFORE UPDATE OF is_missing ON filesystem_entries
         BEGIN SELECT RAISE(ABORT, 'injected missing entry failure'); END",
    )
    .execute(database.pool())
    .await?;
    assert!(jobs.run_batch(&reconciliation.id, 100).await.is_err());

    let partial_target_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_targets
         WHERE job_id = ? AND change_kind = 'REMOVED'",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(partial_target_count, 0);
    let missing_state: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = ?",
    )
    .bind(root_record.id.to_string())
    .bind(movie_name)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        missing_state, 0,
        "filesystem state rolls back with its targets"
    );
    let pending_delta_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_deltas
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND delta_kind = 'REMOVE' AND state = 'PENDING'",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pending_delta_count, 1);

    sqlx::query("DROP TRIGGER fail_missing_entry_update")
        .execute(database.pool())
        .await?;
    Ok(())
}

#[tokio::test]
async fn reconciliation_job_discovers_once_and_processes_a_persisted_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Alpha.Movie.2020.mkv"), b"fixture").await?;
    tokio::fs::write(root.join("Beta.Movie.2021.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    assert_eq!(job.total_count, 0, "job creation must not walk the root");

    let discovery = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(discovery.status, "RUNNING");
    assert_eq!(discovery.processed, 2);
    assert!(!discovery.completed);
    let discovered_total: i64 =
        sqlx::query_scalar("SELECT total_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovered_total, 2);

    tokio::fs::write(root.join("Gamma.Movie.2022.mkv"), b"late fixture").await?;
    jobs.run_to_completion(&job.id, 1, None).await?;

    let final_counts: (i64, i64) =
        sqlx::query_as("SELECT processed_count, total_count FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(final_counts, (2, 2));
    let indexed_paths: Vec<String> =
        sqlx::query_scalar("SELECT relative_path FROM filesystem_entries ORDER BY relative_path")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        indexed_paths,
        vec![
            "Alpha.Movie.2020.mkv".to_owned(),
            "Beta.Movie.2021.mkv".to_owned()
        ]
    );
    let remaining_work: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM reconciliation_scan_entries WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_work, 0);
    Ok(())
}

#[tokio::test]
async fn manifest_streams_large_directory_discovery_in_bounded_chunks()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for index in 0..1_025 {
        tokio::fs::write(
            root.join(format!("Movie {index:04}.Movie.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query(
        "CREATE TABLE manifest_discovery_commit_audit (
            next_sequence INTEGER NOT NULL,
            completed_directory_count INTEGER NOT NULL
        )",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER record_manifest_discovery_checkpoint
         AFTER UPDATE OF next_observation_sequence ON scan_manifest_roots
         WHEN NEW.next_observation_sequence > OLD.next_observation_sequence
         BEGIN
            INSERT INTO manifest_discovery_commit_audit
                (next_sequence, completed_directory_count)
            VALUES (NEW.next_observation_sequence, NEW.completed_directory_count);
         END",
    )
    .execute(database.pool())
    .await?;
    let discovery = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(discovery.processed, 1_025);
    let configured_file_limit = if cfg!(feature = "performance-benchmarks") {
        std::env::var("LUX_PERF_DISCOVERY_TRANSACTION_FILES")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(8_000)
    } else {
        8_000
    };
    let commit_checkpoints: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT next_sequence, completed_directory_count
         FROM manifest_discovery_commit_audit ORDER BY rowid",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        commit_checkpoints.len(),
        1_025_usize.div_ceil(configured_file_limit),
        "each bounded discovery slice must commit its own root checkpoint"
    );
    assert!(
        commit_checkpoints
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0),
        "root checkpoint sequence must advance across committed slices"
    );
    assert!(
        commit_checkpoints[..commit_checkpoints.len() - 1]
            .iter()
            .all(|(_, completed_count)| *completed_count == 0)
    );
    assert_eq!(
        commit_checkpoints
            .last()
            .map(|(_, completed_count)| *completed_count),
        Some(1),
        "only the final slice may complete the directory"
    );
    let pending_paths: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pending_paths, 0);
    let generation_indexed_paths: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(generation_indexed_paths, 1_025);
    let local_batches: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT batch_sequence, source_count, source_refs_json
         FROM scan_local_metadata_batches WHERE job_id = ? ORDER BY batch_sequence",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert!(!local_batches.is_empty());
    assert!(
        local_batches
            .iter()
            .all(|(_, source_count, _)| { (1..=256).contains(source_count) })
    );
    let mut local_source_ids = Vec::new();
    for (_, source_count, source_refs_json) in &local_batches {
        let source_ids: Vec<String> = serde_json::from_str(source_refs_json)?;
        assert_eq!(i64::try_from(source_ids.len())?, *source_count);
        local_source_ids.extend(source_ids);
    }
    let unique_local_source_ids = local_source_ids
        .iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(local_source_ids.len(), 1_025);
    assert_eq!(unique_local_source_ids.len(), local_source_ids.len());
    assert_eq!(
        local_batches
            .iter()
            .map(|(sequence, _, _)| sequence)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        local_batches.len(),
        "observation-based batch sequences remain unique"
    );
    let directory_entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND relative_path <> ''",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(directory_entries, 0);
    jobs.run_to_completion(&job.id, 100, None).await?;
    let unchanged_job = jobs.create_movie_scan_job(library.id).await?;
    for _ in 0..100 {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(&unchanged_job.id)
            .fetch_one(database.pool())
            .await?;
        if state == "READY_TO_DIFF" {
            break;
        }
        assert!(!jobs.run_batch(&unchanged_job.id, 100).await?.completed);
    }
    let unchanged_paths: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_seen_paths
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&unchanged_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unchanged_paths, 0);
    let unchanged_generation_paths: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&unchanged_job.id)
    .bind(&unchanged_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unchanged_generation_paths, 1_025);
    jobs.run_to_completion(&unchanged_job.id, 100, None).await?;
    Ok(())
}

#[cfg(feature = "performance-benchmarks")]
#[tokio::test]
#[ignore = "requires LUX_PERF_DISCOVERY_TRANSACTION_FILES=256"]
async fn manifest_discovery_keeps_committed_slices_when_a_later_slice_fails()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;

    assert_eq!(
        std::env::var("LUX_PERF_DISCOVERY_TRANSACTION_FILES")?.parse::<usize>()?,
        256,
        "run this failure-injection test with the documented SQLite slice budget"
    );

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    for index in 0..1_025 {
        tokio::fs::write(
            root.join(format!("Movie {index:04}.Movie.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query(
        "CREATE TABLE manifest_discovery_commit_audit (
            next_sequence INTEGER NOT NULL
        )",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER record_manifest_discovery_checkpoint
         AFTER UPDATE OF next_observation_sequence ON scan_manifest_roots
         WHEN NEW.next_observation_sequence > OLD.next_observation_sequence
         BEGIN
            INSERT INTO manifest_discovery_commit_audit (next_sequence)
            VALUES (NEW.next_observation_sequence);
         END",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER reject_manifest_discovery_checkpoint_after_first
         BEFORE UPDATE OF next_observation_sequence ON scan_manifest_roots
         WHEN NEW.next_observation_sequence > OLD.next_observation_sequence
          AND (SELECT COUNT(*) FROM manifest_discovery_commit_audit) >= 1
         BEGIN SELECT RAISE(ABORT, 'injected later manifest slice failure'); END",
    )
    .execute(database.pool())
    .await?;

    assert!(jobs.run_batch(&job.id, 1).await.is_err());

    let committed_checkpoints: Vec<i64> = sqlx::query_scalar(
        "SELECT next_sequence FROM manifest_discovery_commit_audit ORDER BY rowid",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(committed_checkpoints.len(), 1);
    let completed_directory_count: i64 = sqlx::query_scalar(
        "SELECT completed_directory_count FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed_directory_count, 0);

    let committed_generation_files: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(committed_generation_files, 256);

    let local_batches: Vec<(i64, String)> = sqlx::query_as(
        "SELECT source_count, source_refs_json FROM scan_local_metadata_batches
         WHERE job_id = ? ORDER BY batch_sequence",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    let mut committed_source_ids = Vec::new();
    for (source_count, source_refs_json) in &local_batches {
        let source_ids: Vec<String> = serde_json::from_str(source_refs_json)?;
        assert_eq!(i64::try_from(source_ids.len())?, *source_count);
        committed_source_ids.extend(source_ids);
    }
    let unique_source_ids = committed_source_ids.iter().collect::<HashSet<_>>();
    assert_eq!(committed_source_ids.len(), 256);
    assert_eq!(unique_source_ids.len(), committed_source_ids.len());

    sqlx::query("DROP TRIGGER reject_manifest_discovery_checkpoint_after_first")
        .execute(database.pool())
        .await?;
    database.pool().close().await;
    drop(jobs);
    drop(libraries);
    drop(database);

    let database = Database::connect(&config).await?;
    let jobs = ScanJobService::new(database.clone());
    let retried = jobs.retry(&job.id).await?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");
    jobs.run_to_completion(&job.id, 100, None).await?;

    let completed_manifest: (String, i64, i64, i64, String, i64, i64) = sqlx::query_as(
        "SELECT manifest.state, manifest.observed_file_count,
                root.completed_directory_count, root.observed_file_count, root.state,
                job.total_count, job.processed_count
         FROM scan_manifests manifest
         JOIN scan_manifest_roots root ON root.manifest_id = manifest.id
         JOIN scan_jobs job ON job.id = manifest.job_id
         WHERE manifest.job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        completed_manifest,
        (
            "COMPLETED".to_owned(),
            1_025,
            1,
            1_025,
            "COMPLETE".to_owned(),
            1_025,
            1_025
        )
    );

    let indexed_files: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_files, 1_025);

    let local_batches: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT batch_sequence, source_count, source_refs_json FROM scan_local_metadata_batches
         WHERE job_id = ? ORDER BY batch_sequence",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    let mut all_source_ids = Vec::new();
    for (_, source_count, source_refs_json) in &local_batches {
        let source_ids: Vec<String> = serde_json::from_str(source_refs_json)?;
        assert_eq!(i64::try_from(source_ids.len())?, *source_count);
        all_source_ids.extend(source_ids);
    }
    let unique_source_ids = all_source_ids.iter().collect::<HashSet<_>>();
    assert_eq!(all_source_ids.len(), 1_025);
    assert_eq!(unique_source_ids.len(), all_source_ids.len());
    assert_eq!(
        local_batches
            .iter()
            .map(|(sequence, _, _)| sequence)
            .collect::<HashSet<_>>()
            .len(),
        local_batches.len()
    );
    Ok(())
}

#[tokio::test]
async fn manifest_discovery_reopens_and_retries_persisted_frontier_idempotently()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let directory = root.join("Directory");
    tokio::fs::create_dir_all(&directory).await?;
    for file_index in 0..8_001 {
        tokio::fs::write(
            directory.join(format!("Movie {file_index:04}.Movie.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &job.id, "PERSISTED").await?;
    sqlx::query(
        "CREATE TABLE manifest_discovery_commit_audit (
            next_sequence INTEGER NOT NULL,
            completed_directory_count INTEGER NOT NULL
        )",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER record_manifest_discovery_checkpoint
         AFTER UPDATE OF next_observation_sequence ON scan_manifest_roots
         WHEN NEW.next_observation_sequence > OLD.next_observation_sequence
         BEGIN
            INSERT INTO manifest_discovery_commit_audit
                (next_sequence, completed_directory_count)
            VALUES (NEW.next_observation_sequence, NEW.completed_directory_count);
         END",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER reject_manifest_discovery_checkpoint_after_two_commits
         BEFORE UPDATE OF next_observation_sequence ON scan_manifest_roots
         WHEN NEW.next_observation_sequence > OLD.next_observation_sequence
          AND (SELECT COUNT(*) FROM manifest_discovery_commit_audit) >= 2
         BEGIN SELECT RAISE(ABORT, 'injected later persisted manifest transaction failure'); END",
    )
    .execute(database.pool())
    .await?;

    let mut later_transaction_failed = false;
    let mut batch_reports = Vec::new();
    for _ in 0..8 {
        match jobs.run_batch(&job.id, 100).await {
            Ok(report) => {
                batch_reports.push((report.status.clone(), report.processed, report.completed));
                if report.completed {
                    break;
                }
            }
            Err(_) => {
                later_transaction_failed = true;
                break;
            }
        }
    }
    let checkpoint_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM manifest_discovery_commit_audit")
            .fetch_one(database.pool())
            .await?;
    assert!(
        later_transaction_failed,
        "the injected later transaction must fail; reports={batch_reports:?}, checkpoints={checkpoint_count}"
    );

    let committed_checkpoints: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT next_sequence, completed_directory_count
         FROM manifest_discovery_commit_audit ORDER BY rowid",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(committed_checkpoints.len(), 2);
    assert_eq!(committed_checkpoints[0].1, 1);
    assert_eq!(committed_checkpoints[1].1, 1);
    let completed_directory_count: i64 = sqlx::query_scalar(
        "SELECT completed_directory_count FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed_directory_count, 1);

    let committed_generation_files: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(committed_generation_files, 7_998);

    let completed_directories_before_restart: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND state = 'COMPLETE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(completed_directories_before_restart, 1);

    sqlx::query("DROP TRIGGER reject_manifest_discovery_checkpoint_after_two_commits")
        .execute(database.pool())
        .await?;
    database.pool().close().await;
    drop(jobs);
    drop(libraries);
    drop(database);

    let database = Database::connect(&config).await?;
    let jobs = ScanJobService::new(database.clone());
    let retried = jobs.retry(&job.id).await?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");

    let retry_frontier: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM scan_manifest_directories
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
                AND state = 'COMPLETE'),
             (SELECT COUNT(*) FROM scan_manifest_directories
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
                AND state = 'PENDING'),
             (SELECT COUNT(*) FROM scan_manifest_directories
              WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
                AND state = 'SCANNING')",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(retry_frontier, (1, 1, 0));

    jobs.run_to_completion(&job.id, 1_000, None).await?;

    let completed_manifest: (String, i64, i64, i64, i64, String, i64, i64) = sqlx::query_as(
        "SELECT manifest.state, manifest.observed_file_count,
                manifest.discovered_directory_count, manifest.completed_directory_count,
                root.observed_file_count, root.state, job.total_count, job.processed_count
         FROM scan_manifests manifest
         JOIN scan_manifest_roots root ON root.manifest_id = manifest.id
         JOIN scan_jobs job ON job.id = manifest.job_id
         WHERE manifest.job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        completed_manifest,
        (
            "COMPLETED".to_owned(),
            8_001,
            2,
            2,
            8_001,
            "COMPLETE".to_owned(),
            8_001,
            8_001
        )
    );

    let indexed_files: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (
             SELECT root.library_root_id FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             WHERE manifest.job_id = ?
         ) AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_files, 8_001);

    let local_batches: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT batch_sequence, source_count, source_refs_json FROM scan_local_metadata_batches
         WHERE job_id = ? ORDER BY batch_sequence",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    let mut committed_source_ids = Vec::new();
    for (_, source_count, source_refs_json) in &local_batches {
        let source_ids: Vec<String> = serde_json::from_str(source_refs_json)?;
        assert_eq!(i64::try_from(source_ids.len())?, *source_count);
        committed_source_ids.extend(source_ids);
    }
    let unique_source_ids = committed_source_ids.iter().collect::<HashSet<_>>();
    assert_eq!(committed_source_ids.len(), 8_001);
    assert_eq!(unique_source_ids.len(), committed_source_ids.len());
    assert_eq!(
        local_batches
            .iter()
            .map(|(sequence, _, _)| sequence)
            .collect::<HashSet<_>>()
            .len(),
        local_batches.len()
    );
    Ok(())
}

#[tokio::test]
async fn manifest_frontier_batches_handle_long_and_small_directories()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let long_directory = root.join("000 Long Directory");
    tokio::fs::create_dir_all(&long_directory).await?;
    for index in 0..2_100 {
        tokio::fs::write(
            long_directory.join(format!("Long Film {index:04}.Movie.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    for index in 0..70 {
        let directory = root.join(format!("Small Directory {index:03}"));
        tokio::fs::create_dir_all(&directory).await?;
        tokio::fs::write(
            directory.join(format!("Small Film {index:03}.Movie.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &job.id, "PERSISTED").await?;
    let root_discovery = jobs.run_batch(&job.id, 1).await?;
    assert!(!root_discovery.completed);
    let pending_frontier_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND state = 'PENDING'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pending_frontier_count, 71);
    jobs.run_batch(&job.id, 100).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let file_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ? LIMIT 1)
           AND entry_kind = 'FILE'
           AND last_seen_generation = (SELECT generation FROM scan_jobs WHERE id = ?)",
    )
    .bind(library.id.to_string())
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(file_count, 2_170);

    let root_state: (String, i64) = sqlx::query_as(
        "SELECT state, completed_directory_count FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(root_state, ("COMPLETE".to_owned(), 72));
    Ok(())
}

#[tokio::test]
async fn reconciliation_hides_items_after_their_last_file_is_deleted()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let deleted_path = root.join("Deleted.Movie.2020.mkv");
    tokio::fs::write(&deleted_path, b"fixture").await?;
    tokio::fs::write(root.join("Kept.Movie.2021.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    tokio::fs::remove_file(&deleted_path).await?;
    tokio::fs::write(root.join("Added.Movie.2022.mkv"), b"fixture").await?;
    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let deleted_is_missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries WHERE relative_path = 'Deleted.Movie.2020.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(deleted_is_missing, 1);

    let catalog = CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
    let principal = AccessPrincipal::new(UserId::new(), true);
    let page = catalog
        .list_library_items_filtered(
            principal,
            &library.id.to_string(),
            &CatalogFilter::default(),
            0,
            100,
        )
        .await?;
    let titles = page
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect::<Vec<_>>();
    assert_eq!(page.total, 2);
    assert_eq!(titles, vec!["Added Movie", "Kept Movie"]);

    let unfiltered_page = catalog
        .list_library_items(principal, &library.id.to_string(), 0, 100)
        .await?;
    assert_eq!(unfiltered_page.total, 2);
    let deleted_item_id: String = sqlx::query_scalar(
        "SELECT ms.item_id
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Deleted.Movie.2020.mkv'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(
        catalog
            .find_item(principal, &deleted_item_id)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn reconciliation_discovery_uses_persisted_snapshot_for_manual_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (directory, filename) in [
        ("Alpha", "Alpha.Movie.2020.mkv"),
        ("Beta", "Beta.Movie.2021.mkv"),
    ] {
        tokio::fs::create_dir_all(root.join(directory)).await?;
        tokio::fs::write(root.join(directory).join(filename), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    set_manifest_discovery_mode(&database, &job.id, "PERSISTED").await?;
    let root_discovery = jobs.run_batch(&job.id, 1).await?;
    assert_eq!(root_discovery.processed, 0);
    let queued_directories: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_manifest_directories
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND state = 'PENDING'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(queued_directories, 2);

    let late_directory = root.join("Gamma");
    tokio::fs::create_dir_all(&late_directory).await?;
    tokio::fs::write(late_directory.join("Gamma.Movie.2022.mkv"), b"late fixture").await?;

    let next_worker = ScanJobService::new(database.clone());
    next_worker.run_to_completion(&job.id, 1, None).await?;

    let indexed_paths: Vec<String> =
        sqlx::query_scalar("SELECT relative_path FROM filesystem_entries ORDER BY relative_path")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        indexed_paths,
        vec![
            "Alpha/Alpha.Movie.2020.mkv".to_owned(),
            "Beta/Beta.Movie.2021.mkv".to_owned()
        ]
    );
    Ok(())
}

#[tokio::test]
async fn reconciliation_does_not_mark_files_missing_when_root_disappears_after_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Keep.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    let discovery = jobs.run_batch(&reconciliation.id, 100).await?;
    assert_eq!(discovery.processed, 1);
    let discovered_total: i64 =
        sqlx::query_scalar("SELECT total_count FROM scan_jobs WHERE id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(discovered_total, 1);

    tokio::fs::rename(&root, temp_dir.path().join("Movies-unmounted")).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let entry_missing: i64 = sqlx::query_scalar("SELECT is_missing FROM filesystem_entries")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(entry_missing, 0);
    let root_available: i64 = sqlx::query_scalar("SELECT is_available FROM library_roots")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(root_available, 0);
    let remaining_work: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM reconciliation_scan_entries WHERE job_id = ?")
            .bind(&reconciliation.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_work, 0);
    Ok(())
}

#[tokio::test]
async fn manifest_does_not_remove_entries_when_root_is_replaced_after_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Keep.Movie.2024.mkv"), b"fixture").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;
    tokio::fs::write(root.join("Keep.Movie.2024.mkv"), b"changed fixture data").await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    loop {
        if jobs.run_batch(&reconciliation.id, 100).await?.completed {
            break;
        }
    }
    let changed_generation_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries entry
         JOIN scan_jobs job ON job.id = ?
         WHERE entry.library_root_id = ?
           AND entry.relative_path = 'Keep.Movie.2024.mkv'
           AND entry.last_seen_generation = job.generation
           AND entry.last_seen_change_kind = 'CHANGED'",
    )
    .bind(&reconciliation.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(changed_generation_count, 1);
    let observed_root_identity: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT device, inode FROM scan_manifest_entries
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND library_root_id = ? AND relative_path = ''
         ORDER BY observation_sequence DESC LIMIT 1",
    )
    .bind(&reconciliation.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let moved_root = temp_dir.path().join("Movies-unmounted");
    tokio::fs::rename(&root, &moved_root).await?;
    tokio::fs::create_dir_all(&root).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let replacement_metadata = tokio::fs::metadata(&root).await?;
        assert_ne!(
            observed_root_identity,
            (
                i64::try_from(replacement_metadata.dev()).ok(),
                i64::try_from(replacement_metadata.ino()).ok()
            ),
            "fixture must replace the observed root directory object"
        );
    }
    #[cfg(not(unix))]
    let _ = observed_root_identity;
    assert!(
        jobs.run_to_completion(&reconciliation.id, 100, None)
            .await
            .is_err()
    );

    let postprocessing_failure: (String, String, i64, Option<String>) = sqlx::query_as(
        "SELECT job.status, job.scan_phase, manifest.postprocessing_targets_ready, job.error
         FROM scan_jobs job
         JOIN scan_manifests manifest ON manifest.job_id = job.id
         WHERE job.id = ?",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        postprocessing_failure,
        (
            "COMPLETED".to_owned(),
            "IDLE".to_owned(),
            0,
            Some("POSTPROCESSING_FAILED".to_owned())
        )
    );
    let log_events = scan_job_log_events(&config.config_dir, &reconciliation.id).await?;
    assert!(
        log_events
            .iter()
            .any(|event| { event.event_code == "POSTPROCESSING_FAILED" && event.level == "ERROR" })
    );

    tokio::fs::remove_dir_all(&root).await?;
    tokio::fs::rename(&moved_root, &root).await?;
    let retried = jobs.retry(&reconciliation.id).await?;
    assert_eq!(retried.id, reconciliation.id);
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let entry_missing: i64 = sqlx::query_scalar(
        "SELECT is_missing FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = 'Keep.Movie.2024.mkv'",
    )
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let root_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE id = ?")
            .bind(root_record.id.to_string())
            .fetch_one(database.pool())
            .await?;
    let manifest_root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
           AND library_root_id = ?",
    )
    .bind(&reconciliation.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;

    assert_eq!(
        entry_missing, 0,
        "a replacement directory is not proof of deletion"
    );
    assert_eq!(
        manifest_root_state, "UNAVAILABLE",
        "root identity was {observed_root_identity:?}"
    );
    assert_eq!(root_available, 1);
    let target_ready: i64 = sqlx::query_scalar(
        "SELECT postprocessing_targets_ready FROM scan_manifests WHERE job_id = ?",
    )
    .bind(&reconciliation.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(target_ready, 1);
    Ok(())
}

#[tokio::test]
async fn failed_reconciliation_keeps_checkpoint_for_retry() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let valid_relative_path = "Valid.Movie.2024.mkv";
    tokio::fs::write(root.join(valid_relative_path), b"fixture").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    // Model an old-version task that has a persisted legacy work queue but no Manifest.
    sqlx::query("DELETE FROM scan_manifests WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE scan_jobs SET discovery_completed = 1, total_count = 1 WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    let invalid_absolute_path = temp_dir.path().join("Outside.Movie.2025.mkv");
    tokio::fs::write(&invalid_absolute_path, b"fixture").await?;
    let invalid_absolute_path = invalid_absolute_path
        .to_str()
        .ok_or("non-utf8 invalid path")?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             last_seen_generation
         ) VALUES (?, (SELECT id FROM library_roots WHERE library_id = ?), ?, 'FILE', 0, 0, ?)",
    )
    .bind("invalid-checkpoint-entry")
    .bind(library.id.to_string())
    .bind(invalid_absolute_path)
    .bind("old-generation")
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO reconciliation_scan_entries (
             job_id, library_root_id, relative_path, entry_type
         ) VALUES (?, ?, ?, 'FILE')",
    )
    .bind(&job.id)
    .bind(root_record.id.to_string())
    .bind(invalid_absolute_path)
    .execute(database.pool())
    .await?;

    let error = jobs
        .run_batch(&job.id, 100)
        .await
        .expect_err("invalid persisted work must fail the scan job");
    assert!(matches!(error, ScanJobError::Scanner(_)));
    let failed_status: (String, Option<String>) =
        sqlx::query_as("SELECT status, error FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(failed_status.0, "FAILED");
    assert!(failed_status.1.is_some());
    let remaining_work: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM reconciliation_scan_entries WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_work, 1);

    let retried = jobs.retry(&job.id).await?;
    assert_ne!(retried.id, job.id);
    assert_eq!(retried.status, "PENDING");
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM scan_manifests WHERE job_id = ? AND state = 'DISCOVERING'",
        )
        .bind(&retried.id)
        .fetch_one(database.pool())
        .await?
            == 1
    );
    jobs.run_to_completion(&retried.id, 100, None).await?;
    let completed_status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&retried.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(completed_status, "COMPLETED");
    Ok(())
}

#[tokio::test]
async fn reconciliation_skips_prefetched_sibling_directories_after_one_directory_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (directory, filename) in [
        ("Alpha", "Alpha.Movie.2020.mkv"),
        ("Beta", "Beta.Movie.2021.mkv"),
    ] {
        tokio::fs::create_dir_all(root.join(directory)).await?;
        tokio::fs::write(root.join(directory).join(filename), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let reconciliation = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_batch(&reconciliation.id, 100).await?;
    tokio::fs::rename(root.join("Alpha"), temp_dir.path().join("Alpha-unmounted")).await?;
    jobs.run_to_completion(&reconciliation.id, 100, None)
        .await?;

    let missing_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM filesystem_entries WHERE is_missing = 1")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(missing_count, 0);
    let root_available: i64 = sqlx::query_scalar("SELECT is_available FROM library_roots")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(root_available, 0);
    Ok(())
}

#[tokio::test]
async fn incremental_scan_processes_only_queued_file() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let relative_path = "New.Movie.2024.mkv";
    tokio::fs::write(root.join(relative_path), b"fixture").await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: relative_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    assert_eq!(job.job_type, "INCREMENTAL_SCAN");

    jobs.run_to_completion(&job.id, 100, None).await?;

    let item_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_items")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(item_count, 1);
    let queued_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_paths WHERE job_id = ? AND processed_at IS NULL",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(queued_count, 0);
    let retained_path_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_paths WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(retained_path_count, 0);
    Ok(())
}

#[tokio::test]
async fn incremental_series_scan_queues_episode_and_hierarchy_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library_with_scraper("Shows", LibraryKind::Series, false, Some("tmdb"), true)
        .await?;
    let root = temp_dir.path().join("Shows");
    let season = root.join("Example Show (2024)").join("Season 01");
    tokio::fs::create_dir_all(&season).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let tmdb = TestScraper::new(TestScraperConfig {
        timeout: Duration::from_millis(1),
        ..TestScraperConfig::default()
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));

    for episode_number in [1, 2] {
        tokio::fs::write(
            season.join(format!("Example.Show.S01E{episode_number:02}.mkv")),
            b"episode",
        )
        .await?;
    }
    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            [1, 2]
                .into_iter()
                .map(|episode_number| IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: format!(
                        "Example Show (2024)/Season 01/Example.Show.S01E{episode_number:02}.mkv"
                    ),
                    kind: ChangeKind::Create,
                })
                .collect(),
        )
        .await?;
    jobs.run_to_completion_with_metadata(&incremental.id, 100, None, Some(metadata))
        .await?;

    let metadata_job: (String, String, i64) = sqlx::query_as(
        "SELECT id, mode, total_count FROM metadata_reidentify_jobs ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(metadata_job.1, "FILL_MISSING");
    assert_eq!(metadata_job.2, 4);

    let item_types: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT mi.item_type, mi.episode_number
         FROM metadata_reidentify_job_items ji
         JOIN media_items mi ON mi.id = ji.item_id
         WHERE ji.job_id = ?
         ORDER BY CASE mi.item_type WHEN 'SERIES' THEN 0 WHEN 'SEASON' THEN 1 ELSE 2 END,
                  mi.episode_number",
    )
    .bind(&metadata_job.0)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        item_types,
        vec![
            ("SERIES".to_owned(), None),
            ("SEASON".to_owned(), None),
            ("EPISODE".to_owned(), Some(1)),
            ("EPISODE".to_owned(), Some(2)),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn incremental_scan_only_queues_metadata_when_library_switch_is_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library_with_scraper("Movies", LibraryKind::Movie, false, Some("tmdb"), false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Existing.Movie.2023.mkv"), b"existing").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: "http://127.0.0.1:9".to_owned(),
        proxy_url: None,
        api_key: Some("test-token".to_owned()),
        read_access_token: None,
        timeout: Duration::from_millis(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));

    let disabled_path = "Disabled.Movie.2024.mkv";
    tokio::fs::write(root.join(disabled_path), b"disabled").await?;
    let disabled_job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: disabled_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion_with_metadata(&disabled_job.id, 100, None, Some(metadata.clone()))
        .await?;
    let disabled_metadata_jobs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(disabled_metadata_jobs, 0);

    libraries
        .update_settings(
            library.id,
            luxd::application::libraries::LibrarySettingsPatch {
                realtime_metadata_auto_match_enabled: Some(true),
                ..Default::default()
            },
        )
        .await?;
    let enabled_path = "Enabled.Movie.2025.mkv";
    tokio::fs::write(root.join(enabled_path), b"enabled").await?;
    let enabled_job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: enabled_path.to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    tokio::time::timeout(
        Duration::from_millis(750),
        jobs.run_to_completion_with_metadata(&enabled_job.id, 100, None, Some(metadata.clone())),
    )
    .await??;

    let metadata_job: (String, i64) = sqlx::query_as(
        "SELECT mode, total_count FROM metadata_reidentify_jobs ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(metadata_job, ("FILL_MISSING".to_owned(), 1));

    let sidecar_path = "Enabled.Movie.2025.nfo";
    tokio::fs::write(root.join(sidecar_path), b"<movie />").await?;
    let sidecar_job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: sidecar_path.to_owned(),
                kind: ChangeKind::Modify,
            }],
        )
        .await?;
    tokio::time::timeout(
        Duration::from_millis(750),
        jobs.run_to_completion_with_metadata(&sidecar_job.id, 100, None, Some(metadata)),
    )
    .await??;
    let metadata_job_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(metadata_job_count, 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn completed_scan_runs_pending_ffprobe_before_worker_returns()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Probe Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Probe.Movie.2024.mp4"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
printf '%s' '{"format":{"format_name":"mp4","duration":"30","bit_rate":"128000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264"}]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let jobs = ScanJobService::new(database.clone());
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, Some(probe)).await?;

    let source: (String, i64, i64, String) = sqlx::query_as(
        "SELECT container, duration_ticks, bitrate, probe_status FROM media_sources",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        source,
        ("mp4".to_owned(), 300_000_000, 128_000, "READY".to_owned())
    );
    let remaining_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_targets, 0);
    let log_events = scan_job_log_events(&config.config_dir, &job.id).await?;
    assert!(
        log_events
            .iter()
            .any(|event| { event.level == "INFO" && event.event_code == "JOB_CREATED" })
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn incremental_scan_probes_only_changed_local_sources()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let changed_path = "Changed Movie (2024)/Changed.Movie.2024.mp4";
    let unchanged_path = "Unchanged Movie (2023)/Unchanged.Movie.2023.mp4";
    let strm_path = "Remote Movie (2022)/Remote.Movie.2022.strm";
    tokio::fs::create_dir_all(root.join("Changed Movie (2024)")).await?;
    tokio::fs::create_dir_all(root.join("Unchanged Movie (2023)")).await?;
    tokio::fs::create_dir_all(root.join("Remote Movie (2022)")).await?;
    tokio::fs::write(root.join(changed_path), b"fixture").await?;
    tokio::fs::write(root.join(unchanged_path), b"fixture").await?;
    tokio::fs::write(root.join(strm_path), "https://example.invalid/media.mkv\n").await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let initial_scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial_scan.id, 100, None).await?;
    tokio::fs::write(root.join(changed_path), b"changed fixture").await?;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
printf '%s' '{"format":{"format_name":"mp4","duration":"30","bit_rate":"128000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264"}]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let incremental_scan = jobs
        .enqueue_incremental_changes(
            library.id,
            [changed_path, strm_path]
                .into_iter()
                .map(|relative_path| IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: relative_path.to_owned(),
                    kind: ChangeKind::Modify,
                })
                .collect(),
        )
        .await?;
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    jobs.run_to_completion(&incremental_scan.id, 100, Some(probe))
        .await?;

    let sources: Vec<(String, String)> = sqlx::query_as(
        "SELECT fe.relative_path, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         ORDER BY fe.relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        sources,
        vec![
            (changed_path.to_owned(), "READY".to_owned()),
            (strm_path.to_owned(), "NOT_CONFIGURED".to_owned()),
            (unchanged_path.to_owned(), "PENDING".to_owned()),
        ]
    );
    let remaining_targets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
            .bind(&incremental_scan.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_targets, 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn full_rescan_probes_sources_added_after_the_first_scan()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for relative_path in [
        "First Movie (2020)/First.Movie.2020.mkv",
        "Second Movie (2021)/Second.Movie.2021.mkv",
    ] {
        let path = root.join(relative_path);
        tokio::fs::create_dir_all(path.parent().ok_or("missing parent")?).await?;
        tokio::fs::write(&path, b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
printf '%s' '{"format":{"format_name":"matroska","duration":"30","bit_rate":"128000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264"},{"index":1,"codec_type":"audio","codec_name":"dts","channels":6}]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let jobs = ScanJobService::new(database.clone());
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    let initial_scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial_scan.id, 100, Some(probe.clone()))
        .await?;
    let initial_statuses: Vec<String> =
        sqlx::query_scalar("SELECT probe_status FROM media_sources ORDER BY id")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(initial_statuses, vec!["READY".to_owned(); 2]);

    let added_path = "Third Movie (2024)/Third.Movie.2024.mkv";
    let added = root.join(added_path);
    tokio::fs::create_dir_all(added.parent().ok_or("missing parent")?).await?;
    tokio::fs::write(&added, b"fixture").await?;

    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, Some(probe)).await?;

    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT fe.relative_path, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         ORDER BY fe.relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        statuses,
        vec![
            (
                "First Movie (2020)/First.Movie.2020.mkv".to_owned(),
                "READY".to_owned()
            ),
            (
                "Second Movie (2021)/Second.Movie.2021.mkv".to_owned(),
                "READY".to_owned()
            ),
            (added_path.to_owned(), "READY".to_owned()),
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn full_scan_imports_existing_strm_media_info_sidecar_without_ffprobe()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Remote Movie (2022)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(
        movie_dir.join("Remote.Movie.2022.strm"),
        "https://example.invalid/media.mkv\n",
    )
    .await?;
    tokio::fs::write(
        movie_dir.join("Remote.Movie.2022-mediainfo.json"),
        br#"[{"MediaSourceInfo":{"Container":"mp4","RunTimeTicks":300000000,"Bitrate":128000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"h264"}]}}]"#,
    )
    .await?;
    let mut poster_bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([255, 0, 0])))
        .write_to(&mut poster_bytes, image::ImageFormat::Jpeg)?;
    tokio::fs::write(
        movie_dir.join("Remote.Movie.2022-poster.jpg"),
        poster_bytes.get_ref(),
    )
    .await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        "#!/bin/sh\nprintf '%s' 'ffprobe must not run' >&2\nexit 1\n",
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    jobs.run_to_completion(&job.id, 100, Some(probe.clone()))
        .await?;

    let source: (String, Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT ms.container, ms.duration_ticks, ms.bitrate, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        source,
        (
            "mp4".to_owned(),
            Some(300000000),
            Some(128000),
            "READY".to_owned()
        )
    );

    let stream_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         JOIN media_sources ON media_sources.id = media_streams.media_source_id
         JOIN filesystem_entries fe ON fe.id = media_sources.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stream_count, 1);

    let source_refs_json: String = sqlx::query_scalar(
        "SELECT source_refs_json FROM scan_local_metadata_batches WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    let source_refs: Vec<String> = serde_json::from_str(&source_refs_json)?;
    let mut source_paths = Vec::with_capacity(source_refs.len());
    for source_ref in source_refs {
        let path: String =
            sqlx::query_scalar("SELECT relative_path FROM filesystem_entries WHERE id = ?")
                .bind(source_ref)
                .fetch_one(database.pool())
                .await?;
        source_paths.push(path);
    }
    source_paths.sort();
    assert_eq!(
        source_paths,
        vec!["Remote Movie (2022)/Remote.Movie.2022.strm".to_owned()]
    );
    let poster_change: (String, String) = sqlx::query_as(
        "SELECT change_kind, processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = 'Remote Movie (2022)/Remote.Movie.2022-poster.jpg'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(poster_change, ("ADD".to_owned(), "DONE".to_owned()));
    let indexed_poster_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_images
         WHERE image_type = 'POSTER' AND local_path LIKE '%Remote.Movie.2022-poster.jpg'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(indexed_poster_count, 1);

    tokio::fs::write(
        movie_dir.join("Remote.Movie.2022-mediainfo.json"),
        br#"[{"MediaSourceInfo":{"Container":"mkv","RunTimeTicks":600000000,"Bitrate":256000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"hevc"},{"Index":1,"Type":"Audio","Codec":"aac"}]}}]"#,
    )
    .await?;
    let changed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&changed.id, 100, Some(probe.clone()))
        .await?;
    let changed_source: (String, Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT ms.container, ms.duration_ticks, ms.bitrate, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        changed_source,
        (
            "mkv".to_owned(),
            Some(600000000),
            Some(256000),
            "READY".to_owned()
        )
    );
    let changed_streams: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT mts.stream_index, mts.stream_type, mts.codec
         FROM media_streams mts
         JOIN media_sources ms ON ms.id = mts.media_source_id
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'
         ORDER BY mts.stream_index",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        changed_streams,
        vec![
            (0, "VIDEO".to_owned(), "hevc".to_owned()),
            (1, "AUDIO".to_owned(), "aac".to_owned()),
        ]
    );
    let sidecar_state: String = sqlx::query_scalar(
        "SELECT processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&changed.id)
    .bind("Remote Movie (2022)/Remote.Movie.2022-mediainfo.json")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(sidecar_state, "DONE");

    let sidecar_path = movie_dir.join("Remote.Movie.2022-mediainfo.json");
    tokio::fs::write(&sidecar_path, b"{not valid JSON").await?;
    let invalid = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&invalid.id, 100, Some(probe.clone()))
        .await?;
    let invalid_source: (String, Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT ms.container, ms.duration_ticks, ms.bitrate, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(invalid_source, changed_source);
    let invalid_state: (String, Option<String>) = sqlx::query_as(
        "SELECT processing_state, error FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&invalid.id)
    .bind("Remote Movie (2022)/Remote.Movie.2022-mediainfo.json")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        invalid_state,
        ("FAILED".to_owned(), Some("INVALID_MEDIA_INFO".to_owned()))
    );

    tokio::fs::remove_file(&sidecar_path).await?;
    let removed = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&removed.id, 100, Some(probe.clone()))
        .await?;
    let removed_source: (Option<String>, Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT ms.container, ms.duration_ticks, ms.bitrate, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        removed_source,
        (None, None, None, "NOT_CONFIGURED".to_owned())
    );
    let removed_stream_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams
         JOIN media_sources ON media_sources.id = media_streams.media_source_id
         JOIN filesystem_entries fe ON fe.id = media_sources.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_stream_count, 0);
    let removed_state: String = sqlx::query_scalar(
        "SELECT processing_state FROM scan_job_file_changes
         WHERE job_id = ? AND relative_path = ?",
    )
    .bind(&removed.id)
    .bind("Remote Movie (2022)/Remote.Movie.2022-mediainfo.json")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_state, "DONE");

    tokio::fs::write(
        &sidecar_path,
        br#"[{"MediaSourceInfo":{"Container":"webm","RunTimeTicks":900000000,"Bitrate":512000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"vp9"}]}}]"#,
    )
    .await?;
    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: root_record.id.to_string(),
                relative_path: "Remote Movie (2022)/Remote.Movie.2022-mediainfo.json".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&incremental.id, 100, Some(probe.clone()))
        .await?;
    let incremental_source: (String, Option<i64>, Option<i64>, String) = sqlx::query_as(
        "SELECT ms.container, ms.duration_ticks, ms.bitrate, ms.probe_status
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Remote Movie (2022)/Remote.Movie.2022.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        incremental_source,
        (
            "webm".to_owned(),
            Some(900000000),
            Some(512000),
            "READY".to_owned()
        )
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn scan_postprocessing_persists_the_current_stage_while_ffprobe_runs()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Slow.Movie.2024.mp4"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
sleep 1
printf '%s' '{"format":{"format_name":"mp4"},"streams":[]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let jobs = ScanJobService::new(database.clone());
    let probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    let job = jobs.create_movie_scan_job(library.id).await?;
    let worker = tokio::spawn({
        let jobs = jobs.clone();
        let job_id = job.id.clone();
        async move { jobs.run_to_completion(&job_id, 100, Some(probe)).await }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let activity: (String, Option<String>) =
                sqlx::query_as("SELECT scan_phase, current_item FROM scan_jobs WHERE id = ?")
                    .bind(&job.id)
                    .fetch_one(database.pool())
                    .await?;
            if activity.0 == "POSTPROCESSING" && activity.1.as_deref() == Some("媒体探测") {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    worker.await??;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn failed_postprocessing_targets_leave_scan_completed_and_retryable()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Retry Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Retry.Movie.2024.mp4"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let fake_ffprobe = temp_dir.path().join("fake-ffprobe");
    fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n")?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let jobs = ScanJobService::new(database.clone());
    let failing_probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(&fake_ffprobe, Duration::from_secs(5)),
    );
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, Some(failing_probe))
        .await?;

    let status: (String, String, Option<String>) =
        sqlx::query_as("SELECT status, scan_phase, error FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(status.0, "COMPLETED");
    assert_eq!(status.1, "IDLE");
    assert_eq!(status.2.as_deref(), Some("POSTPROCESSING_FAILED"));
    let target_state: String = sqlx::query_scalar(
        "SELECT probe_state FROM scan_job_targets WHERE job_id = ? AND target_type = 'SOURCE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(target_state, "FAILED");
    let log_events = scan_job_log_events(&config.config_dir, &job.id).await?;
    assert!(
        log_events
            .iter()
            .any(|event| { event.event_code == "POSTPROCESSING_FAILED" && event.level == "ERROR" })
    );

    fs::write(
        &fake_ffprobe,
        "#!/bin/sh\nprintf '%s' '{\"format\":{\"format_name\":\"mp4\"},\"streams\":[]}'\n",
    )?;
    let retried = jobs.retry(&job.id).await?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.status, "COMPLETED");
    assert_eq!(retried.scan_phase, "POSTPROCESSING");
    assert_eq!(retried.error, None);
    let succeeding_probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    jobs.run_to_completion(&job.id, 100, Some(succeeding_probe))
        .await?;
    let final_status: (String, String, Option<String>) =
        sqlx::query_as("SELECT status, scan_phase, error FROM scan_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        final_status,
        ("COMPLETED".to_owned(), "IDLE".to_owned(), None)
    );
    Ok(())
}

#[tokio::test]
async fn pending_postprocessing_targets_make_scan_retryable()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Pending.Movie.2024.mp4"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    loop {
        if jobs.run_batch(&job.id, 100).await?.completed {
            break;
        }
    }
    jobs.materialize_manifest_postprocessing_targets(&job.id)
        .await?;
    sqlx::query(
        "UPDATE filesystem_entries SET is_missing = 1
         WHERE relative_path = 'Pending.Movie.2024.mp4'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE scan_job_targets
         SET probe_state = 'SKIPPED', metadata_state = 'PENDING', thumbnail_state = 'SKIPPED'
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;

    jobs.run_to_completion(&job.id, 100, None).await?;
    let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(status, "COMPLETED");
    let log_events = scan_job_log_events(&config.config_dir, &job.id).await?;
    assert!(
        log_events
            .iter()
            .any(|event| { event.event_code == "POSTPROCESSING_FAILED" && event.level == "ERROR" })
    );
    Ok(())
}

#[tokio::test]
async fn postprocessing_retry_rejects_finished_targets_and_duplicate_requests()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Retry", LibraryKind::Movie, false)
        .await?;
    let root_path = temp.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root = LibraryService::new(database.clone())
        .add_root(library.id, root_path.to_str().ok_or("root path")?)
        .await?
        .root;
    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_jobs SET status = 'COMPLETED', scan_phase = 'IDLE' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE scan_manifests SET state = 'POSTPROCESSING', postprocessing_targets_ready = 1 WHERE job_id = ?")
        .bind(&job.id).execute(database.pool()).await?;
    sqlx::query("INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind, metadata_state) VALUES (?, 'ITEM', 'item', 'item', 'NEW', 'DONE')")
        .bind(&job.id).execute(database.pool()).await?;
    assert!(matches!(
        jobs.retry(&job.id).await,
        Err(luxd::application::scanner::ScanJobError::AlreadyActive(_))
    ));

    sqlx::query("UPDATE scan_job_targets SET metadata_state = 'FAILED' WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query("INSERT INTO reconciliation_scan_entries (job_id, library_root_id, relative_path, entry_type) VALUES (?, ?, '', 'DIRECTORY')")
        .bind(&job.id).bind(root.id.to_string()).execute(database.pool()).await?;
    assert!(matches!(
        jobs.retry(&job.id).await,
        Err(luxd::application::scanner::ScanJobError::AlreadyActive(_))
    ));
    sqlx::query("UPDATE reconciliation_scan_entries SET status = 'DONE' WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    let competing = jobs.create_movie_scan_job(library.id).await?;
    assert!(matches!(
        jobs.retry(&job.id).await,
        Err(luxd::application::scanner::ScanJobError::AlreadyActive(_))
    ));
    sqlx::query("UPDATE scan_jobs SET status = 'CANCELLED' WHERE id = ?")
        .bind(&competing.id)
        .execute(database.pool())
        .await?;
    let (first, second) = tokio::join!(jobs.retry(&job.id), jobs.retry(&job.id));
    let results = [first, second];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for result in results {
        match result {
            Ok(retried) => {
                assert_eq!(retried.id, job.id);
                assert_eq!(retried.scan_phase, "POSTPROCESSING");
            }
            Err(error) => assert!(
                matches!(
                    error,
                    luxd::application::scanner::ScanJobError::AlreadyActive(_)
                ),
                "{error}"
            ),
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE library_id = ?")
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
    assert_eq!(count, 2, "duplicate retry must not start another full scan");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn metadata_and_thumbnail_failures_are_persisted_per_target()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Broken Metadata Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Broken.Metadata.Movie.2024.mp4"), b"fixture").await?;
    tokio::fs::write(movie_dir.join("Broken.Metadata.Movie.2024.nfo"), b"<movie").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
    let thumbnails =
        ThumbnailService::with_runner(database.clone(), "false", Duration::from_secs(5));
    let job = jobs.create_movie_scan_job(library.id).await?;
    sqlx::query("UPDATE scan_manifests SET workflow_version = 2 WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    jobs.run_to_completion_with_metadata_and_thumbnails(&job.id, 100, None, None, Some(thumbnails))
        .await?;

    let states: (String, String, String) = sqlx::query_as(
        "SELECT status, metadata_state, thumbnail_state
         FROM scan_jobs sj
         JOIN scan_job_targets t ON t.job_id = sj.id
         WHERE sj.id = ? AND t.target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        states,
        (
            "COMPLETED".to_owned(),
            "FAILED".to_owned(),
            "FAILED".to_owned()
        )
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn scan_job_marks_inaccessible_root_unavailable_and_recovers_after_restore()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Recovery.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    assert_eq!(initial.total_count, 0);
    finish_scan(&jobs, &initial.id).await?;

    let mut permissions = tokio::fs::metadata(&root).await?.permissions();
    permissions.set_mode(0o000);
    tokio::fs::set_permissions(&root, permissions).await?;

    let unavailable = jobs.create_movie_scan_job(library.id).await?;
    assert_eq!(unavailable.total_count, 0);
    finish_scan(&jobs, &unavailable.id).await?;
    let root_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE library_id = ?")
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(root_available, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_items")
            .fetch_one(database.pool())
            .await?,
        1
    );
    let unavailable_manifest_root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&unavailable.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unavailable_manifest_root_state, "UNAVAILABLE");

    let mut permissions = tokio::fs::metadata(&root).await?.permissions();
    permissions.set_mode(0o755);
    tokio::fs::set_permissions(&root, permissions).await?;

    let recovered = jobs.create_movie_scan_job(library.id).await?;
    assert_eq!(recovered.total_count, 0);
    finish_scan(&jobs, &recovered.id).await?;
    let recovered_manifest_root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)",
    )
    .bind(&recovered.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(recovered_manifest_root_state, "COMPLETE");
    let recovered_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE library_id = ?")
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(recovered_available, 1);
    Ok(())
}

#[tokio::test]
async fn scans_from_different_libraries_are_serialized() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let first_library = libraries
        .create_library("First Movies", LibraryKind::Movie, false)
        .await?;
    let second_library = libraries
        .create_library("Second Movies", LibraryKind::Movie, false)
        .await?;
    let first_root = temp_dir.path().join("first");
    let second_root = temp_dir.path().join("second");
    tokio::fs::create_dir_all(&first_root).await?;
    tokio::fs::create_dir_all(&second_root).await?;
    for index in 0..512 {
        tokio::fs::write(
            first_root.join(format!("First.Movie.{}.mkv", 2000 + index)),
            b"fixture",
        )
        .await?;
    }
    tokio::fs::write(second_root.join("Second.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(
            first_library.id,
            first_root.to_str().ok_or("non-utf8 first root")?,
        )
        .await?;
    libraries
        .add_root(
            second_library.id,
            second_root.to_str().ok_or("non-utf8 second root")?,
        )
        .await?;

    let scan_lock = Arc::new(Semaphore::new(16));
    let jobs = ScanJobService::new(database.clone()).with_scan_lock(scan_lock);
    let first_job = jobs.create_movie_scan_job(first_library.id).await?;
    let second_job = jobs.create_movie_scan_job(second_library.id).await?;
    sqlx::query(
        "CREATE TRIGGER reject_overlapping_full_scans
         BEFORE UPDATE OF status ON scan_jobs
         WHEN NEW.job_type = 'RECONCILE_LIBRARY' AND NEW.status = 'RUNNING'
           AND EXISTS (
               SELECT 1 FROM scan_jobs active
               WHERE active.job_type = 'RECONCILE_LIBRARY'
                 AND active.status = 'RUNNING' AND active.id <> NEW.id
           )
         BEGIN SELECT RAISE(ABORT, 'overlapping full scans'); END",
    )
    .execute(database.pool())
    .await?;
    let first_job_id = first_job.id.clone();
    let second_job_id = second_job.id.clone();
    let first_jobs = jobs.clone();
    let first_worker =
        tokio::spawn(async move { first_jobs.run_to_completion(&first_job_id, 50, None).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
                .bind(&first_job.id)
                .fetch_one(database.pool())
                .await?;
            if status == "RUNNING" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok::<(), sqlx::Error>(())
    })
    .await??;
    let second_jobs = jobs.clone();
    let second_worker = tokio::spawn(async move {
        second_jobs
            .run_to_completion(&second_job_id, 50, None)
            .await
    });

    tokio::time::timeout(Duration::from_secs(30), async {
        first_worker.await??;
        second_worker.await??;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    let statuses: Vec<(String, String)> =
        sqlx::query_as("SELECT id, status FROM scan_jobs WHERE id IN (?, ?) ORDER BY id")
            .bind(&first_job.id)
            .bind(&second_job.id)
            .fetch_all(database.pool())
            .await?;
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().all(|(_, status)| status == "COMPLETED"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn another_library_starts_indexing_while_scan_postprocessing_runs()
-> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, os::unix::fs::PermissionsExt};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let first_library = libraries
        .create_library("First Movies", LibraryKind::Movie, false)
        .await?;
    let second_library = libraries
        .create_library("Second Movies", LibraryKind::Movie, false)
        .await?;
    let first_root = temp_dir.path().join("first");
    let second_root = temp_dir.path().join("second");
    tokio::fs::create_dir_all(&first_root).await?;
    tokio::fs::create_dir_all(&second_root).await?;
    tokio::fs::write(first_root.join("First.Movie.2024.mkv"), b"fixture").await?;
    tokio::fs::write(second_root.join("Second.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(
            first_library.id,
            first_root.to_str().ok_or("non-utf8 first root")?,
        )
        .await?;
    libraries
        .add_root(
            second_library.id,
            second_root.to_str().ok_or("non-utf8 second root")?,
        )
        .await?;

    let fake_ffprobe = temp_dir.path().join("slow-ffprobe");
    let fake_ffprobe_started = fake_ffprobe.with_extension("started");
    fs::write(
        &fake_ffprobe,
        r#"#!/bin/sh
touch "$0.started"
sleep 2
printf '%s' '{"format":{"format_name":"mp4"},"streams":[]}'
"#,
    )?;
    let mut permissions = fs::metadata(&fake_ffprobe)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffprobe, permissions)?;

    let scan_lock = Arc::new(Semaphore::new(1));
    let jobs = ScanJobService::new(database.clone()).with_scan_lock(scan_lock.clone());
    let first_job = jobs.create_movie_scan_job(first_library.id).await?;
    let second_job = jobs.create_movie_scan_job(second_library.id).await?;
    let first_job_id = first_job.id.clone();
    let first_jobs = jobs.clone();
    let first_probe = MediaProbeService::new(
        database.clone(),
        FfprobeRunner::new(fake_ffprobe, Duration::from_secs(5)),
    );
    let first_worker = tokio::spawn(async move {
        first_jobs
            .run_to_completion(&first_job_id, 100, Some(first_probe))
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let phase: String = sqlx::query_scalar("SELECT scan_phase FROM scan_jobs WHERE id = ?")
                .bind(&first_job.id)
                .fetch_one(database.pool())
                .await?;
            if phase == "POSTPROCESSING" {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if tokio::fs::try_exists(&fake_ffprobe_started).await? {
                break Ok::<(), std::io::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(
        scan_lock.available_permits(),
        1,
        "the shared scan lock should be released while ffprobe is still running"
    );

    let second_job_id = second_job.id.clone();
    let second_jobs = jobs.clone();
    let second_worker = tokio::spawn(async move {
        second_jobs
            .run_to_completion(&second_job_id, 100, None)
            .await
    });
    tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
                .bind(&second_job.id)
                .fetch_one(database.pool())
                .await?;
            if status != "PENDING" {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "another library did not start indexing during scan postprocessing; available scan permits={}",
                scan_lock.available_permits()
            ),
        )
    })??;

    let first_phase: String = sqlx::query_scalar("SELECT scan_phase FROM scan_jobs WHERE id = ?")
        .bind(&first_job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(first_phase, "POSTPROCESSING");

    second_worker.await??;
    first_worker.await??;
    let first_phase: String = sqlx::query_scalar("SELECT scan_phase FROM scan_jobs WHERE id = ?")
        .bind(&first_job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(first_phase, "IDLE");
    Ok(())
}

async fn advance_manifest_to_applying(
    database: &Database,
    jobs: &ScanJobService,
    job_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(
        "UPDATE scan_manifests
         SET workflow_version = 1, discovery_mode = 'PERSISTED'
         WHERE job_id = ?",
    )
    .bind(job_id)
    .execute(database.pool())
    .await?;
    for _ in 0..16 {
        let state: String = sqlx::query_scalar("SELECT state FROM scan_manifests WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(database.pool())
            .await?;
        if state == "APPLYING" {
            return Ok(());
        }
        let report = jobs.run_batch(job_id, 100).await?;
        if report.completed {
            return Err("manifest completed before entering APPLYING".into());
        }
    }
    Err("manifest did not enter APPLYING within the test batch bound".into())
}

#[cfg(unix)]
async fn finish_scan(
    jobs: &ScanJobService,
    job_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    jobs.run_to_completion(job_id, 100, None).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_observation_replaces_the_real_path_entry() -> Result<(), Box<dyn std::error::Error>>
{
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Some.Movie.2024");
    tokio::fs::create_dir_all(&movie_dir).await?;
    let real = movie_dir.join("Some.Movie.2024.mkv");
    tokio::fs::write(&real, b"movie").await?;
    symlink(&real, movie_dir.join("Organised.Movie.2024.mkv"))?;
    // Keep the job on the persisted manifest path instead of the lite path.
    for index in 0..4 {
        tokio::fs::write(root.join(format!("Filler.{index}.2024.mkv")), b"filler").await?;
    }
    let root = tokio::fs::canonicalize(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let stored: Vec<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT relative_path, is_symlink, resolved_path FROM filesystem_entries
         WHERE library_root_id = ? AND entry_kind = 'FILE' AND is_missing = 0
           AND relative_path LIKE 'Some.Movie.2024/%'
         ORDER BY relative_path",
    )
    .bind(root_record.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        stored.len(),
        1,
        "one file identity must keep one entry: {stored:?}"
    );
    assert!(
        stored[0].0.ends_with("Organised.Movie.2024.mkv"),
        "the link path is the one the user organised the library around: {stored:?}"
    );
    assert_eq!(stored[0].1, 1, "the entry must be marked as a link");
    assert!(
        stored[0]
            .2
            .as_deref()
            .is_some_and(|path| path.ends_with("Some.Movie.2024.mkv")),
        "the resolved target must be persisted: {stored:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn directory_link_pointing_at_the_root_does_not_loop()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(root.join("Titles")).await?;
    tokio::fs::write(root.join("Titles").join("Loop.Movie.2024.mkv"), b"movie").await?;
    // A link that points back at the root must be recognised as an already
    // walked identity instead of being re-entered forever.
    symlink(&root, root.join("Back"))?;
    let root = tokio::fs::canonicalize(&root).await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT relative_path FROM filesystem_entries
         WHERE library_root_id = ? AND entry_kind = 'FILE' AND is_missing = 0
         ORDER BY relative_path",
    )
    .bind(root_record.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        stored,
        vec!["Titles/Loop.Movie.2024.mkv".to_owned()],
        "the loop link must not duplicate the subtree"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn one_file_identity_keeps_one_source_across_directories()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(root.join("Shelved")).await?;
    tokio::fs::create_dir_all(root.join("Originals")).await?;
    let real = root.join("Originals").join("Shared.Movie.2024.mkv");
    tokio::fs::write(&real, b"movie").await?;
    // A second directory reaches the same bytes through a link, so the scan
    // observes one identity under two paths in different batches.
    symlink(&real, root.join("Shelved").join("Shared.Movie.2024.mkv"))?;
    let root = tokio::fs::canonicalize(&root).await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let sources: Vec<(String, i64)> = sqlx::query_as(
        "SELECT fe.relative_path, fe.is_symlink FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.device IS NOT NULL AND fe.relative_path LIKE '%Shared.Movie.2024.mkv'
           AND fe.is_missing = 0
         ORDER BY fe.relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        sources.len(),
        1,
        "one identity must settle as one source: {sources:?}"
    );
    assert!(
        sources[0].0.contains("Shelved"),
        "the link path must be the surviving one: {sources:?}"
    );
    assert_eq!(sources[0].1, 1);
    Ok(())
}

#[tokio::test]
async fn full_scan_manifest_updates_changed_strm_url_and_preserves_probe_and_chapters()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("STRM Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let active_strm = root.join("Active.Movie.2025.strm");
    let empty_strm = root.join("Empty.Movie.2025.strm");
    tokio::fs::write(&active_strm, "https://old.example.invalid/stream/v1.mkv\n").await?;
    tokio::fs::write(&empty_strm, "").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let active_source_id: String = sqlx::query_scalar(
        "SELECT ms.id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Active.Movie.2025.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    sqlx::query("UPDATE media_sources SET probe_status = 'READY' WHERE id = ?")
        .bind(&active_source_id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_chapters (
             id, media_source_id, start_position_ticks, name, marker_type,
             chapter_index, provider_id, confidence
         ) VALUES ('chap-active', ?, 0, 'Intro', 'INTRO_START', 0, 'test-provider', 1.0)",
    )
    .bind(&active_source_id)
    .execute(database.pool())
    .await?;

    // Rewrite both files with different lengths so the manifest scan enters the CHANGE path.
    tokio::fs::write(
        &active_strm,
        "https://new.example.invalid/stream/updated-v2-9876543210.mkv\n",
    )
    .await?;
    tokio::fs::write(
        &empty_strm,
        "https://new.example.invalid/stream/populated-from-empty.mkv\n",
    )
    .await?;

    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;

    let (active_url, active_kind, active_probe): (Option<String>, Option<String>, String) =
        sqlx::query_as(
            "SELECT external_url, strm_target_kind, probe_status
             FROM media_sources WHERE id = ?",
        )
        .bind(&active_source_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        active_url.as_deref(),
        Some("https://new.example.invalid/stream/updated-v2-9876543210.mkv")
    );
    assert_eq!(active_kind.as_deref(), Some("URL"));
    assert_eq!(
        active_probe, "READY",
        "updating a non-empty STRM URL during full manifest scan must preserve probe_status"
    );
    let chapter_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_chapters WHERE media_source_id = ?")
            .bind(&active_source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        chapter_count, 1,
        "updating a non-empty STRM URL during full manifest scan must preserve media_chapters"
    );

    let (empty_url, empty_kind, empty_probe): (Option<String>, Option<String>, String) =
        sqlx::query_as(
            "SELECT ms.external_url, ms.strm_target_kind, ms.probe_status
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.relative_path = 'Empty.Movie.2025.strm'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        empty_url.as_deref(),
        Some("https://new.example.invalid/stream/populated-from-empty.mkv")
    );
    assert_eq!(empty_kind.as_deref(), Some("URL"));
    assert_eq!(empty_probe, "NOT_CONFIGURED");
    Ok(())
}

#[tokio::test]
async fn full_scan_manifest_reconciles_strm_url_when_stat_matches_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("STRM Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    let strm_path = root.join("Stable.Stat.2025.strm");
    tokio::fs::write(
        &strm_path,
        "https://example.invalid/movies/current-disk.mkv\n",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let source_id: String = sqlx::query_scalar(
        "SELECT ms.id FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Stable.Stat.2025.strm'",
    )
    .fetch_one(database.pool())
    .await?;
    // Simulate a stale external_url in DB while (size, modified_at, device, inode) match disk
    // identically (e.g. same-length in-place edit with preserved mtime or prior rename/migration).
    sqlx::query(
        "UPDATE media_sources
         SET external_url = 'https://stale.example.invalid/old',
             probe_status = 'READY'
         WHERE id = ?",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_chapters (
             id, media_source_id, start_position_ticks, name, marker_type,
             chapter_index, provider_id, confidence
         ) VALUES ('chap-stable', ?, 0, 'Intro', 'INTRO_START', 0, 'test-provider', 1.0)",
    )
    .bind(&source_id)
    .execute(database.pool())
    .await?;

    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;

    let (reconciled_url, reconciled_kind, probe_status): (Option<String>, Option<String>, String) =
        sqlx::query_as(
            "SELECT external_url, strm_target_kind, probe_status
             FROM media_sources WHERE id = ?",
        )
        .bind(&source_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        reconciled_url.as_deref(),
        Some("https://example.invalid/movies/current-disk.mkv"),
        "full manifest scan must reconcile stale STRM external_url even when stat matches baseline"
    );
    assert_eq!(reconciled_kind.as_deref(), Some("URL"));
    assert_eq!(probe_status, "READY");
    let chapter_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_chapters WHERE media_source_id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(chapter_count, 1);

    // A subsequent full scan with matching disk content must not rewrite media_sources.
    sqlx::query(
        "CREATE TRIGGER fail_redundant_strm_source_update
         BEFORE UPDATE ON media_sources
         WHEN OLD.source_kind = 'STRM_URL'
         BEGIN SELECT RAISE(ABORT, 'redundant media_sources update for unchanged STRM'); END",
    )
    .execute(database.pool())
    .await?;
    let second_rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&second_rescan.id, 100, None).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn full_scan_manifest_indexes_and_updates_symlinked_strm_file()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Symlink STRM Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let targets = root.join("Targets");
    let shelf = root.join("Shelf");
    tokio::fs::create_dir_all(&targets).await?;
    tokio::fs::create_dir_all(&shelf).await?;
    let real_strm = targets.join("Linked.Film.2025.strm");
    tokio::fs::write(&real_strm, "https://old.example.invalid/linked/v1.mkv\n").await?;
    symlink(&real_strm, shelf.join("Linked.Film.2025.strm"))?;
    let root = tokio::fs::canonicalize(&root).await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    let initial_sources: Vec<(String, i64, Option<String>)> = sqlx::query_as(
        "SELECT fe.relative_path, fe.is_symlink, ms.external_url
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.is_missing = 0
         ORDER BY fe.relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        initial_sources,
        vec![(
            "Shelf/Linked.Film.2025.strm".to_owned(),
            1,
            Some("https://old.example.invalid/linked/v1.mkv".to_owned()),
        )]
    );

    tokio::fs::write(
        &real_strm,
        "https://new.example.invalid/linked/updated-v2.mkv\n",
    )
    .await?;
    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;

    let updated_url: Option<String> = sqlx::query_scalar(
        "SELECT ms.external_url
         FROM media_sources ms
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE fe.relative_path = 'Shelf/Linked.Film.2025.strm' AND fe.is_missing = 0",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        updated_url.as_deref(),
        Some("https://new.example.invalid/linked/updated-v2.mkv")
    );
    Ok(())
}
