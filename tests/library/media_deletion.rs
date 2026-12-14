use std::{fs, path::Path, sync::Arc};

use luxd::{
    application::{
        deletion::MediaDeleteService,
        libraries::LibraryService,
        scanner::{IncrementalScanChange, LibraryScanner, ScanJobService},
        watch::ChangeKind,
    },
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use tokio::sync::Barrier;

#[tokio::test]
async fn concurrent_media_deletions_leave_no_orphaned_file()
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
    fs::create_dir_all(&root)?;
    let media_file = root.join("Example.Movie.2024.mkv");
    let danmaku_file = root.join("Example.Movie.2024.xml");
    let mediainfo_file = root.join("Example.Movie.2024-mediainfo.json");
    let other_danmaku_file = root.join("Example.Movie.2024.Extended.xml");
    let other_mediainfo_file = root.join("Example.Movie.2024.Extended-mediainfo.json");
    fs::write(&media_file, b"fixture")?;
    fs::write(&danmaku_file, b"<i></i>")?;
    fs::write(&mediainfo_file, b"{}")?;
    fs::write(&other_danmaku_file, b"<i>keep</i>")?;
    fs::write(&other_mediainfo_file, b"{\"keep\":true}")?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;

    let (item_id, source_id): (String, String) = sqlx::query_as(
        "SELECT mi.id, ms.id FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'MOVIE' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    let deletion = MediaDeleteService::new(database.clone());
    let start = Arc::new(Barrier::new(3));
    let [first_request, second_request] = [(), ()].map(|_| {
        let deletion = deletion.clone();
        let start = Arc::clone(&start);
        let item_id = item_id.clone();
        let source_id = source_id.clone();
        tokio::spawn(async move {
            start.wait().await;
            deletion.delete(&item_id, Some(&source_id)).await
        })
    });
    start.wait().await;
    let first = first_request.await?;
    let second = second_request.await?;

    assert_ne!(first.is_ok(), second.is_ok());
    let remaining_sources: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_sources WHERE id = ?")
            .bind(source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_sources, 0);
    assert!(!media_file.exists());
    assert!(!danmaku_file.exists());
    assert!(!mediainfo_file.exists());
    assert_eq!(fs::read(&other_danmaku_file)?, b"<i>keep</i>");
    assert_eq!(fs::read(&other_mediainfo_file)?, b"{\"keep\":true}");
    assert_no_staged_deletion_files(&root)?;
    Ok(())
}

#[tokio::test]
async fn deletion_cleans_sidecars_after_the_media_file_was_removed()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    fs::create_dir_all(&root)?;
    let media_file = root.join("Example.Movie.2024.strm");
    fs::write(&media_file, b"https://media.example.test/video.mkv\n")?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let (item_id, source_id): (String, String) = sqlx::query_as(
        "SELECT mi.id, ms.id FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'MOVIE' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let sidecars = [
        "Example.Movie.2024.nfo",
        "Example.Movie.2024.zh.srt",
        "Example.Movie.2024.xml",
        "Example.Movie.2024-mediainfo.json",
    ];
    for sidecar in sidecars {
        fs::write(root.join(sidecar), b"sidecar fixture")?;
    }
    fs::remove_file(&media_file)?;

    let report = MediaDeleteService::new(database.clone())
        .delete(&item_id, Some(&source_id))
        .await?;

    assert_eq!(report.deleted_file_count, sidecars.len());
    for sidecar in sidecars {
        assert!(!root.join(sidecar).exists(), "{sidecar} was left behind");
    }
    let remaining_sources: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_sources WHERE id = ?")
            .bind(&source_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining_sources, 0);
    assert_no_staged_deletion_files(&root)?;
    Ok(())
}

fn assert_no_staged_deletion_files(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        assert!(!name.to_string_lossy().starts_with(".lux-delete-"));
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn deleting_a_link_removes_the_link_and_keeps_the_target()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    fs::create_dir_all(root.join("Titles"))?;
    let target = root.join("Titles").join("Example.Movie.2024.mkv");
    fs::write(&target, b"fixture")?;
    let link = root.join("Titles").join("Organised.Movie.2024.mkv");
    symlink(&target, &link)?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;

    let (item_id, source_id): (String, String) = sqlx::query_as(
        "SELECT mi.id, ms.id FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         WHERE mi.library_id = ? AND fe.relative_path LIKE '%Organised.Movie.2024.mkv' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    MediaDeleteService::new(database.clone())
        .delete(&item_id, Some(&source_id))
        .await?;

    assert!(
        fs::symlink_metadata(&link).is_err(),
        "the link itself must be removed"
    );
    assert_eq!(
        fs::read(&target)?,
        b"fixture",
        "the link target must survive the deletion"
    );
    Ok(())
}

#[tokio::test]
async fn deleted_series_strm_is_reindexed_by_incremental_and_full_scan_after_regeneration()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let season_dir = root.join("Test Show").join("Season 1");
    fs::create_dir_all(&season_dir)?;
    let ep1 = season_dir.join("Test.Show.S01E01.strm");
    let ep2 = season_dir.join("Test.Show.S01E02.strm");
    fs::write(&ep1, b"https://cdn.example.test/show/s01e01-v1.mkv\n")?;
    fs::write(&ep2, b"https://cdn.example.test/show/s01e02-v1.mkv\n")?;
    let stored_root = libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial_job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial_job.id, 100, None).await?;

    let series_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'SERIES' AND removed_at IS NULL LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    // Deleting the series removes both .strm files and clears their filesystem_entries rows.
    MediaDeleteService::new(database.clone())
        .delete(&series_id, None)
        .await?;
    assert!(!ep1.exists());
    assert!(!ep2.exists());
    let remaining_entries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path LIKE '%.strm'",
    )
    .bind(stored_root.root.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        remaining_entries, 0,
        "deleting media sources must also delete their filesystem_entries rows"
    );

    // 1) Regenerate S01E01 at the exact same path and re-index via realtime incremental scan.
    fs::write(&ep1, b"https://cdn.example.test/show/s01e01-v2.mkv\n")?;
    let incremental = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![IncrementalScanChange {
                root_id: stored_root.root.id.to_string(),
                relative_path: "Test Show/Season 1/Test.Show.S01E01.strm".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&incremental.id, 100, None).await?;

    let (restored_ep1_id, restored_url): (String, Option<String>) = sqlx::query_as(
        "SELECT mi.id, ms.external_url
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.episode_number = 1 AND mi.removed_at IS NULL
           AND mi.has_available_source = 1
         LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        restored_url.as_deref(),
        Some("https://cdn.example.test/show/s01e01-v2.mkv")
    );
    let visible_series_after_incremental: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE id = ? AND removed_at IS NULL",
    )
    .bind(&series_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(visible_series_after_incremental, 1);

    // 2) Delete S01E01 again, regenerate at the same path, and re-index via full manifest scan.
    MediaDeleteService::new(database.clone())
        .delete(&restored_ep1_id, None)
        .await?;
    assert!(!ep1.exists());
    fs::write(&ep1, b"https://cdn.example.test/show/s01e01-v3.mkv\n")?;
    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;

    let restored_url_after_full: Option<String> = sqlx::query_scalar(
        "SELECT ms.external_url
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.episode_number = 1 AND mi.removed_at IS NULL
           AND mi.has_available_source = 1
         LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        restored_url_after_full.as_deref(),
        Some("https://cdn.example.test/show/s01e01-v3.mkv")
    );
    Ok(())
}

#[tokio::test]
async fn orphaned_media_filesystem_entries_are_recovered_by_incremental_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let series_lib = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let movie_lib = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let series_root_dir = temp_dir.path().join("Shows");
    let movie_root_dir = temp_dir.path().join("Movies");
    fs::create_dir_all(series_root_dir.join("Orphan Show").join("Season 1"))?;
    fs::create_dir_all(&movie_root_dir)?;
    let ep_path = series_root_dir
        .join("Orphan Show")
        .join("Season 1")
        .join("Orphan.Show.S01E01.strm");
    let movie_path = movie_root_dir.join("Orphan.Movie.2024.strm");
    fs::write(&ep_path, b"https://cdn.example.test/orphan-ep.mkv\n")?;
    fs::write(&movie_path, b"https://cdn.example.test/orphan-movie.mkv\n")?;
    let series_root = libraries
        .add_root(
            series_lib.id,
            series_root_dir.to_str().ok_or("non-UTF-8 path")?,
        )
        .await?;
    let movie_root = libraries
        .add_root(
            movie_lib.id,
            movie_root_dir.to_str().ok_or("non-UTF-8 path")?,
        )
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let s_job = jobs.create_movie_scan_job(series_lib.id).await?;
    jobs.run_to_completion(&s_job.id, 100, None).await?;
    let m_job = jobs.create_movie_scan_job(movie_lib.id).await?;
    jobs.run_to_completion(&m_job.id, 100, None).await?;

    // Simulate the legacy deletion bug: media_sources removed and items marked removed_at,
    // while filesystem_entries rows were left behind.
    sqlx::query("DELETE FROM media_sources")
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE media_items SET removed_at = unixepoch()")
        .execute(database.pool())
        .await?;

    // Regenerate files at the exact same paths and trigger incremental scans.
    fs::write(&ep_path, b"https://cdn.example.test/orphan-ep-v2.mkv\n")?;
    fs::write(
        &movie_path,
        b"https://cdn.example.test/orphan-movie-v2.mkv\n",
    )?;
    let ep_inc = jobs
        .enqueue_incremental_changes(
            series_lib.id,
            vec![IncrementalScanChange {
                root_id: series_root.root.id.to_string(),
                relative_path: "Orphan Show/Season 1/Orphan.Show.S01E01.strm".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&ep_inc.id, 100, None).await?;

    let movie_inc = jobs
        .enqueue_incremental_changes(
            movie_lib.id,
            vec![IncrementalScanChange {
                root_id: movie_root.root.id.to_string(),
                relative_path: "Orphan.Movie.2024.strm".to_owned(),
                kind: ChangeKind::Create,
            }],
        )
        .await?;
    jobs.run_to_completion(&movie_inc.id, 100, None).await?;

    let restored_ep_url: Option<String> = sqlx::query_scalar(
        "SELECT ms.external_url
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.removed_at IS NULL AND mi.has_available_source = 1",
    )
    .bind(series_lib.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        restored_ep_url.as_deref(),
        Some("https://cdn.example.test/orphan-ep-v2.mkv")
    );

    let restored_movie_url: Option<String> = sqlx::query_scalar(
        "SELECT ms.external_url
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'MOVIE'
           AND mi.removed_at IS NULL AND mi.has_available_source = 1",
    )
    .bind(movie_lib.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        restored_movie_url.as_deref(),
        Some("https://cdn.example.test/orphan-movie-v2.mkv")
    );
    Ok(())
}

#[tokio::test]
async fn startup_repair_cleans_orphaned_media_entries_but_keeps_sidecars()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let season_dir = root.join("Legacy Show").join("Season 1");
    fs::create_dir_all(&season_dir)?;
    let ep_path = season_dir.join("Legacy.Show.S01E01.strm");
    let nfo_path = season_dir.join("Legacy.Show.S01E01.nfo");
    fs::write(&ep_path, b"https://cdn.example.test/legacy-v1.mkv\n")?;
    fs::write(
        &nfo_path,
        b"<episodedetails><title>Ep 1</title></episodedetails>",
    )?;
    let stored_root = libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 path")?)
        .await?;

    let jobs = ScanJobService::new(database.clone());
    let initial = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&initial.id, 100, None).await?;

    // Simulate legacy orphan left behind by an earlier deletion.
    sqlx::query("DELETE FROM media_sources")
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE media_items SET removed_at = unixepoch()")
        .execute(database.pool())
        .await?;

    let repaired = database
        .repair_orphaned_media_filesystem_entries(
            luxd::application::scanner::is_supported_media_file,
        )
        .await?;
    assert_eq!(repaired, 1);

    // Sidecar entry must remain untouched; orphaned media entry must be gone.
    let remaining_strm: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path LIKE '%.strm'",
    )
    .bind(stored_root.root.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_strm, 0);
    let remaining_nfo: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path LIKE '%.nfo'",
    )
    .bind(stored_root.root.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_nfo, 1);

    // Repair marker makes subsequent startups a no-op.
    assert_eq!(
        database
            .repair_orphaned_media_filesystem_entries(
                luxd::application::scanner::is_supported_media_file,
            )
            .await?,
        0
    );

    // Full manifest scan now re-ingests the regenerated .strm cleanly.
    fs::write(&ep_path, b"https://cdn.example.test/legacy-v2.mkv\n")?;
    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;
    let restored_url: Option<String> = sqlx::query_scalar(
        "SELECT ms.external_url
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.removed_at IS NULL AND mi.has_available_source = 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        restored_url.as_deref(),
        Some("https://cdn.example.test/legacy-v2.mkv")
    );
    Ok(())
}
