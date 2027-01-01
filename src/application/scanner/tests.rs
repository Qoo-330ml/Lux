use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::library::read_strm_target;
use super::names::{MixedManifestClassification, infer_sibling_movie_variant_suffix_with_probe};
use super::{
    LOCAL_METADATA_COMPLETION_FALLBACK, LOCAL_METADATA_JOB_REFRESH_FALLBACK, LibraryScanner,
    LocalMetadataCompletenessTrigger, MANIFEST_DISCOVERY_BATCH_SIZE,
    MANIFEST_STREAMED_ENTRY_BATCH_SIZE, MANIFEST_STREAMED_INDEX_BATCH_SIZE, MAX_STRM_TARGET_BYTES,
    ManifestDirectoryReader, ManifestFilenameInput, ManifestRemovalOutcome,
    ManifestRootDiscoveryContext, MixedClassification, MixedClassificationCache,
    NewScanManifestDiscoveryChunk, NewScanManifestEntry, PendingManifestDirectoryChunk,
    PreparedManifestFilename, ScanJobService, ScannerError, ScraperAvailabilityPreflight,
    classify_manifest_removal_outcomes, classify_mixed_file, compute_file_fingerprint,
    compute_scan_fingerprint_v2, configured_scan_concurrency, decode_file_identity_u64,
    encode_file_identity_i64, infer_sibling_movie_variant_suffix, is_lite_manifest_discovery,
    manifest_directory_observation_matches, manifest_entry_observation_from_stat,
    manifest_file_observation_matches, manifest_root_identity_matches, media_source_folder,
    merge_movie_provider_ids, metadata_auto_match_policy_for_scan_job,
    metadata_auto_match_policy_for_scan_job_snapshot, normalize_incremental_path,
    notify_local_metadata_images_waiter, parse_episode_filename, parse_movie_filename,
    prepare_manifest_filename, read_manifest_strm_target, resolve_local_metadata_auto_match_policy,
    retain_link_observations, safe_scan_activity_label, scan_fingerprint_matches_observation,
    scan_lock_database_wait_backoff, stat_manifest_directory_file_batch_sync,
    stat_manifest_relative_file_sync, stat_manifest_root_sync,
};
use crate::application::scraper::{
    ScraperAdapter, ScraperCreditsResponse, ScraperError, ScraperExternalIdsResponse,
    ScraperFuture, ScraperGetRequest, ScraperImageRequest, ScraperImagesResponse, ScraperMetadata,
    ScraperMetadataBundle, ScraperProvider, ScraperSearchRequest, ScraperSearchResponse,
    ScraperTrailersResponse,
};
use crate::storage::{MetadataAutoMatchPolicy, StoredScanJob};
use tokio::sync::{Notify, Semaphore};

#[derive(Clone)]
struct GateSearchScraper {
    search_started: Arc<Notify>,
    release_search: Arc<Semaphore>,
}

#[test]
fn scraper_preflight_failure_enters_bounded_fill_missing_retry() {
    assert!(ScraperAvailabilityPreflight::from_check_result(Err(())).allows_fill_missing());
    assert!(ScraperAvailabilityPreflight::from_check_result(Ok(Some(true))).allows_fill_missing());
    assert!(
        !ScraperAvailabilityPreflight::from_check_result(Ok(Some(false))).allows_fill_missing()
    );
    assert!(!ScraperAvailabilityPreflight::from_check_result(Ok(None)).allows_fill_missing());
}

fn unsupported_scraper_call<T: Send + 'static>(
    capability: &'static str,
) -> ScraperFuture<'static, Result<T, ScraperError>> {
    Box::pin(std::future::ready(Err(
        ScraperError::UnsupportedCapability(capability.to_owned()),
    )))
}

impl ScraperAdapter for GateSearchScraper {
    fn provider_key(&self) -> &str {
        "scan-test-provider"
    }

    fn search(
        &self,
        _request: ScraperSearchRequest,
    ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
        let started = self.search_started.clone();
        let release = self.release_search.clone();
        Box::pin(async move {
            started.notify_one();
            let permit = release
                .acquire()
                .await
                .map_err(|error| ScraperError::Provider(error.to_string()))?;
            permit.forget();
            Ok(ScraperSearchResponse::default())
        })
    }

    fn get(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
        unsupported_scraper_call("metadata.get")
    }

    fn bundle(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
        unsupported_scraper_call("metadata.bundle")
    }

    fn images(
        &self,
        _request: ScraperImageRequest,
    ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
        unsupported_scraper_call("metadata.images")
    }

    fn credits(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
        unsupported_scraper_call("metadata.credits")
    }

    fn external_ids(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
        unsupported_scraper_call("metadata.externalIds")
    }

    fn trailers(
        &self,
        _request: ScraperGetRequest,
    ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
        unsupported_scraper_call("metadata.trailers")
    }
}

#[test]
fn configured_scan_concurrency_prefers_global_override_then_library_value() {
    assert_eq!(configured_scan_concurrency(Some(8), Some(4), 16), 8);
    assert_eq!(configured_scan_concurrency(None, Some(4), 16), 4);
    assert_eq!(configured_scan_concurrency(None, None, 16), 16);
}

fn stored_scan_job(job_type: &str, auto_metadata_match: bool) -> StoredScanJob {
    StoredScanJob {
        id: "scan-job".to_owned(),
        library_id: "library".to_owned(),
        job_type: job_type.to_owned(),
        status: "RUNNING".to_owned(),
        generation: "generation".to_owned(),
        cursor: None,
        processed_count: 0,
        total_count: 0,
        processed_media_count: None,
        cancel_requested: false,
        error: None,
        created_at: 0,
        started_at: None,
        finished_at: None,
        discovery_completed: false,
        auto_metadata_match,
        current_item: None,
        scan_phase: "INDEXING".to_owned(),
    }
}

#[test]
fn metadata_completeness_policy_is_explicit_for_scan_triggers() {
    let incremental_disabled = stored_scan_job("INCREMENTAL_SCAN", false);
    let incremental_enabled = stored_scan_job("INCREMENTAL_SCAN", true);
    let full_scan = stored_scan_job("RECONCILE_LIBRARY", false);

    assert_eq!(
        metadata_auto_match_policy_for_scan_job(Some(&incremental_disabled)),
        MetadataAutoMatchPolicy::Disabled
    );
    assert_eq!(
        metadata_auto_match_policy_for_scan_job(Some(&incremental_enabled)),
        MetadataAutoMatchPolicy::Enabled
    );
    assert_eq!(
        metadata_auto_match_policy_for_scan_job(Some(&full_scan)),
        MetadataAutoMatchPolicy::UseLibrarySetting
    );
    assert_eq!(
        metadata_auto_match_policy_for_scan_job(None),
        MetadataAutoMatchPolicy::Disabled
    );
    assert!(!MetadataAutoMatchPolicy::Disabled.allows_scraper_lookup());
    assert!(MetadataAutoMatchPolicy::UseLibrarySetting.allows_scraper_lookup());
    assert!(MetadataAutoMatchPolicy::Enabled.allows_scraper_lookup());
}

#[tokio::test]
async fn local_only_trigger_never_schedules_online_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;

    let policy = resolve_local_metadata_auto_match_policy(
        &database,
        LocalMetadataCompletenessTrigger::LocalOnly,
    )
    .await?;

    assert_eq!(policy, MetadataAutoMatchPolicy::Disabled);
    Ok(())
}

#[tokio::test]
async fn incremental_scan_completeness_policy_does_not_reload_its_metadata_page_job()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job_id = "incremental-completeness-page-policy";
    sqlx::query(
        "INSERT INTO scan_jobs (
                 id, library_id, job_type, status, generation, auto_metadata_match
             ) VALUES (?, ?, 'INCREMENTAL_SCAN', 'RUNNING', 'generation', 1)",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    let page = database.load_scan_job_metadata_page(job_id, 8).await?;
    assert_eq!(database.query_count(), 1);
    assert!(page.auto_metadata_match);
    database.reset_query_count();

    let policy = resolve_local_metadata_auto_match_policy(
        &database,
        LocalMetadataCompletenessTrigger::ScanJobPolicy(
            metadata_auto_match_policy_for_scan_job_snapshot(
                page.job_type.as_deref(),
                page.auto_metadata_match,
            ),
        ),
    )
    .await?;

    assert_eq!(policy, MetadataAutoMatchPolicy::Enabled);
    assert_eq!(
        database.query_count(),
        0,
        "completeness policy should reuse scan-job values returned with its metadata page"
    );
    Ok(())
}

#[tokio::test]
async fn library_deletion_waits_for_terminal_active_run_and_fences_new_runs()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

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
    let job_id = "active-terminal-job";
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'COMPLETED', 'generation', 'POSTPROCESSING')",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let library_id = library.id.to_string();
    let active_run = jobs
        .track_scan_job_run(job_id, &library_id)
        .ok_or("initial run should register before deletion starts")?;
    sqlx::query("UPDATE scan_jobs SET status = 'CANCELLED', scan_phase = 'IDLE' WHERE id = ?")
        .bind(job_id)
        .execute(database.pool())
        .await?;

    let deletion_jobs = jobs.clone();
    let preparation =
        tokio::spawn(async move { deletion_jobs.prepare_library_deletion(library.id).await });
    let fence_set = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while let Some(late_run) = jobs.track_scan_job_run("late-run", &library_id) {
            drop(late_run);
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .is_ok();
    assert!(fence_set, "deletion should fence new runs promptly");
    assert!(
        !preparation.is_finished(),
        "deletion must still wait when the active run's database row is terminal"
    );

    drop(active_run);
    let _deletion_guard =
        tokio::time::timeout(std::time::Duration::from_secs(1), preparation).await??;
    libraries.delete_library(library.id).await?;
    Ok(())
}

#[test]
fn scan_lock_database_wait_backoff_starts_at_ten_ms_and_caps_at_250_ms() {
    let delays = (0..=6)
        .map(scan_lock_database_wait_backoff)
        .collect::<Vec<_>>();

    assert_eq!(
        delays,
        [10, 20, 40, 80, 160, 250, 250].map(std::time::Duration::from_millis)
    );
    assert_eq!(
        scan_lock_database_wait_backoff(usize::MAX),
        std::time::Duration::from_millis(250)
    );
}

#[test]
fn movie_folder_provider_ids_fill_missing_values_without_overriding_file_tags() {
    let file_provider_ids =
        std::collections::BTreeMap::from([("Tmdb".to_owned(), "file-id".to_owned())]);
    let folder_provider_ids = std::collections::BTreeMap::from([
        ("Tmdb".to_owned(), "folder-id".to_owned()),
        ("Imdb".to_owned(), "tt1234567".to_owned()),
    ]);

    let merged = merge_movie_provider_ids(file_provider_ids, &folder_provider_ids);

    assert_eq!(
        merged,
        std::collections::BTreeMap::from([
            ("Imdb".to_owned(), "tt1234567".to_owned()),
            ("Tmdb".to_owned(), "file-id".to_owned()),
        ])
    );
}

#[test]
fn manifest_filename_preparation_classifies_and_reuses_parsed_names() {
    let movie = prepare_manifest_filename(
        "Movie.Name.2020.1080p.mkv",
        ManifestFilenameInput::MovieLibrary,
    )
    .expect("movie-library classification");
    assert!(matches!(
        movie,
        PreparedManifestFilename::Movie(parsed) if parsed.production_year == Some(2020)
    ));

    let unresolved = prepare_manifest_filename("", ManifestFilenameInput::MovieLibrary)
        .expect("unparseable movie becomes unresolved");
    assert!(matches!(unresolved, PreparedManifestFilename::Unresolved));

    let episode = prepare_manifest_filename(
        "Example.Show.S01E02.mkv",
        ManifestFilenameInput::SeriesLibrary,
    )
    .expect("series-library classification");
    assert!(matches!(
        episode,
        PreparedManifestFilename::Episode(parsed) if parsed.season == 1 && parsed.episode == 2
    ));

    assert!(
        prepare_manifest_filename(
            "",
            ManifestFilenameInput::LegacyMixed(Some(MixedClassification::Movie)),
        )
        .is_none()
    );

    let carried_name =
        parse_movie_filename("Movie.Name.2020.1080p.mkv").expect("known movie filename parses");
    let mixed_movie = prepare_manifest_filename(
        "not-a-movie.mkv",
        ManifestFilenameInput::PreparedMixed(MixedManifestClassification::Movie(Some(
            carried_name,
        ))),
    )
    .expect("mixed classifier's parsed name is reused");
    assert!(matches!(
        mixed_movie,
        PreparedManifestFilename::Movie(parsed) if parsed.production_year == Some(2020)
    ));

    let mixed_episode = prepare_manifest_filename(
        "not-an-episode.mkv",
        ManifestFilenameInput::PreparedMixed(MixedManifestClassification::Episode(
            parse_episode_filename("Example.Show.S01E02.mkv"),
        )),
    )
    .expect("mixed classifier's parsed episode is reused");
    assert!(matches!(
        mixed_episode,
        PreparedManifestFilename::Episode(parsed) if parsed.season == 1 && parsed.episode == 2
    ));
}

#[tokio::test]
async fn movie_manifest_groups_generic_suffixes_with_exact_sibling_bases()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    for code in ["ADN-610", "ADN-723"] {
        let movie_dir = media_root.join(code);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join(format!("{code}.mp4")), b"base").await?;
        tokio::fs::write(movie_dir.join(format!("{code}-C.mp4")), b"variant").await?;
    }

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF-8 media root")?,
        )
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&job.id, 100, None).await?;

    let movies: Vec<(String, i64)> = sqlx::query_as(
        "SELECT item.title, COUNT(source.id)
             FROM media_items item
             JOIN media_sources source ON source.item_id = item.id
             WHERE item.library_id = ? AND item.item_type = 'MOVIE' AND item.removed_at IS NULL
             GROUP BY item.id
             ORDER BY item.title",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    let editions: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT entry.relative_path, source.edition_name
             FROM media_sources source
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             ORDER BY entry.relative_path",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        editions,
        vec![
            ("ADN-610/ADN-610-C.mp4".to_owned(), Some("C".to_owned())),
            ("ADN-610/ADN-610.mp4".to_owned(), None),
            ("ADN-723/ADN-723-C.mp4".to_owned(), Some("C".to_owned())),
            ("ADN-723/ADN-723.mp4".to_owned(), None),
        ]
    );
    assert_eq!(
        movies,
        vec![("ADN 610".to_owned(), 2), ("ADN 723".to_owned(), 2)]
    );

    for code in ["ADN-610", "ADN-723"] {
        let legacy_item_id = format!("legacy-{code}");
        let legacy_title = format!("{} C", code.replace('-', " "));
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, original_title,
                    identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&legacy_item_id)
        .bind(library.id.to_string())
        .bind(&legacy_title)
        .bind(legacy_title.to_lowercase())
        .bind(&legacy_title)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE media_sources SET item_id = ?, edition_name = NULL
                 WHERE filesystem_entry_id = (
                     SELECT id FROM filesystem_entries
                     WHERE library_root_id = ? AND relative_path = ?
                 )",
        )
        .bind(&legacy_item_id)
        .bind(root.id.to_string())
        .bind(format!("{code}/{code}-C.mp4"))
        .execute(database.pool())
        .await?;
    }

    let rescan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&rescan.id, 100, None).await?;
    let movies: Vec<(String, i64)> = sqlx::query_as(
        "SELECT item.title, COUNT(source.id)
             FROM media_items item
             JOIN media_sources source ON source.item_id = item.id
             WHERE item.library_id = ? AND item.item_type = 'MOVIE' AND item.removed_at IS NULL
             GROUP BY item.id
             ORDER BY item.title",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        movies,
        vec![("ADN 610".to_owned(), 2), ("ADN 723".to_owned(), 2)]
    );
    let removed_legacy_items: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
             WHERE id IN (?, ?) AND removed_at IS NOT NULL",
    )
    .bind("legacy-ADN-610")
    .bind("legacy-ADN-723")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(removed_legacy_items, 2);

    sqlx::query("UPDATE media_sources SET probe_status = 'READY'")
        .execute(database.pool())
        .await?;
    let scan_again = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan_again.id, 100, None).await?;
    let probe_statuses: Vec<String> =
        sqlx::query_scalar("SELECT probe_status FROM media_sources ORDER BY id")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(probe_statuses, vec!["READY".to_owned(); 4]);
    Ok(())
}

#[tokio::test]
async fn inferred_variant_requires_a_regular_base_video_in_the_same_directory() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let variant_dir = temp_dir.path().join("Variants");
    let other_dir = temp_dir.path().join("Other");
    tokio::fs::create_dir_all(&variant_dir)
        .await
        .expect("variant directory");
    tokio::fs::create_dir_all(&other_dir)
        .await
        .expect("other directory");
    let variant_path = variant_dir.join("ADN-610-Alternate.mp4");
    tokio::fs::write(&variant_path, b"variant")
        .await
        .expect("variant file");
    tokio::fs::write(other_dir.join("ADN-610.mp4"), b"base elsewhere")
        .await
        .expect("base in a different directory");

    assert_eq!(
        infer_sibling_movie_variant_suffix(&variant_path).await,
        None
    );

    tokio::fs::write(variant_dir.join("ADN-610.mkv"), b"base")
        .await
        .expect("base video with a different supported extension");
    assert_eq!(
        infer_sibling_movie_variant_suffix(&variant_path)
            .await
            .as_deref(),
        Some("Alternate")
    );

    let provider_tagged = variant_dir.join("ADN-610-C [tmdbid=123].mp4");
    tokio::fs::write(&provider_tagged, b"provider tagged")
        .await
        .expect("tagged filename");
    assert_eq!(
        infer_sibling_movie_variant_suffix(&provider_tagged).await,
        None,
        "provider ID tags must not be mistaken for variant suffixes"
    );
    tokio::fs::remove_file(&provider_tagged)
        .await
        .expect("remove provider tagged filename");

    tokio::fs::remove_file(&variant_path)
        .await
        .expect("remove competing base candidate");
    let multi_hyphen_variant = variant_dir.join("ADN-610-Alternate-Cut.mp4");
    tokio::fs::write(&multi_hyphen_variant, b"multi-hyphen variant")
        .await
        .expect("multi-hyphen variant file");
    assert_eq!(
        infer_sibling_movie_variant_suffix(&multi_hyphen_variant)
            .await
            .as_deref(),
        Some("Alternate-Cut")
    );

    tokio::fs::write(&variant_path, b"variant")
        .await
        .expect("restore competing variant file");
    tokio::fs::write(variant_dir.join("ADN.mp4"), b"ambiguous base")
        .await
        .expect("second possible exact base");
    assert_eq!(
        infer_sibling_movie_variant_suffix(&variant_path).await,
        None,
        "more than one exact prefix match must not be guessed"
    );
}

#[tokio::test]
async fn inferred_variant_counts_candidate_metadata_probes() {
    let variant_path = PathBuf::from("/virtual/ADN-725-Alternate-Cut.mp4");
    let base_path = variant_path
        .parent()
        .expect("variant parent")
        .join("ADN-725.mp4");
    let expected_base_path = Arc::new(base_path);
    let probe_count = Arc::new(AtomicUsize::new(0));
    let inferred_suffix = infer_sibling_movie_variant_suffix_with_probe(&variant_path, {
        let expected_base_path = Arc::clone(&expected_base_path);
        let probe_count = Arc::clone(&probe_count);
        move |candidate| {
            let expected_base_path = Arc::clone(&expected_base_path);
            let probe_count = Arc::clone(&probe_count);
            async move {
                probe_count.fetch_add(1, Ordering::Relaxed);
                candidate == *expected_base_path
            }
        }
    })
    .await;

    assert_eq!(inferred_suffix.as_deref(), Some("Alternate-Cut"));
    // Two non-matching base candidates each probe all 22 unique sibling spellings (11 extensions
    // in lower and upper case); the match then hits on the first probe: 2 * 22 + 1 = 45.
    assert_eq!(probe_count.load(Ordering::Relaxed), 45);
}

#[tokio::test]
async fn movie_variant_rescan_reuses_the_suffix_found_by_the_quick_check()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("ADN-725");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("ADN-725.mp4"), b"base").await?;
    let variant_path = movie_dir.join("ADN-725-Alternate-Cut.mp4");
    tokio::fs::write(&variant_path, b"variant").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF-8 media root")?,
        )
        .await?;
    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_movie_library(library.id).await?;

    sqlx::query(
        "UPDATE media_sources SET edition_name = NULL
             WHERE filesystem_entry_id = (
                 SELECT id FROM filesystem_entries
                 WHERE relative_path = 'ADN-725/ADN-725-Alternate-Cut.mp4'
             )",
    )
    .execute(database.pool())
    .await?;
    scanner.scan_movie_library(library.id).await?;
    let edition: Option<String> = sqlx::query_scalar(
        "SELECT source.edition_name
             FROM media_sources source
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             WHERE entry.relative_path = 'ADN-725/ADN-725-Alternate-Cut.mp4'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(edition.as_deref(), Some("Alternate-Cut"));

    tokio::fs::write(&variant_path, b"variant content changed").await?;
    let report = scanner.scan_movie_library(library.id).await?;
    assert_eq!(report.changed_files, 1);

    let edition: Option<String> = sqlx::query_scalar(
        "SELECT source.edition_name
             FROM media_sources source
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             WHERE entry.relative_path = 'ADN-725/ADN-725-Alternate-Cut.mp4'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(edition.as_deref(), Some("Alternate-Cut"));
    Ok(())
}

#[test]
fn lite_manifest_discovery_requires_the_streamed_v3_contract() {
    assert!(is_lite_manifest_discovery(2, 3, "LITE"));
    assert!(!is_lite_manifest_discovery(1, 3, "LITE"));
    assert!(!is_lite_manifest_discovery(2, 2, "LITE"));
    assert!(!is_lite_manifest_discovery(2, 3, "PERSISTED"));
}

#[tokio::test]
async fn lite_manifest_session_loads_root_baselines_with_one_query()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library_service = LibraryService::new(database.clone());
    let library = library_service
        .create_library("Multi-root", LibraryKind::Movie, false)
        .await?;
    let mut root_ids = Vec::new();
    for index in 0..4 {
        let root_path = temp_dir.path().join(format!("root-{index}"));
        std::fs::create_dir_all(&root_path)?;
        let root = library_service
            .add_root(library.id, root_path.to_str().ok_or("non-UTF-8 root path")?)
            .await?
            .root;
        root_ids.push(root.id.to_string());
    }

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let manifest = database
        .get_scan_manifest_by_job(&job.id)
        .await?
        .ok_or("scan manifest was not created")?;
    for (root_id, state) in [(&root_ids[0], "COMPLETE"), (&root_ids[1], "UNAVAILABLE")] {
        sqlx::query(
            "UPDATE scan_manifest_roots SET state = ?
                 WHERE manifest_id = ? AND library_root_id = ?",
        )
        .bind(state)
        .bind(&manifest.id)
        .bind(root_id)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation
             ) VALUES ('existing-entry', ?, 'existing.mkv', 'FILE', 1, 1, 'generation')",
    )
    .bind(&root_ids[3])
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    jobs.ensure_lite_manifest_discovery_session(&manifest.id)
        .await?;
    assert_eq!(database.query_count(), 1);

    let directories = jobs.pop_lite_manifest_directories(&manifest.id, 10);
    assert_eq!(directories.len(), 2);
    let baselines = directories
        .into_iter()
        .map(|(root_id, relative_directory, has_filesystem_entries)| {
            assert!(relative_directory.is_empty());
            (root_id, has_filesystem_entries)
        })
        .collect::<HashMap<_, _>>();
    assert!(!baselines.contains_key(&root_ids[0]));
    assert!(!baselines.contains_key(&root_ids[1]));
    assert_eq!(baselines.get(&root_ids[2]), Some(&false));
    assert_eq!(baselines.get(&root_ids[3]), Some(&true));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_lite_directory_does_not_abandon_the_rest_of_the_batch()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Lite batch", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let blocked = root.join("0-blocked");
    let readable = root.join("9-readable");
    std::fs::create_dir_all(&blocked)?;
    std::fs::create_dir_all(&readable)?;
    std::fs::write(readable.join("Readable.Movie.2024.mkv"), b"fixture")?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?
        .root;

    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let manifest = database
        .get_scan_manifest_by_job(&job.id)
        .await?
        .ok_or("scan manifest was not created")?;
    // Discover the root baseline so both child directories are queued.
    jobs.run_batch(&job.id, 1).await?;
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))?;
    // Read the unreadable directory first and its readable sibling second.
    while !jobs
        .pop_lite_manifest_directories(&manifest.id, 64)
        .is_empty()
    {}
    jobs.push_lite_manifest_directories(
        &manifest.id,
        &root_record.id.to_string(),
        true,
        ["0-blocked".to_owned(), "9-readable".to_owned()],
    );
    jobs.run_batch(&job.id, 10).await?;

    let discovered_items: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_items WHERE title = 'Readable Movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        discovered_items, 1,
        "the sibling directory must still be discovered after an unreadable one"
    );
    let root_state: String = sqlx::query_scalar(
        "SELECT state FROM scan_manifest_roots
         WHERE manifest_id = ? AND library_root_id = ?",
    )
    .bind(&manifest.id)
    .bind(root_record.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        root_state, "UNAVAILABLE",
        "missing-file detection for the root stays conservative"
    );
    let root_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE id = ?")
            .bind(root_record.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(root_available, 0);

    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755))?;
    database.close().await;
    Ok(())
}

#[test]
fn manifest_discovery_budget_stays_within_streamed_file_budget() {
    assert_eq!(MANIFEST_DISCOVERY_BATCH_SIZE, 80);
    assert_eq!(MANIFEST_STREAMED_INDEX_BATCH_SIZE, 8_000);
    assert_eq!(MANIFEST_STREAMED_ENTRY_BATCH_SIZE, 8_192);
    const _: () =
        assert!(MANIFEST_DISCOVERY_BATCH_SIZE * 100 <= MANIFEST_STREAMED_INDEX_BATCH_SIZE);
    const _: () = assert!(MANIFEST_STREAMED_INDEX_BATCH_SIZE < MANIFEST_STREAMED_ENTRY_BATCH_SIZE);
}

#[tokio::test]
async fn manifest_single_chunk_commit_rejects_replaced_empty_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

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
    let root_path = temp_dir.path().join("Movies");
    let bucket_path = root_path.join("Bucket");
    std::fs::create_dir_all(&bucket_path)?;
    let root_path = std::fs::canonicalize(root_path)?;
    let bucket_path = root_path.join("Bucket");
    let root_record = libraries
        .add_root(library.id, root_path.to_str().ok_or("non-utf8 path")?)
        .await?
        .root;
    let root = database
        .find_library_root(&root_record.id.to_string())
        .await?
        .ok_or("stored library root is missing")?;

    let reader = ManifestDirectoryReader::open(&root_path, "Bucket")?;
    let root_observation = reader.root_observation.clone();
    let directory_observation = reader.directory_observation.clone();
    let (reader, batch) = reader.next_batch(16)?;
    drop(reader);
    std::fs::rename(&bucket_path, root_path.join("Bucket.old"))?;
    std::fs::create_dir(&bucket_path)?;

    let service = ScanJobService::new(database);
    let cancellation = std::sync::atomic::AtomicBool::new(false);
    let child_directories = batch.child_directories;
    let entries = batch.entries;
    let incomplete_chunk = PendingManifestDirectoryChunk {
        relative_directory: "Bucket".to_owned(),
        root_observation: root_observation.clone(),
        directory_observation: directory_observation.clone(),
        child_directories: child_directories.clone(),
        entries: entries.clone(),
        completed_directory: None,
    };
    let result = service
        .commit_pending_manifest_directory_chunks(
            ManifestRootDiscoveryContext {
                job_id: "replacement-test-job",
                manifest_id: "replacement-test-manifest",
                root: &root,
                cancellation: &cancellation,
                stream_files_during_discovery: true,
                skip_baseline_queries: false,
                library_kind: "MOVIE",
                preparation_concurrency: 1,
                expected_root_identity: root_observation.device.zip(root_observation.inode),
            },
            vec![incomplete_chunk],
        )
        .await;
    assert!(
        matches!(result, Err(ScannerError::RootIdentityChanged(_))),
        "incomplete unchanged-only chunks must not checkpoint after directory replacement"
    );

    let batched_chunk = PendingManifestDirectoryChunk {
        relative_directory: "Bucket".to_owned(),
        root_observation: root_observation.clone(),
        directory_observation: directory_observation.clone(),
        child_directories: child_directories.clone(),
        entries: entries.clone(),
        completed_directory: Some("Bucket".to_owned()),
    };
    let result = service
        .commit_pending_manifest_directory_chunks(
            ManifestRootDiscoveryContext {
                job_id: "replacement-test-job",
                manifest_id: "replacement-test-manifest",
                root: &root,
                cancellation: &cancellation,
                stream_files_during_discovery: true,
                skip_baseline_queries: false,
                library_kind: "MOVIE",
                preparation_concurrency: 1,
                expected_root_identity: root_observation.device.zip(root_observation.inode),
            },
            vec![batched_chunk],
        )
        .await;
    assert!(
        matches!(result, Err(ScannerError::RootIdentityChanged(_))),
        "batched discovery must reject an empty directory replacement"
    );

    let single_chunk = NewScanManifestDiscoveryChunk {
        manifest_id: "replacement-test-manifest",
        job_id: "replacement-test-job",
        library_root_id: &root.id,
        child_directories: &child_directories,
        entries: &entries,
        positive_indexes: &[],
        unchanged_paths: &[],
        seen_filesystem_entries: &[],
        completed_directory: Some("Bucket"),
    };
    let result = service
        .commit_scan_manifest_discovery_chunk(
            &single_chunk,
            &cancellation,
            true,
            root_path,
            root_observation,
            directory_observation,
        )
        .await;
    assert!(
        matches!(result, Err(ScannerError::RootIdentityChanged(_))),
        "single-directory discovery must reject an empty directory replacement"
    );
    Ok(())
}

#[tokio::test]
async fn full_manifest_scan_refreshes_home_once_before_postprocessing()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            access::{AccessPrincipal, MediaAccessService},
            admin_events::{UserEventHub, UserEventScope},
            catalog::CatalogService,
            home::HomeService,
            libraries::LibraryService,
            setup::SetupService,
            webhooks::WebhookService,
        },
        config::{Config, DatabaseConfiguration, PostgresConnection},
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let postgres_backend =
        std::env::var("LUX_SCAN_TEST_BACKEND").is_ok_and(|backend| backend == "postgres");
    let database = if postgres_backend {
        let database_name = std::env::var("POSTGRES_TEST_DATABASE")?;
        if matches!(
            database_name.as_str(),
            "postgres" | "template0" | "template1"
        ) {
            return Err("POSTGRES_TEST_DATABASE must name a disposable empty database".into());
        }
        Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(PostgresConnection {
                host: std::env::var("POSTGRES_TEST_HOST")
                    .unwrap_or_else(|_| "127.0.0.1".to_owned()),
                port: std::env::var("POSTGRES_TEST_PORT")
                    .unwrap_or_else(|_| "55432".to_owned())
                    .parse()?,
                database: database_name,
                username: std::env::var("POSTGRES_TEST_USER").unwrap_or_else(|_| "lux".to_owned()),
                password: std::env::var("POSTGRES_TEST_PASSWORD")
                    .unwrap_or_else(|_| "lux-test-password".to_owned()),
                ssl_mode: "disable".to_owned(),
            }),
        )
        .await?
    } else {
        Database::connect(&config).await?
    };
    let admin = SetupService::new(database.clone())?
        .complete("Admin", "Admin", "correct password")
        .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, true)
        .await?;
    let root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&root).await?;
    tokio::fs::write(root.join("Home.Refresh.2025.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF-8 root path")?)
        .await?;

    let home = HomeService::new(
        CatalogService::new(database.clone(), MediaAccessService::new(database.clone())),
        libraries,
    );
    let principal = AccessPrincipal::new(admin.id, true);
    let library_ids = [library.id.to_string()];
    let before = home.snapshot(principal, library_ids.to_vec()).await?;
    assert_eq!(before.recently_added.total, 0);

    let user_events = UserEventHub::new();
    let mut receiver = user_events.subscribe_for("viewer");
    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    webhooks
        .create_destination(
            "Scan completion test",
            "http://127.0.0.1:8098/hook",
            true,
            true,
            &["SCAN_COMPLETED".to_owned()],
            None,
        )
        .await?;
    let jobs = ScanJobService::new(database.clone())
        .with_home(home.clone())
        .with_user_events(user_events)
        .with_webhooks(webhooks);
    let job = jobs.create_movie_scan_job(library.id).await?;
    loop {
        let report = jobs.run_batch(&job.id, 100).await?;
        if report.completed {
            assert_eq!(report.status, "COMPLETED");
            break;
        }
    }

    let stored_job = database
        .find_scan_job(&job.id)
        .await?
        .ok_or("scan job disappeared")?;
    assert_eq!(stored_job.scan_phase, "POSTPROCESSING");
    assert_eq!(
        receiver.try_recv().ok().map(|event| event.scope()),
        Some(UserEventScope::Home)
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let dedupe_placeholder = if postgres_backend { "$1" } else { "?" };
    let scan_completed_query = format!(
        "SELECT COUNT(*) FROM notification_events
             WHERE event_type = 'SCAN_COMPLETED' AND dedupe_key = {dedupe_placeholder}"
    );
    let scan_completed_events: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(scan_completed_query))
        .bind(format!("scan:{}:SCAN_COMPLETED", job.id))
        .fetch_one(database.pool())
        .await?;
    assert_eq!(scan_completed_events, 1);
    let after_index = home.snapshot(principal, library_ids.to_vec()).await?;
    assert_eq!(after_index.recently_added.total, 1);

    let repeated_postprocessing_batch = jobs.run_batch(&job.id, 100).await?;
    assert_eq!(repeated_postprocessing_batch.status, "COMPLETED");

    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    Ok(())
}

#[tokio::test]
async fn local_metadata_image_waiter_wakes_when_batch_images_complete()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&media_root).await?;
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?
        .root;
    let job_id = "image-waiter-job";
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation', 'POSTPROCESSING')",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO scan_local_metadata_batches
             (id, job_id, library_root_id, batch_sequence, source_refs_json, source_count, status)
             VALUES ('image-waiter-batch', ?, ?, 0, '[\"source\"]', 1, 'RUNNING')",
    )
    .bind(job_id)
    .bind(root.id.to_string())
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let waiter_jobs = jobs.clone();
    let waiter =
        tokio::spawn(async move { waiter_jobs.wait_for_local_metadata_images(job_id).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "the image batch is still pending");

    assert!(
        database
            .mark_scan_local_metadata_images_complete("image-waiter-batch")
            .await?
    );
    notify_local_metadata_images_waiter(
        &jobs.local_metadata_image_notifications,
        "image-waiter-job",
    );
    tokio::time::timeout(std::time::Duration::from_millis(250), waiter)
        .await
        .expect("image waiter should wake before the fallback")??;
    Ok(())
}

#[tokio::test]
async fn local_metadata_completion_waiter_uses_notification_before_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job_id = "local-metadata-completion-waiter";
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation', 'POSTPROCESSING')",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO scan_job_targets
             (job_id, target_type, target_id, item_id, change_kind, metadata_state)
             VALUES (?, 'ITEM', 'item-1', 'item-1', 'NEW', 'PENDING')",
    )
    .bind(job_id)
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let notify = Arc::new(Notify::new());
    jobs.metadata_notifications
        .lock()
        .map_err(|_| "metadata notification registry poisoned")?
        .insert(job_id.to_owned(), Arc::clone(&notify));
    let waiter_jobs = jobs.clone();
    let waiter = tokio::spawn(async move { waiter_jobs.wait_for_local_metadata(job_id).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    sqlx::query(
        "UPDATE scan_job_targets SET metadata_state = 'DONE'
             WHERE job_id = ? AND target_id = 'item-1'",
    )
    .bind(job_id)
    .execute(database.pool())
    .await?;
    notify.notify_waiters();
    tokio::time::timeout(std::time::Duration::from_millis(250), waiter)
        .await
        .expect("completion notification should beat the fallback")??;
    Ok(())
}

#[tokio::test]
async fn local_metadata_completion_waiter_wakes_when_scan_is_cancelled()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job_id = "local-metadata-cancelled-waiter";
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation', 'POSTPROCESSING')",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO scan_job_targets
             (job_id, target_type, target_id, item_id, change_kind, metadata_state)
             VALUES (?, 'ITEM', 'item-1', 'item-1', 'NEW', 'PENDING')",
    )
    .bind(job_id)
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    let notify = Arc::new(Notify::new());
    jobs.metadata_notifications
        .lock()
        .map_err(|_| "metadata notification registry poisoned")?
        .insert(job_id.to_owned(), Arc::clone(&notify));
    let waiter_jobs = jobs.clone();
    let waiter_job_id = job_id.to_owned();
    let (completed_sender, completed_receiver) = tokio::sync::oneshot::channel();
    let waiter = tokio::spawn(async move {
        let result = waiter_jobs.wait_for_local_metadata(&waiter_job_id).await;
        let _ = completed_sender.send(());
        result
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    jobs.cancel(job_id).await?;
    let woke_before_fallback =
        tokio::time::timeout(std::time::Duration::from_millis(250), completed_receiver)
            .await
            .is_ok();
    if !woke_before_fallback {
        notify.notify_waiters();
    }
    waiter.await??;
    assert!(
        woke_before_fallback,
        "same-process cancellation should wake the waiter without the 5-second fallback"
    );
    Ok(())
}

#[test]
fn local_metadata_completion_waiter_keeps_five_second_fallback() {
    assert_eq!(
        LOCAL_METADATA_COMPLETION_FALLBACK,
        std::time::Duration::from_secs(5)
    );
}

#[tokio::test]
async fn local_metadata_worker_does_not_reload_scan_job_after_notification()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let job_id = "local-metadata-idle-worker";
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation', 'POSTPROCESSING')",
    )
    .bind(job_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let jobs = ScanJobService::new(database.clone());
    database.reset_query_count();
    let mut worker = Some(jobs.start_local_metadata_worker(job_id));
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        worker
            .as_mut()
            .expect("worker handle should be available")
            .idle_page_receiver
            .recv(),
    )
    .await?
    .expect("worker should finish its startup page before waiting");
    assert_eq!(
        database.query_count(),
        1,
        "worker startup should load job lifecycle with its first metadata page"
    );
    database.reset_query_count();
    jobs.notify_local_metadata_worker(job_id);
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        worker
            .as_mut()
            .expect("worker handle should be available")
            .idle_page_receiver
            .recv(),
    )
    .await?
    .expect("notification should trigger one lifecycle page read");
    let notification_queries = database.query_count();
    ScanJobService::stop_local_metadata_worker(&mut worker).await;
    assert_eq!(notification_queries, 1);
    sqlx::query("UPDATE scan_jobs SET status = 'FAILED' WHERE id = ?")
        .bind(job_id)
        .execute(database.pool())
        .await?;

    for (terminal_job_id, terminal_status) in [
        ("local-metadata-failed-worker", "FAILED"),
        ("local-metadata-cancelled-worker", "CANCELLED"),
    ] {
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
                 VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'generation', 'POSTPROCESSING')",
        )
        .bind(terminal_job_id)
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        let mut terminal_worker = Some(jobs.start_local_metadata_worker(terminal_job_id));
        tokio::time::timeout(
            std::time::Duration::from_millis(250),
            terminal_worker
                .as_mut()
                .expect("worker handle should be available")
                .idle_page_receiver
                .recv(),
        )
        .await?
        .expect("worker should finish its startup page before waiting");
        assert_eq!(database.query_count(), 1);

        sqlx::query("UPDATE scan_jobs SET status = ? WHERE id = ?")
            .bind(terminal_status)
            .bind(terminal_job_id)
            .execute(database.pool())
            .await?;
        database.reset_query_count();
        jobs.notify_local_metadata_worker(terminal_job_id);
        tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while !terminal_worker
                .as_ref()
                .is_some_and(|worker| worker.task.is_finished())
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(database.query_count(), 1);
        ScanJobService::stop_local_metadata_worker(&mut terminal_worker).await;
    }

    database.reset_query_count();
    let mut missing_worker =
        Some(jobs.start_local_metadata_worker("local-metadata-missing-worker"));
    tokio::time::timeout(std::time::Duration::from_millis(250), async {
        while !missing_worker
            .as_ref()
            .is_some_and(|worker| worker.task.is_finished())
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(database.query_count(), 1);
    ScanJobService::stop_local_metadata_worker(&mut missing_worker).await;
    Ok(())
}

#[tokio::test]
async fn local_metadata_worker_defers_targets_when_manifest_root_identity_changes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&media_root).await?;
    tokio::fs::write(media_root.join("Movie.mkv"), b"movie").await?;
    tokio::fs::write(
        media_root.join("Movie.nfo"),
        "<movie><title>Must Not Be Read</title></movie>",
    )
    .await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?
        .root;
    let jobs = ScanJobService::new(database.clone());
    let job = jobs.create_movie_scan_job(library.id).await?;
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = ?")
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO scan_manifest_roots (
                 manifest_id, library_root_id, state, postprocessing_target_stage
             ) VALUES (?, ?, 'COMPLETE', 'NEW')
             ON CONFLICT(manifest_id, library_root_id) DO UPDATE SET
                 state = 'COMPLETE', postprocessing_target_stage = 'NEW'",
    )
    .bind(&manifest_id)
    .bind(root.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO scan_manifest_entries (
                 manifest_id, library_root_id, relative_path, observation_sequence,
                 entry_kind, size, modified_at, device, inode
             ) VALUES (?, ?, '', 1, 'DIRECTORY', 0, 1, 0, 0)
             ON CONFLICT(manifest_id, library_root_id, relative_path, observation_sequence)
             DO UPDATE SET device = 0, inode = 0",
    )
    .bind(&manifest_id)
    .bind(root.id.to_string())
    .execute(database.pool())
    .await?;
    let item_id = "manifest-root-mismatch-item";
    sqlx::query(
        "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Original title', 'original title', 'LOCAL_CONFIRMED')",
    )
    .bind(item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, last_seen_change_kind
             ) VALUES ('manifest-root-mismatch-entry', ?, 'Movie.mkv', 'FILE',
                       5, 1, ?, 'NEW')",
    )
    .bind(root.id.to_string())
    .bind(&job.generation)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, is_default
             ) VALUES ('manifest-root-mismatch-source', ?, 'LOCAL_FILE',
                       'manifest-root-mismatch-entry', 1)",
    )
    .bind(item_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, change_kind, metadata_state
             ) VALUES (?, 'ITEM', ?, ?, 'NEW', 'PENDING')",
    )
    .bind(&job.id)
    .bind(item_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;

    let mut worker = Some(jobs.start_local_metadata_worker(&job.id));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let target_state: String = sqlx::query_scalar(
                "SELECT metadata_state FROM scan_job_targets
                     WHERE job_id = ? AND item_id = ?",
            )
            .bind(&job.id)
            .bind(item_id)
            .fetch_one(database.pool())
            .await?;
            if target_state == "FAILED" {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    ScanJobService::stop_local_metadata_worker(&mut worker).await;

    let title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(title, "Original title");
    let root_available: i64 =
        sqlx::query_scalar("SELECT is_available FROM library_roots WHERE id = ?")
            .bind(root.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert_eq!(root_available, 0);
    Ok(())
}

#[test]
fn local_metadata_worker_job_state_fallback_is_five_seconds() {
    assert_eq!(
        LOCAL_METADATA_JOB_REFRESH_FALLBACK,
        std::time::Duration::from_secs(5)
    );
}

#[tokio::test]
async fn local_metadata_worker_persists_capability_missing()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, reidentify::MetadataReidentifyService,
            scraper::ScraperProvider,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Local Completeness (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Local.Completeness.2024.mkv"), b"movie").await?;
    tokio::fs::write(
        movie_dir.join("Local.Completeness.2024.nfo"),
        "<movie><title>NFO Completeness Title</title></movie>",
    )
    .await?;
    tokio::fs::write(movie_dir.join("poster.jpg"), b"poster").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id = sqlx::query_scalar::<_, String>(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER fail_capability_nfo_update
             BEFORE UPDATE OF title ON media_items
             WHEN OLD.item_type = 'MOVIE'
             BEGIN SELECT RAISE(ABORT, 'injected capability NFO failure'); END",
    )
    .execute(database.pool())
    .await?;

    let images =
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?;
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let reidentify = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::unconfigured(),
        Some(selection.clone()),
    );
    let jobs = ScanJobService::new(database.clone())
        .with_metadata_selection(selection)
        .with_metadata_reidentify(reidentify);
    jobs.start_local_metadata_outbox_worker().await?;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_backfills
                     WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
            )
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
            if status == "FAILED" {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM item_metadata_completeness WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?
            + sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM item_metadata_completeness_snapshots WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?,
        0,
        "a failed local NFO read cannot confirm missing capabilities"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?,
        1,
        "poster is still available before the NFO retry"
    );
    sqlx::query("DROP TRIGGER fail_capability_nfo_update")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "UPDATE scan_local_metadata_backfills SET next_attempt_at = 0
             WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    // The raw UPDATE above bypasses the service write that signals the outbox worker. The worker
    // otherwise only re-reads the queue after its 10 s idle fallback, which is this test's whole
    // timeout budget.
    jobs.notify_local_metadata_outbox_worker();

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let backfill_status: String = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_backfills
                     WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
            )
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
            let poster = database
                .find_item_metadata_completeness(&item_id, "POSTER")
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            let metadata = database
                .find_item_metadata_completeness(&item_id, "METADATA")
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            if backfill_status == "COMPLETED"
                && poster.as_ref().is_some_and(|state| {
                    state.local_state == "READY" && state.is_missing == Some(false)
                })
                && metadata.as_ref().is_some_and(|state| {
                    state.local_state == "READY" && state.is_missing == Some(true)
                })
            {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;

    let outbox_movie_dir = media_root.join("Outbox Completeness (2025)");
    tokio::fs::create_dir_all(&outbox_movie_dir).await?;
    tokio::fs::write(
        outbox_movie_dir.join("Outbox.Completeness.2025.mkv"),
        b"movie",
    )
    .await?;
    tokio::fs::write(
        outbox_movie_dir.join("Outbox.Completeness.2025.nfo"),
        "<movie><title>Outbox Completeness</title></movie>",
    )
    .await?;
    tokio::fs::write(outbox_movie_dir.join("poster.jpg"), b"poster").await?;
    let scan_job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan_job.id, 100, None).await?;
    let outbox_item_id = sqlx::query_scalar::<_, String>(
        "SELECT item.id FROM media_items item
                 JOIN media_sources source ON source.item_id = item.id
                 JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
                 WHERE entry.relative_path LIKE 'Outbox Completeness (2025)/%'
                   AND item.library_id = ? AND item.item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let batch_status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_batches WHERE job_id = ? LIMIT 1",
            )
            .bind(&scan_job.id)
            .fetch_optional(database.pool())
            .await?;
            let poster = database
                .find_item_metadata_completeness(&outbox_item_id, "POSTER")
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            if batch_status.as_deref() == Some("COMPLETED")
                && poster.as_ref().is_some_and(|state| {
                    state.local_state == "READY" && state.is_missing == Some(false)
                })
            {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;

    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'",
        )
        .fetch_one(database.pool())
        .await?,
        0,
        "capability checks store missing state without dispatch in this task"
    );
    Ok(())
}

#[tokio::test]
async fn local_metadata_backfill_is_local_only_with_unified_scraping_switch()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, reidentify::MetadataReidentifyService,
            scraper::ScraperProvider,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Backfill Local Only (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Backfill.Local.Only.2024.mkv"), b"movie").await?;
    tokio::fs::write(
        movie_dir.join("Backfill.Local.Only.2024.nfo"),
        "<movie><title>Backfill Local Only</title></movie>",
    )
    .await?;
    tokio::fs::write(movie_dir.join("poster.jpg"), b"poster").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    let images =
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?;
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let provider = GateSearchScraper {
        search_started: Arc::new(Notify::new()),
        release_search: Arc::new(Semaphore::new(0)),
    };
    let reidentify = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::from_adapter(provider),
        Some(selection.clone()),
    );
    let jobs = ScanJobService::new(database.clone())
        .with_metadata_selection(selection)
        .with_metadata_reidentify(reidentify);
    jobs.start_local_metadata_outbox_worker().await?;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_backfills
                 WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
            )
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
            let completeness = database
                .find_item_metadata_completeness(&item_id, "METADATA")
                .await
                .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
            if status == "COMPLETED"
                && completeness
                    .as_ref()
                    .is_some_and(|state| state.local_state == "READY")
            {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM metadata_reidentify_jobs")
            .fetch_one(database.pool())
            .await?,
        0,
        "local backfill must record completeness without queueing online metadata"
    );
    Ok(())
}

#[tokio::test]
async fn local_metadata_skips_unreadable_images_without_stalling_batches_or_backfill()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, reidentify::MetadataReidentifyService,
            scraper::ScraperProvider,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let backfill_dir = media_root.join("Backfill Bad Poster (2024)");
    tokio::fs::create_dir_all(&backfill_dir).await?;
    tokio::fs::write(backfill_dir.join("Backfill.Bad.Poster.2024.mkv"), b"movie").await?;
    // A directory named like a poster is still discovered by the image stage and
    // fails when the worker tries to read it as a file.
    tokio::fs::create_dir(backfill_dir.join("poster.jpg")).await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;

    let images =
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?;
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let reidentify = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::unconfigured(),
        Some(selection.clone()),
    );
    let jobs = ScanJobService::new(database.clone())
        .with_metadata_selection(selection)
        .with_metadata_reidentify(reidentify);
    jobs.start_local_metadata_outbox_worker().await?;

    let library_id = library.id.to_string();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let status: String = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_backfills
                 WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
            )
            .bind(&library_id)
            .fetch_one(database.pool())
            .await?;
            if status == "COMPLETED" {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let backfill_item_id: String = sqlx::query_scalar(
        "SELECT item.id FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path LIKE 'Backfill Bad Poster (2024)/%'
           AND item.library_id = ? AND item.item_type = 'MOVIE'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let backfill_metadata = database
        .find_item_metadata_completeness(&backfill_item_id, "METADATA")
        .await?;
    assert!(
        backfill_metadata
            .as_ref()
            .is_some_and(|state| state.local_state == "READY" && state.is_missing == Some(true)),
        "a bad local image must not stop local metadata completeness"
    );
    let backfill_error: Option<String> = sqlx::query_scalar(
        "SELECT error FROM scan_local_metadata_backfills
         WHERE library_root_id = (SELECT id FROM library_roots WHERE library_id = ?)",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    assert!(
        backfill_error
            .as_deref()
            .is_some_and(|error| error.contains("local image")),
        "the skipped image should be visible on the completed backfill page: {backfill_error:?}"
    );

    let outbox_dir = media_root.join("Outbox Bad Poster (2024)");
    tokio::fs::create_dir_all(&outbox_dir).await?;
    tokio::fs::write(outbox_dir.join("Outbox.Bad.Poster.2024.mkv"), b"movie").await?;
    tokio::fs::create_dir(outbox_dir.join("poster.jpg")).await?;
    let scan_job = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion(&scan_job.id, 100, None).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM scan_local_metadata_batches WHERE job_id = ? LIMIT 1",
            )
            .bind(&scan_job.id)
            .fetch_optional(database.pool())
            .await?;
            if status.as_deref() == Some("COMPLETED") {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let outbox_item_id: String = sqlx::query_scalar(
        "SELECT item.id FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
         WHERE entry.relative_path LIKE 'Outbox Bad Poster (2024)/%'
           AND item.library_id = ? AND item.item_type = 'MOVIE'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let outbox_metadata = database
        .find_item_metadata_completeness(&outbox_item_id, "METADATA")
        .await?;
    assert!(
        outbox_metadata
            .as_ref()
            .is_some_and(|state| state.local_state == "READY" && state.is_missing == Some(true)),
        "a bad local image must not stop the new-item outbox batch"
    );
    let batch_error: Option<String> = sqlx::query_scalar(
        "SELECT error FROM scan_local_metadata_batches WHERE job_id = ? LIMIT 1",
    )
    .bind(&scan_job.id)
    .fetch_one(database.pool())
    .await?;
    assert!(
        batch_error
            .as_deref()
            .is_some_and(|error| error.contains("local image")),
        "the skipped image should be visible on the completed outbox batch: {batch_error:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "stage 23 synthetic automatic online queue measurement; requires LUX_PERF_MEDIA_ROOT"]
async fn stage23_online_fill_missing_benchmark() -> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, nfo::LocalNfoMetadataStore,
            reidentify::MetadataReidentifyService,
        },
        config::{Config, DatabaseConfiguration, PostgresConnection},
        library::LibraryKind,
        storage::Database,
    };
    use std::time::{Duration, Instant};
    let count: usize = std::env::var("LUX_PERF_FILE_COUNT")?.parse()?;
    let root = std::path::PathBuf::from(std::env::var("LUX_PERF_MEDIA_ROOT")?);
    let backend = std::env::var("LUX_PERF_BACKEND").unwrap_or_else(|_| "sqlite".into());
    let configuration = match backend.as_str() {
        "sqlite" => DatabaseConfiguration::Sqlite,
        "postgres" => {
            let name = std::env::var("POSTGRES_TEST_DATABASE")?;
            if !name.starts_with("s23_") {
                return Err("benchmark requires an s23_ disposable database".into());
            }
            DatabaseConfiguration::Postgres(PostgresConnection {
                host: "127.0.0.1".into(),
                port: std::env::var("POSTGRES_TEST_PORT")?.parse()?,
                database: name,
                username: std::env::var("POSTGRES_TEST_USER")?,
                password: std::env::var("POSTGRES_TEST_PASSWORD")?,
                ssl_mode: "disable".into(),
            })
        }
        _ => return Err("unsupported benchmark database backend".into()),
    };
    let temp = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: temp.path().join("config"),
    };
    let database = Database::connect_with_configuration(&config, &configuration).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Online fixture", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-UTF8 fixture")?)
        .await?;
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    let provider = GateSearchScraper {
        search_started: Arc::new(Notify::new()),
        release_search: Arc::new(Semaphore::new(0)),
    };
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
        config.config_dir.clone(),
    );
    let metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::from_adapter(provider.clone()),
        Some(selection.clone()),
    );
    let jobs = ScanJobService::new(database.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .with_metadata_selection(selection)
        .with_metadata_reidentify(metadata);
    jobs.start_local_metadata_outbox_worker().await?;
    let job = jobs.create_movie_scan_job(library.id).await?;
    let started = Instant::now();
    let scan_jobs = jobs.clone();
    let job_id = job.id.clone();
    let scan = tokio::spawn(async move {
        scan_jobs.run_to_completion(&job_id, 500, None).await?;
        Ok::<_, super::ScanJobError>(started.elapsed().as_nanos())
    });
    tokio::time::timeout(Duration::from_secs(600), provider.search_started.notified()).await?;
    let first_provider_request_ns = started.elapsed().as_nanos();
    let scan_complete_ns = tokio::time::timeout(Duration::from_secs(600), scan).await???;
    let bind = if backend == "postgres" { "$1" } else { "?" };
    let local_query = format!(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN status <> 'COMPLETED' OR images_completed_at IS NULL THEN 1 ELSE 0 END), 0) FROM scan_local_metadata_batches WHERE job_id = {bind}"
    );
    let deadline = Instant::now() + Duration::from_secs(600);
    let local_complete_ns = loop {
        let (batches, unfinished): (i64, i64) =
            sqlx::query_as(sqlx::AssertSqlSafe(local_query.clone()))
                .bind(&job.id)
                .fetch_one(database.pool())
                .await?;
        if batches > 0 && unfinished == 0 {
            break started.elapsed().as_nanos();
        }
        if Instant::now() > deadline {
            return Err("local queue timed out while provider was blocked".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let queue_query = format!(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN status IN ('QUEUED', 'RUNNING') THEN 1 ELSE 0 END), 0), COALESCE(MAX(total_count), 0) FROM metadata_reidentify_jobs WHERE library_id = {bind} AND mode = 'FILL_MISSING'"
    );
    let (jobs_before_release, active_before_release, max_items_before_release): (i64, i64, i64) =
        sqlx::query_as(sqlx::AssertSqlSafe(queue_query.clone()))
            .bind(library.id.to_string())
            .fetch_one(database.pool())
            .await?;
    assert!(
        jobs_before_release > 0 && active_before_release > 0,
        "the provider gate must leave real online jobs active"
    );
    let release_ns = started.elapsed().as_nanos();
    // Title fallback may issue several searches per item. After the gate
    // opens, keep every synthetic search unblocked until the queue drains.
    provider
        .release_search
        .add_permits(Semaphore::MAX_PERMITS / 2);
    let item_query = format!(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN item.status = 'COMPLETED' AND item.error = 'LOW_CONFIDENCE' AND item.automatic_retry_count = 0 AND item.automatic_retry_after IS NULL THEN 1 ELSE 0 END), 0) FROM metadata_reidentify_job_items item JOIN metadata_reidentify_jobs job ON job.id = item.job_id WHERE job.library_id = {bind} AND job.mode = 'FILL_MISSING'"
    );
    let mut peak_jobs = active_before_release;
    let (online_complete_ns, job_count, item_count) = loop {
        let (job_count, active, max_items): (i64, i64, i64) =
            sqlx::query_as(sqlx::AssertSqlSafe(queue_query.clone()))
                .bind(library.id.to_string())
                .fetch_one(database.pool())
                .await?;
        let (items, successful): (i64, i64) =
            sqlx::query_as(sqlx::AssertSqlSafe(item_query.clone()))
                .bind(library.id.to_string())
                .fetch_one(database.pool())
                .await?;
        peak_jobs = peak_jobs.max(active);
        assert!(max_items <= 100 && max_items_before_release <= 100);
        assert!(
            items <= count as i64,
            "duplicate automatic work in synthetic fixture"
        );
        if items == count as i64 && successful == items && active == 0 {
            break (started.elapsed().as_nanos(), job_count, items);
        }
        if Instant::now() > deadline {
            return Err(format!("online drain timed out: jobs={job_count}, active={active}, items={items}, lowConfidence={successful}").into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(scan_complete_ns < release_ns && local_complete_ns < release_ns);
    println!(
        "STAGE23 ONLINE RESULT {}",
        serde_json::json!({
            "commit": crate::COMMIT, "architecture": std::env::consts::ARCH,
            "databaseBackend": backend, "fileCount": count,
            "firstProviderRequestMs": first_provider_request_ns / 1_000_000,
            "scanJobCompletionMs": scan_complete_ns / 1_000_000,
            "localQueueCompleteMs": local_complete_ns / 1_000_000,
            "providerGateReleasedMs": release_ns / 1_000_000,
            "onlineQueueCompleteMs": online_complete_ns / 1_000_000,
            "onlineDrainAfterProviderReleaseMs": (online_complete_ns - release_ns) / 1_000_000,
            "onlineFillMissingJobCount": job_count, "onlineItemCount": item_count,
            "maxObservedActiveJobs": peak_jobs, "maxItemsPerJobBound": 100,
            "scanAndLocalQueueCompletedWhileProviderBlocked": true,
            "providerMode": "synthetic empty search; held until scan and local queue complete",
            "timingNote": "providerGateReleasedMs includes intentional gate hold; onlineDrainAfterProviderReleaseMs measures scheduling/storage drain with an immediate empty provider, not real network latency",
        })
    );
    Ok(())
}

#[tokio::test]
async fn local_metadata_worker_dispatches_fill_missing_without_blocking_scan()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            admin_events::{UserEventHub, UserEventScope},
            candidates::MetadataSelectionService,
            images::ImageWriteService,
            libraries::LibraryService,
            nfo::LocalNfoMetadataStore,
            reidentify::MetadataReidentifyService,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Dispatch Missing Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Dispatch.Missing.Movie.2024.mkv"), b"movie").await?;
    tokio::fs::write(
        movie_dir.join("Dispatch.Missing.Movie.2024.nfo"),
        "<movie><title>Dispatch Missing Movie</title></movie>",
    )
    .await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

    let gate_scraper = GateSearchScraper {
        search_started: Arc::new(Notify::new()),
        release_search: Arc::new(Semaphore::new(0)),
    };
    let search_started = gate_scraper.search_started.notified();
    let images =
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?;
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::from_adapter(gate_scraper.clone()),
        Some(selection.clone()),
    );
    let user_events = UserEventHub::new();
    let jobs = ScanJobService::new(database.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .with_user_events(user_events.clone())
        .with_metadata_selection(selection)
        .with_metadata_reidentify(metadata);
    jobs.start_local_metadata_outbox_worker().await?;
    let scan_job = jobs.create_movie_scan_job(library.id).await?;
    let scan_job_id = scan_job.id.clone();
    let scanner = jobs.clone();
    let scan_run =
        tokio::spawn(async move { scanner.run_to_completion(&scan_job_id, 100, None).await });

    tokio::time::timeout(std::time::Duration::from_secs(10), search_started).await?;
    scan_run.await??;
    let scan_status: String = sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
        .bind(&scan_job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(scan_status, "COMPLETED");

    let fill_job: (String, i64, String) = sqlx::query_as(
        "SELECT id, total_count, status FROM metadata_reidentify_jobs
             WHERE mode = 'FILL_MISSING' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(fill_job.1, 1);
    assert_eq!(
        fill_job.2, "RUNNING",
        "the provider worker is independently running"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE mode = 'FILL_MISSING' AND library_id = ?",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?,
        1,
        "workflow 3 does not enqueue a second terminal library job"
    );
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let mut user_events_receiver = user_events.subscribe_for("viewer");
    gate_scraper.release_search.add_permits(16);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&fill_job.0)
                    .fetch_one(database.pool())
                    .await?;
            if !matches!(status.as_str(), "QUEUED" | "RUNNING") {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let fill_item: (String, Option<String>, i64, Option<i64>) = sqlx::query_as(
        "SELECT status, error, automatic_retry_count, automatic_retry_after
             FROM metadata_reidentify_job_items
             WHERE job_id = ?",
    )
    .bind(&fill_job.0)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        fill_item.0, "COMPLETED",
        "fill-missing result: {fill_item:?}"
    );
    assert_eq!(
        fill_item.1.as_deref(),
        Some("NO_CANDIDATE"),
        "an empty provider search is a no-candidate result, not provider unavailability"
    );
    assert_eq!(
        fill_item.2, 0,
        "no-candidate results do not consume retry budget"
    );
    assert_eq!(
        fill_item.3, None,
        "no-candidate results do not enter cooldown"
    );
    let home_event = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        user_events_receiver.recv(),
    )
    .await??
    .scope();
    assert_eq!(home_event, UserEventScope::Home);
    Ok(())
}

#[tokio::test]
async fn incremental_metadata_dispatch_uses_the_scan_job_policy_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{
            candidates::MetadataSelectionService, images::ImageWriteService,
            libraries::LibraryService, nfo::LocalNfoMetadataStore,
            reidentify::MetadataReidentifyService, scraper::ScraperProvider,
        },
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Shows");
    let series_dir = media_root.join("Incremental Policy Show (2024)");
    let season_dir = series_dir.join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Incremental policy", LibraryKind::Series, false)
        .await?;
    let root = libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "UPDATE libraries
             SET realtime_metadata_auto_match_enabled = 1, scraper_id = 'scan-test-provider'
             WHERE id = ?",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;

    let gate_scraper = GateSearchScraper {
        search_started: Arc::new(Notify::new()),
        release_search: Arc::new(Semaphore::new(16)),
    };
    let images =
        ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?;
    let selection = MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::from_adapter(gate_scraper),
        Some(selection.clone()),
    );
    let jobs = ScanJobService::new(database.clone())
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .with_metadata_selection(selection)
        .with_metadata_reidentify(metadata.clone());
    let initial_scan = jobs.create_movie_scan_job(library.id).await?;
    jobs.run_to_completion_with_metadata(&initial_scan.id, 100, None, Some(metadata.clone()))
        .await?;
    tokio::fs::write(
        season_dir.join("Incremental.Policy.Show.S01E01.mkv"),
        b"episode",
    )
    .await?;
    tokio::fs::write(
        season_dir.join("Incremental.Policy.Show.S01E02.mkv"),
        b"episode",
    )
    .await?;
    let scan_job = jobs
            .enqueue_incremental_changes(
                library.id,
                [1, 2]
                    .into_iter()
                    .map(|episode_number| super::IncrementalScanChange {
                        root_id: root.root.id.to_string(),
                        relative_path: format!(
                            "Incremental Policy Show (2024)/Season 01/Incremental.Policy.Show.S01E{episode_number:02}.mkv"
                        ),
                        kind: crate::application::watch::ChangeKind::Create,
                    })
                    .collect(),
            )
            .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT auto_metadata_match FROM scan_jobs WHERE id = ?",)
            .bind(&scan_job.id)
            .fetch_one(database.pool())
            .await?,
        1
    );
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;

    jobs.run_to_completion_with_metadata(&scan_job.id, 100, None, Some(metadata.clone()))
        .await?;
    let incremental_item_id = sqlx::query_scalar::<_, String>(
        "SELECT item.id FROM media_items item
             JOIN media_sources source ON source.item_id = item.id
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             WHERE item.library_id = ? AND item.item_type = 'EPISODE'
               AND entry.relative_path LIKE 'Incremental Policy Show (2024)/%'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let hierarchy_types: Vec<String> = sqlx::query_scalar(
        "SELECT item_type FROM media_items WHERE library_id = ?
             ORDER BY CASE item_type WHEN 'SERIES' THEN 0 WHEN 'SEASON' THEN 1 ELSE 2 END",
    )
    .bind(&library_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        hierarchy_types,
        vec!["SERIES", "SEASON", "EPISODE", "EPISODE"],
        "the incremental fixture must contain the episode hierarchy"
    );
    let incremental_metadata = database
        .find_item_metadata_completeness(&incremental_item_id, "METADATA")
        .await?;
    assert!(
        incremental_metadata
            .as_ref()
            .is_some_and(|state| state.local_state == "READY" && state.is_missing == Some(true)),
        "incremental local metadata must persist missing episode metadata before online dispatch"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE mode = 'FILL_MISSING' AND library_id = ?",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await?,
        1,
        "an opted-in incremental job keeps its creation-time policy snapshot"
    );

    let first_fill_missing_job_id = sqlx::query_scalar::<_, String>(
        "SELECT id FROM metadata_reidentify_jobs
             WHERE mode = 'FILL_MISSING' AND library_id = ?
             ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let first_fill_missing_item_types: Vec<String> = sqlx::query_scalar(
        "SELECT item.item_type FROM metadata_reidentify_job_items job_item
             JOIN media_items item ON item.id = job_item.item_id
             WHERE job_item.job_id = ?
             ORDER BY CASE item.item_type
                 WHEN 'SERIES' THEN 0 WHEN 'SEASON' THEN 1 WHEN 'EPISODE' THEN 2 ELSE 3 END",
    )
    .bind(&first_fill_missing_job_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        first_fill_missing_item_types,
        vec!["SERIES", "SEASON", "EPISODE", "EPISODE"],
        "incremental episode metadata should include its season and series containers"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&first_fill_missing_job_id)
                    .fetch_one(database.pool())
                    .await?;
            if !matches!(status.as_str(), "QUEUED" | "RUNNING") {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
             SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE',
                 automatic_retry_count = 0, automatic_retry_after = NULL
             WHERE job_id = ?",
    )
    .bind(&first_fill_missing_job_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE server_settings SET value = CAST(unixepoch() - 1 AS TEXT)
             WHERE key = 'metadata_fill_missing_legacy_retry_after'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
             SET status = 'DEFERRED', error = 'DEFERRED_PROVIDER_UNAVAILABLE',
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ?",
    )
    .bind(&first_fill_missing_job_id)
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    tokio::fs::write(
        season_dir.join("Incremental.Policy.Show.S01E01.mkv"),
        b"changed episode",
    )
    .await?;
    let retry_scan_job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![super::IncrementalScanChange {
                root_id: root.root.id.to_string(),
                relative_path:
                    "Incremental Policy Show (2024)/Season 01/Incremental.Policy.Show.S01E01.mkv"
                        .to_owned(),
                kind: crate::application::watch::ChangeKind::Modify,
            }],
        )
        .await?;
    jobs.run_to_completion_with_metadata(&retry_scan_job.id, 100, None, Some(metadata.clone()))
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE mode = 'FILL_MISSING' AND library_id = ?",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await?,
        2,
        "a later automatic scan must retry a due provider failure when completeness is still READY"
    );
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;

    let opted_out_series_dir = media_root.join("Opted Out Policy Show (2024)");
    let opted_out_season_dir = opted_out_series_dir.join("Season 01");
    tokio::fs::create_dir_all(&opted_out_season_dir).await?;
    let opted_out_episode_path = opted_out_season_dir.join("Opted.Out.Policy.Show.S01E01.mkv");
    tokio::fs::write(&opted_out_episode_path, b"episode").await?;
    let opted_out_job = jobs
        .enqueue_incremental_changes(
            library.id,
            vec![super::IncrementalScanChange {
                root_id: root.root.id.to_string(),
                relative_path:
                    "Opted Out Policy Show (2024)/Season 01/Opted.Out.Policy.Show.S01E01.mkv"
                        .to_owned(),
                kind: crate::application::watch::ChangeKind::Create,
            }],
        )
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT auto_metadata_match FROM scan_jobs WHERE id = ?",)
            .bind(&opted_out_job.id)
            .fetch_one(database.pool())
            .await?,
        0
    );
    jobs.run_to_completion_with_metadata(&opted_out_job.id, 100, None, Some(metadata))
        .await?;
    let opted_out_item_id = sqlx::query_scalar::<_, String>(
        "SELECT item.id FROM media_items item
             JOIN media_sources source ON source.item_id = item.id
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             WHERE item.library_id = ? AND item.item_type = 'EPISODE'
               AND entry.relative_path LIKE 'Opted Out Policy Show (2024)/%'",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await?;
    let opted_out_metadata = database
        .find_item_metadata_completeness(&opted_out_item_id, "METADATA")
        .await?;
    assert!(
        opted_out_metadata
            .as_ref()
            .is_some_and(|state| state.local_state == "READY" && state.is_missing == Some(true)),
        "an opted-out incremental job still persists episode metadata missing state"
    );
    let hierarchy_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE id = ?
         UNION SELECT parent_id FROM media_items WHERE id = ? AND parent_id IS NOT NULL
         UNION SELECT series_id FROM media_items WHERE id = ? AND series_id IS NOT NULL",
    )
    .bind(&opted_out_item_id)
    .bind(&opted_out_item_id)
    .bind(&opted_out_item_id)
    .fetch_all(database.pool())
    .await?;
    let mut ready_missing_hierarchy = 0_i64;
    for hierarchy_id in &hierarchy_ids {
        if database
            .find_item_metadata_completeness(hierarchy_id, "METADATA")
            .await?
            .is_some_and(|state| state.local_state == "READY" && state.is_missing == Some(true))
        {
            ready_missing_hierarchy += 1;
        }
    }
    assert_eq!(
        ready_missing_hierarchy, 3,
        "an opted-out incremental scan still records local missing metadata for the hierarchy"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE mode = 'FILL_MISSING' AND library_id = ?",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await?,
        2,
        "a saved incremental opt-out does not add another job after a due retry"
    );
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[test]
fn manifest_directory_reader_enumerates_from_the_open_directory_handle()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp_dir.path())?;
    std::fs::create_dir(root.join("Nested"))?;
    std::fs::write(root.join("Example.Movie.2025.mkv"), b"fixture")?;

    let reader = ManifestDirectoryReader::open(&root, "")?;
    let (_reader, batch) = reader.next_batch(500)?;

    assert!(batch.completed);
    assert_eq!(batch.child_directories, vec!["Nested"]);
    let observed_file = batch
        .entries
        .iter()
        .find(|entry| entry.relative_path == "Example.Movie.2025.mkv")
        .ok_or("file observation is missing")?;
    assert!(
        observed_file.fingerprint_pending && observed_file.fingerprint.is_empty(),
        "directory enumeration must defer file fingerprint computation until after baseline comparison"
    );
    assert!(
        batch
            .entries
            .iter()
            .any(|entry| entry.relative_path.is_empty())
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn manifest_directory_batch_stat_detects_file_changes_without_directory_mtime_change()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp_dir.path())?;
    let bucket = root.join("Bucket");
    std::fs::create_dir(&bucket)?;
    let file_path = bucket.join("Example.Movie.2025.mkv");
    std::fs::write(&file_path, b"original")?;

    let reader = ManifestDirectoryReader::open(&root, "Bucket")?;
    let root_observation = reader.root_observation.clone();
    let directory_observation = reader.directory_observation.clone();
    let (_reader, batch) = reader.next_batch(500)?;
    let file_observation = batch
        .entries
        .into_iter()
        .find(|entry| entry.entry_kind == "FILE")
        .ok_or("file observation is missing")?;
    let directory_modified_before = std::fs::metadata(&bucket)?.modified()?;

    std::fs::write(&file_path, b"replacement content with another size")?;

    let directory_modified_after = std::fs::metadata(&bucket)?.modified()?;
    assert_eq!(directory_modified_before, directory_modified_after);
    let current_files = stat_manifest_directory_file_batch_sync(
        &root,
        &root_observation,
        &directory_observation,
        std::slice::from_ref(&file_observation),
    )?;
    let current_file = current_files
        .into_iter()
        .next()
        .flatten()
        .ok_or("changed file disappeared during the second stat")?;
    assert!(!manifest_file_observation_matches(
        &file_observation,
        &current_file
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn manifest_directory_batch_stat_rejects_replaced_parent_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let root = std::fs::canonicalize(temp_dir.path())?;
    let bucket = root.join("Bucket");
    std::fs::create_dir(&bucket)?;
    std::fs::write(bucket.join("Example.Movie.2025.mkv"), b"fixture")?;

    let reader = ManifestDirectoryReader::open(&root, "Bucket")?;
    let root_observation = reader.root_observation.clone();
    let directory_observation = reader.directory_observation.clone();
    let (_reader, batch) = reader.next_batch(500)?;
    let file_observation = batch
        .entries
        .into_iter()
        .find(|entry| entry.entry_kind == "FILE")
        .ok_or("file observation is missing")?;

    std::fs::rename(&bucket, root.join("Bucket.old"))?;
    std::fs::create_dir(&bucket)?;
    std::fs::write(bucket.join("Example.Movie.2025.mkv"), b"replacement").map(|_| ())?;

    let result = stat_manifest_directory_file_batch_sync(
        &root,
        &root_observation,
        &directory_observation,
        &[file_observation],
    );
    assert!(matches!(result, Err(ScannerError::RootIdentityChanged(_))));
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[tokio::test]
async fn manifest_strm_read_rejects_same_inode_replaced_by_symlink()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let library_path = temp_dir.path().join("Library");
    std::fs::create_dir(&library_path)?;
    let root = std::fs::canonicalize(library_path)?;
    let strm_path = root.join("Example.Movie.2025.strm");
    std::fs::write(&strm_path, "https://example.invalid/video")?;
    let external_path = temp_dir.path().join("Moved.strm");
    let root_observation = stat_manifest_root_sync(&root)?;
    let observation = stat_manifest_relative_file_sync(
        &root,
        "Example.Movie.2025.strm",
        root_observation.device,
        root_observation.inode,
    )?
    .expect("STRM file observation");

    std::fs::rename(&strm_path, &external_path)?;
    std::os::unix::fs::symlink(&external_path, &strm_path)?;

    let result = read_manifest_strm_target(
        root,
        "Example.Movie.2025.strm".to_owned(),
        root_observation.device,
        root_observation.inode,
        observation,
    )
    .await;
    assert!(result.is_err(), "manifest read must not follow the symlink");
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[tokio::test]
async fn manifest_strm_read_allows_in_root_symlink_target() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let library_path = temp_dir.path().join("Library");
    let targets_dir = library_path.join("Targets");
    std::fs::create_dir_all(&targets_dir)?;
    let root = std::fs::canonicalize(library_path)?;
    let target_path = root.join("Targets").join("Real.Movie.2025.strm");
    std::fs::write(&target_path, "lux://115/pickcode-in-root\n")?;
    let link_path = root.join("Linked.Movie.2025.strm");
    std::os::unix::fs::symlink(&target_path, &link_path)?;

    let root_observation = stat_manifest_root_sync(&root)?;
    let observation = stat_manifest_relative_file_sync(
        &root,
        "Linked.Movie.2025.strm",
        root_observation.device,
        root_observation.inode,
    )?
    .expect("symlinked STRM file observation");
    assert!(observation.is_symlink);

    let target = read_manifest_strm_target(
        root,
        "Linked.Movie.2025.strm".to_owned(),
        root_observation.device,
        root_observation.inode,
        observation,
    )
    .await?;
    assert_eq!(
        target.kind,
        crate::application::strm_target::StrmTargetKind::Url
    );
    assert_eq!(target.value.as_deref(), Some("lux://115/pickcode-in-root"));
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[test]
fn manifest_strm_read_respects_symlink_policy_allowed_target_roots()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let library_path = temp_dir.path().join("Library");
    let external_dir = temp_dir.path().join("External");
    std::fs::create_dir_all(&library_path)?;
    std::fs::create_dir_all(&external_dir)?;
    let root = std::fs::canonicalize(library_path)?;
    let external_root = std::fs::canonicalize(external_dir)?;
    let target_path = external_root.join("External.Movie.2025.strm");
    std::fs::write(&target_path, "https://example.invalid/external.mkv\n")?;
    let link_path = root.join("Linked.External.2025.strm");
    std::os::unix::fs::symlink(&target_path, &link_path)?;

    let root_observation = stat_manifest_root_sync(&root)?;
    let allow_external = super::symlink::SymlinkPolicy::new(
        super::symlink::DirectoryLinkPolicy::None,
        vec![external_root.clone()],
    );
    let observation = match super::manifest::followed_symlink_observation(
        &allow_external,
        &root,
        &link_path,
        "Linked.External.2025.strm",
        true,
        true,
    ) {
        Some(super::manifest::FollowedSymlink::File(observation)) => observation,
        _ => panic!("expected allowed external symlink file observation"),
    };

    let denied = super::manifest::read_manifest_strm_target_with_policy_sync(
        &root,
        "Linked.External.2025.strm",
        root_observation.device,
        root_observation.inode,
        &observation,
        &super::symlink::SymlinkPolicy::strict(),
    );
    assert!(
        denied.is_err(),
        "strict policy must reject symlinked STRM outside the owning root"
    );

    let allowed = super::manifest::read_manifest_strm_target_with_policy_sync(
        &root,
        "Linked.External.2025.strm",
        root_observation.device,
        root_observation.inode,
        &observation,
        &allow_external,
    )?;
    assert_eq!(
        allowed.value.as_deref(),
        Some("https://example.invalid/external.mkv")
    );
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[tokio::test]
async fn manifest_strm_read_rejects_oversized_target_contents()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let library_path = temp_dir.path().join("Library");
    std::fs::create_dir(&library_path)?;
    let root = std::fs::canonicalize(library_path)?;
    let strm_path = root.join("Example.Movie.2025.strm");
    std::fs::write(
        &strm_path,
        format!("https://example.invalid/{}", "x".repeat(1024 * 1024)),
    )?;
    let root_observation = stat_manifest_root_sync(&root)?;
    let observation = stat_manifest_relative_file_sync(
        &root,
        "Example.Movie.2025.strm",
        root_observation.device,
        root_observation.inode,
    )?
    .expect("STRM file observation");

    let result = read_manifest_strm_target(
        root,
        "Example.Movie.2025.strm".to_owned(),
        root_observation.device,
        root_observation.inode,
        observation,
    )
    .await;

    assert!(matches!(
        result,
        Err(ScannerError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::InvalidData
    ));
    Ok(())
}

#[tokio::test]
async fn non_manifest_strm_read_rejects_oversized_target_contents()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let strm_path = temp_dir.path().join("oversized.strm");
    std::fs::write(
        &strm_path,
        format!(
            "https://example.invalid/{}",
            "x".repeat(MAX_STRM_TARGET_BYTES)
        ),
    )?;

    let result = read_strm_target(&strm_path).await;

    assert!(matches!(
        result,
        Err(ScannerError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::InvalidData
    ));
    Ok(())
}

#[test]
fn manifest_removal_confirmation_rejects_reappeared_paths() {
    let decision = classify_manifest_removal_outcomes(&[
        ("reappeared".to_owned(), ManifestRemovalOutcome::Present),
        ("still-missing".to_owned(), ManifestRemovalOutcome::Missing),
    ]);

    assert_eq!(decision.confirmed_missing_ids, vec!["still-missing"]);
    assert_eq!(decision.unstable_ids, vec!["reappeared"]);
    assert!(!decision.root_identity_lost);
}

#[test]
fn manifest_removal_io_error_invalidates_all_sibling_deletes() {
    let decision = classify_manifest_removal_outcomes(&[
        ("missing".to_owned(), ManifestRemovalOutcome::Missing),
        ("unreadable".to_owned(), ManifestRemovalOutcome::PathIoError),
    ]);

    assert!(decision.confirmed_missing_ids.is_empty());
    assert_eq!(decision.unstable_ids, vec!["missing", "unreadable"]);
    assert!(!decision.root_identity_lost);
}

#[test]
fn manifest_root_without_stable_identity_is_never_authoritative() {
    let observed = NewScanManifestEntry {
        relative_path: String::new(),
        entry_kind: "DIRECTORY".to_owned(),
        size: 0,
        modified_at: 0,
        device: None,
        inode: None,
        fingerprint: Vec::new(),
        fingerprint_pending: false,
        is_symlink: false,
        resolved_path: None,
    };

    assert!(!manifest_root_identity_matches(None, None, &observed));
}

#[test]
fn media_source_folder_uses_the_source_parent_directory() {
    assert_eq!(
        media_source_folder("Movies/Dune/Dune.2021.mkv").unwrap(),
        "Movies/Dune"
    );
    assert_eq!(media_source_folder("Dune.2021.mkv").unwrap(), ".");
}

#[test]
fn normalize_incremental_path_canonicalizes_external_separators() {
    assert_eq!(
        normalize_incremental_path(r"Movies\Dune\Dune.2021.mkv").unwrap(),
        "Movies/Dune/Dune.2021.mkv"
    );
}

#[test]
fn scan_activity_label_uses_only_the_relative_basename() {
    assert_eq!(
        safe_scan_activity_label("Movies/Dune/Dune.2021.mkv").as_deref(),
        Some("Dune.2021.mkv")
    );
    assert_eq!(
        safe_scan_activity_label("/private/root/Secret.strm?token=abc").as_deref(),
        Some("Secret.strm")
    );
    assert_eq!(safe_scan_activity_label("/"), None);
}

#[tokio::test]
async fn mixed_classification_cache_reuses_the_series_nfo_probe() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let root = temp_dir.path();
    let series_dir = root.join("Example Show");
    tokio::fs::create_dir_all(&series_dir)
        .await
        .expect("series directory");
    tokio::fs::write(series_dir.join("tvshow.nfo"), "<tvshow />")
        .await
        .expect("series NFO");
    let first = series_dir.join("first.mkv");
    let second = series_dir.join("second.mkv");
    let mut cache = MixedClassificationCache::default();

    assert!(matches!(
        classify_mixed_file(root, &first, &mut cache).await,
        MixedClassification::Unresolved
    ));
    assert!(matches!(
        classify_mixed_file(root, &second, &mut cache).await,
        MixedClassification::Unresolved
    ));
    assert_eq!(cache.nfo_roots.len(), 1);
}

#[cfg(unix)]
mod symlink_discovery {
    use super::super::symlink::{DirectoryLinkPolicy, SymlinkPolicy};
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::Path;

    fn discover(
        root: &Path,
        policy: SymlinkPolicy,
    ) -> Result<Vec<NewScanManifestEntry>, Box<dyn std::error::Error>> {
        let mut pending = vec![String::new()];
        let mut entries = Vec::new();
        while let Some(relative_directory) = pending.pop() {
            let mut reader = ManifestDirectoryReader::open_with_policy(
                root,
                &relative_directory,
                policy.clone(),
            )?;
            loop {
                let (next_reader, batch) = reader.next_batch(64)?;
                reader = next_reader;
                pending.extend(batch.child_directories);
                entries.extend(batch.entries);
                if batch.completed {
                    break;
                }
            }
        }
        Ok(entries
            .into_iter()
            .filter(|entry| entry.entry_kind == "FILE")
            .collect())
    }

    fn fixture(
        target_inside: bool,
    ) -> Result<(tempfile::TempDir, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(root.join("Links"))?;
        let target_directory = if target_inside {
            std::fs::create_dir_all(root.join("Inside"))?;
            root.join("Inside")
        } else {
            std::fs::create_dir_all(temp.path().join("Outside"))?;
            temp.path().join("Outside")
        };
        let target = target_directory.join("Some.Movie.2024.mkv");
        std::fs::write(&target, b"abcdef")?;
        symlink(&target, root.join("Links").join("Some.Movie.2024.mkv"))?;
        Ok((
            temp,
            std::fs::canonicalize(root)?,
            std::fs::canonicalize(target)?,
        ))
    }

    fn root_children() -> SymlinkPolicy {
        SymlinkPolicy::new(DirectoryLinkPolicy::RootChildren, Vec::new())
    }

    #[test]
    fn media_file_symlink_inside_the_root_is_observed_through_the_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, root, target) = fixture(true)?;
        let entries = discover(&root, root_children())?;
        let entry = entries
            .iter()
            .find(|entry| entry.relative_path == "Links/Some.Movie.2024.mkv")
            .ok_or("the media symlink must be discovered")?;
        assert_eq!(entry.size, 6, "size must come from the target");
        assert_eq!(
            entry.inode.map(decode_file_identity_u64),
            Some(std::fs::metadata(&target)?.ino()),
            "identity must come from the target"
        );
        Ok(())
    }

    #[test]
    fn media_file_symlink_outside_the_root_is_skipped_by_default()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, root, _target) = fixture(false)?;
        let entries = discover(&root, root_children())?;
        assert!(
            !entries
                .iter()
                .any(|entry| entry.relative_path == "Links/Some.Movie.2024.mkv"),
            "a target outside the library root must not be indexed"
        );
        Ok(())
    }

    #[test]
    fn configured_target_root_allows_an_external_media_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, root, target) = fixture(false)?;
        let allowed = target.parent().ok_or("target has no parent")?.to_owned();
        let entries = discover(
            &root,
            SymlinkPolicy::new(DirectoryLinkPolicy::RootChildren, vec![allowed]),
        )?;
        assert!(
            entries
                .iter()
                .any(|entry| entry.relative_path == "Links/Some.Movie.2024.mkv"),
            "an explicitly allowed target root must be followed"
        );
        Ok(())
    }

    #[test]
    fn dangling_media_symlink_is_skipped_without_failing_the_scan()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(root.join("Links"))?;
        symlink(
            temp.path().join("Missing").join("Gone.2024.mkv"),
            root.join("Links").join("Gone.2024.mkv"),
        )?;
        let root = std::fs::canonicalize(root)?;
        let entries = discover(&root, root_children())?;
        assert!(
            !entries
                .iter()
                .any(|entry| entry.relative_path.starts_with("Links/"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn batch_walker_follows_only_file_links_inside_the_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(&root)?;
        let root = std::fs::canonicalize(root)?;
        let inside_target = root.join("Inside.Movie.2024.mkv");
        std::fs::write(&inside_target, b"fixture")?;
        let inside_link = root.join("Inside.Link.2024.mkv");
        symlink(&inside_target, &inside_link)?;
        std::fs::create_dir_all(temp.path().join("Outside"))?;
        let outside_target = temp.path().join("Outside").join("Outside.Movie.2024.mkv");
        std::fs::write(&outside_target, b"fixture")?;
        let outside_link = root.join("Outside.Link.2024.mkv");
        symlink(&outside_target, &outside_link)?;
        let broken_link = root.join("Broken.Link.2024.mkv");
        symlink(root.join("Missing.Movie.2024.mkv"), &broken_link)?;

        let mut walker = super::super::library::FileBatchWalker::new(&root).await;
        let files = walker
            .next_batch(16)
            .await?
            .ok_or("the walker must yield the batch")?;
        assert!(files.contains(&inside_target));
        assert!(
            files.contains(&inside_link),
            "a file link inside the library root must be walked"
        );
        assert!(
            !files.contains(&outside_link),
            "a file link outside the library root must be skipped"
        );
        assert!(
            !files.contains(&broken_link),
            "a dangling file link must be skipped"
        );
        Ok(())
    }

    #[test]
    fn recheck_observes_the_symlink_target_with_the_same_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, root, _target) = fixture(true)?;
        let reader = ManifestDirectoryReader::open_with_policy(&root, "Links", root_children())?;
        let (reader, batch) = reader.next_batch(8)?;
        let expected = batch
            .entries
            .into_iter()
            .find(|entry| entry.relative_path == "Links/Some.Movie.2024.mkv")
            .ok_or("expected symlink observation")?;
        let observed = stat_manifest_directory_file_batch_sync(
            &root,
            &reader.root_observation,
            &reader.directory_observation,
            std::slice::from_ref(&expected),
        )?
        .into_iter()
        .next()
        .flatten()
        .ok_or("the recheck must still see the symlinked file")?;
        assert_eq!(observed.size, expected.size);
        assert_eq!(observed.inode, expected.inode);
        Ok(())
    }

    #[test]
    fn symlink_observation_records_its_resolved_path() -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, root, target) = fixture(true)?;
        let entries = discover(&root, root_children())?;
        let entry = entries
            .iter()
            .find(|entry| entry.relative_path == "Links/Some.Movie.2024.mkv")
            .ok_or("the media symlink must be discovered")?;
        assert!(entry.is_symlink);
        let expected = target.to_str().ok_or("target path is not utf8")?;
        assert_eq!(entry.resolved_path.as_deref(), Some(expected));
        Ok(())
    }

    #[test]
    fn root_child_directory_symlink_is_walked() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(root.join("Real"))?;
        std::fs::write(root.join("Real").join("Inside.2024.mkv"), b"x")?;
        symlink(root.join("Real"), root.join("Alias"))?;
        let root = std::fs::canonicalize(root)?;
        let entries = discover(&root, root_children())?;
        assert!(
            entries
                .iter()
                .any(|entry| entry.relative_path == "Real/Inside.2024.mkv")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.relative_path == "Alias/Inside.2024.mkv"),
            "a linked directory directly under the root must be entered"
        );
        Ok(())
    }

    #[test]
    fn nested_directory_symlink_is_not_walked_under_root_children()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(root.join("A").join("B"))?;
        std::fs::create_dir_all(root.join("Other"))?;
        std::fs::write(root.join("Other").join("Deep.2024.mkv"), b"x")?;
        symlink(root.join("Other"), root.join("A").join("B").join("Alias"))?;
        let root = std::fs::canonicalize(root)?;
        let entries = discover(&root, root_children())?;
        assert!(
            !entries
                .iter()
                .any(|entry| entry.relative_path.starts_with("A/B/Alias/")),
            "root_children must stop at one level"
        );
        Ok(())
    }

    #[test]
    fn directory_symlink_outside_the_root_is_not_walked() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Media");
        std::fs::create_dir_all(root.join("Links"))?;
        std::fs::create_dir_all(temp.path().join("Outside"))?;
        std::fs::write(temp.path().join("Outside").join("Hidden.2024.mkv"), b"x")?;
        symlink(
            temp.path().join("Outside"),
            root.join("Links").join("Alias"),
        )?;
        let root = std::fs::canonicalize(root)?;
        let entries = discover(&root, root_children())?;
        assert!(
            !entries
                .iter()
                .any(|entry| entry.relative_path.starts_with("Links/Alias/")),
            "a linked directory outside the root must stay closed"
        );
        Ok(())
    }
}

#[test]
fn link_observation_replaces_the_real_path_in_a_batch() {
    let entry = |relative_path: &str, is_symlink: bool, inode: i64| NewScanManifestEntry {
        relative_path: relative_path.to_owned(),
        entry_kind: "FILE".to_owned(),
        size: 4,
        modified_at: 7,
        device: Some(11),
        inode: Some(inode),
        fingerprint: Vec::new(),
        fingerprint_pending: false,
        is_symlink,
        resolved_path: is_symlink.then(|| "/media/real.mkv".to_owned()),
    };
    let mut observations = vec![
        entry("Real.mkv", false, 42),
        entry("Link.mkv", true, 42),
        entry("Other.mkv", false, 43),
    ];
    retain_link_observations(&mut observations);
    let paths: Vec<&str> = observations
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    assert_eq!(paths, ["Link.mkv", "Other.mkv"]);
}

#[tokio::test]
async fn batch_walker_canonicalizes_its_root_before_symlink_checks()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let real_root = temp.path().join("Media");
    std::fs::create_dir(&real_root)?;
    let real_file = real_root.join("Real.Movie.2024.mkv");
    std::fs::write(&real_file, b"fixture")?;
    let link = real_root.join("Linked.Movie.2024.mkv");
    std::os::unix::fs::symlink(&real_file, &link)?;
    // The libraries are registered with a canonical path, so feed the walker a path that still
    // needs resolving: containment checks only pass when the walker canonicalizes it itself.
    let aliased_root = temp.path().join("Aliased");
    std::os::unix::fs::symlink(&real_root, &aliased_root)?;

    let mut walker = super::library::FileBatchWalker::new(&aliased_root).await;
    let files = walker
        .next_batch(16)
        .await?
        .expect("the walker must yield the batch");
    assert!(
        files.contains(&aliased_root.join("Real.Movie.2024.mkv")),
        "regular files under the root must be walked"
    );
    assert!(
        files.contains(&aliased_root.join("Linked.Movie.2024.mkv")),
        "a file link inside the canonicalized root must be followed"
    );
    Ok(())
}

#[test]
fn season_directory_accepts_a_single_trailing_label_word() {
    use super::names::parse_season_directory;

    assert_eq!(parse_season_directory("Season 1"), Some((1, None)));
    assert_eq!(parse_season_directory("season 01"), Some((1, None)));
    assert_eq!(parse_season_directory("S2"), Some((2, None)));
    assert_eq!(parse_season_directory("Specials"), Some((0, None)));
    assert_eq!(parse_season_directory("Season 1 (2024)"), Some((1, None)));
    assert_eq!(
        parse_season_directory("Season 1(1)"),
        Some((1, None)),
        "a duplicated season folder is still that season without the copy marker"
    );
    assert_eq!(parse_season_directory("S01(2)"), Some((1, None)));
    assert_eq!(
        parse_season_directory("Season 1 DV"),
        Some((1, Some("DV".to_owned())))
    );
    assert_eq!(
        parse_season_directory("season 2 国语"),
        Some((2, Some("国语".to_owned())))
    );
    assert_eq!(
        parse_season_directory("S01 HDR"),
        Some((1, Some("HDR".to_owned())))
    );
    assert_eq!(
        parse_season_directory("Season 1 - CMCTV"),
        Some((1, Some("CMCTV".to_owned())))
    );
    assert_eq!(
        parse_season_directory("Season 2 - HHWEB"),
        Some((2, Some("HHWEB".to_owned())))
    );
    assert_eq!(
        parse_season_directory("S01 - HDR"),
        Some((1, Some("HDR".to_owned())))
    );
    assert_eq!(
        parse_season_directory("Season 1-CMCTV"),
        Some((1, Some("CMCTV".to_owned())))
    );
    assert_eq!(parse_season_directory("Season 1 - Part Two"), None);
    assert_eq!(parse_season_directory("Season 1-2"), None);
    assert_eq!(parse_season_directory("Season 1 - 2"), None);
    assert_eq!(parse_season_directory("Season 1 -"), None);
    assert_eq!(parse_season_directory("Season 1 - -"), None);
    assert_eq!(parse_season_directory("Season 1 Part Two"), None);
    assert_eq!(parse_season_directory("Season 1DV"), None);
    assert_eq!(parse_season_directory("Season DV"), None);
    assert_eq!(parse_season_directory("Extras"), None);
}

#[tokio::test]
async fn season_directories_with_hyphen_label_merge_into_multi_version_episodes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Shows");
    let series_dir = media_root
        .join("2019")
        .join("优雅的母女 (2019) {tmdb-94952}");
    for group in ["CMCTV", "HHWEB"] {
        let season_dir = series_dir.join(format!("Season 1 - {group}"));
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(
            season_dir.join("优雅的母女-S01E01-1080p-H.265.25fps-AAC 2.0.strm"),
            "http://example.invalid/stream\n",
        )
        .await?;
    }

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;

    let count = |item_type: &'static str| {
        let database = database.clone();
        let library_id = library.id.to_string();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = ?",
            )
            .bind(library_id)
            .bind(item_type)
            .fetch_one(database.pool())
            .await
        }
    };
    assert_eq!(count("SERIES").await?, 1);
    assert_eq!(count("SEASON").await?, 1);
    assert_eq!(count("EPISODE").await?, 1);
    let labels: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT s.edition_name FROM media_sources s
         JOIN media_items i ON i.id = s.item_id
         WHERE i.library_id = ? AND i.item_type = 'EPISODE'
         ORDER BY s.edition_name",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        labels,
        vec![Some("CMCTV".to_owned()), Some("HHWEB".to_owned())]
    );
    Ok(())
}

#[tokio::test]
async fn season_directories_with_a_label_merge_into_multi_version_episodes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Shows");
    let series_dir = media_root.join("Pride Show (2026)");
    for label in ["DV", "HDR"] {
        let season_dir = series_dir.join(format!("Season 1 {label}"));
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(season_dir.join("Pride.Show.S01E01.mkv"), label).await?;
    }

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;

    let count = |item_type: &'static str| {
        let database = database.clone();
        let library_id = library.id.to_string();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = ?",
            )
            .bind(library_id)
            .bind(item_type)
            .fetch_one(database.pool())
            .await
        }
    };
    assert_eq!(count("SERIES").await?, 1);
    assert_eq!(count("SEASON").await?, 1);
    assert_eq!(count("EPISODE").await?, 1);
    let labels: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT s.edition_name FROM media_sources s
         JOIN media_items i ON i.id = s.item_id
         WHERE i.library_id = ? AND i.item_type = 'EPISODE'
         ORDER BY s.edition_name",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(labels, vec![Some("DV".to_owned()), Some("HDR".to_owned())]);
    Ok(())
}

#[tokio::test]
async fn merged_series_batch_and_manifest_scans_attach_ongoing_episodes_to_primary()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{item_merge::ItemMergeService, libraries::LibraryService},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root_a = temp_dir.path().join("115");
    let root_b = temp_dir.path().join("123");
    let show_a_s1 = root_a
        .join("国产剧")
        .join("云初令 (2026) {tmdb-999001}")
        .join("Season 01");
    let show_b_s1 = root_b
        .join("国产剧")
        .join("云初令 (2026) {tmdb-999001}")
        .join("Season 01");
    tokio::fs::create_dir_all(&show_a_s1).await?;
    tokio::fs::create_dir_all(&show_b_s1).await?;
    tokio::fs::write(
        show_a_s1.join("云初令.S01E01.1080p.strm"),
        "http://example.invalid/a/s01e01\n",
    )
    .await?;
    tokio::fs::write(
        show_a_s1.join("云初令.S01E02.1080p.strm"),
        "http://example.invalid/a/s01e02\n",
    )
    .await?;
    tokio::fs::write(
        show_b_s1.join("云初令.S01E01.2160p-HHWEB.strm"),
        "http://example.invalid/b/s01e01\n",
    )
    .await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("剧集", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(library.id, root_a.to_str().ok_or("non-utf8 root a")?)
        .await?;
    libraries
        .add_root(library.id, root_b.to_str().ok_or("non-utf8 root b")?)
        .await?;

    let scan_jobs = ScanJobService::new(database.clone());
    let initial_job = scan_jobs.create_movie_scan_job(library.id).await?;
    scan_jobs
        .run_to_completion(&initial_job.id, 100, None)
        .await?;

    let library_id_text = library.id.to_string();
    let merge_report = ItemMergeService::new(database.clone())
        .merge_identity_duplicates(Some(&library_id_text), 10)
        .await?;
    assert_eq!(merge_report.groups_merged, 1);

    let primary_series_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'SERIES'
           AND removed_at IS NULL AND merged_into_item_id IS NULL",
    )
    .bind(&library_id_text)
    .fetch_one(database.pool())
    .await?;

    // Secondary root gets an overlapping episode (S01E02), a brand-new episode (S01E03),
    // and a brand-new season (S02E01).
    let show_b_s2 = root_b
        .join("国产剧")
        .join("云初令 (2026) {tmdb-999001}")
        .join("Season 02");
    tokio::fs::create_dir_all(&show_b_s2).await?;
    tokio::fs::write(
        show_b_s1.join("云初令.S01E02.2160p-HHWEB.strm"),
        "http://example.invalid/b/s01e02\n",
    )
    .await?;
    tokio::fs::write(
        show_b_s1.join("云初令.S01E03.2160p-HHWEB.strm"),
        "http://example.invalid/b/s01e03\n",
    )
    .await?;
    tokio::fs::write(
        show_b_s2.join("云初令.S02E01.2160p-HHWEB.strm"),
        "http://example.invalid/b/s02e01\n",
    )
    .await?;

    let second_job = scan_jobs.create_movie_scan_job(library.id).await?;
    scan_jobs
        .run_to_completion(&second_job.id, 100, None)
        .await?;

    let active_seasons: Vec<(i64, String)> = sqlx::query_as(
        "SELECT season_number, series_id FROM media_items
         WHERE library_id = ? AND item_type = 'SEASON'
           AND removed_at IS NULL AND merged_into_item_id IS NULL
         ORDER BY season_number, id",
    )
    .bind(&library_id_text)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        active_seasons,
        vec![
            (1, primary_series_id.clone()),
            (2, primary_series_id.clone()),
        ],
        "new season from merged secondary root must attach to primary series without duplicates"
    );

    let episode_sources: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT mi.season_number, mi.episode_number,
                COUNT(ms.id) AS source_count,
                SUM(CASE WHEN ms.is_default = 1 THEN 1 ELSE 0 END) AS default_count
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.series_id = ? AND mi.removed_at IS NULL AND mi.merged_into_item_id IS NULL
         GROUP BY mi.id
         ORDER BY mi.season_number, mi.episode_number, mi.id",
    )
    .bind(&library_id_text)
    .bind(&primary_series_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        episode_sources,
        vec![(1, 1, 2, 1), (1, 2, 2, 1), (1, 3, 1, 1), (2, 1, 1, 1),],
        "overlapping and new episodes from merged secondary root must attach cleanly to primary"
    );

    // Primary root later catches up with S01E03 and S02E01; neither season nor episode may duplicate.
    let show_a_s2 = root_a
        .join("国产剧")
        .join("云初令 (2026) {tmdb-999001}")
        .join("Season 02");
    tokio::fs::create_dir_all(&show_a_s2).await?;
    tokio::fs::write(
        show_a_s1.join("云初令.S01E03.1080p.strm"),
        "http://example.invalid/a/s01e03\n",
    )
    .await?;
    tokio::fs::write(
        show_a_s2.join("云初令.S02E01.1080p.strm"),
        "http://example.invalid/a/s02e01\n",
    )
    .await?;

    let third_job = scan_jobs.create_movie_scan_job(library.id).await?;
    scan_jobs
        .run_to_completion(&third_job.id, 100, None)
        .await?;

    // Also re-scan via LibraryScanner::scan_series_library so .strm single-item rescan stays idempotent.
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;

    let final_seasons: Vec<(i64, String)> = sqlx::query_as(
        "SELECT season_number, series_id FROM media_items
         WHERE library_id = ? AND item_type = 'SEASON'
           AND removed_at IS NULL AND merged_into_item_id IS NULL
         ORDER BY season_number, id",
    )
    .bind(&library_id_text)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        final_seasons,
        vec![
            (1, primary_series_id.clone()),
            (2, primary_series_id.clone()),
        ]
    );

    let final_episodes: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT mi.season_number, mi.episode_number,
                COUNT(ms.id) AS source_count,
                SUM(CASE WHEN ms.is_default = 1 THEN 1 ELSE 0 END) AS default_count
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.series_id = ? AND mi.removed_at IS NULL AND mi.merged_into_item_id IS NULL
         GROUP BY mi.id
         ORDER BY mi.season_number, mi.episode_number, mi.id",
    )
    .bind(&library_id_text)
    .bind(&primary_series_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        final_episodes,
        vec![(1, 1, 2, 1), (1, 2, 2, 1), (1, 3, 2, 1), (2, 1, 2, 1),]
    );

    let hidden_series_episodes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE library_id = ? AND item_type = 'EPISODE'
           AND series_id <> ? AND removed_at IS NULL AND merged_into_item_id IS NULL",
    )
    .bind(&library_id_text)
    .bind(&primary_series_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(hidden_series_episodes, 0);
    Ok(())
}

#[tokio::test]
async fn merged_series_single_item_and_chained_merge_scans_avoid_duplicate_seasons_and_episodes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::{item_merge::ItemMergeService, libraries::LibraryService},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root_a = temp_dir.path().join("root-a");
    let root_b = temp_dir.path().join("root-b");
    let root_c = temp_dir.path().join("root-c");
    // Top-level series directory triggers `ensure_episode_hierarchy` single-item path on rescan;
    // chained merge C -> B -> A exercises multi-hop merge resolution.
    for (dir, file_s1, content) in [
        (
            root_a.join("Ongoing Show (2026)").join("Season 01"),
            "Ongoing.Show.S01E01.mkv",
            "a1",
        ),
        (
            root_b.join("Ongoing Show (2026)").join("Season 01"),
            "Ongoing.Show.S01E01.mkv",
            "b1",
        ),
        (
            root_c.join("Ongoing Show (2026)").join("Season 01"),
            "Ongoing.Show.S01E01.mkv",
            "c1",
        ),
    ] {
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join(file_s1), content).await?;
    }
    tokio::fs::write(
        root_a
            .join("Ongoing Show (2026)")
            .join("Season 01")
            .join("Ongoing.Show.S01E02.mkv"),
        "a2",
    )
    .await?;
    let a_s2 = root_a.join("Ongoing Show (2026)").join("Season 02");
    tokio::fs::create_dir_all(&a_s2).await?;
    tokio::fs::write(a_s2.join("Ongoing.Show.S02E01.mkv"), "a201").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await?;
    let root_a_rec = libraries
        .add_root(library.id, root_a.to_str().ok_or("non-utf8 root a")?)
        .await?
        .root;
    let root_b_rec = libraries
        .add_root(library.id, root_b.to_str().ok_or("non-utf8 root b")?)
        .await?
        .root;
    let root_c_rec = libraries
        .add_root(library.id, root_c.to_str().ok_or("non-utf8 root c")?)
        .await?
        .root;

    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_mixed_library(library.id).await?;

    let series_for_root = |root_id: String| {
        let database = database.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT id FROM media_items
                 WHERE item_type = 'SERIES' AND identity_key = ?",
            )
            .bind(format!("series:{root_id}:Ongoing Show (2026)"))
            .fetch_one(database.pool())
            .await
        }
    };
    let series_a = series_for_root(root_a_rec.id.to_string()).await?;
    let series_b = series_for_root(root_b_rec.id.to_string()).await?;
    let series_c = series_for_root(root_c_rec.id.to_string()).await?;

    let merge_service = ItemMergeService::new(database.clone());
    merge_service
        .merge(&series_b, &[series_b.clone(), series_c.clone()])
        .await?;
    merge_service
        .merge(&series_a, &[series_a.clone(), series_b.clone()])
        .await?;

    // Now Root C (two hops away from Root A!) gets overlapping S01E02 and overlapping Season 02 S02E01.
    let c_s1 = root_c.join("Ongoing Show (2026)").join("Season 01");
    let c_s2 = root_c.join("Ongoing Show (2026)").join("Season 02");
    tokio::fs::create_dir_all(&c_s2).await?;
    tokio::fs::write(c_s1.join("Ongoing.Show.S01E02.mkv"), "c2").await?;
    tokio::fs::write(c_s2.join("Ongoing.Show.S02E01.mkv"), "c201").await?;

    scanner.scan_mixed_library(library.id).await?;

    let library_id_text = library.id.to_string();
    let active_seasons: Vec<(i64, String)> = sqlx::query_as(
        "SELECT season_number, series_id FROM media_items
         WHERE library_id = ? AND item_type = 'SEASON'
           AND removed_at IS NULL AND merged_into_item_id IS NULL
         ORDER BY season_number, id",
    )
    .bind(&library_id_text)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        active_seasons,
        vec![(1, series_a.clone()), (2, series_a.clone())]
    );

    let active_episodes: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT mi.season_number, mi.episode_number,
                COUNT(ms.id) AS source_count,
                SUM(CASE WHEN ms.is_default = 1 THEN 1 ELSE 0 END) AS default_count
         FROM media_items mi
         JOIN media_sources ms ON ms.item_id = mi.id
         WHERE mi.library_id = ? AND mi.item_type = 'EPISODE'
           AND mi.series_id = ? AND mi.removed_at IS NULL AND mi.merged_into_item_id IS NULL
         GROUP BY mi.id
         ORDER BY mi.season_number, mi.episode_number, mi.id",
    )
    .bind(&library_id_text)
    .bind(&series_a)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        active_episodes,
        vec![(1, 1, 3, 1), (1, 2, 2, 1), (2, 1, 2, 1),]
    );
    Ok(())
}

#[test]
fn extra_directory_filter_ignores_nested_extras_and_preserves_real_titles() {
    use super::names::{is_ignored_extra_relative_directory, is_ignored_extra_relative_file};

    for dir in [
        "video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras",
        "Movie/Extras",
        "Movie/Featurettes",
        "Show/Trailers",
        "Show/Behind the Scenes",
        "Show/Deleted Scenes",
        "Show/Interviews",
        "Show/Scenes",
        "Show/Shorts",
        "Show/Sample",
        "Show/Samples",
        "Show/Extras/nested",
        "Show\\extras\\sub",
    ] {
        assert!(
            is_ignored_extra_relative_directory("SERIES", dir),
            "expected '{dir}' to be ignored"
        );
    }

    assert!(is_ignored_extra_relative_file(
        "SERIES",
        "video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras/绿灯军团 - S01E01 - 先导片.mkv"
    ));
    assert!(is_ignored_extra_relative_file(
        "MOVIE",
        "Movie/Extras/behind.the.scenes.mkv"
    ));

    // Top-level directories, year/provider-tagged real titles, and HOMEVIDEOS remain visible.
    for dir in [
        "Extras",
        "extras",
        "video/每日更新/tv/欧美剧/Extras (2005)",
        "video/每日更新/tv/欧美剧/Extras (2005)/Season 01",
        "video/每日更新/tv/欧美剧/Extras {tmdb-2996}/Season 01",
        "video/每日更新/tv/欧美剧/绿灯军团 (2026)/Season 01",
        "video/每日更新/tv/欧美剧/绿灯军团 (2026)/Specials",
    ] {
        assert!(
            !is_ignored_extra_relative_directory("SERIES", dir),
            "expected '{dir}' to stay visible"
        );
    }
    assert!(!is_ignored_extra_relative_file(
        "SERIES",
        "Extras/Season 01/Extras.S01E01.mkv"
    ));
    assert!(!is_ignored_extra_relative_file(
        "HOMEVIDEOS",
        "Trip/extras/clip.mkv"
    ));
    assert!(!is_ignored_extra_relative_directory(
        "HOMEVIDEOS",
        "Trip/extras"
    ));
}

#[tokio::test]
async fn series_batch_and_manifest_scans_skip_extras_and_auto_clean_stale_entries()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root = temp_dir.path().join("media");
    let show_base = root.join("video/每日更新/tv/欧美剧/绿灯军团 (2026)");
    let extras_dir = show_base.join("extras");
    let season_dir = show_base.join("Season 01");
    let real_extras_show_dir = root.join("video/每日更新/tv/欧美剧/Extras (2005)/Season 01");
    tokio::fs::create_dir_all(&extras_dir).await?;
    tokio::fs::create_dir_all(&season_dir).await?;
    tokio::fs::create_dir_all(&real_extras_show_dir).await?;

    let extra_rel = "video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras/绿灯军团 - S01E01 - 先导片 - 2160p - WEB-DL - Dolby Vision - HEVC - DDP Atmos 5.1 - ZZH.mkv";
    let main_rel =
        "video/每日更新/tv/欧美剧/绿灯军团 (2026)/Season 01/绿灯军团 - S01E01 - Pilot.mkv";
    let real_show_rel = "video/每日更新/tv/欧美剧/Extras (2005)/Season 01/Extras - S01E01.mkv";
    tokio::fs::write(root.join(extra_rel), b"extra-pilot").await?;
    tokio::fs::write(root.join(main_rel), b"main-pilot").await?;
    tokio::fs::write(root.join(real_show_rel), b"real-extras-show").await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("剧集", LibraryKind::Series, false)
        .await?;
    let root_record = libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?
        .root;

    // 1. Batch scan must skip nested `extras/` while keeping `Extras (2005)`.
    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_series_library(library.id).await?;

    let library_id_text = library.id.to_string();
    let root_id_text = root_record.id.to_string();
    let active_series = |db: Database| {
        let library_id_text = library_id_text.clone();
        async move {
            sqlx::query_as::<_, (String, Option<i64>)>(
                "SELECT title, production_year FROM media_items
                 WHERE library_id = ? AND item_type = 'SERIES' AND removed_at IS NULL
                 ORDER BY title",
            )
            .bind(&library_id_text)
            .fetch_all(db.pool())
            .await
        }
    };
    assert_eq!(
        active_series(database.clone()).await?,
        vec![
            ("Extras".to_owned(), Some(2005)),
            ("绿灯军团".to_owned(), Some(2026)),
        ]
    );

    // 2. Seed a previously misidentified `extras` series (simulating pre-fix DB state) while the
    //    file still exists on disk.
    let stale_series_id = "stale-extras-series";
    let stale_season_id = "stale-extras-season";
    let stale_episode_id = "stale-extras-episode";
    let stale_fs_id = "stale-extras-fs";
    let stale_source_id = "stale-extras-source";
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identity_key, identification_status)
         VALUES (?, ?, 'SERIES', '临时演员', '临时演员', ?, 'ONLINE_CONFIRMED')",
    )
    .bind(stale_series_id)
    .bind(&library_id_text)
    .bind(format!("series:{root_id_text}:video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras"))
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, parent_id, series_id, season_number, title, sort_title, identity_key, identification_status)
         VALUES (?, ?, 'SEASON', ?, ?, 1, 'Season 01', 'season 01', ?, 'PENDING')",
    )
    .bind(stale_season_id)
    .bind(&library_id_text)
    .bind(stale_series_id)
    .bind(stale_series_id)
    .bind(format!("series:{root_id_text}:video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras:season:1"))
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (id, library_id, item_type, parent_id, series_id, season_number, episode_number, title, sort_title, identity_key, identification_status)
         VALUES (?, ?, 'EPISODE', ?, ?, 1, 1, '先导片', '先导片', ?, 'PENDING')",
    )
    .bind(stale_episode_id)
    .bind(&library_id_text)
    .bind(stale_season_id)
    .bind(stale_series_id)
    .bind(format!("episode:{root_id_text}:video/每日更新/tv/欧美剧/绿灯军团 (2026)/extras:season:1:episode:1:edition:standard"))
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, fingerprint, last_seen_generation, is_missing)
         VALUES (?, ?, ?, 'FILE', 11, 1700000000, X'0102', 'old-gen', 0)",
    )
    .bind(stale_fs_id)
    .bind(&root_id_text)
    .bind(extra_rel)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, filesystem_entry_id, source_kind, container, size, is_default, probe_status)
         VALUES (?, ?, ?, 'LOCAL_FILE', 'mkv', 11, 1, 'PENDING')",
    )
    .bind(stale_source_id)
    .bind(stale_episode_id)
    .bind(stale_fs_id)
    .execute(database.pool())
    .await?;

    // 3. Running a full manifest scan must auto-clean the stale extras entry even though the file
    //    is still present on disk, while keeping both real series active.
    let scan_jobs = ScanJobService::new(database.clone());
    let job = scan_jobs.create_movie_scan_job(library.id).await?;
    scan_jobs.run_to_completion(&job.id, 100, None).await?;

    let stale_missing: i64 =
        sqlx::query_scalar("SELECT is_missing FROM filesystem_entries WHERE id = ?")
            .bind(stale_fs_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(stale_missing, 1);

    let stale_removed_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_items
         WHERE id IN (?, ?, ?) AND removed_at IS NOT NULL",
    )
    .bind(stale_series_id)
    .bind(stale_season_id)
    .bind(stale_episode_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stale_removed_count, 3);

    assert_eq!(
        active_series(database.clone()).await?,
        vec![
            ("Extras".to_owned(), Some(2005)),
            ("绿灯军团".to_owned(), Some(2026)),
        ]
    );
    Ok(())
}

#[test]
fn file_identity_i64_round_trips_full_u64_range() {
    let samples = [
        0_u64,
        1_u64,
        42_u64,
        i64::MAX as u64,
        (i64::MAX as u64) + 1,
        0x9abc_def0_1234_5678_u64,
        u64::MAX,
    ];
    for value in samples {
        let encoded = encode_file_identity_i64(value);
        if value <= i64::MAX as u64 {
            assert_eq!(encoded, value as i64);
        } else {
            assert!(encoded < 0);
        }
        assert_eq!(decode_file_identity_u64(encoded), value);
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
#[test]
fn manifest_entry_observation_from_stat_preserves_high_bit_inode()
-> Result<(), Box<dyn std::error::Error>> {
    let high_inode = 0x9abc_def0_1234_5678_u64;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    stat.st_dev = 42;
    stat.st_ino = high_inode;
    stat.st_size = 0;
    stat.st_mtime = 1_735_689_600;
    stat.st_mtime_nsec = 123_456;

    let observed = manifest_entry_observation_from_stat(
        String::new(),
        "DIRECTORY",
        &stat,
        Path::new("/media/sync/Movie/Movie-2025"),
    )?;

    assert_eq!(observed.device, Some(encode_file_identity_i64(42)));
    assert_eq!(observed.inode, Some(encode_file_identity_i64(high_inode)));
    assert!(
        manifest_root_identity_matches(observed.device, observed.inode, &observed),
        "root with high-bit FUSE inode must match its own identity"
    );
    assert!(
        manifest_directory_observation_matches(&observed, &observed),
        "directory with high-bit FUSE inode must match its own observation"
    );
    Ok(())
}

#[test]
fn scan_fingerprint_matches_observation_accepts_high_bit_inode() {
    let relative_path = "Movie-2025/Example.2025.mkv";
    let size = 4_096;
    let modified_at = 1_735_689_600_000_000_000_i64;
    let device = 77_u64;
    let high_inode = (i64::MAX as u64) + 99;
    let fingerprint_v2 = compute_scan_fingerprint_v2(
        relative_path,
        size,
        modified_at,
        Some(device),
        Some(high_inode),
    );
    let baseline = crate::storage::StoredFilesystemEntry {
        id: "entry-high-inode".to_owned(),
        relative_path: relative_path.to_owned(),
        entry_kind: "FILE".to_owned(),
        size,
        modified_at,
        device: Some(encode_file_identity_i64(device)),
        inode: Some(encode_file_identity_i64(high_inode)),
        fingerprint: Some(fingerprint_v2),
        last_seen_generation: "gen-1".to_owned(),
        is_missing: false,
        item_id: None,
        item_type: None,
        item_identity_key: None,
        parent_identity_key: None,
        series_provider_ids_json: None,
    };

    assert!(scan_fingerprint_matches_observation(
        &baseline,
        relative_path,
        size,
        modified_at,
        Some(device),
        Some(high_inode),
    ));

    let legacy_baseline = crate::storage::StoredFilesystemEntry {
        device: None,
        inode: None,
        fingerprint: Some(compute_file_fingerprint(
            relative_path,
            size,
            modified_at,
            Some(device),
            Some(high_inode),
        )),
        ..baseline
    };
    assert!(scan_fingerprint_matches_observation(
        &legacy_baseline,
        relative_path,
        size,
        modified_at,
        Some(device),
        Some(high_inode),
    ));
}

#[tokio::test]
async fn high_bit_inode_round_trips_through_database_manifest_and_filesystem_entries()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        application::libraries::LibraryService,
        config::Config,
        library::LibraryKind,
        storage::{Database, NewFilesystemEntry},
    };

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Rclone High Inode", LibraryKind::Movie, false)
        .await?;
    let root_dir = temp.path().join("Movie-2025");
    tokio::fs::create_dir_all(&root_dir).await?;
    let root = libraries
        .add_root(library.id, root_dir.to_str().ok_or("non-utf8 root")?)
        .await?
        .root;
    let root_id = root.id.to_string();

    let high_inode = 0xd1e2_f3a4_b5c6_7890_u64;
    let encoded_device = encode_file_identity_i64(55);
    let encoded_inode = encode_file_identity_i64(high_inode);

    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    assert!(database.claim_scan_job(&job.id).await?);
    let manifest = database
        .get_scan_manifest_by_job(&job.id)
        .await?
        .ok_or("manifest missing")?;

    let root_entry = NewScanManifestEntry {
        relative_path: String::new(),
        entry_kind: "DIRECTORY".to_owned(),
        size: 0,
        modified_at: 1_735_689_600_000_000_000,
        device: Some(encoded_device),
        inode: Some(encoded_inode),
        fingerprint: compute_file_fingerprint(
            "",
            0,
            1_735_689_600_000_000_000,
            Some(55),
            Some(high_inode),
        ),
        fingerprint_pending: false,
        is_symlink: false,
        resolved_path: None,
    };
    database
        .commit_scan_manifest_discovery_chunk(&NewScanManifestDiscoveryChunk {
            manifest_id: &manifest.id,
            job_id: &job.id,
            library_root_id: &root_id,
            child_directories: &[],
            entries: std::slice::from_ref(&root_entry),
            positive_indexes: &[],
            unchanged_paths: &[],
            seen_filesystem_entries: &[],
            completed_directory: Some(""),
        })
        .await?;

    let stored_identity = database
        .get_scan_manifest_root_identity(&manifest.id, &root_id)
        .await?
        .ok_or("root identity missing")?;
    assert_eq!(stored_identity.1, Some(encoded_device));
    assert_eq!(stored_identity.2, Some(encoded_inode));
    assert!(manifest_root_identity_matches(
        stored_identity.1,
        stored_identity.2,
        &root_entry,
    ));

    let file_fp = compute_scan_fingerprint_v2(
        "Film.2025.mkv",
        1024,
        1_735_689_600_000_000_000,
        Some(55),
        Some(high_inode),
    );
    database
        .insert_filesystem_entry(NewFilesystemEntry {
            id: "fs-high-inode",
            library_root_id: &root_id,
            relative_path: "Film.2025.mkv",
            entry_kind: "FILE",
            size: 1024,
            modified_at: 1_735_689_600_000_000_000,
            device: Some(encoded_device),
            inode: Some(encoded_inode),
            fingerprint: &file_fp,
            last_seen_generation: &job.generation,
        })
        .await?;

    let found = database
        .find_filesystem_entry_by_inode(
            &library.id.to_string(),
            &root_id,
            encoded_device,
            encoded_inode,
            "Renamed.2025.mkv",
        )
        .await?
        .ok_or("entry must be found by high-bit inode")?;
    assert_eq!(found.id, "fs-high-inode");
    assert_eq!(found.inode, Some(encoded_inode));

    database.close().await;
    Ok(())
}
