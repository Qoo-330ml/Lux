#![allow(unused_imports)]
use super::super::*;
use super::*;
use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
use crate::{
    application::{
        access::MediaAccessService,
        candidates::MetadataCandidateService,
        catalog::CatalogService,
        libraries::LibraryService,
        metadata::MetadataEnricher,
        scanner::{LibraryScanner, ScanJobService},
        setup::SetupService,
    },
    config::{Config, DatabaseBackend, DatabaseConfiguration, PostgresConnection},
    library::LibraryKind,
    storage::{
        ApplyUserPermissionPreset, CONTENT_RESTRICTION_INDEX_BATCH_LIMIT, ItemImageBatchInsert,
        ItemImageInsert, LocalNfoDefaultsRepair, MediaContentRestrictionIndexCandidate,
        MetadataAutoMatchPolicy, MetadataCapabilityResult, MetadataImageUnavailable,
        NewEmbyDirectPlaybackTicket, NewFilesystemEntry, NewInvitationUserAccount,
        NewItemMetadataCompletenessCheck, NewItemMetadataCompletenessResult, NewMailChallenge,
        NewMailOutboxMessage, NewMediaChapterMarker, NewMetadataCandidate,
        NewNotificationDestination, NewNotificationEvent, NewStoredUserPermissions,
        NewUserAccessBlacklistRule, NewUserActivityEvent, NewUserContentRestrictions,
        NewUserDeviceObservation, NewUserInvitation, NewUserRegistrationRequest,
        PlaybackAdmissionDecision, PlaybackAdmissionDenialReason, StoredUserActivityEvent,
        UserAccessBlacklistRuleMatchQuery, UserAccessBlacklistRulePageQuery,
        UserAccessBlacklistRuleScope, UserActivityEventQuery, UserContentRestrictionsCasResult,
        UserDevicePageQuery, UserEmailChangeCreateResult, UserEmailChangeVerifyResult,
        UserInvitationAcceptResult, UserInvitationCreateResult, UserInvitationResendResult,
        UserInvitationStatus, UserPermissionCopyGroups, UserPermissionCopyResult,
        UserPlaybackPolicy, UserRegistrationApproveResult, UserRegistrationCreateResult,
        UserRegistrationRejectResult, UserRegistrationResendResult, UserRegistrationStatus,
        UserRegistrationVerifyResult,
    },
};

#[tokio::test]
async fn scan_job_retry_diagnostics_cover_history_and_filter_before_pagination()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    assert_scan_job_retry_diagnostics(&database, temp.path()).await
}

#[tokio::test]
async fn incremental_strm_count_uses_exact_file_paths_and_preserves_directory_scopes() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("STRM count", LibraryKind::Movie, false)
        .await
        .expect("library");
    let media_root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&media_root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(
            library.id,
            media_root_path.to_str().expect("UTF-8 media root"),
        )
        .await
        .expect("library root")
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();

    for (entry_id, path) in [
        ("strm-count-nfo-entry", "Movie/Movie.nfo"),
        ("strm-count-video-entry", "Movie/Movie.strm"),
    ] {
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: entry_id,
                library_root_id: &root_id,
                relative_path: path,
                entry_kind: "FILE",
                size: 1,
                modified_at: 1,
                device: None,
                inode: None,
                fingerprint: b"fingerprint",
                last_seen_generation: "strm-count-generation",
            })
            .await
            .expect("filesystem entry");
    }
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('strm-count-item', ?, 'MOVIE', 'STRM Movie', 'strm-movie', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
         VALUES ('strm-count-source', 'strm-count-item', 'STRM_URL', 'strm-count-video-entry')",
    )
    .execute(database.pool())
    .await
    .expect("STRM media source");

    database
        .create_scan_job(
            "strm-count-nfo",
            &library_id,
            "INCREMENTAL_SCAN",
            "nfo",
            0,
            false,
        )
        .await
        .expect("NFO scan job");
    database
        .enqueue_incremental_scan_path("strm-count-nfo", &root_id, "Movie/Movie.nfo", "MODIFY")
        .await
        .expect("enqueue NFO scan path");
    sqlx::query("UPDATE scan_job_paths SET processed_at = 1 WHERE job_id = 'strm-count-nfo'")
        .execute(database.pool())
        .await
        .expect("mark NFO scan path processed");
    database.reset_query_count();
    assert_eq!(
        database
            .count_strm_media_sources_for_incremental_scan("strm-count-nfo")
            .await
            .expect("count NFO scan STRM sources"),
        0
    );
    assert_eq!(
        database.query_count(),
        2,
        "file-only scans use the narrow path"
    );
    sqlx::query("UPDATE scan_jobs SET status = 'COMPLETED' WHERE id = 'strm-count-nfo'")
        .execute(database.pool())
        .await
        .expect("complete NFO scan job");

    database
        .create_scan_job(
            "strm-count-strm",
            &library_id,
            "INCREMENTAL_SCAN",
            "strm",
            0,
            false,
        )
        .await
        .expect("STRM scan job");
    database
        .enqueue_incremental_scan_path("strm-count-strm", &root_id, "Movie/Movie.strm", "MODIFY")
        .await
        .expect("enqueue STRM scan path");
    sqlx::query("UPDATE scan_job_paths SET processed_at = 1 WHERE job_id = 'strm-count-strm'")
        .execute(database.pool())
        .await
        .expect("mark STRM scan path processed");
    database.reset_query_count();
    assert_eq!(
        database
            .count_strm_media_sources_for_incremental_scan("strm-count-strm")
            .await
            .expect("count STRM scan sources"),
        1
    );
    assert_eq!(
        database.query_count(),
        2,
        "STRM file scans use the narrow path"
    );
    sqlx::query("UPDATE scan_jobs SET status = 'COMPLETED' WHERE id = 'strm-count-strm'")
        .execute(database.pool())
        .await
        .expect("complete STRM scan job");

    database
        .create_scan_job(
            "strm-count-directory",
            &library_id,
            "INCREMENTAL_SCAN",
            "directory",
            0,
            false,
        )
        .await
        .expect("directory scan job");
    database
        .enqueue_incremental_scan_path("strm-count-directory", &root_id, ".", "MODIFY")
        .await
        .expect("enqueue directory scan path");
    sqlx::query("UPDATE scan_job_paths SET processed_at = 1 WHERE job_id = 'strm-count-directory'")
        .execute(database.pool())
        .await
        .expect("mark directory scan path processed");
    database.reset_query_count();
    assert_eq!(
        database
            .count_strm_media_sources_for_incremental_scan("strm-count-directory")
            .await
            .expect("count directory STRM sources"),
        1
    );
    assert_eq!(
        database.query_count(),
        2,
        "directory scans retain recursive counting"
    );

    database.close().await;
}

#[tokio::test]
async fn scan_job_metadata_target_selection_uses_one_query_without_a_local_source()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    database
        .query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('metadata-target-without-source', ?, 'MOVIE', 'Movie', 'movie', 'PENDING')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, change_kind, metadata_state
             ) VALUES (?, 'ITEM', 'metadata-target-without-source',
                       'metadata-target-without-source', 'NEW', 'PENDING')",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    let report = MetadataEnricher::new(database.clone())
        .enrich_scan_job_targets(&job.id, 32)
        .await?;

    assert_eq!(report.items_processed, 0);
    assert_eq!(
        database.query_count(),
        1,
        "pending state and the unavailable-source result should share one bounded page query"
    );
    Ok(())
}

#[tokio::test]
async fn local_metadata_completion_wait_state_uses_one_query_and_stops_for_cancelled_jobs()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    database
        .query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, change_kind, metadata_state
             ) VALUES (?, 'ITEM', 'completion-wait-target', 'completion-wait-target',
                       'NEW', 'PENDING')",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    assert_eq!(
        database
            .local_metadata_completion_wait_state(&job.id)
            .await?,
        (true, false)
    );
    assert_eq!(
        database.query_count(),
        1,
        "pending state and job cancellation must be observed by one storage query"
    );

    database.request_scan_job_cancel(&job.id).await?;
    assert_eq!(
        database
            .local_metadata_completion_wait_state(&job.id)
            .await?,
        (true, true)
    );
    assert_eq!(
        database
            .local_metadata_completion_wait_state("missing-completion-wait-job")
            .await?,
        (false, false)
    );

    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'DONE'
             WHERE job_id = ? AND target_id = 'completion-wait-target'",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .local_metadata_completion_wait_state(&job.id)
            .await?,
        (false, false)
    );
    Ok(())
}

#[tokio::test]
async fn scan_local_metadata_sources_batch_nested_series_directories() {
    const DIRECTORY_COUNT: usize = 205;
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Local metadata sources", LibraryKind::Series, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = LibraryService::new(database.clone())
        .add_root(library.id, root_path.to_str().expect("media root"))
        .await
        .expect("root");
    let root_id = root.root.id.to_string();
    let library_id = library.id.to_string();
    let mut poster_entry_ids = Vec::with_capacity(DIRECTORY_COUNT);
    for index in 0..DIRECTORY_COUNT {
        let series_id = format!("local-source-series-{index:03}");
        let season_id = format!("local-source-season-{index:03}");
        let episode_id = format!("local-source-episode-{index:03}");
        let poster_entry_id = format!("local-source-poster-entry-{index:03}");
        let episode_entry_id = format!("local-source-episode-entry-{index:03}");
        let directory = format!("Series {index:03}");
        sqlx::query(
            "INSERT INTO media_items
                 (id, library_id, item_type, title, sort_title, identification_status)
             VALUES (?, ?, 'SERIES', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&series_id)
        .bind(&library_id)
        .bind(&series_id)
        .bind(&series_id)
        .execute(database.pool())
        .await
        .expect("series");
        sqlx::query(
            "INSERT INTO media_items
                 (id, library_id, item_type, parent_id, series_id, season_number,
                  title, sort_title, identification_status)
             VALUES (?, ?, 'SEASON', ?, ?, 1, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&season_id)
        .bind(&library_id)
        .bind(&series_id)
        .bind(&series_id)
        .bind(&season_id)
        .bind(&season_id)
        .execute(database.pool())
        .await
        .expect("season");
        sqlx::query(
            "INSERT INTO media_items
                 (id, library_id, item_type, parent_id, series_id, season_number,
                  episode_number, title, sort_title, identification_status)
             VALUES (?, ?, 'EPISODE', ?, ?, 1, 1, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&episode_id)
        .bind(&library_id)
        .bind(&season_id)
        .bind(&series_id)
        .bind(&episode_id)
        .bind(&episode_id)
        .execute(database.pool())
        .await
        .expect("episode");
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: &poster_entry_id,
                library_root_id: &root_id,
                relative_path: &format!("{directory}/poster.jpg"),
                entry_kind: "FILE",
                size: 1,
                modified_at: 1,
                device: None,
                inode: None,
                fingerprint: b"poster",
                last_seen_generation: "generation",
            })
            .await
            .expect("poster entry");
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: &episode_entry_id,
                library_root_id: &root_id,
                relative_path: &format!("{directory}/Season 1/Episode.mkv"),
                entry_kind: "FILE",
                size: 1,
                modified_at: 1,
                device: None,
                inode: None,
                fingerprint: b"episode",
                last_seen_generation: "generation",
            })
            .await
            .expect("episode entry");
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
             VALUES (?, ?, 'LOCAL_FILE', ?, 1)",
        )
        .bind(format!("local-source-media-source-{index:03}"))
        .bind(&episode_id)
        .bind(&episode_entry_id)
        .execute(database.pool())
        .await
        .expect("episode source");
        poster_entry_ids.push(poster_entry_id);
    }

    database.reset_query_count();
    let sources = database
        .list_scan_local_metadata_sources(&poster_entry_ids)
        .await
        .expect("local metadata sources");
    assert_eq!(sources.len(), DIRECTORY_COUNT);
    assert_eq!(database.query_count(), 4);
}

#[tokio::test]
async fn manifest_unresolved_files_use_bounded_batch_writes()
-> Result<(), Box<dyn std::error::Error>> {
    const FILE_COUNT: usize = 205;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Manifest unresolved", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root = LibraryService::new(database.clone())
        .add_root(
            library.id,
            root_path.to_str().ok_or("non-UTF-8 media root")?,
        )
        .await?;
    let root_id = root.root.id.to_string();
    let mut files = Vec::with_capacity(FILE_COUNT);
    for index in 0..FILE_COUNT {
        let relative_path = format!("folder-{index}/video-{index}.mkv");
        let filesystem_entry_id = format!("unresolved-entry-{index}");
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: &filesystem_entry_id,
                library_root_id: &root_id,
                relative_path: &relative_path,
                entry_kind: "FILE",
                size: 1,
                modified_at: 1,
                device: None,
                inode: None,
                fingerprint: b"fixture",
                last_seen_generation: "generation",
            })
            .await?;
        files.push(NewScanManifestUnresolvedFile {
            item_id: format!("unresolved-item-{index}"),
            filesystem_entry_id,
            source_id: format!("unresolved-source-{index}"),
            relative_path,
            size: 1,
            modified_at: 1,
            inode: None,
            fingerprint: b"fixture".to_vec(),
            title: format!("Video {index}"),
            identity_key: format!("unresolved:{root_id}:video-{index}"),
            source_kind: "LOCAL_FILE".to_owned(),
            container: "mkv".to_owned(),
            external_url: None,
            strm_target_kind: None,
            home_video: false,
        });
    }

    let mut transaction = database.pool().begin().await?;
    database.reset_query_count();
    database
        .materialize_manifest_unresolved_files_after_filesystem_insert_in_transaction(
            &mut transaction,
            &library_id,
            &root_id,
            &files,
        )
        .await?;
    assert_eq!(database.query_count(), 12);
    transaction.commit().await?;

    let item_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'UNRESOLVED'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_sources WHERE source_kind = 'LOCAL_FILE'
         AND item_id IN (SELECT id FROM media_items WHERE library_id = ?)",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let parent_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items item
         JOIN media_items parent ON item.parent_id = parent.id
         WHERE item.library_id = ? AND item.item_type = 'UNRESOLVED'
           AND parent.item_type = 'FOLDER'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(item_count, FILE_COUNT as i64);
    assert_eq!(source_count, FILE_COUNT as i64);
    assert_eq!(parent_count, FILE_COUNT as i64);
    Ok(())
}

#[tokio::test]
async fn scan_job_metadata_page_preserves_kind_priority_and_item_order()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await?;
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root_path = root_path.to_str().ok_or("non-UTF8 test root")?;
    database
        .query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('metadata-page-root', ?, ?, ?, 1, 0)",
        )
        .bind(library.id.to_string())
        .bind(root_path)
        .bind(root_path)
        .execute(database.pool())
        .await?;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    database
        .query("UPDATE scan_jobs SET auto_metadata_match = 1 WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    for (item_id, item_type, parent_id, series_id, season_number) in [
        ("movie-z", "MOVIE", None, None, None),
        ("movie-a", "MOVIE", None, None, None),
        ("video-a", "VIDEO", None, None, None),
        ("series-a", "SERIES", None, None, None),
        (
            "season-a",
            "SEASON",
            Some("series-a"),
            Some("series-a"),
            Some(1_i64),
        ),
        (
            "episode-a",
            "EPISODE",
            Some("season-a"),
            Some("series-a"),
            Some(1_i64),
        ),
    ] {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     title, sort_title, identification_status
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(item_type)
            .bind(parent_id)
            .bind(series_id)
            .bind(season_number)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }
    for item_id in ["movie-z", "movie-a", "video-a", "episode-a"] {
        let entry_id = format!("entry-{item_id}");
        let source_id = format!("source-{item_id}");
        let relative_path = format!("{item_id}.mkv");
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES (?, 'metadata-page-root', ?, 'FILE', 1, 1, 'generation')",
            )
            .bind(&entry_id)
            .bind(&relative_path)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES (?, ?, 'LOCAL_FILE', ?, 1)",
            )
            .bind(&source_id)
            .bind(item_id)
            .bind(&entry_id)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO scan_job_targets (
                     job_id, target_type, target_id, item_id, change_kind, metadata_state
                 ) VALUES (?, 'ITEM', ?, ?, 'NEW', 'PENDING')",
            )
            .bind(&job.id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }
    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(&job.id, 1).await?;
    assert!(page.has_pending);
    assert_eq!(page.job_type.as_deref(), Some(job.job_type.as_str()));
    assert_eq!(page.job_status.as_deref(), Some(job.status.as_str()));
    assert!(page.auto_metadata_match);
    let StoredScanJobMetadataSources::Movies(movies) = page.sources else {
        return Err("movie targets should have priority over other media types".into());
    };
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].item_id, "movie-a");
    assert_eq!(database.query_count(), 1);

    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'DONE'
             WHERE job_id = ? AND target_id IN ('movie-a', 'movie-z')",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database
        .query("DELETE FROM media_sources WHERE item_id = 'movie-z'")
        .execute(database.pool())
        .await?;
    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'PENDING'
             WHERE job_id = ? AND target_id = 'movie-z'",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(&job.id, 8).await?;
    let StoredScanJobMetadataSources::HomeVideos(videos) = page.sources else {
        return Err("home video targets should follow movies".into());
    };
    assert_eq!(
        videos
            .iter()
            .map(|source| source.item_id.as_str())
            .collect::<Vec<_>>(),
        ["video-a"]
    );
    assert_eq!(database.query_count(), 1);

    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'DONE'
             WHERE job_id = ? AND target_id = 'video-a'",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(&job.id, 8).await?;
    let StoredScanJobMetadataSources::Episodes(episodes) = page.sources else {
        return Err("episode targets should follow home videos".into());
    };
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].episode_id, "episode-a");
    assert_eq!(episodes[0].series_id, "series-a");
    assert_eq!(database.query_count(), 1);

    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'DONE'
             WHERE job_id = ? AND target_id = 'episode-a'",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(&job.id, 8).await?;
    assert!(
        page.has_pending,
        "an unavailable movie source remains pending"
    );
    assert!(matches!(page.sources, StoredScanJobMetadataSources::None));
    assert_eq!(database.query_count(), 1);

    database
        .query(
            "UPDATE scan_job_targets SET metadata_state = 'FAILED'
             WHERE job_id = ? AND target_id = 'movie-z'",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(&job.id, 8).await?;
    assert!(!page.has_pending);
    assert!(matches!(page.sources, StoredScanJobMetadataSources::None));
    assert_eq!(database.query_count(), 1);

    database
        .query("UPDATE scan_jobs SET status = 'FAILED' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
             VALUES ('metadata-page-empty-job', ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let empty_job_page = database
        .load_scan_job_metadata_page("metadata-page-empty-job", 8)
        .await?;
    assert_eq!(
        empty_job_page.job_type.as_deref(),
        Some("RECONCILE_LIBRARY")
    );
    assert_eq!(empty_job_page.job_status.as_deref(), Some("RUNNING"));
    assert!(!empty_job_page.auto_metadata_match);
    assert!(!empty_job_page.has_pending);
    assert!(matches!(
        empty_job_page.sources,
        StoredScanJobMetadataSources::None
    ));
    assert_eq!(database.query_count(), 1);

    database.reset_query_count();
    let failed_job_page = database.load_scan_job_metadata_page(&job.id, 8).await?;
    assert_eq!(
        failed_job_page.job_type.as_deref(),
        Some(job.job_type.as_str())
    );
    assert_eq!(failed_job_page.job_status.as_deref(), Some("FAILED"));
    assert_eq!(database.query_count(), 1);

    database.reset_query_count();
    let missing_job_page = database
        .load_scan_job_metadata_page("metadata-page-job-does-not-exist", 8)
        .await?;
    assert_eq!(missing_job_page.job_type, None);
    assert_eq!(missing_job_page.job_status, None);
    assert!(!missing_job_page.auto_metadata_match);
    assert!(!missing_job_page.has_pending);
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn scan_manifest_postprocessing_state_loads_roots_in_one_query()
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
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root_path = root_path.to_str().ok_or("non-UTF8 test root")?;
    database
        .query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('manifest-state-root', ?, ?, ?, 1, 0)",
        )
        .bind(library.id.to_string())
        .bind(root_path)
        .bind(root_path)
        .execute(database.pool())
        .await?;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    database
        .query(
            "UPDATE scan_manifests SET state = 'POSTPROCESSING', workflow_version = 3,
                 discovery_format_version = 3, discovery_mode = 'LITE'
             WHERE job_id = ?",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_manifest_roots (
                 manifest_id, library_root_id, state, postprocessing_target_stage
             ) VALUES (?, 'manifest-state-root', 'COMPLETE', 'NEW')
             ON CONFLICT(manifest_id, library_root_id) DO UPDATE SET
                 state = 'COMPLETE', postprocessing_target_stage = 'NEW'",
        )
        .bind(&manifest_id)
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_manifest_entries (
                 manifest_id, library_root_id, relative_path, observation_sequence,
                 entry_kind, size, modified_at, device, inode
             ) VALUES (?, 'manifest-state-root', '', 1,
                       'DIRECTORY', 0, 1, 11, 22)
             ON CONFLICT(manifest_id, library_root_id, relative_path, observation_sequence)
             DO UPDATE SET device = 11, inode = 22",
        )
        .bind(&manifest_id)
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, last_seen_change_kind
             ) VALUES ('manifest-positive-entry', 'manifest-state-root', 'movie.mkv',
                       'FILE', 1, 1, ?, 'NEW')",
        )
        .bind(&job.generation)
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    let state = database
        .get_scan_manifest_postprocessing_state_by_job(&job.id)
        .await?
        .ok_or("scan manifest state should be present")?;
    assert_eq!(state.manifest_id, manifest_id);
    assert_eq!(state.workflow_version, 3);
    assert_eq!(state.discovery_format_version, 3);
    assert_eq!(state.roots.len(), 1);
    assert_eq!(state.roots[0].expected_device, Some(11));
    assert_eq!(state.roots[0].expected_inode, Some(22));
    assert!(state.roots[0].has_positive_rows);
    assert!(state.roots[0].has_stage_rows);
    assert_eq!(database.query_count(), 1);

    database.reset_query_count();
    assert!(
        database
            .get_scan_manifest_postprocessing_state_by_job("missing-manifest-job")
            .await?
            .is_none()
    );
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn thumbnail_scraper_retry_claims_use_one_bounded_update() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('retry-lib', 'Retries', 'MOVIE')")
        .execute(database.pool())
        .await
        .expect("retry library");
    sqlx::query(
        "WITH RECURSIVE numbers(n) AS (
             SELECT 0 UNION ALL SELECT n + 1 FROM numbers WHERE n < 204
         )
         INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         )
         SELECT 'retry-item-' || printf('%03d', n), 'retry-lib', 'MOVIE',
                'Retry ' || n, 'retry ' || n, 'LOCAL_CONFIRMED'
         FROM numbers",
    )
    .execute(database.pool())
    .await
    .expect("retry items");
    for index in 0..205 {
        assert!(
            database
                .ensure_thumbnail_scraper_retry(&format!("retry-item-{index:03}"), 1, 10)
                .await
                .expect("seed retry")
        );
    }

    database.reset_query_count();
    let claimed = database
        .claim_due_thumbnail_scraper_retries(10, 20, 128)
        .await
        .expect("claim retries");
    assert_eq!(claimed.len(), 100);
    assert_eq!(database.query_count(), 2);
    assert!(
        claimed
            .windows(2)
            .all(|pair| pair[0].item_id < pair[1].item_id)
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thumbnail_scraper_retries WHERE status = 'PENDING'",
    )
    .fetch_one(database.pool())
    .await
    .expect("pending retries");
    assert_eq!(pending, 105);
    let claimed_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thumbnail_scraper_retries
         WHERE status = 'RUNNING' AND claimed_until = 20 AND updated_at = 10",
    )
    .fetch_one(database.pool())
    .await
    .expect("claim lease");
    assert_eq!(claimed_count, 100);
    let remaining = database
        .claim_due_thumbnail_scraper_retries(19, 30, 100)
        .await
        .expect("claim other pending retries");
    assert_eq!(remaining.len(), 100);
    assert_eq!(remaining[0].item_id, "retry-item-100");
    assert_eq!(
        database
            .claim_due_thumbnail_scraper_retries(19, 30, 100)
            .await
            .expect("claim tail")
            .len(),
        5
    );
    database.reset_query_count();
    assert!(
        database
            .claim_due_thumbnail_scraper_retries(19, 30, 100)
            .await
            .expect("no early reclaim")
            .is_empty()
    );
    assert_eq!(database.query_count(), 1);
    database.reset_query_count();
    let reclaimed = database
        .claim_due_thumbnail_scraper_retries(20, 40, 100)
        .await
        .expect("reclaim expired lease");
    assert_eq!(reclaimed.len(), 100);
    assert_eq!(database.query_count(), 2);
    assert_eq!(reclaimed[0].item_id, "retry-item-000");
    assert!(reclaimed.iter().all(|retry| retry.status == "RUNNING"
        && retry.attempt_count == 1
        && retry.first_attempt_at == 1
        && retry.next_retry_at == Some(10)));
}

#[tokio::test]
async fn scan_local_metadata_backfill_roots_register_in_one_query()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Backfill roots", LibraryKind::Movie, false)
        .await?;

    database.reset_query_count();
    assert_eq!(
        database.ensure_scan_local_metadata_backfill_roots().await?,
        0
    );
    assert_eq!(
        database.query_count(),
        1,
        "an empty root list uses one query"
    );

    for index in 0..4 {
        let root_path = temp_dir.path().join(format!("root-{index}"));
        std::fs::create_dir_all(&root_path)?;
        libraries
            .add_root(library.id, root_path.to_str().ok_or("non-UTF-8 root path")?)
            .await?;
    }

    database.reset_query_count();
    assert_eq!(
        database.ensure_scan_local_metadata_backfill_roots().await?,
        4
    );
    assert_eq!(database.query_count(), 1, "four roots use one query");
    let row_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_local_metadata_backfills")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(row_count, 4);

    database.reset_query_count();
    assert_eq!(
        database.ensure_scan_local_metadata_backfill_roots().await?,
        0
    );
    assert_eq!(
        database.query_count(),
        1,
        "idempotent registration uses one query"
    );
    Ok(())
}

#[tokio::test]
async fn progressive_scan_metadata_dispatch_is_atomic_and_deduplicated() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    for directory in [
        "First Movie (2025)",
        "Second Movie (2025)",
        "Third Movie (2025)",
        "Replay Movie (2025)",
    ] {
        let movie_dir = media_root.join(directory);
        tokio::fs::create_dir_all(&movie_dir)
            .await
            .expect("movie directory");
        let filename = directory.replace(' ', ".");
        tokio::fs::write(movie_dir.join(format!("{filename}.mkv")), b"video")
            .await
            .expect("movie file");
    }
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Progressive dispatch", LibraryKind::Movie, false)
        .await
        .expect("library");
    libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("index movies");
    let item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await
        .expect("indexed movies");
    assert_eq!(item_ids.len(), 4);
    let library_id = library.id.to_string();

    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await
        .expect("disable scan auto-match");
    let poster_fingerprints = [
        b"poster-v1".to_vec(),
        b"poster-v2".to_vec(),
        b"poster-v3".to_vec(),
        b"poster-v4".to_vec(),
    ];
    let mut poster_results = Vec::new();
    for (item_id, fingerprint) in item_ids.iter().zip(&poster_fingerprints) {
        assert!(
            database
                .prepare_item_metadata_completeness_check(item_id, "POSTER", fingerprint)
                .await
                .expect("prepare poster")
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(item_id, "POSTER", fingerprint)
                .await
                .expect("claim poster")
        );
        poster_results.push(NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: fingerprint,
            is_missing: true,
            checked_at: 10,
        });
    }
    let disabled = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &poster_results, &item_ids)
        .await
        .expect("persist missing posters while auto-match is disabled");
    assert_eq!(disabled.updated_count, 4);
    assert!(disabled.scheduled_job_ids.is_empty());
    for item_id in &item_ids {
        let completeness = database
            .find_item_metadata_completeness(item_id, "POSTER")
            .await
            .expect("read disabled missing poster")
            .expect("poster completeness");
        assert_eq!(completeness.local_state, "READY");
        assert_eq!(completeness.is_missing, Some(true));
    }

    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await
        .expect("enable scan auto-match");

    let incremental_disabled_fingerprint = b"incremental-disabled";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &item_ids[0],
                "EXTERNAL_IDS",
                incremental_disabled_fingerprint,
            )
            .await
            .expect("prepare disabled incremental capability")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                &item_ids[0],
                "EXTERNAL_IDS",
                incremental_disabled_fingerprint,
            )
            .await
            .expect("claim disabled incremental capability")
    );
    let incremental_disabled_result = [NewItemMetadataCompletenessResult {
        item_id: &item_ids[0],
        capability: "EXTERNAL_IDS",
        input_fingerprint: incremental_disabled_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let incremental_disabled = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &incremental_disabled_result,
            std::slice::from_ref(&item_ids[0]),
            MetadataAutoMatchPolicy::Disabled,
        )
        .await
        .expect("incremental job policy overrides enabled full-scan policy");
    assert_eq!(incremental_disabled.updated_count, 1);
    assert!(incremental_disabled.scheduled_job_ids.is_empty());

    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await
        .expect("disable full-scan policy");
    let incremental_enabled_fingerprint = b"incremental-enabled";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &item_ids[2],
                "TRAILERS",
                incremental_enabled_fingerprint,
            )
            .await
            .expect("prepare enabled incremental capability")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                &item_ids[2],
                "TRAILERS",
                incremental_enabled_fingerprint,
            )
            .await
            .expect("claim enabled incremental capability")
    );
    let incremental_enabled_result = [NewItemMetadataCompletenessResult {
        item_id: &item_ids[2],
        capability: "TRAILERS",
        input_fingerprint: incremental_enabled_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    database.reset_query_count();
    let incremental_enabled = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &incremental_enabled_result,
            std::slice::from_ref(&item_ids[2]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("incremental job policy can enable auto-match for its sources");
    assert_eq!(incremental_enabled.scheduled_job_ids.len(), 1);
    assert_eq!(
        database.query_count(),
        8,
        "completeness confirmation, legacy+snapshot missing lookup, and fill-missing enqueue should stay bounded"
    );

    let replay_fingerprint = b"replay-without-new-result";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_ids[3], "POSTER", replay_fingerprint,)
            .await
            .expect("prepare replay poster")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_ids[3], "POSTER", replay_fingerprint,)
            .await
            .expect("claim replay poster")
    );
    let replay_result = [NewItemMetadataCompletenessResult {
        item_id: &item_ids[3],
        capability: "POSTER",
        input_fingerprint: replay_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let policy_disabled = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &replay_result,
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Disabled,
        )
        .await
        .expect("persist missing without scheduling when the call disables auto-match");
    assert_eq!(policy_disabled.updated_count, 1);
    assert!(policy_disabled.scheduled_job_ids.is_empty());
    let replayed_without_new_result = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("schedule an already-confirmed missing poster after policy changes");
    assert_eq!(replayed_without_new_result.updated_count, 0);
    assert_eq!(replayed_without_new_result.scheduled_job_ids.len(), 1);
    let replayed_active_job = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("deduplicate replay against the active fill-missing job");
    assert!(replayed_active_job.scheduled_job_ids.is_empty());

    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'DEFERRED', updated_at = unixepoch()
         WHERE id IN (
             SELECT job_id FROM metadata_reidentify_job_items WHERE item_id = ?
         ) AND mode = 'FILL_MISSING'",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("defer the existing fill-missing job");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE'
         WHERE item_id = ? AND job_id IN (
             SELECT id FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'
         )",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("record provider-unavailable item result");
    let replayed_deferred_job = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("deduplicate replay against the deferred fill-missing job");
    assert!(replayed_deferred_job.scheduled_job_ids.is_empty());

    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await
        .expect("restore full-scan policy");
    let explicit_job_id = "manual-fill-missing";
    database
        .create_metadata_reidentify_job(explicit_job_id, &[item_ids[0].clone()], "FILL_MISSING")
        .await
        .expect("create active manual fill-missing job");

    let backdrop_fingerprints = [
        b"backdrop-v1".to_vec(),
        b"backdrop-v2".to_vec(),
        b"backdrop-v3".to_vec(),
        b"backdrop-v4".to_vec(),
    ];
    let mut backdrop_results = Vec::new();
    for (item_id, fingerprint) in item_ids.iter().zip(&backdrop_fingerprints) {
        assert!(
            database
                .prepare_item_metadata_completeness_check(item_id, "BACKDROP", fingerprint)
                .await
                .expect("prepare backdrop")
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(item_id, "BACKDROP", fingerprint)
                .await
                .expect("claim backdrop")
        );
        backdrop_results.push(NewItemMetadataCompletenessResult {
            item_id,
            capability: "BACKDROP",
            input_fingerprint: fingerprint,
            is_missing: true,
            checked_at: 11,
        });
    }

    sqlx::query(
        "CREATE TRIGGER reject_fill_missing_job
         BEFORE INSERT ON metadata_reidentify_job_items
         WHEN EXISTS (
             SELECT 1 FROM metadata_reidentify_jobs
             WHERE id = NEW.job_id AND mode = 'FILL_MISSING'
         )
         BEGIN SELECT RAISE(ABORT, 'injected fill-missing job failure'); END",
    )
    .execute(database.pool())
    .await
    .expect("install rollback trigger");
    assert!(
        database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library_id,
                &backdrop_results,
                &item_ids,
            )
            .await
            .is_err()
    );
    sqlx::query("DROP TRIGGER reject_fill_missing_job")
        .execute(database.pool())
        .await
        .expect("remove rollback trigger");
    for item_id in &item_ids {
        let completeness = database
            .find_item_metadata_completeness(item_id, "BACKDROP")
            .await
            .expect("read rolled-back completeness")
            .expect("backdrop completeness");
        assert_eq!(completeness.local_state, "RUNNING");
        assert_eq!(completeness.is_missing, None);
    }

    let scheduled = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &backdrop_results, &item_ids)
        .await
        .expect("atomically persist and schedule missing backdrops");
    assert_eq!(scheduled.updated_count, 4);
    assert_eq!(scheduled.scheduled_job_ids.len(), 1);
    let scheduled_job_id = &scheduled.scheduled_job_ids[0];
    let job: (String, String, i64, String) = database
        .query_as(
            "SELECT mode, status, total_count, job_scope
             FROM metadata_reidentify_jobs WHERE id = ?",
        )
        .bind(scheduled_job_id)
        .fetch_one(database.pool())
        .await
        .expect("scheduled fill-missing job");
    assert_eq!(
        job,
        (
            "FILL_MISSING".to_owned(),
            "QUEUED".to_owned(),
            3,
            "ITEMS".to_owned()
        )
    );
    let scheduled_items: Vec<String> = database
        .query_scalar(
            "SELECT item_id FROM metadata_reidentify_job_items WHERE job_id = ? ORDER BY item_id",
        )
        .bind(scheduled_job_id)
        .fetch_all(database.pool())
        .await
        .expect("scheduled item page");
    assert_eq!(scheduled_items, item_ids[1..].to_vec());

    let queued_merge_fingerprint = b"queued-merge-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &item_ids[0],
                "STILL",
                queued_merge_fingerprint,
            )
            .await
            .expect("prepare queued merge check")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                &item_ids[0],
                "STILL",
                queued_merge_fingerprint,
            )
            .await
            .expect("claim queued merge check")
    );
    let queued_merge_result = [NewItemMetadataCompletenessResult {
        item_id: &item_ids[0],
        capability: "STILL",
        input_fingerprint: queued_merge_fingerprint,
        is_missing: true,
        checked_at: 11,
    }];
    let explicit_item_auto_replay = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &queued_merge_result,
            &[item_ids[0].clone()],
        )
        .await
        .expect("skip an item already owned by an explicit job");
    assert!(explicit_item_auto_replay.scheduled_job_ids.is_empty());
    assert_eq!(
        database
            .query_scalar::<i64>("SELECT total_count FROM metadata_reidentify_jobs WHERE id = ?",)
            .bind(scheduled_job_id)
            .fetch_one(database.pool())
            .await
            .expect("read merged queued job count"),
        3
    );
    let explicit_job_state: (String, i64) = database
        .query_as("SELECT dispatch_source, total_count FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(explicit_job_id)
        .fetch_one(database.pool())
        .await
        .expect("read explicit job state");
    assert_eq!(explicit_job_state, ("EXPLICIT".to_owned(), 1));

    let replayed = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &backdrop_results, &item_ids)
        .await
        .expect("replay the already completed local result");
    assert_eq!(replayed.updated_count, 0);
    assert!(replayed.scheduled_job_ids.is_empty());

    let still_fingerprints = [
        b"still-v1".to_vec(),
        b"still-v2".to_vec(),
        b"still-v3".to_vec(),
        b"still-v4".to_vec(),
    ];
    let duplicate_results = item_ids
        .iter()
        .zip(&still_fingerprints)
        .map(|(item_id, fingerprint)| NewItemMetadataCompletenessResult {
            item_id,
            capability: "STILL",
            input_fingerprint: fingerprint,
            is_missing: true,
            checked_at: 12,
        })
        .collect::<Vec<_>>();
    for result in &duplicate_results {
        assert!(
            database
                .prepare_item_metadata_completeness_check(
                    result.item_id,
                    result.capability,
                    result.input_fingerprint,
                )
                .await
                .expect("prepare still")
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(
                    result.item_id,
                    result.capability,
                    result.input_fingerprint,
                )
                .await
                .expect("claim still")
        );
    }
    let deduplicated = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &duplicate_results,
            &item_ids,
        )
        .await
        .expect("reuse active fill-missing jobs");
    assert_eq!(deduplicated.updated_count, 4);
    assert!(deduplicated.scheduled_job_ids.is_empty());
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'",
            )
            .fetch_one(database.pool())
            .await
            .expect("count fill-missing jobs"),
        3,
        "explicit and automatic jobs keep independent queue ownership"
    );
    let source_counts: Vec<(String, i64)> = database
        .query_as(
            "SELECT dispatch_source, COUNT(*) FROM metadata_reidentify_jobs
             WHERE mode = 'FILL_MISSING' GROUP BY dispatch_source ORDER BY dispatch_source",
        )
        .fetch_all(database.pool())
        .await
        .expect("count jobs by dispatch source");
    assert_eq!(
        source_counts,
        vec![("AUTOMATIC".to_owned(), 2), ("EXPLICIT".to_owned(), 1)]
    );

    let pagination_root_path = temp_dir.path().join("Pagination Movies");
    for index in 0..103 {
        let directory = format!("Pagination Movie {index:03} (2025)");
        let movie_dir = pagination_root_path.join(&directory);
        tokio::fs::create_dir_all(&movie_dir)
            .await
            .expect("pagination movie directory");
        tokio::fs::write(
            movie_dir.join(format!("Pagination.Movie.{index:03}.2025.mkv")),
            b"video",
        )
        .await
        .expect("pagination movie file");
    }
    let pagination_library = libraries
        .create_library("Progressive dispatch pagination", LibraryKind::Movie, false)
        .await
        .expect("pagination library");
    libraries
        .add_root(
            pagination_library.id,
            pagination_root_path.to_str().expect("pagination root"),
        )
        .await
        .expect("pagination library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(pagination_library.id)
        .await
        .expect("index pagination movies");
    let pagination_library_id = pagination_library.id.to_string();
    let pagination_item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await
        .expect("read pagination movies");
    assert_eq!(pagination_item_ids.len(), 103);
    let unsupported_item_id = &pagination_item_ids[0];
    let removed_item_id = &pagination_item_ids[1];
    database
        .query("UPDATE media_items SET item_type = 'FOLDER' WHERE id = ?")
        .bind(unsupported_item_id)
        .execute(database.pool())
        .await
        .expect("mark one item type as unsupported for automatic metadata jobs");
    database
        .query("UPDATE media_items SET removed_at = 1 WHERE id = ?")
        .bind(removed_item_id)
        .execute(database.pool())
        .await
        .expect("mark one item removed before metadata completion");
    let pagination_fingerprint = b"pagination-input-v1";
    let pagination_checks = pagination_item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessCheck {
            item_id,
            capability: "POSTER",
            input_fingerprint: pagination_fingerprint,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&pagination_checks)
            .await
            .expect("claim pagination completeness checks")
            .len(),
        103
    );
    let pagination_results = pagination_item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: pagination_fingerprint,
            is_missing: true,
            checked_at: 13,
        })
        .collect::<Vec<_>>();
    let pagination_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &pagination_library_id,
            &pagination_results,
            &pagination_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("enqueue pagination jobs");
    assert_eq!(pagination_dispatch.updated_count, 102);
    assert_eq!(pagination_dispatch.scheduled_job_ids.len(), 2);
    let pagination_job_counts: Vec<i64> = database
        .query_scalar(
            "SELECT total_count FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING' ORDER BY total_count DESC",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await
        .expect("read pagination job sizes");
    assert_eq!(pagination_job_counts, vec![100, 1]);
    let pagination_job_item_ids: Vec<String> = database
        .query_scalar(
            "SELECT job_items.item_id FROM metadata_reidentify_job_items job_items
             JOIN metadata_reidentify_jobs jobs ON jobs.id = job_items.job_id
             WHERE jobs.library_id = ? AND jobs.mode = 'FILL_MISSING'",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await
        .expect("read paginated job items");
    assert_eq!(pagination_job_item_ids.len(), 101);
    assert!(!pagination_job_item_ids.contains(unsupported_item_id));
    assert!(!pagination_job_item_ids.contains(removed_item_id));
    let removed_completeness = database
        .find_item_metadata_completeness(removed_item_id, "POSTER")
        .await
        .expect("read removed item completeness")
        .expect("removed item completeness row");
    assert_eq!(removed_completeness.local_state, "RUNNING");

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET error = 'METADATA_WRITE_FAILED'
         WHERE item_id = ? AND status = 'FAILED'
           AND job_id IN (
               SELECT id FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'
           )",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("set a non-provider deferred error");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED'
         WHERE item_id = ? AND status = 'PENDING'
           AND job_id IN (
               SELECT id FROM metadata_reidentify_jobs
               WHERE mode = 'FILL_MISSING' AND status = 'QUEUED'
           )",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("finish the changed snapshot job before testing deferred retry");
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'COMPLETED', processed_count = total_count
         WHERE mode = 'FILL_MISSING' AND status = 'QUEUED' AND id IN (
             SELECT job_id FROM metadata_reidentify_job_items WHERE item_id = ?
         )",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("close the queued snapshot job before testing deferred retry");
    let retried_non_provider_failure = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("allow retry after a non-provider failure");
    assert_eq!(retried_non_provider_failure.scheduled_job_ids.len(), 1);

    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'DEFERRED', updated_at = unixepoch() - 3601
         WHERE id IN (
             SELECT job_id FROM metadata_reidentify_job_items WHERE item_id = ?
         ) AND mode = 'FILL_MISSING'",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("age prior deferred fill-missing jobs");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE',
             automatic_retry_after = unixepoch() - 1
         WHERE item_id = ? AND job_id IN (
             SELECT id FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'
         )",
    )
    .bind(&item_ids[3])
    .execute(database.pool())
    .await
    .expect("restore provider failure after deferral window");
    let retried_expired_provider_failure = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&item_ids[3]),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("allow retry after deferred deduplication expires");
    assert_eq!(retried_expired_provider_failure.scheduled_job_ids.len(), 1);

    database.close().await;
}

#[tokio::test]
async fn metadata_job_list_skips_the_pending_aggregation_unless_requested() {
    let pool = metadata_job_page_pool().await;
    let database = metadata_job_page_database(pool);
    database.reset_query_count();
    // The candidate table does not exist yet: a default page that joined it would fail here.
    let jobs = database
        .list_metadata_reidentify_jobs(None, 0, 1, false)
        .await
        .expect("the default page must not read metadata_candidates");
    assert_eq!(database.query_count(), 1);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, "newer");
    assert_eq!(jobs[0].pending_count, None);

    let filtered = database
        .list_metadata_reidentify_jobs(Some("QUEUED"), 0, 10, false)
        .await
        .expect("the filtered page must not read metadata_candidates");
    assert_eq!(filtered.len(), 2);
    assert!(filtered.iter().all(|job| job.pending_count.is_none()));

    // The explicit request still aggregates, so it needs the candidate table.
    assert!(
        database
            .list_metadata_reidentify_jobs(None, 0, 1, true)
            .await
            .is_err(),
        "explicit pending requests must aggregate metadata_candidates"
    );

    metadata_job_page_candidates(database.pool()).await;
    let jobs = database
        .list_metadata_reidentify_jobs(None, 0, 1, true)
        .await
        .expect("explicit pending request");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, "newer");
    assert_eq!(jobs[0].pending_count, Some(1));
    database.close().await;
}

#[tokio::test]
async fn metadata_job_list_counts_only_pending_items_on_the_requested_page() {
    let pool = metadata_job_page_pool().await;
    metadata_job_page_candidates(&pool).await;
    let database = metadata_job_page_database(pool);
    database.reset_query_count();
    let jobs = database
        .list_metadata_reidentify_jobs(None, 0, 1, true)
        .await
        .expect("list metadata jobs");
    assert_eq!(database.query_count(), 1);

    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, "newer");
    assert_eq!(jobs[0].pending_count, Some(1));

    let plan = sqlx::query(
        "EXPLAIN QUERY PLAN
             WITH selected_jobs AS (
                 SELECT id
                 FROM metadata_reidentify_jobs
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1 OFFSET 0
             ), pending_counts AS (
                 SELECT job_items.job_id, COUNT(DISTINCT candidates.item_id) AS pending_count
                 FROM metadata_reidentify_job_items job_items
                 JOIN selected_jobs ON selected_jobs.id = job_items.job_id
                 JOIN metadata_candidates candidates
                   ON candidates.item_id = job_items.item_id
                  AND candidates.status = 'PENDING'
                 GROUP BY job_items.job_id
             )
             SELECT selected_jobs.id, pending_counts.pending_count
             FROM selected_jobs
             LEFT JOIN pending_counts ON pending_counts.job_id = selected_jobs.id",
    )
    .fetch_all(database.pool())
    .await
    .expect("explain metadata summary query");
    let plan_details = plan
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
    assert!(
        plan_details
            .iter()
            .any(|detail| detail
                .contains("USING COVERING INDEX idx_metadata_reidentify_items_status")),
        "metadata summary should seek selected job items by job_id: {plan_details:?}"
    );
    assert!(
        plan_details
            .iter()
            .any(|detail| detail.contains("USING COVERING INDEX idx_metadata_candidates_item")),
        "metadata summary should seek candidates by item_id: {plan_details:?}"
    );
    assert!(
        plan_details
            .iter()
            .all(|detail| !detail.contains("SCAN metadata_reidentify_job_items")),
        "metadata summary must not scan all job items: {plan_details:?}"
    );
    assert!(
        plan_details
            .iter()
            .all(|detail| !detail.contains("SCAN metadata_candidates")),
        "metadata summary must not scan all candidates: {plan_details:?}"
    );
    database.close().await;
}

#[tokio::test]
async fn restoring_a_person_manifest_batches_identity_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let identities = [
        ("tmdb", "57975"),
        ("douban", "1313123"),
        ("imdb", "nm0000001"),
        ("anilist", "42"),
    ];

    database.reset_query_count();
    database
        .restore_canonical_person("lux-000001", "华晨宇", &identities)
        .await
        .expect("restore person");

    assert_eq!(database.query_count(), 5);
    let identity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM person_identities WHERE person_id = 'lux-000001'")
            .fetch_one(database.pool())
            .await
            .expect("identity count");
    assert_eq!(identity_count, identities.len() as i64);
}

#[tokio::test]
async fn restoring_a_person_manifest_chunks_large_identity_sets() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let owned_identities = (0..205)
        .map(|index| ("tmdb".to_owned(), format!("id-{index}")))
        .collect::<Vec<_>>();
    let identities = owned_identities
        .iter()
        .map(|(provider, provider_id)| (provider.as_str(), provider_id.as_str()))
        .collect::<Vec<_>>();

    database.reset_query_count();
    database
        .restore_canonical_person("lux-000001", "Person", &identities)
        .await
        .expect("restore person with many identities");

    assert_eq!(database.query_count(), 9);
    let identity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM person_identities WHERE person_id = 'lux-000001'")
            .fetch_one(database.pool())
            .await
            .expect("identity count");
    assert_eq!(identity_count, owned_identities.len() as i64);
}

#[tokio::test]
async fn manifest_baseline_reads_reuse_bucketed_templates_without_extra_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Manifest baseline templates", LibraryKind::Movie, false)
        .await
        .expect("library");
    let first_root_path = temp_dir.path().join("first-media-root");
    let other_root_path = temp_dir.path().join("other-media-root");
    tokio::fs::create_dir_all(&first_root_path)
        .await
        .expect("first media root");
    tokio::fs::create_dir_all(&other_root_path)
        .await
        .expect("other media root");
    let library_service = LibraryService::new(database.clone());
    let first_root = library_service
        .add_root(
            library.id,
            first_root_path.to_str().expect("UTF-8 first media root"),
        )
        .await
        .expect("first library root")
        .root;
    let other_root = library_service
        .add_root(
            library.id,
            other_root_path.to_str().expect("UTF-8 other media root"),
        )
        .await
        .expect("other library root")
        .root;
    let first_root_id = first_root.id.to_string();
    let other_root_id = other_root.id.to_string();
    for (entry_id, root_id, path, size, fingerprint) in [
        (
            "manifest-baseline-first-root",
            first_root_id.as_str(),
            "same.mkv",
            17,
            b"first-fingerprint".as_slice(),
        ),
        (
            "manifest-baseline-last-root",
            first_root_id.as_str(),
            "last.mkv",
            23,
            b"last-fingerprint".as_slice(),
        ),
        (
            "manifest-baseline-other-root",
            other_root_id.as_str(),
            "same.mkv",
            99,
            b"other-fingerprint".as_slice(),
        ),
    ] {
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: entry_id,
                library_root_id: root_id,
                relative_path: path,
                entry_kind: "FILE",
                size,
                modified_at: size + 100,
                device: None,
                inode: None,
                fingerprint,
                last_seen_generation: "manifest-baseline-template-generation",
            })
            .await
            .expect("filesystem entry");
    }

    database.reset_query_count();
    let empty = database
        .list_scan_manifest_filesystem_baselines(&first_root_id, &[])
        .await
        .expect("empty baseline lookup");
    assert!(empty.is_empty());
    assert_eq!(database.query_count(), 0);
    assert_eq!(database.filesystem_path_templates.entry_count(), 0);

    database.reset_query_count();
    let one_path = database
        .list_scan_manifest_filesystem_baselines(&first_root_id, &["same.mkv".to_owned()])
        .await
        .expect("one path baseline lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 1);
    assert_eq!(one_path.len(), 1);
    assert_eq!(one_path["same.mkv"].id, "manifest-baseline-first-root");
    assert_eq!(one_path["same.mkv"].size, 17);
    assert_eq!(one_path["same.mkv"].modified_at, 117);
    assert_eq!(
        one_path["same.mkv"].fingerprint.as_deref(),
        Some(b"first-fingerprint".as_slice())
    );

    database.reset_query_count();
    let three_paths = database
        .list_scan_manifest_filesystem_baselines(
            &first_root_id,
            &[
                "same.mkv".to_owned(),
                "same.mkv".to_owned(),
                "missing.mkv".to_owned(),
            ],
        )
        .await
        .expect("duplicate and missing path lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 2);
    assert_eq!(three_paths.len(), 1);
    assert_eq!(three_paths["same.mkv"].id, "manifest-baseline-first-root");

    database.reset_query_count();
    let four_paths = database
        .list_scan_manifest_filesystem_baselines(
            &first_root_id,
            &[
                "same.mkv".to_owned(),
                "last.mkv".to_owned(),
                "missing-one.mkv".to_owned(),
                "missing-two.mkv".to_owned(),
            ],
        )
        .await
        .expect("full four-path bucket lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 2);
    assert_eq!(four_paths.len(), 2);

    database.reset_query_count();
    let other_root_entry = database
        .list_scan_manifest_filesystem_baselines(&other_root_id, &["same.mkv".to_owned()])
        .await
        .expect("same relative path in another root");
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        other_root_entry["same.mkv"].id,
        "manifest-baseline-other-root"
    );

    let paths_with_matches_at = |count: usize, first: usize, last: usize| {
        let mut paths = (0..count)
            .map(|index| format!("missing-{index}.mkv"))
            .collect::<Vec<_>>();
        paths[first] = "same.mkv".to_owned();
        paths[last] = "last.mkv".to_owned();
        paths
    };

    for (count, first, last, expected_shapes) in
        [(256, 0, 255, 3), (257, 0, 256, 4), (2_900, 0, 2_899, 5)]
    {
        database.reset_query_count();
        let paths = paths_with_matches_at(count, first, last);
        let baselines = database
            .list_scan_manifest_filesystem_baselines(&first_root_id, &paths)
            .await
            .expect("manifest baseline bucket boundary lookup");
        assert_eq!(database.query_count(), 1, "path_count={count}");
        assert_eq!(
            database.filesystem_path_templates.entry_count(),
            expected_shapes,
            "path_count={count}"
        );
        assert_eq!(baselines.len(), 2, "path_count={count}");
    }

    for (count, expected_queries) in [(2_901, 2), (5_801, 3)] {
        database.reset_query_count();
        let paths = paths_with_matches_at(count, 0, count - 1);
        let baselines = database
            .list_scan_manifest_filesystem_baselines(&first_root_id, &paths)
            .await
            .expect("manifest baseline cross-chunk lookup");
        assert_eq!(
            database.query_count(),
            expected_queries,
            "path_count={count}"
        );
        assert_eq!(baselines.len(), 2, "path_count={count}");
        assert_eq!(
            baselines["same.mkv"].id, "manifest-baseline-first-root",
            "path_count={count}"
        );
        assert_eq!(
            baselines["last.mkv"].id, "manifest-baseline-last-root",
            "path_count={count}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn movie_batch_insert_updates_strm_poster_fallbacks_as_a_set() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root")
        .root;
    let files = [
        NewMovieFile {
            filesystem_entry_id: "strm-entry-1".to_owned(),
            source_id: "strm-source-1".to_owned(),
            relative_path: "First.Remote.2024.strm".to_owned(),
            size: 1,
            modified_at: 1,
            device: None,
            inode: None,
            fingerprint: vec![1],
            title: "First Remote".to_owned(),
            sort_title: "first remote".to_owned(),
            original_title: "First Remote".to_owned(),
            production_year: Some(2024),
            provider_ids_json: None,
            source_kind: "STRM_URL".to_owned(),
            strm_target_kind: Some("URL".to_owned()),
            edition_name: None,
            quality_label: None,
            container: "strm".to_owned(),
            external_url: Some("https://example.invalid/first".to_owned()),
        },
        NewMovieFile {
            filesystem_entry_id: "strm-entry-2".to_owned(),
            source_id: "strm-source-2".to_owned(),
            relative_path: "Second.Remote.2025.strm".to_owned(),
            size: 1,
            modified_at: 2,
            device: None,
            inode: None,
            fingerprint: vec![2],
            title: "Second Remote".to_owned(),
            sort_title: "second remote".to_owned(),
            original_title: "Second Remote".to_owned(),
            production_year: Some(2025),
            provider_ids_json: None,
            source_kind: "STRM_URL".to_owned(),
            strm_target_kind: Some("URL".to_owned()),
            edition_name: None,
            quality_label: None,
            container: "strm".to_owned(),
            external_url: Some("https://example.invalid/second".to_owned()),
        },
    ];

    database.reset_query_count();
    database
        .insert_movie_files_batch(
            &library.id.to_string(),
            &root.id.to_string(),
            "generation",
            &files,
        )
        .await
        .expect("batch insert");

    assert_eq!(
        database.query_count(),
        5,
        "STRM poster fallback promotion should use one set-based update"
    );
    let fallback_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items WHERE item_type = 'MOVIE' AND poster_fallback_required = 1",
    )
    .fetch_one(database.pool())
    .await
    .expect("poster fallback count");
    assert_eq!(fallback_count, 2);
}

#[tokio::test]
async fn metadata_jobs_process_series_before_seasons_and_episodes() {
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query("CREATE TABLE media_items (id TEXT PRIMARY KEY, item_type TEXT NOT NULL)")
        .execute(&pool)
        .await
        .expect("create media items table");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_job_items (
                job_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                status TEXT NOT NULL,
                priority INTEGER NOT NULL,
                PRIMARY KEY (job_id, item_id)
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata job items table");
    for (item_id, item_type, priority) in [
        ("episode", "EPISODE", 2_i64),
        ("season", "SEASON", 1_i64),
        ("series", "SERIES", 0_i64),
    ] {
        sqlx::query("INSERT INTO media_items (id, item_type) VALUES (?, ?)")
            .bind(item_id)
            .bind(item_type)
            .execute(&pool)
            .await
            .expect("insert media item");
        sqlx::query(
            "INSERT INTO metadata_reidentify_job_items
                 (job_id, item_id, status, priority)
                 VALUES ('job', ?, 'PENDING', ?)",
        )
        .bind(item_id)
        .bind(priority)
        .execute(&pool)
        .await
        .expect("insert metadata job item");
    }
    let database = Database {
        pool,
        log_store: LogStore::new(Path::new("unused-metadata-order-test")),
        pool_max_connections: 1,
        path: PathBuf::from("metadata-order-test.db"),
        server_id: "test".to_owned(),
        backend: DatabaseBackend::Sqlite,
        person_credits_write_lock: Arc::new(AsyncMutex::new(())),
        metadata_write_lock: Arc::new(AsyncMutex::new(())),
        recommendation_stats_refresh_lock: Arc::new(AsyncMutex::new(())),
        statistics_refresh_lock: Arc::new(AsyncMutex::new(())),
        recommendation_rating_median_cache: Arc::new(AsyncMutex::new(
            RecommendationRatingMedianCache::default(),
        )),
        dashboard_stats_cache: Arc::new(AsyncMutex::new(None)),
        write_probe: Arc::new(AsyncMutex::new(None)),
        filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
        access_changes: Arc::new(AccessChangeEpochs::default()),
        auth_cache: Arc::new(AuthCacheEpochs::default()),
        outbox_signals: Arc::new(OutboxSignals::default()),
        mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
        query_count: Arc::new(AtomicUsize::new(0)),
    };

    assert_eq!(
        database.next_metadata_reidentify_item("job").await.unwrap(),
        Some("series".to_owned())
    );
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
             SET status = 'COMPLETED'
             WHERE job_id = 'job' AND item_id = 'series'",
    )
    .execute(&database.pool)
    .await
    .expect("complete series item");
    assert_eq!(
        database.next_metadata_reidentify_item("job").await.unwrap(),
        Some("season".to_owned())
    );
    database.close().await;
}

#[tokio::test]
async fn metadata_jobs_claim_items_in_priority_order_as_a_batch() {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query("CREATE TABLE media_items (id TEXT PRIMARY KEY, item_type TEXT NOT NULL)")
        .execute(&pool)
        .await
        .expect("create media items table");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_jobs (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                cancel_requested INTEGER NOT NULL
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata jobs table");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_job_items (
                job_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                status TEXT NOT NULL,
                priority INTEGER NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT 0,
                request_fingerprint BLOB,
                request_capabilities_json TEXT NOT NULL DEFAULT '[]',
                claimed_request_fingerprint BLOB,
                claimed_request_capabilities_json TEXT NOT NULL DEFAULT '[]',
                PRIMARY KEY (job_id, item_id)
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata job items table");
    sqlx::query(
        "CREATE INDEX idx_metadata_reidentify_items_claim_priority
             ON metadata_reidentify_job_items(job_id, status, priority, item_id)",
    )
    .execute(&pool)
    .await
    .expect("create metadata job claim index");
    for (item_id, item_type, priority) in [
        ("episode", "EPISODE", 2_i64),
        ("season", "SEASON", 1_i64),
        ("series", "SERIES", 0_i64),
        ("movie", "MOVIE", 0_i64),
    ] {
        sqlx::query("INSERT INTO media_items (id, item_type) VALUES (?, ?)")
            .bind(item_id)
            .bind(item_type)
            .execute(&pool)
            .await
            .expect("insert media item");
        sqlx::query(
            "INSERT INTO metadata_reidentify_job_items
                 (job_id, item_id, status, priority)
                 VALUES ('job', ?, 'PENDING', ?)",
        )
        .bind(item_id)
        .bind(priority)
        .execute(&pool)
        .await
        .expect("insert metadata job item");
    }
    sqlx::query("INSERT INTO metadata_reidentify_jobs (id, status, cancel_requested) VALUES ('job', 'RUNNING', 0)")
        .execute(&pool)
        .await
        .expect("insert metadata job");
    let plan = sqlx::query(
        "EXPLAIN QUERY PLAN
         SELECT MIN(priority) FROM metadata_reidentify_job_items
         WHERE job_id = 'job' AND status = 'PENDING'",
    )
    .fetch_all(&pool)
    .await
    .expect("explain priority lookup");
    let plan_details = plan
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
    assert!(
        plan_details.iter().any(|detail| {
            detail.contains("USING COVERING INDEX idx_metadata_reidentify_items_claim_priority")
        }),
        "priority lookup should use the claim index: {plan_details:?}"
    );
    let database = Database {
        pool,
        log_store: LogStore::new(Path::new("unused-metadata-batch-claim-test")),
        pool_max_connections: 1,
        path: PathBuf::from("metadata-batch-claim-test.db"),
        server_id: "test".to_owned(),
        backend: DatabaseBackend::Sqlite,
        person_credits_write_lock: Arc::new(AsyncMutex::new(())),
        metadata_write_lock: Arc::new(AsyncMutex::new(())),
        recommendation_stats_refresh_lock: Arc::new(AsyncMutex::new(())),
        statistics_refresh_lock: Arc::new(AsyncMutex::new(())),
        recommendation_rating_median_cache: Arc::new(AsyncMutex::new(
            RecommendationRatingMedianCache::default(),
        )),
        dashboard_stats_cache: Arc::new(AsyncMutex::new(None)),
        write_probe: Arc::new(AsyncMutex::new(None)),
        filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
        access_changes: Arc::new(AccessChangeEpochs::default()),
        auth_cache: Arc::new(AuthCacheEpochs::default()),
        outbox_signals: Arc::new(OutboxSignals::default()),
        mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
        query_count: Arc::new(AtomicUsize::new(0)),
    };

    let claimed = database
        .claim_next_metadata_reidentify_items("job", 2)
        .await
        .expect("claim metadata items");
    assert_eq!(claimed, vec!["movie", "series"]);
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED'
         WHERE job_id = 'job' AND item_id IN ('movie', 'series')",
    )
    .execute(&database.pool)
    .await
    .expect("complete series item");
    let claimed = database
        .claim_next_metadata_reidentify_items("job", 2)
        .await
        .expect("claim remaining metadata items");
    assert_eq!(claimed, vec!["season"]);
    let statuses = sqlx::query_as::<_, (String, String)>(
        "SELECT item_id, status FROM metadata_reidentify_job_items
         WHERE job_id = 'job' ORDER BY item_id",
    )
    .fetch_all(&database.pool)
    .await
    .expect("read claimed statuses");
    assert_eq!(
        statuses,
        vec![
            ("episode".to_owned(), "PENDING".to_owned()),
            ("movie".to_owned(), "COMPLETED".to_owned()),
            ("season".to_owned(), "RUNNING".to_owned()),
            ("series".to_owned(), "COMPLETED".to_owned()),
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn metadata_jobs_reconcile_items_left_running_by_workers() {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_jobs (
                id TEXT PRIMARY KEY,
                processed_count INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata jobs table");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_job_items (
                job_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                status TEXT NOT NULL,
                candidate_count INTEGER NOT NULL,
                error TEXT,
                updated_at INTEGER NOT NULL,
                request_fingerprint BLOB,
                request_capabilities_json TEXT NOT NULL DEFAULT '[]',
                claimed_request_fingerprint BLOB,
                claimed_request_capabilities_json TEXT NOT NULL DEFAULT '[]',
                PRIMARY KEY (job_id, item_id)
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata job items table");
    sqlx::query(
        "INSERT INTO metadata_reidentify_jobs (id, processed_count, updated_at)
             VALUES ('job', 0, unixepoch())",
    )
    .execute(&pool)
    .await
    .expect("insert metadata job");
    for (item_id, status) in [
        ("running-1", "RUNNING"),
        ("running-2", "RUNNING"),
        ("done", "COMPLETED"),
    ] {
        sqlx::query(
            "INSERT INTO metadata_reidentify_job_items (
                    job_id, item_id, status, candidate_count, error, updated_at
                 ) VALUES ('job', ?, ?, 0, NULL, unixepoch())",
        )
        .bind(item_id)
        .bind(status)
        .execute(&pool)
        .await
        .expect("insert metadata job item");
    }
    let database = Database {
        pool,
        log_store: LogStore::new(Path::new("unused-metadata-reconcile-test")),
        pool_max_connections: 1,
        path: PathBuf::from("metadata-reconcile-test.db"),
        server_id: "test".to_owned(),
        backend: DatabaseBackend::Sqlite,
        person_credits_write_lock: Arc::new(AsyncMutex::new(())),
        metadata_write_lock: Arc::new(AsyncMutex::new(())),
        recommendation_stats_refresh_lock: Arc::new(AsyncMutex::new(())),
        statistics_refresh_lock: Arc::new(AsyncMutex::new(())),
        recommendation_rating_median_cache: Arc::new(AsyncMutex::new(
            RecommendationRatingMedianCache::default(),
        )),
        dashboard_stats_cache: Arc::new(AsyncMutex::new(None)),
        write_probe: Arc::new(AsyncMutex::new(None)),
        filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
        access_changes: Arc::new(AccessChangeEpochs::default()),
        auth_cache: Arc::new(AuthCacheEpochs::default()),
        outbox_signals: Arc::new(OutboxSignals::default()),
        mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
        query_count: Arc::new(AtomicUsize::new(0)),
    };

    let reconciled = database
        .fail_running_metadata_reidentify_items("job", "WORKER_FAILED")
        .await
        .expect("reconcile running items");

    assert_eq!(reconciled, 2);
    let failed_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metadata_reidentify_job_items
             WHERE job_id = 'job' AND status = 'FAILED' AND error = 'WORKER_FAILED'",
    )
    .fetch_one(database.pool())
    .await
    .expect("failed item count");
    assert_eq!(failed_count, 2);
    let processed_count: i64 =
        sqlx::query_scalar("SELECT processed_count FROM metadata_reidentify_jobs WHERE id = 'job'")
            .fetch_one(database.pool())
            .await
            .expect("processed count");
    assert_eq!(processed_count, 2);
    database.close().await;
}

#[tokio::test]
async fn chapter_detection_job_items_are_inserted_in_bounded_batches() {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Chapter batch", LibraryKind::Series, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('chapter-season-batch', ?, 'SEASON', 'Season 1', 'season-1', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("season item");
    sqlx::query(
        "WITH RECURSIVE sequence(value) AS (
             SELECT 1 UNION ALL SELECT value + 1 FROM sequence WHERE value < ?
         )
         INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         )
         SELECT 'chapter-item-' || value, ?, 'EPISODE', 'Episode ' || value,
                'episode-' || value, 'LOCAL_CONFIRMED'
         FROM sequence",
    )
    .bind(ITEM_COUNT as i64)
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("episode items");
    sqlx::query(
        "WITH RECURSIVE sequence(value) AS (
             SELECT 1 UNION ALL SELECT value + 1 FROM sequence WHERE value < ?
         )
         INSERT INTO media_sources (id, item_id, source_kind, probe_status)
         SELECT 'chapter-source-' || value, 'chapter-item-' || value, 'LOCAL_FILE', 'READY'
         FROM sequence",
    )
    .bind(ITEM_COUNT as i64)
    .execute(database.pool())
    .await
    .expect("media sources");

    let source_ids = (1..=ITEM_COUNT)
        .map(|index| format!("chapter-source-{index}"))
        .collect::<Vec<_>>();
    let item_ids = (1..=ITEM_COUNT)
        .map(|index| format!("chapter-item-{index}"))
        .collect::<Vec<_>>();
    let job_id = "chapter-job-batch-insert";
    let new_job = |id| NewChapterDetectionJob {
        id,
        library_id: &library_id,
        plugin_id: "org.lux.intro-outro-detector",
        concurrency: 1,
        intro_window_seconds: 180,
        credits_window_seconds: 180,
        match_threshold: 0.8,
        total_count: ITEM_COUNT as i64,
    };
    assert!(
        database
            .create_chapter_detection_job(new_job(job_id))
            .await
            .expect("create chapter job")
    );

    database.reset_query_count();
    database
        .insert_chapter_detection_job_items(&[])
        .await
        .expect("empty input should be a no-op");
    assert_eq!(database.query_count(), 0);

    let input_fingerprint = [0x24; 32];
    let source_fingerprint = b"source-fingerprint";
    let items = source_ids
        .iter()
        .zip(&item_ids)
        .enumerate()
        .map(|(index, (source_id, item_id))| NewChapterDetectionJobItem {
            job_id,
            source_id,
            item_id,
            season_id: "chapter-season-batch",
            source_fingerprint,
            input_fingerprint: &input_fingerprint,
            is_context: index % 2 == 0,
        })
        .collect::<Vec<_>>();
    database.reset_query_count();
    database
        .insert_chapter_detection_job_items(&items)
        .await
        .expect("insert chapter job items");
    assert_eq!(database.query_count(), 3);
    let persisted_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chapter_detection_job_items WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(database.pool())
            .await
            .expect("persisted item count");
    assert_eq!(persisted_count, ITEM_COUNT as i64);
    let context_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chapter_detection_job_items
         WHERE job_id = ? AND is_context = 1",
    )
    .bind(job_id)
    .fetch_one(database.pool())
    .await
    .expect("context item count");
    assert_eq!(context_count, ITEM_COUNT.div_ceil(2) as i64);
    let stored_item: (String, Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT status, source_fingerprint, input_fingerprint
         FROM chapter_detection_job_items WHERE job_id = ? AND source_id = ?",
    )
    .bind(job_id)
    .bind(&source_ids[0])
    .fetch_one(database.pool())
    .await
    .expect("stored item fields");
    assert_eq!(stored_item.0, "PENDING");
    assert_eq!(stored_item.1, source_fingerprint);
    assert_eq!(stored_item.2, input_fingerprint);

    sqlx::query("UPDATE chapter_detection_jobs SET status = 'COMPLETED' WHERE id = ?")
        .bind(job_id)
        .execute(database.pool())
        .await
        .expect("complete first job");
    let rollback_job_id = "chapter-job-batch-rollback";
    assert!(
        database
            .create_chapter_detection_job(new_job(rollback_job_id))
            .await
            .expect("create rollback job")
    );
    let mut invalid_items = source_ids
        .iter()
        .zip(&item_ids)
        .map(|(source_id, item_id)| NewChapterDetectionJobItem {
            job_id: rollback_job_id,
            source_id,
            item_id,
            season_id: "chapter-season-batch",
            source_fingerprint,
            input_fingerprint: &input_fingerprint,
            is_context: false,
        })
        .collect::<Vec<_>>();
    invalid_items[ITEM_COUNT - 1].source_id = &source_ids[0];
    assert!(
        database
            .insert_chapter_detection_job_items(&invalid_items)
            .await
            .is_err()
    );
    let rolled_back_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chapter_detection_job_items WHERE job_id = ?")
            .bind(rollback_job_id)
            .fetch_one(database.pool())
            .await
            .expect("rolled back item count");
    assert_eq!(rolled_back_count, 0);
    database.close().await;
}

#[tokio::test]
async fn filesystem_entry_scan_updates_include_inode_in_the_state_write() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Filesystem entry updates", LibraryKind::Movie, false)
        .await
        .expect("library");
    let media_root = temp_dir.path().join("filesystem-entry-updates");
    tokio::fs::create_dir_all(&media_root)
        .await
        .expect("media root");
    let root = LibraryService::new(database.clone())
        .add_root(library.id, media_root.to_str().expect("UTF-8 media root"))
        .await
        .expect("library root")
        .root;
    let root_id = root.id.to_string();
    database
        .insert_filesystem_entry(NewFilesystemEntry {
            id: "filesystem-entry-update",
            library_root_id: &root_id,
            relative_path: "movie.mkv",
            entry_kind: "FILE",
            size: 10,
            modified_at: 20,
            device: None,
            inode: Some(30),
            fingerprint: b"old-fingerprint",
            last_seen_generation: "old-generation",
        })
        .await
        .expect("filesystem entry");
    sqlx::query(
        "UPDATE filesystem_entries SET is_missing = 1 WHERE id = 'filesystem-entry-update'",
    )
    .execute(database.pool())
    .await
    .expect("mark filesystem entry missing");

    database.reset_query_count();
    database
        .update_filesystem_entry(FilesystemEntryUpdate {
            id: "filesystem-entry-update",
            size: 40,
            modified_at: 50,
            fingerprint: b"new-fingerprint",
            device: None,
            inode: Some(60),
            last_seen_generation: "new-generation",
        })
        .await
        .expect("filesystem entry update");
    assert_eq!(database.query_count(), 2);

    let updated: (i64, i64, Option<i64>, Vec<u8>, String, i64) = sqlx::query_as(
        "SELECT size, modified_at, inode, fingerprint, last_seen_generation, is_missing
         FROM filesystem_entries WHERE id = 'filesystem-entry-update'",
    )
    .fetch_one(database.pool())
    .await
    .expect("updated filesystem entry");
    assert_eq!(
        updated,
        (
            40,
            50,
            Some(60),
            b"new-fingerprint".to_vec(),
            "new-generation".to_owned(),
            0,
        )
    );

    sqlx::query(
        "UPDATE filesystem_entries SET is_missing = 1 WHERE id = 'filesystem-entry-update'",
    )
    .execute(database.pool())
    .await
    .expect("mark filesystem entry missing again");
    database.reset_query_count();
    database
        .mark_filesystem_entry_seen("filesystem-entry-update", "seen-generation", None, Some(70))
        .await
        .expect("mark filesystem entry seen");
    assert_eq!(database.query_count(), 2);

    let seen: (Option<i64>, String, i64) = sqlx::query_as(
        "SELECT inode, last_seen_generation, is_missing
         FROM filesystem_entries WHERE id = 'filesystem-entry-update'",
    )
    .fetch_one(database.pool())
    .await
    .expect("seen filesystem entry");
    assert_eq!(seen, (Some(70), "seen-generation".to_owned(), 0));
}

#[tokio::test]
async fn incremental_scan_paths_are_enqueued_with_bounded_sql_and_last_change_wins() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Incremental queue", LibraryKind::Movie, false)
        .await
        .expect("library");
    let media_root = temp_dir.path().join("incremental-queue");
    tokio::fs::create_dir_all(&media_root)
        .await
        .expect("media root");
    let root = LibraryService::new(database.clone())
        .add_root(library.id, media_root.to_str().expect("UTF-8 media root"))
        .await
        .expect("library root")
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();
    database
        .create_scan_job(
            "incremental-queue-job",
            &library_id,
            "INCREMENTAL_SCAN",
            "generation",
            0,
            false,
        )
        .await
        .expect("scan job");

    database.reset_query_count();
    database
        .enqueue_incremental_scan_path(
            "incremental-queue-job",
            &root_id,
            "folder/file-000.mkv",
            "CREATE",
        )
        .await
        .expect("initial incremental path");
    assert_eq!(database.query_count(), 2);
    sqlx::query(
        "UPDATE scan_job_paths SET processed_at = 1
         WHERE job_id = 'incremental-queue-job' AND relative_path = 'folder/file-000.mkv'",
    )
    .execute(database.pool())
    .await
    .expect("mark initial path processed");

    let mut paths = (0..205)
        .map(|index| {
            (
                root_id.clone(),
                format!("folder/file-{index:03}.mkv"),
                "CREATE".to_owned(),
            )
        })
        .collect::<Vec<_>>();
    paths.push((
        root_id.clone(),
        "folder/file-000.mkv".to_owned(),
        "MODIFY".to_owned(),
    ));
    let paths = paths
        .iter()
        .map(|(root_id, relative_path, change_kind)| {
            (
                root_id.as_str(),
                relative_path.as_str(),
                change_kind.as_str(),
            )
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    database
        .enqueue_incremental_scan_paths("incremental-queue-job", &paths)
        .await
        .expect("incremental paths");

    assert_eq!(database.query_count(), 6);
    let stored: (i64, i64, String, Option<i64>) = sqlx::query_as(
        "SELECT job.total_count,
                (SELECT COUNT(*) FROM scan_job_paths WHERE job_id = job.id),
                path.change_kind, path.processed_at
         FROM scan_jobs job
         JOIN scan_job_paths path ON path.job_id = job.id
         WHERE job.id = 'incremental-queue-job'
           AND path.relative_path = 'folder/file-000.mkv'",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored incremental paths");
    assert_eq!(stored, (205, 205, "MODIFY".to_owned(), None));
}

#[tokio::test]
async fn reconciliation_entries_use_scan_safe_batches() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Scan batches", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("media root path"))
        .await
        .expect("library root")
        .root;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await
        .expect("scan job");
    sqlx::query("UPDATE scan_jobs SET status = 'RUNNING' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await
        .expect("start scan job");
    database
        .clear_reconciliation_scan_entries(&job.id)
        .await
        .expect("clear root entry");

    let paths = (0..1_025)
        .map(|index| format!("Movie {index:04}.mkv"))
        .collect::<Vec<_>>();
    database.reset_query_count();
    database
        .commit_reconciliation_discovery_chunk(&job.id, &root.id.to_string(), &[], &paths, None)
        .await
        .expect("commit reconciliation entries");

    database.reset_query_count();
    database
        .commit_reconciliation_discovery_chunk(&job.id, &root.id.to_string(), &[], &paths, None)
        .await
        .expect("re-commit reconciliation entries");

    assert_eq!(database.query_count(), 6);
    let stored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND entry_type = 'FILE'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("stored reconciliation entries");
    assert_eq!(stored, 1_025);
    let total_count: i64 = sqlx::query_scalar("SELECT total_count FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await
        .expect("scan total count");
    assert_eq!(total_count, 1_025);
}

#[tokio::test]
async fn chapter_detection_outcomes_commit_status_state_and_progress_as_one_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Chapter jobs", LibraryKind::Series, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 root"))
        .await
        .expect("library root");
    let root_id: String = sqlx::query_scalar("SELECT id FROM library_roots LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("root");
    let item_id = "chapter-item";
    let source_id = "chapter-source";
    let entry_id = "chapter-entry";
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
         VALUES (?, ?, 'EPISODE', 'Episode', 'episode', 'LOCAL_CONFIRMED')",
    )
    .bind(item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO filesystem_entries
         (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation)
         VALUES (?, ?, 'episode.mkv', 'FILE', 1, 1, 'generation')",
    )
    .bind(entry_id)
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("filesystem entry");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, duration_ticks)
         VALUES (?, ?, 'LOCAL_FILE', ?, 10000000)",
    )
    .bind(source_id)
    .bind(item_id)
    .bind(entry_id)
    .execute(database.pool())
    .await
    .expect("media source");
    database
        .create_chapter_detection_job(NewChapterDetectionJob {
            id: "chapter-job-batch",
            library_id: &library.id.to_string(),
            plugin_id: "builtin",
            concurrency: 1,
            intro_window_seconds: 15,
            credits_window_seconds: 15,
            match_threshold: 0.8,
            total_count: 1,
        })
        .await
        .expect("chapter job");
    database
        .claim_chapter_detection_job("chapter-job-batch")
        .await
        .expect("claim chapter job");
    sqlx::query(
        "INSERT INTO chapter_detection_job_items
         (job_id, source_id, item_id, season_id, source_fingerprint, input_fingerprint, is_context, status)
         VALUES (?, ?, ?, ?, ?, ?, 0, 'PENDING')",
    )
    .bind("chapter-job-batch")
    .bind(source_id)
    .bind(item_id)
    .bind(item_id)
    .bind(vec![1_u8])
    .bind(vec![2_u8])
    .execute(database.pool())
    .await
    .expect("chapter item");

    database.reset_query_count();
    database
        .apply_chapter_detection_outcomes(
            "chapter-job-batch",
            "builtin",
            &[ChapterDetectionOutcomeUpdate {
                source_id: source_id.to_owned(),
                status: "COMPLETED".to_owned(),
                error: None,
                source_state: Some(ChapterDetectionSourceStateUpdate {
                    input_fingerprint: vec![2],
                    status: "NOT_FOUND".to_owned(),
                    last_checked_at: 10,
                    last_success_at: None,
                    next_retry_at: Some(20),
                    error: None,
                    intro_fingerprint: None,
                    credits_fingerprint: None,
                }),
            }],
            Some(source_id),
            1,
        )
        .await
        .expect("apply chapter batch");
    assert_eq!(database.query_count(), 3);
    let item_status: String = sqlx::query_scalar(
        "SELECT status FROM chapter_detection_job_items WHERE job_id = ? AND source_id = ?",
    )
    .bind("chapter-job-batch")
    .bind(source_id)
    .fetch_one(database.pool())
    .await
    .expect("item status");
    let source_status: String = sqlx::query_scalar(
        "SELECT status FROM chapter_detection_source_states WHERE source_id = ? AND plugin_id = ?",
    )
    .bind(source_id)
    .bind("builtin")
    .fetch_one(database.pool())
    .await
    .expect("source state");
    let progress: (i64, String) =
        sqlx::query_as("SELECT processed_count, cursor FROM chapter_detection_jobs WHERE id = ?")
            .bind("chapter-job-batch")
            .fetch_one(database.pool())
            .await
            .expect("job progress");
    assert_eq!(item_status, "COMPLETED");
    assert_eq!(source_status, "NOT_FOUND");
    assert_eq!(progress, (1, source_id.to_owned()));
}

#[tokio::test]
async fn chapter_detection_consecutive_failures_back_off_exponentially_up_to_14_days() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:0".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-ch', 'Shows', 'SERIES')")
        .execute(database.pool())
        .await
        .expect("library");
    sqlx::query("INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable) VALUES ('root-ch', 'lib-ch', '/m', '/m', 1, 1)")
        .execute(database.pool())
        .await
        .expect("root");
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
         VALUES ('ep-ch', 'lib-ch', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED')",
    )
    .execute(database.pool())
    .await
    .expect("item");
    sqlx::query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation)
         VALUES ('fe-ch', 'root-ch', 'ep1.strm', 'FILE', 1, 1, 'gen')",
    )
    .execute(database.pool())
    .await
    .expect("fe");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
         VALUES ('src-ch', 'ep-ch', 'STRM_URL', 'fe-ch')",
    )
    .execute(database.pool())
    .await
    .expect("source");
    database
        .create_chapter_detection_job(NewChapterDetectionJob {
            id: "job-ch",
            library_id: "lib-ch",
            plugin_id: "builtin",
            concurrency: 1,
            intro_window_seconds: 15,
            credits_window_seconds: 15,
            match_threshold: 0.8,
            total_count: 1,
        })
        .await
        .expect("job");

    let mut now = 1_000_000_i64;
    let mut observed_intervals = Vec::new();
    for _ in 0..6 {
        database
            .apply_chapter_detection_outcomes(
                "job-ch",
                "builtin",
                &[ChapterDetectionOutcomeUpdate {
                    source_id: "src-ch".to_owned(),
                    status: "FAILED".to_owned(),
                    error: Some("upstream timeout".to_owned()),
                    source_state: Some(ChapterDetectionSourceStateUpdate {
                        input_fingerprint: vec![7],
                        status: "FAILED".to_owned(),
                        last_checked_at: now,
                        last_success_at: None,
                        next_retry_at: Some(now + 86_400),
                        error: Some("upstream timeout".to_owned()),
                        intro_fingerprint: None,
                        credits_fingerprint: None,
                    }),
                }],
                None,
                1,
            )
            .await
            .expect("apply failure");
        let next_retry_at: i64 = sqlx::query_scalar(
            "SELECT next_retry_at FROM chapter_detection_source_states
             WHERE source_id = 'src-ch' AND plugin_id = 'builtin'",
        )
        .fetch_one(database.pool())
        .await
        .expect("next_retry_at");
        observed_intervals.push(next_retry_at - now);
        now = next_retry_at;
    }
    assert_eq!(
        observed_intervals,
        vec![86_400, 172_800, 345_600, 691_200, 1_209_600, 1_209_600]
    );
}

#[tokio::test]
async fn danmaku_track_upsert_skips_redundant_writes_and_batches_progress() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:0".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('lib-dm', 'Shows', 'SERIES')")
        .execute(database.pool())
        .await
        .expect("library");
    sqlx::query("INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable) VALUES ('root-dm', 'lib-dm', '/m', '/m', 1, 1)")
        .execute(database.pool())
        .await
        .expect("root");
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
         VALUES ('ep-dm', 'lib-dm', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED')",
    )
    .execute(database.pool())
    .await
    .expect("item");
    sqlx::query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation)
         VALUES ('fe-dm', 'root-dm', 'ep1.strm', 'FILE', 1, 1, 'gen')",
    )
    .execute(database.pool())
    .await
    .expect("fe");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
         VALUES ('src-dm', 'ep-dm', 'STRM_URL', 'fe-dm')",
    )
    .execute(database.pool())
    .await
    .expect("source");

    database
        .upsert_danmaku_track(crate::storage::NewDanmakuTrack {
            id: "track-1",
            media_source_id: "src-dm",
            relative_path: "ep1.xml",
            provider: Some("dandanplay"),
            provider_anime_id: Some("100"),
            provider_episode_id: Some("1001"),
            fingerprint: Some(b"fp-1"),
            status: "READY",
            error_code: None,
        })
        .await
        .expect("initial upsert");
    sqlx::query("UPDATE danmaku_tracks SET updated_at = 123 WHERE media_source_id = 'src-dm'")
        .execute(database.pool())
        .await
        .expect("pin updated_at");
    database
        .upsert_danmaku_track(crate::storage::NewDanmakuTrack {
            id: "track-2",
            media_source_id: "src-dm",
            relative_path: "ep1.xml",
            provider: Some("dandanplay"),
            provider_anime_id: Some("100"),
            provider_episode_id: Some("1001"),
            fingerprint: Some(b"fp-1"),
            status: "READY",
            error_code: None,
        })
        .await
        .expect("redundant upsert");
    let updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at FROM danmaku_tracks WHERE media_source_id = 'src-dm'",
    )
    .fetch_one(database.pool())
    .await
    .expect("updated_at");
    assert_eq!(
        updated_at, 123,
        "unchanged danmaku track must not rewrite row"
    );

    database
        .create_danmaku_match_job(crate::storage::NewDanmakuMatchJob {
            id: "dm-job",
            library_id: "lib-dm",
            overwrite: false,
            concurrency: 2,
        })
        .await
        .expect("create job");
    database
        .increment_danmaku_match_progress_batch("dm-job", 5, 3, 2)
        .await
        .expect("batch progress");
    let job = database
        .find_danmaku_match_job("dm-job")
        .await
        .expect("find job")
        .expect("job exists");
    assert_eq!(job.processed_count, 10);
    assert_eq!(job.success_count, 5);
    assert_eq!(job.skipped_count, 3);
    assert_eq!(job.failed_count, 2);
}

#[tokio::test]
async fn detected_media_chapters_are_inserted_in_one_bounded_batch()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Chapter markers", LibraryKind::Series, false)
        .await?;
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    libraries
        .add_root(library.id, root_path.to_str().ok_or("non-utf8 root")?)
        .await?;
    let root_id: String = sqlx::query_scalar("SELECT id FROM library_roots LIMIT 1")
        .fetch_one(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
         VALUES ('marker-item', ?, 'EPISODE', 'Episode', 'episode', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries
         (id, library_root_id, relative_path, entry_kind, size, modified_at, fingerprint, last_seen_generation)
         VALUES ('marker-entry', ?, 'episode.mkv', 'FILE', 1, 1, ?, 'generation')",
    )
    .bind(&root_id)
    .bind(vec![1_u8])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
         VALUES ('marker-source', 'marker-item', 'LOCAL_FILE', 'marker-entry')",
    )
    .execute(database.pool())
    .await?;

    let markers = (0_usize..3)
        .map(|index| NewMediaChapterMarker {
            start_position_ticks: ((index + 1) * 10_000_000) as i64,
            name: None,
            marker_type: ["INTRO_START", "INTRO_END", "CREDITS_START"][index].to_owned(),
            chapter_index: index as i64,
            confidence: 0.9,
        })
        .collect::<Vec<_>>();
    database.reset_query_count();
    assert!(
        database
            .replace_detected_media_chapters("marker-source", "detector", &[1], &markers)
            .await?
    );
    assert_eq!(database.query_count(), 3);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM media_chapters
             WHERE media_source_id = 'marker-source' AND provider_id = 'detector'",
        )
        .fetch_one(database.pool())
        .await?,
        3
    );
    Ok(())
}

#[tokio::test]
async fn syncing_person_rebuild_jobs_batches_libraries_and_skips_noop_updates() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let mut enabled_library_ids = Vec::new();
    for index in 0..4 {
        let library = libraries
            .create_library(&format!("People {index}"), LibraryKind::Movie, false)
            .await
            .expect("enabled library");
        enabled_library_ids.push(library.id.to_string());
    }
    let disabled_library = libraries
        .create_library("Disabled People", LibraryKind::Movie, false)
        .await
        .expect("disabled library");
    let disabled_library_id = disabled_library.id.to_string();
    sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
        .bind(&disabled_library_id)
        .execute(database.pool())
        .await
        .expect("disable library");

    database.reset_query_count();
    let jobs = database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("create jobs for enabled libraries");
    assert_eq!(database.query_count(), 2);
    assert_eq!(jobs.len(), enabled_library_ids.len());
    let disabled_job_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM person_index_rebuild_jobs WHERE library_id = ?")
            .bind(&disabled_library_id)
            .fetch_one(database.pool())
            .await
            .expect("disabled library job count");
    assert_eq!(disabled_job_count, 0);

    sqlx::query("CREATE TABLE person_index_rebuild_update_probe (count INTEGER NOT NULL)")
        .execute(database.pool())
        .await
        .expect("create update probe");
    sqlx::query("INSERT INTO person_index_rebuild_update_probe (count) VALUES (0)")
        .execute(database.pool())
        .await
        .expect("initialize update probe");
    sqlx::query(
        "CREATE TRIGGER person_index_rebuild_update_probe_trigger
         AFTER UPDATE ON person_index_rebuild_jobs
         BEGIN
             UPDATE person_index_rebuild_update_probe SET count = count + 1;
         END",
    )
    .execute(database.pool())
    .await
    .expect("create update trigger");

    database.reset_query_count();
    database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("sync unchanged jobs");
    assert_eq!(database.query_count(), 2);
    let unchanged_update_count: i64 =
        sqlx::query_scalar("SELECT count FROM person_index_rebuild_update_probe")
            .fetch_one(database.pool())
            .await
            .expect("unchanged update count");
    assert_eq!(unchanged_update_count, 0);

    sqlx::query(
        "UPDATE person_index_rebuild_jobs
         SET status = 'RUNNING', cursor_id = 'checkpoint', processed_count = 2,
             total_count = 4, cancel_requested = 1, run_token = 'run-token', error = 'old'
         WHERE library_id = ?",
    )
    .bind(&enabled_library_ids[0])
    .execute(database.pool())
    .await
    .expect("prepare old-schema job");
    sqlx::query("UPDATE person_index_rebuild_update_probe SET count = 0")
        .execute(database.pool())
        .await
        .expect("reset update probe");

    database.reset_query_count();
    database
        .sync_person_index_rebuild_jobs(2)
        .await
        .expect("reset jobs for new schema");
    assert_eq!(database.query_count(), 2);
    type PersonIndexRebuildSchemaResetRow = (
        i64,
        String,
        Option<String>,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
    );
    let schema_changed: PersonIndexRebuildSchemaResetRow = sqlx::query_as(
        "SELECT schema_version, status, cursor_id, processed_count, total_count,
                    cancel_requested, run_token, error
             FROM person_index_rebuild_jobs WHERE library_id = ?",
    )
    .bind(&enabled_library_ids[0])
    .fetch_one(database.pool())
    .await
    .expect("schema-changed job");
    assert_eq!(
        schema_changed,
        (2, "QUEUED".to_owned(), None, 0, 0, 0, None, None)
    );
    let schema_change_update_count: i64 =
        sqlx::query_scalar("SELECT count FROM person_index_rebuild_update_probe")
            .fetch_one(database.pool())
            .await
            .expect("schema change update count");
    assert_eq!(schema_change_update_count, enabled_library_ids.len() as i64);
}

#[tokio::test]
async fn reconciliation_batch_commit_is_atomic_and_counts_confirmed_and_missing_entries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Atomic scan", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("root directory");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 root"))
        .await
        .expect("library root")
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();

    let job_id = "reconciliation-atomic-test";
    let generation = "generation-1";
    sqlx::query(
        "INSERT INTO scan_jobs (
             id, library_id, job_type, status, generation, total_count,
             discovery_completed, processed_count
         ) VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', ?, 0, 1, 0)",
    )
    .bind(job_id)
    .bind(&library_id)
    .bind(generation)
    .execute(database.pool())
    .await
    .expect("scan job");

    let first_path = "Atomic.Movie.2024.mkv";
    let second_path = "Already.Done.Movie.2023.mkv";
    let attachment_path = "Atomic.Movie.2024.en.srt";
    for path in [first_path, second_path, attachment_path] {
        sqlx::query(
            "INSERT INTO reconciliation_scan_entries (
                 job_id, library_root_id, relative_path, entry_type, status
             ) VALUES (?, ?, ?, 'FILE', 'PENDING')",
        )
        .bind(job_id)
        .bind(&root_id)
        .bind(path)
        .execute(database.pool())
        .await
        .expect("pending work item");
    }
    sqlx::query(
        "INSERT INTO reconciliation_scan_entries (
             job_id, library_root_id, relative_path, entry_type, status
         ) VALUES (?, ?, '', 'DIRECTORY', 'PENDING')",
    )
    .bind(job_id)
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("pending directory work item");

    let movie_file = NewMovieFile {
        filesystem_entry_id: "atomic-filesystem-entry".to_owned(),
        source_id: "atomic-source".to_owned(),
        relative_path: first_path.to_owned(),
        size: 7,
        modified_at: 1,
        device: None,
        inode: None,
        fingerprint: vec![1, 2, 3],
        title: "Atomic Movie".to_owned(),
        sort_title: "atomic movie".to_owned(),
        original_title: "Atomic Movie".to_owned(),
        production_year: Some(2024),
        provider_ids_json: None,
        source_kind: "LOCAL_FILE".to_owned(),
        strm_target_kind: None,
        edition_name: None,
        quality_label: None,
        container: "mkv".to_owned(),
        external_url: None,
    };
    let entries = vec![
        StoredReconciliationScanEntry {
            library_root_id: root_id.clone(),
            relative_path: attachment_path.to_owned(),
        },
        StoredReconciliationScanEntry {
            library_root_id: root_id.clone(),
            relative_path: first_path.to_owned(),
        },
        StoredReconciliationScanEntry {
            library_root_id: root_id.clone(),
            relative_path: second_path.to_owned(),
        },
    ];
    let new_paths = vec![first_path.to_owned()];
    let missing_paths = vec![second_path.to_owned()];
    let file_change_events = vec![(attachment_path.to_owned(), "ADD".to_owned())];

    sqlx::query(
        "CREATE TRIGGER fail_reconciliation_targets
         BEFORE INSERT ON scan_job_targets
         BEGIN SELECT RAISE(ABORT, 'injected target failure'); END",
    )
    .execute(database.pool())
    .await
    .expect("failure trigger");

    let batch = ReconciliationBatchCommit {
        job_id,
        library_id: &library_id,
        library_root_id: &root_id,
        generation,
        entries: &entries,
        movie_files: std::slice::from_ref(&movie_file),
        episode_files: &[],
        seen_entry_ids: &[],
        missing_paths: &missing_paths,
        new_paths: &new_paths,
        changed_paths: &[],
        sidecar_paths: &[],
        file_change_events: &file_change_events,
    };
    assert!(database.commit_reconciliation_batch(&batch).await.is_err());

    let rollback_state: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM filesystem_entries),
             (SELECT COUNT(*) FROM media_sources),
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?),
             (SELECT processed_count FROM scan_jobs WHERE id = ?)",
    )
    .bind(job_id)
    .bind(job_id)
    .bind(job_id)
    .fetch_one(database.pool())
    .await
    .expect("rollback state");
    assert_eq!(rollback_state, (0, 0, 0, 0, 0));
    let pending_after_failure: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reconciliation_scan_entries
         WHERE job_id = ? AND entry_type = 'FILE' AND status = 'PENDING'",
    )
    .bind(job_id)
    .fetch_one(database.pool())
    .await
    .expect("pending after failure");
    assert_eq!(pending_after_failure, 3);

    sqlx::query("DROP TRIGGER fail_reconciliation_targets")
        .execute(database.pool())
        .await
        .expect("drop failure trigger");
    database.reset_query_count();
    let committed = database
        .commit_reconciliation_batch(&batch)
        .await
        .expect("retry batch");
    assert_eq!(committed.confirmed_entries, 3);
    assert!(committed.metadata_targets_changed);
    assert_eq!(database.query_count(), 12);

    let persisted_file_change: (String, String) = sqlx::query_as(
        "SELECT relative_path, change_kind FROM scan_job_file_changes
         WHERE job_id = ? AND library_root_id = ?",
    )
    .bind(job_id)
    .bind(&root_id)
    .fetch_one(database.pool())
    .await
    .expect("committed file change");
    assert_eq!(
        persisted_file_change,
        (attachment_path.to_owned(), "ADD".to_owned())
    );

    let second_commit = database
        .commit_reconciliation_batch(&batch)
        .await
        .expect("idempotent confirmation");
    assert_eq!(second_commit.confirmed_entries, 0);
    assert!(!second_commit.metadata_targets_changed);

    let entry_states: Vec<(String, i64)> = sqlx::query_as(
        "SELECT status, COUNT(*)
         FROM reconciliation_scan_entries
         WHERE job_id = ?
         GROUP BY status
         ORDER BY status",
    )
    .bind(job_id)
    .fetch_all(database.pool())
    .await
    .expect("entry states");
    assert_eq!(
        entry_states,
        vec![("DONE".to_owned(), 2), ("PENDING".to_owned(), 1)]
    );

    let final_state: (i64, i64, i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM filesystem_entries),
             (SELECT COUNT(*) FROM media_sources),
             (SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?),
             (SELECT processed_count FROM scan_jobs WHERE id = ?),
             (SELECT total_count FROM scan_jobs WHERE id = ?),
             (SELECT cursor FROM scan_jobs WHERE id = ?)",
    )
    .bind(job_id)
    .bind(job_id)
    .bind(job_id)
    .bind(job_id)
    .fetch_one(database.pool())
    .await
    .expect("final state");
    assert_eq!(final_state, (1, 1, 2, 3, 3, Some(second_path.to_owned())));
    assert!(final_state.4 >= final_state.3);
}

#[tokio::test]
async fn empty_reconciliation_batch_is_a_noop() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let batch = ReconciliationBatchCommit {
        job_id: "missing-job",
        library_id: "missing-library",
        library_root_id: "missing-root",
        generation: "missing-generation",
        entries: &[],
        movie_files: &[],
        episode_files: &[],
        seen_entry_ids: &[],
        missing_paths: &[],
        new_paths: &[],
        changed_paths: &[],
        sidecar_paths: &[],
        file_change_events: &[],
    };

    database.reset_query_count();
    let result = database
        .commit_reconciliation_batch(&batch)
        .await
        .expect("empty batch should be ignored");

    assert_eq!(result.confirmed_entries, 0);
    assert_eq!(result.created_items, 0);
    assert!(!result.metadata_targets_changed);
    assert_eq!(database.query_count(), 0);
}

#[tokio::test]
async fn library_pipeline_activity_page_is_bounded_and_aggregates_scan_status()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::StoredPipelineStageKind;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let alpha = libraries
        .create_library("Alpha", LibraryKind::Movie, false)
        .await?;
    let beta = libraries
        .create_library("Beta", LibraryKind::Movie, false)
        .await?;
    let disabled = libraries
        .create_library("Disabled", LibraryKind::Movie, false)
        .await?;
    let removed = libraries
        .create_library("Removed", LibraryKind::Movie, false)
        .await?;
    sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
        .bind(disabled.id.to_string())
        .execute(database.pool())
        .await?;
    database
        .create_scan_job(
            "pipeline-removed-library",
            &removed.id.to_string(),
            "RECONCILE_LIBRARY",
            "g0",
            1,
            false,
        )
        .await?;
    libraries.delete_library(removed.id).await?;

    let alpha_id = alpha.id.to_string();
    database
        .create_scan_job(
            "pipeline-alpha-running",
            &alpha_id,
            "RECONCILE_LIBRARY",
            "g1",
            4,
            false,
        )
        .await?;
    database
        .create_scan_job(
            "pipeline-alpha-completed",
            &alpha_id,
            "INCREMENTAL_SCAN",
            "g2",
            7,
            false,
        )
        .await?;
    sqlx::query(
        "UPDATE scan_jobs
         SET status = 'RUNNING', scan_phase = 'INDEXING', processed_count = 2,
             updated_at = 100
         WHERE id = 'pipeline-alpha-running'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE scan_jobs
         SET status = 'COMPLETED', scan_phase = 'IDLE', processed_count = 7,
             updated_at = 200
         WHERE id = 'pipeline-alpha-completed'",
    )
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    let first_page = database.list_library_pipeline_activity(1, 1).await?;
    assert_eq!(first_page.total_libraries, 2);
    assert_eq!(first_page.libraries.len(), 1);
    assert_eq!(first_page.libraries[0].name, "Alpha");
    let index = first_page.libraries[0]
        .stages
        .iter()
        .find(|stage| stage.kind == StoredPipelineStageKind::Index)
        .ok_or("missing index stage")?;
    assert!(index.planned);
    assert_eq!(index.counts.running, 1);
    assert_eq!(index.counts.completed, 1);
    assert_eq!(index.recent_activity_at, Some(200));
    assert!(database.query_count() <= 2, "page query must stay bounded");

    let second_page = database.list_library_pipeline_activity(2, 1).await?;
    assert_eq!(second_page.total_libraries, 2);
    assert_eq!(second_page.libraries[0].name, "Beta");
    assert_eq!(second_page.libraries[0].id, beta.id.to_string());
    assert!(
        second_page.libraries[0]
            .stages
            .iter()
            .all(|stage| !stage.planned)
    );
    assert!(
        database
            .list_library_pipeline_activity(3, 1)
            .await?
            .libraries
            .is_empty()
    );
    assert!(
        database
            .list_library_pipeline_activity(1, 51)
            .await
            .is_err()
    );

    database.close().await;
    Ok(())
}
