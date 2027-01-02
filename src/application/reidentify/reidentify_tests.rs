use super::*;

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        error::Error,
        io::{self, Write},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::{Semaphore, mpsc, oneshot, watch};

    use super::{
        AUTO_MATCH_MIN_SCORE, METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE,
        METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT, METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY,
        METADATA_FILL_MISSING_MAX_WORKER_LIMIT, METADATA_GLOBAL_WORKER_LIMIT,
        MetadataCandidatePage, MetadataCandidateView, MetadataConcurrencySettingSource,
        MetadataFillMissingDispatcher, MetadataFillMissingDispatchers,
        MetadataFillMissingPendingJobs, MetadataJobOwners, MetadataRefreshMode,
        MetadataRequestPlan, acquire_metadata_worker_permit_or_cancel, best_automatic_candidate,
        candidate_count_for_page, deduplicate_item_ids_preserving_first_occurrence,
        dispatch_panic_outcome, metadata_fill_missing_configured_worker_limit,
        metadata_fill_missing_global_permits, metadata_fill_missing_worker_limit_from_setting,
        metadata_global_permits, metadata_reidentify_issue_diagnostic,
        metadata_request_plan_is_complete, metadata_worker_concurrency,
        metadata_worker_configured_concurrency, metadata_worker_default_concurrency,
        parse_metadata_fill_missing_concurrency, reserve_fill_missing_queue_capacity,
        run_fill_missing_dispatcher_loop, signal_automatic_fill_missing_queue,
    };
    use crate::{
        application::{
            candidates::MetadataSelectionService,
            images::ImageWriteService,
            libraries::LibraryService,
            scanner::LibraryScanner,
            scraper::{
                ScraperAdapter, ScraperCreditsResponse, ScraperError, ScraperExternalIdsResponse,
                ScraperFuture, ScraperGetRequest, ScraperImageRequest, ScraperImagesResponse,
                ScraperMetadata, ScraperMetadataBundle, ScraperSearchRequest,
                ScraperSearchResponse, ScraperSearchResult, ScraperTrailer,
                ScraperTrailersResponse,
            },
        },
        config::Config,
        library::{LibraryKind, LibraryScraperRole},
        storage::Database,
    };

    #[derive(Clone)]
    struct CapturedTraceWriterFactory(Arc<Mutex<Vec<u8>>>);

    struct CapturedTraceWriter(Arc<Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedTraceWriterFactory {
        type Writer = CapturedTraceWriter;

        fn make_writer(&'a self) -> Self::Writer {
            CapturedTraceWriter(Arc::clone(&self.0))
        }
    }

    impl Write for CapturedTraceWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut output = self
                .0
                .lock()
                .map_err(|_| io::Error::other("captured trace buffer is unavailable"))?;
            output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct RoleRecordingAdapter {
        provider_key: String,
        match_found: bool,
        fail_search: bool,
        fail_get: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl RoleRecordingAdapter {
        fn new(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self::with_match(provider_key, calls, true)
        }

        fn with_match(
            provider_key: &str,
            calls: Arc<Mutex<Vec<String>>>,
            match_found: bool,
        ) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found,
                fail_search: false,
                fail_get: false,
                calls,
            }
        }

        fn with_search_failure(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found: true,
                fail_search: true,
                fail_get: false,
                calls,
            }
        }

        fn with_get_failure(provider_key: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                provider_key: provider_key.to_owned(),
                match_found: true,
                fail_search: false,
                fail_get: true,
                calls,
            }
        }

        fn record(&self, method: &str) {
            self.calls
                .lock()
                .expect("role scraper call list should not be poisoned")
                .push(format!("{}:{method}", self.provider_key));
        }

        fn search_response(&self) -> ScraperSearchResponse {
            ScraperSearchResponse {
                items: vec![ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie".to_owned()),
                    overview: Some("A complete scraper result.".to_owned()),
                    production_year: Some(2020),
                    provider_ids: BTreeMap::from([(
                        self.provider_key.clone(),
                        format!("{}-1", self.provider_key),
                    )]),
                    ..ScraperSearchResult::default()
                }],
            }
        }

        fn bundle_response(&self) -> ScraperMetadataBundle {
            let provider_id = format!("{}-1", self.provider_key);
            ScraperMetadataBundle {
                metadata: ScraperMetadata {
                    item_type: Some("Movie".to_owned()),
                    title: Some("Example Movie".to_owned()),
                    original_title: Some("Example Movie Original".to_owned()),
                    overview: Some("A complete scraper result.".to_owned()),
                    production_year: Some(2020),
                    premiere_date: Some("2020-01-01".to_owned()),
                    original_language: Some("en".to_owned()),
                    status: Some("Released".to_owned()),
                    rating: Some(8.0),
                    provider_ids: BTreeMap::from([
                        (self.provider_key.clone(), provider_id.clone()),
                        ("imdb".to_owned(), "tt-example".to_owned()),
                    ]),
                    ..ScraperMetadata::default()
                },
                credits: ScraperCreditsResponse {
                    cast: vec![crate::application::scraper::ScraperActorCredit {
                        provider_id: "actor-1".to_owned(),
                        name: Some("演员甲".to_owned()),
                        character: Some("角色甲".to_owned()),
                        order: Some(0),
                        ..Default::default()
                    }],
                    crew: vec![
                        crate::application::scraper::ScraperCrewCredit {
                            provider_id: "director-1".to_owned(),
                            name: Some("导演甲".to_owned()),
                            job: Some("Director".to_owned()),
                            department: Some("Directing".to_owned()),
                        },
                        crate::application::scraper::ScraperCrewCredit {
                            provider_id: "writer-1".to_owned(),
                            name: Some("编剧甲".to_owned()),
                            job: Some("Writer".to_owned()),
                            department: Some("Writing".to_owned()),
                        },
                    ],
                },
                external_ids: ScraperExternalIdsResponse {
                    provider_ids: BTreeMap::from([
                        (self.provider_key.clone(), provider_id),
                        ("imdb".to_owned(), "tt-example".to_owned()),
                    ]),
                },
                trailers: ScraperTrailersResponse {
                    trailers: vec![ScraperTrailer {
                        url: Some("https://video.example/trailer".to_owned()),
                        ..Default::default()
                    }],
                },
                ..Default::default()
            }
        }
    }

    impl ScraperAdapter for RoleRecordingAdapter {
        fn provider_key(&self) -> &str {
            &self.provider_key
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            self.record("search");
            if self.fail_search {
                return Box::pin(std::future::ready(Err(ScraperError::Provider(
                    "test scraper search failed".to_owned(),
                ))));
            }
            let response = if self.match_found {
                self.search_response()
            } else {
                ScraperSearchResponse::default()
            };
            Box::pin(std::future::ready(Ok(response)))
        }

        fn get(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            self.record("get");
            if self.fail_get {
                return Box::pin(std::future::ready(Err(ScraperError::Provider(
                    "test metadata request failed".to_owned(),
                ))));
            }
            let mut metadata = self.bundle_response().metadata;
            metadata.genres = vec![format!("{} supplemental genre", self.provider_key)];
            Box::pin(std::future::ready(Ok(metadata)))
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            let prior_bundle_calls = self
                .calls
                .lock()
                .expect("role scraper call list should not be poisoned")
                .iter()
                .filter(|call| call.as_str() == format!("{}:bundle", self.provider_key))
                .count();
            self.record("bundle");
            if self.fail_get {
                return Box::pin(std::future::ready(Err(ScraperError::Provider(
                    "test metadata request failed".to_owned(),
                ))));
            }
            let mut bundle = self.bundle_response();
            if prior_bundle_calls > 0 {
                bundle.metadata.genres = vec![format!("{} supplemental genre", self.provider_key)];
            }
            Box::pin(std::future::ready(Ok(bundle)))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            self.record("images");
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            self.record("credits");
            Box::pin(std::future::ready(Ok(self.bundle_response().credits)))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            self.record("externalIds");
            Box::pin(std::future::ready(Ok(self.bundle_response().external_ids)))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            self.record("trailers");
            Box::pin(std::future::ready(Ok(self.bundle_response().trailers)))
        }
    }

    async fn role_test_fixture() -> Result<(TempDir, Config, Database, String), Box<dyn Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let root = temp_dir.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"fixture").await?;
        tokio::fs::write(movie_dir.join("backdrop.jpg"), b"local backdrop").await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(
                serde_json::json!({
                    "images": {
                        "poster": false,
                        "artwork": false,
                        "banner": false,
                        "logo": false,
                        "thumbnail": false,
                        "disc": false,
                        "wallpaper": false
                    }
                })
                .to_string(),
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let item_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        Ok((temp_dir, config, database, item_id))
    }

    /// Two scanned movies in one library, so a test can process one item with prefetched rows and
    /// the other with the per-item reads it replaced, then compare the two results.
    async fn two_movie_fixture() -> Result<(TempDir, Config, Database, Vec<String>), Box<dyn Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let root = temp_dir.path().join("Movies");
        for (directory, file_name) in [
            ("Example Movie (2020)", "Example.Movie.2020.mkv"),
            ("Second Movie (2021)", "Second.Movie.2021.mkv"),
        ] {
            let movie_dir = root.join(directory);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(file_name), b"fixture").await?;
            tokio::fs::write(movie_dir.join("backdrop.jpg"), b"local backdrop").await?;
        }

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(
                serde_json::json!({
                    "images": {
                        "poster": false,
                        "artwork": false,
                        "banner": false,
                        "logo": false,
                        "thumbnail": false,
                        "disc": false,
                        "wallpaper": false
                    }
                })
                .to_string(),
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let item_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        if item_ids.len() != 2 {
            return Err("two-movie fixture did not scan two movies".into());
        }
        Ok((temp_dir, config, database, item_ids))
    }

    #[tokio::test]
    async fn metadata_job_creation_validates_items_with_one_batch_read()
    -> Result<(), Box<dyn Error>> {
        const ITEM_COUNT: usize = 100;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Metadata jobs", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let item_ids = (0..ITEM_COUNT)
            .map(|index| format!("metadata-job-item-{index:03}"))
            .collect::<Vec<_>>();
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        let service = super::MetadataReidentifyService::new(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
        );
        database.reset_query_count();
        let job = service.create_job(item_ids).await?;

        assert_eq!(job.total_count, ITEM_COUNT as i64);
        assert_eq!(database.query_count(), 6);
        Ok(())
    }

    /// The real assembly passes `ScraperProvider::unconfigured()` and scrapes through the resolver,
    /// so `FULL_REFRESH` must clear the cache owned by the resolver's `PluginService`. Clearing the
    /// placeholder adapter alone left every cached response in place and reproduced the field
    /// report: a full refresh kept writing the pre-config-change plugin output for up to 24 hours.
    #[tokio::test]
    async fn full_refresh_clears_the_resolver_provider_response_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::provider_cache::{CacheLookup, cache_key};

        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let library_id = fixture_library_id(&database, &item_id).await?;
        let plugins = crate::application::plugins::PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config.config_dir.clone(),
        );
        let cache = plugins.provider_cache();
        let key = cache_key(
            "org.lux.tmdb",
            "metadata.images",
            &serde_json::json!({"providerId": "603", "language": "zh-CN"}),
        )
        .ok_or("cache key should serialize")?;
        let CacheLookup::Owner(owner) = cache.begin(&key).await else {
            return Err("cache key should start empty".into());
        };
        cache
            .store_shared(&key, Arc::new(serde_json::json!({"images": []})), 60)
            .await;
        owner.finish();
        assert!(
            matches!(cache.begin(&key).await, CacheLookup::Hit(_)),
            "the fixture should start with a warm response cache"
        );

        let resolver = crate::application::scraper::ScraperResolver::new(database.clone(), plugins);
        let service = super::MetadataReidentifyService::with_resolver(
            database,
            super::ScraperProvider::unconfigured(),
            resolver,
        );
        let job = service
            .create_library_refresh_job(&library_id, super::MetadataRefreshMode::FullRefresh)
            .await?;
        tokio::time::timeout(Duration::from_secs(30), service.run(&job.id))
            .await
            .expect("full refresh should finish");

        assert!(
            matches!(cache.begin(&key).await, CacheLookup::Owner(_)),
            "FULL_REFRESH must drop the responses the resolver clients cached"
        );
        Ok(())
    }

    /// Inserts `count` identical movies next to the fixture's scanned movie.
    ///
    /// The rows are byte-for-byte identical apart from their ids, so processing one of them costs
    /// the same statements as processing any other.
    async fn insert_identical_movies(
        database: &Database,
        library_id: &str,
        count: usize,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let mut item_ids = Vec::with_capacity(count);
        for index in 0..count {
            let item_id = format!("identical-fixture-movie-{index:03}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', 'Example Movie', 'Example Movie', 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(library_id)
            .execute(database.pool())
            .await?;
            item_ids.push(item_id);
        }
        Ok(item_ids)
    }

    async fn fixture_library_id(
        database: &Database,
        item_id: &str,
    ) -> Result<String, Box<dyn Error>> {
        sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
            .bind(item_id)
            .fetch_one(database.pool())
            .await
            .map_err(Into::into)
    }

    /// S4: one batch read per claim replaces two keyed reads per claimed item.
    #[tokio::test]
    async fn claim_batch_prefetch_reads_configuration_and_attempt_history_once_per_batch()
    -> Result<(), Box<dyn Error>> {
        const ITEM_COUNT: usize = 6;

        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let library_id = fixture_library_id(&database, &item_id).await?;
        let item_ids = insert_identical_movies(&database, &library_id, ITEM_COUNT).await?;
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO metadata_capability_attempts
                     (item_id, provider, provider_id, capability, status)
                 VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
            Some(selection),
        );

        // Warm the pooled connection so the counters below measure only this test's statements.
        database.list_metadata_attempts(&item_ids[0]).await?;

        // The pre-S4 shape: one configuration read and one attempt-history read per item.
        let mut per_item_configurations = HashMap::new();
        let mut per_item_attempts = HashMap::new();
        database.reset_query_count();
        for item_id in &item_ids {
            let mut configurations = database
                .list_item_scraper_configurations_by_ids(std::slice::from_ref(item_id))
                .await?;
            per_item_configurations.insert(
                item_id.clone(),
                configurations.remove(item_id).unwrap_or_default(),
            );
            per_item_attempts.insert(
                item_id.clone(),
                database.list_metadata_attempts(item_id).await?,
            );
        }
        assert_eq!(
            database.query_count(),
            ITEM_COUNT * 2,
            "the per-item path costs two keyed reads per claimed item"
        );

        database.reset_query_count();
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;
        assert_eq!(
            database.query_count(),
            2,
            "a claim batch reads configuration and attempt history once"
        );
        assert_eq!(
            prefetch.scraper_configurations.as_ref(),
            Some(&per_item_configurations),
            "the batch read returns the same configuration rows as the per-item reads"
        );
        assert_eq!(
            prefetch.metadata_attempts.as_ref(),
            Some(&per_item_attempts),
            "the batch read returns the same attempt rows as the per-item reads"
        );

        database.reset_query_count();
        for item_id in &item_ids {
            let item_prefetch = prefetch.for_item(item_id);
            assert_eq!(
                item_prefetch.scraper_configuration.as_ref(),
                per_item_configurations.get(item_id)
            );
            assert_eq!(
                item_prefetch.metadata_attempts.as_ref(),
                per_item_attempts.get(item_id)
            );
        }
        assert_eq!(
            database.query_count(),
            0,
            "handing an item its slice of the batch costs no statements"
        );
        Ok(())
    }

    /// S4: the attempt-history snapshot replaces the per-item read of the request plan and is
    /// authoritative while the plan is computed, but never after the item's own writes.
    #[tokio::test]
    async fn fill_missing_plan_uses_the_prefetched_attempt_history_without_reading_it()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en',
                provider_ids_json = ?, metadata_scraper_id = 'tmdb',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "tmdb": "603" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO metadata_capability_attempts
                 (item_id, provider, provider_id, capability, status)
             VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let live_plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;
        let per_item_statements = database.query_count();
        assert!(
            !live_plan.requestable.needs_credits,
            "an unavailable credits attempt suppresses the credits request: {live_plan:?}"
        );

        let history = database.list_metadata_attempts(&item_id).await?;
        database.reset_query_count();
        let prefetched_plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, Some(&history))
            .await?;
        assert_eq!(
            prefetched_plan, live_plan,
            "the prefetched plan must match the plan built from the per-item read"
        );
        assert_eq!(
            database.query_count(),
            per_item_statements - 1,
            "the prefetched history removes the attempt-history statement"
        );

        // The snapshot is authoritative, not a hint: the empty history a claim batch saw before
        // this item's first search still requests the credits the live row suppresses.
        database.reset_query_count();
        let before_first_search = selection
            .fill_missing_request_plan_for_current(
                &item_id,
                &current,
                Some(&(Vec::new(), Vec::new())),
            )
            .await?;
        assert!(before_first_search.requestable.needs_credits);
        assert_eq!(
            database.query_count(),
            per_item_statements - 1,
            "an empty snapshot still skips the attempt-history statement"
        );
        Ok(())
    }

    /// S4: the job worker resolves the claimed batch's configuration instead of re-reading the
    /// library scrapers for every item.
    #[tokio::test]
    async fn process_item_uses_the_claim_batch_scraper_configuration_without_a_per_item_read()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let service = super::MetadataReidentifyService::with_resolver(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;
        assert_eq!(
            database
                .claim_next_metadata_reidentify_items(&job.id, item_ids.len())
                .await?
                .len(),
            item_ids.len()
        );
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[0],
                super::MetadataRefreshMode::FillMissing,
                None,
                &prefetch.for_item(&item_ids[0]),
            )
            .await;
        let prefetched_statements = database.query_count();

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[1],
                super::MetadataRefreshMode::FillMissing,
                None,
                &super::ItemPrefetch::default(),
            )
            .await;
        let per_item_statements = database.query_count();

        assert_eq!(
            per_item_statements,
            prefetched_statements + 1,
            "only the per-item configuration read disappeared"
        );
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None)
            ],
            "both items finish the same way without a configured scraper"
        );
        assert_eq!(
            media_item_identity_rows(&database, &item_ids).await?,
            vec![
                (None, None, "LOCAL_CONFIRMED".to_owned()),
                (None, None, "LOCAL_CONFIRMED".to_owned())
            ]
        );
        Ok(())
    }

    /// S4: the same call site uses the batch attempt history for the pre-attempt request plan.
    #[tokio::test]
    async fn process_item_uses_the_claim_batch_attempt_history_without_a_per_item_read()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        for item_id in &item_ids {
            sqlx::query(
                "UPDATE media_items SET
                    provider_ids_json = ?, metadata_scraper_id = 'tmdb',
                    identification_status = 'ONLINE_CONFIRMED'
                 WHERE id = ?",
            )
            .bind(serde_json::json!({ "tmdb": "603" }).to_string())
            .bind(item_id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO metadata_capability_attempts
                     (item_id, provider, provider_id, capability, status)
                 VALUES (?, 'tmdb', '603', 'CREDITS', 'UNAVAILABLE')",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        let resolver = crate::application::scraper::ScraperResolver::new(
            database.clone(),
            crate::application::plugins::PluginService::new(
                database.clone(),
                config.config_dir.clone(),
            ),
        );
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_resolver_and_selection(
            database.clone(),
            crate::application::scraper::ScraperProvider::unconfigured(),
            resolver,
            Some(selection),
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;
        assert_eq!(
            database
                .claim_next_metadata_reidentify_items(&job.id, item_ids.len())
                .await?
                .len(),
            item_ids.len()
        );
        let prefetch = service
            .prefetch_claimed_items(&item_ids, super::MetadataRefreshMode::FillMissing)
            .await;
        let prefetched_item = prefetch.for_item(&item_ids[0]);
        assert!(
            prefetched_item.metadata_attempts.is_some(),
            "a fill-missing batch prefetches attempt history"
        );

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[0],
                super::MetadataRefreshMode::FillMissing,
                None,
                &prefetched_item,
            )
            .await;
        let prefetched_statements = database.query_count();

        database.reset_query_count();
        service
            .process_item(
                &job.id,
                &item_ids[1],
                super::MetadataRefreshMode::FillMissing,
                None,
                &super::ItemPrefetch {
                    scraper_configuration: prefetch.for_item(&item_ids[1]).scraper_configuration,
                    metadata_attempts: None,
                },
            )
            .await;
        let per_item_statements = database.query_count();

        assert_eq!(
            per_item_statements,
            prefetched_statements + 1,
            "only the per-item attempt-history read disappeared"
        );
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None)
            ],
            "both items finish the same way"
        );
        assert_eq!(
            media_item_identity_rows(&database, &item_ids).await?,
            vec![
                (
                    Some(serde_json::json!({ "tmdb": "603" }).to_string()),
                    Some("tmdb".to_owned()),
                    "ONLINE_CONFIRMED".to_owned()
                ),
                (
                    Some(serde_json::json!({ "tmdb": "603" }).to_string()),
                    Some("tmdb".to_owned()),
                    "ONLINE_CONFIRMED".to_owned()
                )
            ]
        );
        Ok(())
    }

    async fn metadata_job_item_rows(
        database: &Database,
        job_id: &str,
    ) -> Result<Vec<(String, i64, Option<String>)>, Box<dyn Error>> {
        sqlx::query_as(
            "SELECT status, candidate_count, error
             FROM metadata_reidentify_job_items
             WHERE job_id = ?
             ORDER BY item_id",
        )
        .bind(job_id)
        .fetch_all(database.pool())
        .await
        .map_err(Into::into)
    }

    async fn media_item_identity_rows(
        database: &Database,
        item_ids: &[String],
    ) -> Result<Vec<(Option<String>, Option<String>, String)>, Box<dyn Error>> {
        let placeholders = std::iter::repeat_n("?", item_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = sqlx::query_as::<_, (Option<String>, Option<String>, String)>(
            sqlx::AssertSqlSafe(format!(
                "SELECT provider_ids_json, metadata_scraper_id, identification_status
                 FROM media_items
                 WHERE id IN ({placeholders})
                 ORDER BY id"
            )),
        );
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(database.pool())
            .await
            .map_err(Into::into)
    }

    #[tokio::test]
    async fn fill_missing_plan_skips_attempt_history_reads_without_provider_identity()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        assert!(current.provider_ids_json.is_none());
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;

        assert!(plan.requestable.needs_metadata);
        assert_eq!(
            database.query_count(),
            6,
            "media strategy, local image inventory and writeback-path reads remain, but attempt history is skipped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn backup_fill_missing_plan_skips_capability_attempt_history()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                provider_ids_json = '{\"tmdb\":\"603\"}',
                metadata_scraper_id = 'tmdb',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );

        database.reset_query_count();
        let plan = selection
            .fallback_request_plan_for_current(&item_id, &current)
            .await?;

        assert!(plan.needs_metadata);
        assert_eq!(
            database.query_count(),
            6,
            "fallbacks need current completeness but not primary-provider retry history"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_skips_complete_local_items_before_resolving_scrapers()
    -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                item_type = 'EPISODE', overview = 'Existing overview',
                premiere_date = '2020-01-01',
                provider_ids_json = ?, identification_status = 'ONLINE_CONFIRMED',
                metadata_scraper_id = 'tmdb', metadata_provenance_json = ?
             WHERE id = ?",
        )
        .bind(serde_json::json!({"tmdb": "603", "imdb": "tt0133093"}).to_string())
        .bind(serde_json::json!({"title": "LOCAL_NFO", "overview": "LOCAL_NFO"}).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path, source)
             VALUES ('fill-missing-local-fanart', ?, 'FANART', 0, ?, 'LOCAL')",
        )
        .bind(&item_id)
        .bind(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/backdrop.jpg")
                .to_string_lossy()
                .as_ref(),
        )
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::with_search_failure("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture episode is missing")?;
        database.reset_query_count();
        let plan = selection
            .fill_missing_request_plan_for_current(&item_id, &current, None)
            .await?;
        assert!(
            super::metadata_request_plan_is_complete(plan.requestable),
            "unexpected fill-missing plan: {plan:?}"
        );
        assert_eq!(
            database.query_count(),
            4,
            "a complete item skips capability, image attempt-history, and redundant writeback-path reads"
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper),
            Some(selection),
        );

        let job = service
            .create_item_refresh_job(&item_id, super::MetadataRefreshMode::FillMissing)
            .await?;
        service.run(&job.id).await;

        let completed = service.get_job(&job.id).await?;
        assert_eq!(completed.status, "COMPLETED");
        assert!(
            calls
                .lock()
                .expect("scraper call list should not be poisoned")
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_uses_existing_provider_id_without_title_search()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                provider_ids_json = ?, metadata_scraper_id = NULL,
                identification_status = 'LOCAL_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({"tmdb": "603"}).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::new("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![super::ResolvedScraper {
            scraper_id: "tmdb".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(scraper),
        }];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FillMissing,
                &scrapers,
                Some(MetadataRequestPlan {
                    needs_images: true,
                    ..MetadataRequestPlan::default()
                }),
            )
            .await?;

        let calls = calls
            .lock()
            .expect("scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "tmdb:images"));
        assert!(calls.iter().all(|call| call != "tmdb:search"));
        Ok(())
    }

    #[tokio::test]
    async fn scraper_roles_recompute_missing_capabilities_after_primary_selection()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "primary:bundle"));
        assert!(calls.iter().all(|call| !call.starts_with("backup:")));
        Ok(())
    }

    #[tokio::test]
    async fn backup_takes_over_in_order_when_primary_cannot_identify() -> Result<(), Box<dyn Error>>
    {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_match("primary", Arc::clone(&calls), false);
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let candidate_count = service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::Reidentify,
                &scrapers,
                None,
            )
            .await?;

        assert!(matches!(
            candidate_count,
            super::RefreshItemOutcome::Confirmed(count) if count > 0
        ));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let first_backup_call = calls
            .iter()
            .position(|call| call.starts_with("backup:"))
            .ok_or("backup scraper was not called")?;
        assert!(
            calls[..first_backup_call]
                .iter()
                .all(|call| call.starts_with("primary:"))
        );
        assert!(
            calls[first_backup_call..]
                .iter()
                .all(|call| call.starts_with("backup:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_tries_backup_after_primary_scraper_error()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_search_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("item metadata missing")?;
        let page = service
            .search_item_candidates_with_scrapers(
                &item_id,
                "Example Movie",
                Some(2020),
                &scrapers,
                &current,
            )
            .await?;

        assert!(page.items.iter().any(|item| item.provider == "backup"));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let first_backup_call = calls
            .iter()
            .position(|call| call.starts_with("backup:"))
            .ok_or("backup scraper was not called")?;
        assert!(
            calls[..first_backup_call]
                .iter()
                .all(|call| call.starts_with("primary:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_reports_missing_scraper_configuration()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );

        let error = service
            .search_item_candidates(&item_id, "Example Movie", Some(2020))
            .await
            .expect_err("a library without an online scraper cannot search candidates");

        assert!(
            matches!(error, super::MetadataCandidateError::ScraperNotConfigured),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_with_provider_ids_skips_text_search()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(primary),
        }];
        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let provider_ids =
            std::collections::BTreeMap::from([("Primary".to_owned(), "direct-603".to_owned())]);

        let page = service
            .search_item_candidates_with_scrapers_and_provider_ids(
                &item_id,
                None,
                None,
                Some(&provider_ids),
                &scrapers,
                &current,
            )
            .await?;

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].provider_id, "primary-1");
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(
            calls
                .iter()
                .any(|call| call == "primary:bundle" || call == "primary:get"),
            "expected direct bundle/get call, got {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call == "primary:search"),
            "text search must not run when providerIds matches scraper: {calls:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_reports_each_failed_scraper() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_search_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::with_search_failure("backup", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
        );
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("item metadata missing")?;
        let error = service
            .search_item_candidates_with_scrapers(
                &item_id,
                "Example Movie",
                Some(2020),
                &scrapers,
                &current,
            )
            .await
            .expect_err("every configured scraper failed, so the search cannot succeed");

        let super::MetadataCandidateError::ScraperFailed(failures) = error else {
            return Err(format!("unexpected error: {error}").into());
        };
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].scraper_id, "primary");
        assert_eq!(
            failures[0].cause,
            super::ScraperFailureCause::ProviderFailed
        );
        assert_eq!(failures[1].scraper_id, "backup");
        assert_eq!(
            failures[1].cause,
            super::ScraperFailureCause::ProviderFailed
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_candidate_search_rejects_home_video_items() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        sqlx::query("UPDATE media_items SET item_type = 'VIDEO' WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );

        let error = service
            .search_item_candidates(&item_id, "Example Movie", None)
            .await
            .expect_err("home video items have no online metadata source");

        assert!(
            matches!(error, super::MetadataCandidateError::VideoItemUnsupported),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn backup_requests_only_missing_image_capability() -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir.clone(),
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let primary_only = vec![super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(primary.clone()),
        }];
        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &primary_only,
                None,
            )
            .await?;
        calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clear();
        tokio::fs::remove_file(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/backdrop.jpg"),
        )
        .await?;

        let current = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("refreshed fixture movie is missing")?;
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];
        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &current,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let backup_calls = calls
            .into_iter()
            .filter(|call| call.starts_with("backup:"))
            .collect::<Vec<_>>();
        assert_eq!(backup_calls, ["backup:search", "backup:images"]);
        Ok(())
    }

    /// S2: a backup attempt that misses before selection writes nothing, so the next backup reuses
    /// the snapshot instead of re-reading the same item row.
    #[tokio::test]
    async fn backup_attempts_reuse_the_item_snapshot_until_an_attempt_can_write()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en', rating = 8.0,
                provider_ids_json = ?, metadata_scraper_id = 'primary',
                identification_status = 'ONLINE_CONFIRMED'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "primary": "primary-1", "imdb": "tt-example" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_get_failure("primary", Arc::clone(&calls));
        let first_backup =
            RoleRecordingAdapter::with_match("backup-one", Arc::clone(&calls), false);
        let second_backup =
            RoleRecordingAdapter::with_match("backup-two", Arc::clone(&calls), false);
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir,
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup-one".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(first_backup),
            },
            super::ResolvedScraper {
                scraper_id: "backup-two".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(second_backup),
            },
        ];
        let before = media_item_identity_rows(&database, std::slice::from_ref(&item_id)).await?;

        database.reset_query_count();
        let outcome = service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;
        let statements = database.query_count();

        assert!(
            matches!(outcome, super::RefreshItemOutcome::Confirmed(0)),
            "outcome: {}",
            match outcome {
                super::RefreshItemOutcome::Confirmed(count) => format!("confirmed {count}"),
                super::RefreshItemOutcome::NeedsReview(count) => format!("review {count}"),
                super::RefreshItemOutcome::SkippedInactive(count) => {
                    format!("skipped inactive {count}")
                }
            }
        );
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        let providers = calls
            .iter()
            .map(|call| call.split(':').next().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            providers,
            [
                "primary",
                "backup-one",
                "backup-one",
                "backup-two",
                "backup-two"
            ],
            "the fallback loop tries each backup once, in order"
        );
        assert_eq!(
            media_item_identity_rows(&database, std::slice::from_ref(&item_id)).await?,
            before,
            "a pre-selection miss must not rewrite the item row"
        );
        // Before the snapshot was reused the same loop cost 17 statements: the second backup
        // re-read the item row it was about to plan against (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`
        // S2). One item read remains for the first backup, which runs after the primary attempts.
        assert_eq!(
            statements, 16,
            "one fallback-loop statement is the item read; the second backup reuses it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_identity_is_preserved_when_primary_fails_before_backup_fill()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        sqlx::query(
            "UPDATE media_items SET
                original_title = 'Example Movie', overview = 'Existing overview',
                production_year = 2020, premiere_date = '2020-01-01',
                original_language = 'en', rating = 8.0,
                provider_ids_json = ?, metadata_scraper_id = 'primary'
             WHERE id = ?",
        )
        .bind(serde_json::json!({ "primary": "primary-1", "imdb": "tt-example" }).to_string())
        .bind(&item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE libraries SET scraper_id = 'primary'
             WHERE id = (SELECT library_id FROM media_items WHERE id = ?)",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_get_failure("primary", Arc::clone(&calls));
        let backup = RoleRecordingAdapter::new("backup", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "backup".to_owned(),
                role: LibraryScraperRole::Backup,
                provider: super::ScraperProvider::from_adapter(backup),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let selected_scraper: Option<String> =
            sqlx::query_scalar("SELECT metadata_scraper_id FROM media_items WHERE id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(selected_scraper.as_deref(), Some("primary"));
        Ok(())
    }

    #[tokio::test]
    async fn supplemental_scraper_attempt_failures_are_logged_after_primary_success()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);
        let primary = RoleRecordingAdapter::new("primary", Arc::clone(&calls));
        let supplement =
            RoleRecordingAdapter::with_search_failure("supplement", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir,
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(selection),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "supplement".to_owned(),
                role: LibraryScraperRole::Supplement,
                provider: super::ScraperProvider::from_adapter(supplement),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-supplement-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let calls = calls
            .lock()
            .expect("scraper call list should not be poisoned")
            .clone();
        assert!(calls.iter().any(|call| call == "primary:search"));
        assert!(calls.iter().any(|call| call == "supplement:search"));
        let logs = String::from_utf8(
            captured_logs
                .lock()
                .map_err(|_| "trace buffer poisoned")?
                .clone(),
        )?;
        assert!(logs.contains("metadata_reidentify_scraper_attempt_issue"));
        assert!(logs.contains("metadata-supplement-job"));
        assert!(logs.contains(&item_id));
        assert!(logs.contains("supplement"));
        assert!(logs.contains("SUPPLEMENT"));
        assert!(logs.contains("PROVIDER_ERROR"));
        assert!(logs.contains("RECOVERABLE"));
        assert!(!logs.contains("test scraper search failed"));
        Ok(())
    }

    #[tokio::test]
    async fn both_scraper_supplements_after_using_backup_role() -> Result<(), Box<dyn Error>> {
        let (temp_dir, config, database, item_id) = role_test_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let primary = RoleRecordingAdapter::with_match("primary", Arc::clone(&calls), false);
        let both = RoleRecordingAdapter::new("both", Arc::clone(&calls));
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(primary.clone()),
            Some(MetadataSelectionService::with_config_dir(
                database.clone(),
                ImageWriteService::new(database.clone())?,
                config.config_dir.clone(),
            )),
        );
        let item = database
            .find_media_item_metadata(&item_id)
            .await?
            .ok_or("fixture movie is missing")?;
        let scrapers = vec![
            super::ResolvedScraper {
                scraper_id: "primary".to_owned(),
                role: LibraryScraperRole::Primary,
                provider: super::ScraperProvider::from_adapter(primary),
            },
            super::ResolvedScraper {
                scraper_id: "both".to_owned(),
                role: LibraryScraperRole::Both,
                provider: super::ScraperProvider::from_adapter(both),
            },
        ];

        service
            .refresh_with_scraper_roles(
                "metadata-test-job",
                &item_id,
                &item,
                super::MetadataRefreshMode::FullRefresh,
                &scrapers,
                None,
            )
            .await?;

        let nfo = tokio::fs::read_to_string(
            temp_dir
                .path()
                .join("Movies/Example Movie (2020)/movie.nfo"),
        )
        .await?;
        assert!(nfo.contains("<genre>both supplemental genre</genre>"));
        let calls = calls
            .lock()
            .expect("role scraper call list should not be poisoned")
            .clone();
        assert!(
            calls
                .iter()
                .filter(|call| call.as_str() == "both:bundle")
                .count()
                >= 2
                || (calls.iter().any(|call| call == "both:bundle")
                    && calls.iter().any(|call| call == "both:get")),
            "expected both backup and supplemental fetches, got {calls:?}"
        );
        Ok(())
    }

    fn candidate(id: &str, score: f64) -> MetadataCandidateView {
        MetadataCandidateView {
            id: id.to_owned(),
            item_id: "item".to_owned(),
            item_title: "title".to_owned(),
            provider: "tmdb".to_owned(),
            provider_id: id.to_owned(),
            candidate: Value::Null,
            score,
            status: "PENDING".to_owned(),
            expires_at: None,
            field_diffs: Vec::new(),
        }
    }

    #[test]
    fn automatic_matching_chooses_the_highest_qualifying_score() {
        let page = MetadataCandidatePage {
            items: vec![
                candidate("lower", AUTO_MATCH_MIN_SCORE),
                candidate("higher", 90.0),
            ],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("higher")
        );
    }

    #[test]
    fn automatic_matching_accepts_equal_high_confidence_candidates_in_search_order() {
        let page = MetadataCandidatePage {
            items: vec![candidate("first", 90.0), candidate("second", 90.0)],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("first")
        );
    }

    #[test]
    fn automatic_matching_accepts_duplicate_provider_candidates() {
        let mut duplicate = candidate("duplicate-1", 95.0);
        duplicate.provider_id = "same-provider-id".to_owned();
        let mut repeated = candidate("duplicate-2", 95.0);
        repeated.provider_id = "same-provider-id".to_owned();
        let page = MetadataCandidatePage {
            items: vec![duplicate, repeated],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert!(best_automatic_candidate(&page).is_some());
    }

    #[test]
    fn automatic_matching_accepts_qualifying_candidates_with_a_small_margin() {
        let page = MetadataCandidatePage {
            items: vec![candidate("first", 90.0), candidate("second", 85.1)],
            total: 2,
            offset: 0,
            limit: 50,
        };

        assert_eq!(
            best_automatic_candidate(&page).map(|item| item.id.as_str()),
            Some("first")
        );
    }

    #[test]
    fn automatic_matching_rejects_scores_below_threshold() {
        let page = MetadataCandidatePage {
            items: vec![candidate("low", AUTO_MATCH_MIN_SCORE - 0.1)],
            total: 1,
            offset: 0,
            limit: 50,
        };

        assert!(best_automatic_candidate(&page).is_none());
    }

    #[test]
    fn automatic_candidate_summary_preserves_page_bounded_candidate_counts() {
        let page = MetadataCandidatePage {
            items: vec![candidate("best", 95.0), candidate("second", 90.0)],
            total: 60,
            offset: 0,
            limit: 50,
        };

        assert_eq!(candidate_count_for_page(&page), 50);
        assert_eq!(
            candidate_count_for_page(&MetadataCandidatePage { total: 1, ..page }),
            1
        );
    }

    #[test]
    fn metadata_worker_concurrency_is_bounded_without_overthrottling() {
        assert_eq!(metadata_worker_concurrency(16), 16);
        assert_eq!(metadata_worker_concurrency(2), 2);
        assert_eq!(metadata_worker_concurrency(0), 1);
    }

    #[test]
    fn fill_missing_concurrency_defaults_and_accepts_supported_boundaries() {
        assert_eq!(
            parse_metadata_fill_missing_concurrency(None),
            (4, MetadataConcurrencySettingSource::Unset)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some(" 1 ")),
            (1, MetadataConcurrencySettingSource::Explicit)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some("12")),
            (12, MetadataConcurrencySettingSource::Explicit)
        );
    }

    #[test]
    fn fill_missing_concurrency_clamps_invalid_and_out_of_range_values() {
        for value in [Some("0"), Some("-2")] {
            assert_eq!(
                parse_metadata_fill_missing_concurrency(value),
                (1, MetadataConcurrencySettingSource::Clamped)
            );
        }
        for value in [
            Some("13"),
            Some("18446744073709551615"),
            Some("999999999999999999999999999999999999999999999999999"),
        ] {
            assert_eq!(
                parse_metadata_fill_missing_concurrency(value),
                (12, MetadataConcurrencySettingSource::Clamped)
            );
        }
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some(
                "-999999999999999999999999999999999999999999999999999"
            )),
            (1, MetadataConcurrencySettingSource::Clamped)
        );
        assert_eq!(
            parse_metadata_fill_missing_concurrency(Some("not-a-number")),
            (4, MetadataConcurrencySettingSource::Invalid)
        );
    }

    #[test]
    fn fill_missing_concurrency_warnings_do_not_log_raw_values() {
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);

        assert_eq!(
            metadata_fill_missing_worker_limit_from_setting(Some("NOT_A_SECRET_SENTINEL")),
            4
        );
        assert_eq!(
            metadata_fill_missing_worker_limit_from_setting(Some("13")),
            12
        );

        let logs = String::from_utf8_lossy(
            &captured_logs
                .lock()
                .expect("captured log lock should be available"),
        )
        .to_string();
        assert!(logs.contains("LUX_METADATA_CONCURRENCY was invalid"));
        assert!(logs.contains("was outside the supported range and has been clamped"));
        assert!(!logs.contains("NOT_A_SECRET_SENTINEL"));
    }

    #[test]
    fn metadata_worker_defaults_are_four_for_both_backends() {
        assert_eq!(metadata_worker_default_concurrency(false), 4);
        assert_eq!(metadata_worker_default_concurrency(true), 4);
    }

    #[test]
    fn metadata_worker_mode_limits_preserve_other_backend_defaults() {
        let fill_missing_limit = metadata_fill_missing_configured_worker_limit();
        for supports_concurrent_writers in [false, true] {
            for mode in [
                MetadataRefreshMode::Reidentify,
                MetadataRefreshMode::FillMissing,
                MetadataRefreshMode::FullRefresh,
            ] {
                let expected = if matches!(mode, MetadataRefreshMode::FillMissing) {
                    fill_missing_limit
                } else {
                    metadata_worker_default_concurrency(supports_concurrent_writers)
                };
                assert_eq!(
                    metadata_worker_configured_concurrency(
                        supports_concurrent_writers,
                        mode,
                        fill_missing_limit
                    ),
                    expected,
                    "unexpected default for concurrent_writers={supports_concurrent_writers} in {mode:?} mode"
                );
            }
        }
        assert_eq!(METADATA_FILL_MISSING_DEFAULT_WORKER_LIMIT, 4);
        assert_eq!(METADATA_FILL_MISSING_MAX_WORKER_LIMIT, 12);
    }

    #[test]
    fn metadata_worker_permits_are_process_global_and_hard_capped() {
        let first = metadata_global_permits();
        let second = metadata_global_permits();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.available_permits() <= METADATA_GLOBAL_WORKER_LIMIT);
    }

    #[test]
    fn fill_missing_worker_permits_are_process_global_and_hard_capped() {
        let first = metadata_fill_missing_global_permits();
        let second = metadata_fill_missing_global_permits();
        let configured_limit = metadata_fill_missing_configured_worker_limit();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.available_permits() <= configured_limit);
        assert!(first.available_permits() <= METADATA_FILL_MISSING_MAX_WORKER_LIMIT);
    }

    #[tokio::test]
    async fn fill_missing_cancellation_remains_latched_after_notification_is_consumed() {
        let owners = MetadataJobOwners::default();
        let owner = owners
            .claim("cancelled-metadata-job")
            .expect("job owner should be available");
        let global_permits = Arc::new(Semaphore::new(METADATA_GLOBAL_WORKER_LIMIT));
        let fill_missing_permits = Arc::new(Semaphore::new(0));
        owners.notify_cancel_requested("cancelled-metadata-job");

        let first_wait = acquire_metadata_worker_permit_or_cancel(
            owner.cancellation(),
            &global_permits,
            &fill_missing_permits,
            MetadataRefreshMode::FillMissing,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), first_wait)
                .await
                .expect("first wait should observe the cancellation notification")
                .is_none()
        );

        let second_wait = acquire_metadata_worker_permit_or_cancel(
            owner.cancellation(),
            &global_permits,
            &fill_missing_permits,
            MetadataRefreshMode::FillMissing,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second_wait)
                .await
                .expect("subsequent waits must still observe the cancellation")
                .is_none()
        );
    }

    #[test]
    fn complete_metadata_request_plans_stop_supplemental_work() {
        assert!(metadata_request_plan_is_complete(
            MetadataRequestPlan::default()
        ));
        assert!(!metadata_request_plan_is_complete(MetadataRequestPlan {
            needs_images: true,
            ..MetadataRequestPlan::default()
        }));
    }

    #[tokio::test]
    async fn fill_missing_dispatcher_recovers_panics_and_coalesces_only_when_idle() {
        let (sender, receiver) = mpsc::channel(3);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let mut completion_receivers = Vec::new();
        {
            let mut pending = pending_jobs.lock().expect("pending jobs lock");
            for job_id in ["panics", "continues"] {
                let (completion_sender, completion_receiver) = oneshot::channel();
                pending.job_ids.insert(job_id.to_owned());
                pending
                    .completion_senders
                    .insert(job_id.to_owned(), completion_sender);
                completion_receivers.push(completion_receiver);
            }
            let (completion_sender, completion_receiver) = oneshot::channel();
            pending.job_ids.insert("fresh".to_owned());
            pending
                .completion_senders
                .insert("fresh".to_owned(), completion_sender);
            completion_receivers.push(completion_receiver);
        }
        sender.send("panics".to_owned()).await.expect("queue open");
        sender
            .send("continues".to_owned())
            .await
            .expect("queue open");

        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
        let run_completed = completed_tx.clone();
        let recovered = completed_tx;
        let job_starts = Arc::new(Mutex::new(Vec::new()));
        let run_job_starts = Arc::clone(&job_starts);
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender,
            move |job_id| {
                let completed = run_completed.clone();
                let job_starts = Arc::clone(&run_job_starts);
                async move {
                    job_starts
                        .lock()
                        .expect("job start timestamps lock")
                        .push((job_id.clone(), tokio::time::Instant::now()));
                    if job_id == "panics" {
                        panic!("injected dispatcher job panic");
                    }
                    let _ = completed.send(format!("ran:{job_id}"));
                    true
                }
            },
            move |job_id| {
                let recovered = recovered.clone();
                async move {
                    let _ = recovered.send(format!("recovered:{job_id}"));
                }
            },
            || async { Ok(Vec::new()) },
        ));

        let observed = [
            completed_rx.recv().await.expect("panic recovery recorded"),
            completed_rx.recv().await.expect("next job still ran"),
        ];
        assert!(observed.contains(&"recovered:panics".to_owned()));
        assert!(observed.contains(&"ran:continues".to_owned()));
        {
            let job_starts = job_starts.lock().expect("job start timestamps lock");
            assert_eq!(job_starts[0].0, "panics");
            assert_eq!(job_starts[1].0, "continues");
            assert!(
                job_starts[1].1.duration_since(job_starts[0].1) < Duration::from_millis(900),
                "a queued job should not incur another coalescing delay"
            );
        }
        let first_completions = completion_receivers.drain(..2);
        for completion in first_completions {
            completion.await.expect("dispatch completion signaled");
        }
        let fresh_enqueued_at = tokio::time::Instant::now();
        sender.send("fresh".to_owned()).await.expect("queue open");
        completion_receivers
            .pop()
            .expect("fresh completion receiver")
            .await
            .expect("fresh job completion signaled");
        assert_eq!(
            completed_rx.recv().await.as_deref(),
            Some("ran:fresh"),
            "a new job after the queue became idle should run"
        );
        {
            let job_starts = job_starts.lock().expect("job start timestamps lock");
            assert_eq!(job_starts[2].0, "fresh");
            assert!(
                job_starts[2].1.duration_since(fresh_enqueued_at) >= Duration::from_millis(900),
                "the first job after an idle period should receive a coalescing window"
            );
        }
        drop(sender);
        worker
            .await
            .expect("dispatcher exits after the queue closes");
        assert!(
            pending_jobs
                .lock()
                .expect("pending jobs lock")
                .job_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn automatic_fill_missing_enqueue_bypasses_a_full_explicit_channel()
    -> Result<(), Box<dyn Error>> {
        const AUTOMATIC_JOB_COUNT: usize = METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY + 8;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Automatic dispatch wake", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        for index in 0..AUTOMATIC_JOB_COUNT {
            sqlx::query(
                "INSERT INTO metadata_reidentify_jobs (
                     id, status, total_count, mode, library_id, job_scope, dispatch_source
                 ) VALUES (?, 'QUEUED', 1, 'FILL_MISSING', ?, 'LIBRARY', 'AUTOMATIC')",
            )
            .bind(format!("automatic-job-{index:03}"))
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        }
        let mut service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let dispatchers = MetadataFillMissingDispatchers::default();
        service.fill_missing_dispatchers = Some(dispatchers.clone());
        let (sender, receiver) = mpsc::channel(METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY);
        for index in 0..METADATA_FILL_MISSING_DISPATCH_QUEUE_CAPACITY {
            sender
                .send(format!("explicit-already-queued-{index}"))
                .await
                .expect("explicit queue should be open");
        }
        let (automatic_wakeup, mut automatic_wakeup_receiver) = mpsc::channel(1);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let worker = tokio::spawn(async move {
            let _receiver = receiver;
            std::future::pending::<()>().await;
        });
        dispatchers.state.lock().await.by_library.insert(
            library_id,
            MetadataFillMissingDispatcher {
                sender: sender.clone(),
                pending_jobs: Arc::clone(&pending_jobs),
                automatic_wakeup: automatic_wakeup.clone(),
                worker,
            },
        );

        let completion_receiver_count = tokio::time::timeout(Duration::from_secs(5), async {
            let mut completion_receiver_count = 0;
            for index in 0..AUTOMATIC_JOB_COUNT {
                if service
                    .enqueue_fill_missing_job_id(&format!("automatic-job-{index:03}"))
                    .await?
                    .is_some()
                {
                    completion_receiver_count += 1;
                }
            }
            Ok::<_, super::MetadataDispatchError>(completion_receiver_count)
        })
        .await??;
        assert_eq!(
            completion_receiver_count,
            super::METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT
        );
        assert_eq!(
            pending_jobs
                .lock()
                .expect("pending jobs lock")
                .job_ids
                .len(),
            super::METADATA_FILL_MISSING_AUTO_COMPLETION_LIMIT,
            "automatic completion state stays bounded per library"
        );
        assert!(automatic_wakeup_receiver.try_recv().is_ok());
        assert!(automatic_wakeup_receiver.try_recv().is_err());
        assert!(sender.try_send("explicit-backpressure".to_owned()).is_err());

        let workers = dispatchers.shutdown().await.expect("first shutdown");
        for worker in workers {
            worker.abort();
            let _ = worker.await;
        }
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn startup_resume_wakes_persisted_automatic_queued_jobs() -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_id) = role_test_fixture().await?;
        let library_id: String =
            sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let job = service
            .create_library_refresh_job(&library_id, super::MetadataRefreshMode::FillMissing)
            .await?;
        sqlx::query(
            "UPDATE metadata_reidentify_jobs SET dispatch_source = 'AUTOMATIC' WHERE id = ?",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;

        assert_eq!(service.resume_interrupted_metadata_jobs().await?, 0);
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let job = database
                    .find_metadata_reidentify_job(&job.id)
                    .await
                    .expect("metadata job should remain readable")
                    .expect("queued metadata job should remain persisted");
                if job.status != "QUEUED" {
                    break job.status;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("startup recovery should drain the persisted automatic job");
        assert_ne!(status, "QUEUED");
        drop(service);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn automatic_fill_missing_persistent_queue_drains_in_order_past_channel_capacity() {
        const AUTOMATIC_JOB_COUNT: usize =
            METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize + 8;

        let persistent_queue = Arc::new(Mutex::new(
            (0..AUTOMATIC_JOB_COUNT)
                .map(|index| format!("automatic-{index:03}"))
                .collect::<VecDeque<_>>(),
        ));
        let (sender, receiver) = mpsc::channel(1);
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let (started_sender, mut started_receiver) = mpsc::unbounded_channel();
        let (completed_sender, mut completed_receiver) = mpsc::unbounded_channel();
        let provider_gate = Arc::new(Semaphore::new(0));
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let list_queue = Arc::clone(&persistent_queue);
        let run_queue = Arc::clone(&persistent_queue);
        let run_gate = Arc::clone(&provider_gate);
        let run_started = started_sender.clone();
        let run_completed = completed_sender.clone();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let queue = Arc::clone(&run_queue);
                let gate = Arc::clone(&run_gate);
                let started = run_started.clone();
                let completed = run_completed.clone();
                async move {
                    if job_id == "automatic-000" {
                        let _ = started.send(job_id.clone());
                        if let Ok(permit) = gate.acquire().await {
                            permit.forget();
                        }
                    }
                    if job_id.starts_with("automatic-") {
                        queue
                            .lock()
                            .expect("persistent queue lock")
                            .retain(|queued| queued != &job_id);
                    }
                    let _ = completed.send(job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    let page = queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .take(METADATA_FILL_MISSING_AUTO_DISPATCH_PAGE_SIZE as usize)
                        .cloned()
                        .collect();
                    Ok(page)
                }
            },
        ));
        automatic_wakeup_sender
            .try_send(())
            .expect("automatic wake channel should be empty");
        let started_job = tokio::time::timeout(Duration::from_secs(3), started_receiver.recv())
            .await
            .expect("first automatic job should reach the gated provider")
            .expect("automatic job start should be recorded");
        assert_eq!(started_job, "automatic-000");
        assert_eq!(
            persistent_queue
                .lock()
                .expect("persistent queue lock")
                .len(),
            AUTOMATIC_JOB_COUNT,
            "the blocked first job remains persisted while the rest wait"
        );
        persistent_queue
            .lock()
            .expect("persistent queue lock")
            .push_back("automatic-late".to_owned());
        for _ in 0..10 {
            let _ = automatic_wakeup_sender.try_send(());
        }

        provider_gate.add_permits(1);
        let mut completed_automatic = Vec::with_capacity(AUTOMATIC_JOB_COUNT + 1);
        for _ in 0..=AUTOMATIC_JOB_COUNT {
            completed_automatic.push(
                tokio::time::timeout(Duration::from_secs(3), completed_receiver.recv())
                    .await
                    .expect("dispatcher should keep draining the durable queue")
                    .expect("automatic job completion should be recorded"),
            );
        }
        let mut expected_automatic = (0..AUTOMATIC_JOB_COUNT)
            .map(|index| format!("automatic-{index:03}"))
            .collect::<Vec<_>>();
        expected_automatic.push("automatic-late".to_owned());
        assert_eq!(completed_automatic, expected_automatic);
        assert!(
            persistent_queue
                .lock()
                .expect("persistent queue lock")
                .is_empty()
        );

        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .job_ids
            .insert("explicit-job".to_owned());
        let (completion_sender, completion_receiver) = oneshot::channel();
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .completion_senders
            .insert("explicit-job".to_owned(), completion_sender);
        sender
            .try_send("explicit-job".to_owned())
            .expect("one explicit job fits while the provider is unblocked");
        assert!(sender.try_send("second-explicit-job".to_owned()).is_err());
        completion_receiver
            .await
            .expect("explicit completion is signaled after its run");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), completed_receiver.recv())
                .await
                .expect("explicit job should run")
                .expect("explicit completion should be recorded"),
            "explicit-job"
        );
        drop(sender);
        worker
            .await
            .expect("dispatcher exits after explicit channel closes");
    }

    #[tokio::test]
    async fn automatic_completion_waiter_is_retained_until_job_settles() {
        let queue = Arc::new(Mutex::new(VecDeque::from(["automatic-retry".to_owned()])));
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .job_ids
            .insert("automatic-retry".to_owned());
        let (completion_sender, mut completion_receiver) = oneshot::channel();
        pending_jobs
            .lock()
            .expect("pending jobs lock")
            .completion_senders
            .insert("automatic-retry".to_owned(), completion_sender);

        let (sender, receiver) = mpsc::channel(1);
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        let attempt_count = Arc::new(Mutex::new(0_usize));
        let run_attempt_count = Arc::clone(&attempt_count);
        let run_queue = Arc::clone(&queue);
        let list_queue = Arc::clone(&queue);
        let (attempt_sender, mut attempt_receiver) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            Arc::clone(&pending_jobs),
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let attempt_count = Arc::clone(&run_attempt_count);
                let queue = Arc::clone(&run_queue);
                let attempt_sender = attempt_sender.clone();
                async move {
                    let attempt = {
                        let mut count = attempt_count.lock().expect("attempt count lock");
                        *count += 1;
                        *count
                    };
                    let _ = attempt_sender.send(attempt);
                    if attempt == 1 {
                        return false;
                    }
                    queue
                        .lock()
                        .expect("persistent queue lock")
                        .retain(|queued| queued != &job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    Ok(queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .cloned()
                        .collect())
                }
            },
        ));

        automatic_wakeup_sender
            .try_send(())
            .expect("automatic wake channel should be empty");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), attempt_receiver.recv())
                .await
                .expect("first provider attempt should run")
                .expect("first provider attempt should be observed"),
            1
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut completion_receiver)
                .await
                .is_err(),
            "a still-queued job must not publish completion"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), attempt_receiver.recv())
                .await
                .expect("queued provider attempt should be retried")
                .expect("retry attempt should be observed"),
            2
        );
        tokio::time::timeout(Duration::from_secs(1), &mut completion_receiver)
            .await
            .expect("completion should follow the settled retry")
            .expect("completion sender should remain available");
        assert!(queue.lock().expect("persistent queue lock").is_empty());

        drop(sender);
        worker.await.expect("dispatcher exits after channel closes");
    }

    #[tokio::test]
    async fn automatic_signal_survives_when_explicit_queue_is_ready() {
        let queue = Arc::new(Mutex::new(VecDeque::from(["automatic".to_owned()])));
        let (sender, receiver) = mpsc::channel(1);
        sender
            .try_send("explicit".to_owned())
            .expect("explicit queue should accept one job");
        let (automatic_wakeup_sender, automatic_wakeup_receiver) = mpsc::channel(1);
        automatic_wakeup_sender
            .try_send(())
            .expect("automatic signal channel should accept one wake");
        let pending_jobs = Arc::new(Mutex::new(MetadataFillMissingPendingJobs::default()));
        let run_queue = Arc::clone(&queue);
        let list_queue = Arc::clone(&queue);
        let (completed_sender, mut completed_receiver) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run_fill_missing_dispatcher_loop(
            receiver,
            pending_jobs,
            automatic_wakeup_receiver,
            automatic_wakeup_sender.clone(),
            move |job_id| {
                let queue = Arc::clone(&run_queue);
                let completed = completed_sender.clone();
                async move {
                    if job_id == "automatic" {
                        queue
                            .lock()
                            .expect("persistent queue lock")
                            .retain(|queued| queued != &job_id);
                    }
                    let _ = completed.send(job_id);
                    true
                }
            },
            |_| async {},
            move || {
                let queue = Arc::clone(&list_queue);
                async move {
                    Ok(queue
                        .lock()
                        .expect("persistent queue lock")
                        .iter()
                        .cloned()
                        .collect())
                }
            },
        ));

        let mut completed = Vec::with_capacity(2);
        for _ in 0..2 {
            completed.push(
                tokio::time::timeout(Duration::from_secs(4), completed_receiver.recv())
                    .await
                    .expect("both ready queues should drain")
                    .expect("job completion should be recorded"),
            );
        }
        completed.sort();
        assert_eq!(completed, vec!["automatic", "explicit"]);
        assert!(queue.lock().expect("persistent queue lock").is_empty());

        drop(sender);
        worker
            .await
            .expect("dispatcher exits after explicit channel closes");
    }

    #[tokio::test]
    async fn fill_missing_dispatcher_shutdown_wakes_a_submission_waiting_for_capacity() {
        let (sender, _receiver) = mpsc::channel(1);
        sender
            .send("already-queued".to_owned())
            .await
            .expect("queue open");
        let (shutdown_sender, _) = watch::channel(false);
        let mut shutdown_watch = shutdown_sender.subscribe();
        let mut waiting = Box::pin(reserve_fill_missing_queue_capacity(
            &sender,
            &mut shutdown_watch,
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err(),
            "a full dispatcher must apply backpressure before shutdown"
        );
        shutdown_sender.send_replace(true);
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(100), waiting)
                .await
                .expect("shutdown should wake the waiting submission"),
            Err(super::MetadataDispatchError::ShuttingDown)
        ));
    }

    #[test]
    fn metadata_job_is_never_completed_while_items_remain_unprocessed() {
        let input = |queue_incomplete, cancel_requested| super::MetadataJobOutcomeInput {
            cancel_requested,
            reconciliation_failed: false,
            queue_incomplete,
            has_scraper_unavailable: Some(false),
            has_item_issues: Some(false),
            has_completed_items: Some(false),
        };
        assert_eq!(
            super::metadata_job_outcome(input(true, false)),
            ("FAILED", Some("QUEUE_INCOMPLETE"))
        );
        assert_eq!(
            super::metadata_job_outcome(input(true, true)),
            ("CANCELLED", None)
        );
        assert_eq!(
            super::metadata_job_outcome(input(false, false)),
            ("COMPLETED", None)
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(false),
                has_item_issues: Some(true),
                has_completed_items: Some(true),
            }),
            ("COMPLETED_WITH_ISSUES", Some("ITEM_ISSUES"))
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(true),
                has_item_issues: Some(true),
                has_completed_items: Some(true),
            }),
            (
                "COMPLETED_WITH_ISSUES",
                Some("PARTIAL_PROVIDER_UNAVAILABLE")
            )
        );
        assert_eq!(
            super::metadata_job_outcome(super::MetadataJobOutcomeInput {
                cancel_requested: false,
                reconciliation_failed: false,
                queue_incomplete: false,
                has_scraper_unavailable: Some(true),
                has_item_issues: Some(true),
                has_completed_items: Some(false),
            }),
            ("DEFERRED", Some("DEFERRED_PROVIDER_UNAVAILABLE"))
        );
    }

    #[test]
    fn dispatch_failures_fail_queued_jobs_except_during_shutdown() {
        use super::MetadataDispatchError as Error;
        assert!(super::dispatch_error_strands_queued_job(
            &Error::QueueClosed
        ));
        assert!(super::dispatch_error_strands_queued_job(
            &Error::StateUnavailable
        ));
        assert!(super::dispatch_error_strands_queued_job(&Error::Storage(
            "busy".to_owned()
        )));
        assert!(!super::dispatch_error_strands_queued_job(
            &Error::ShuttingDown
        ));
        assert!(!super::dispatch_error_strands_queued_job(
            &Error::InvalidJob
        ));
    }

    #[test]
    fn automatic_wakeup_reports_a_closed_dispatcher_queue() {
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        assert!(matches!(
            signal_automatic_fill_missing_queue(&sender),
            Err(super::MetadataDispatchError::QueueClosed)
        ));
    }

    #[test]
    fn panicked_fill_missing_job_preserves_a_requested_cancellation() {
        assert_eq!(dispatch_panic_outcome(true), ("CANCELLED", None));
        assert_eq!(
            dispatch_panic_outcome(false),
            ("FAILED", Some("WORKER_PANICKED"))
        );
    }

    #[test]
    fn metadata_reidentify_deduplication_keeps_first_occurrence_order() {
        let unique_ids = deduplicate_item_ids_preserving_first_occurrence(
            ["b", "a", "b", "c", "a"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        );

        assert_eq!(unique_ids, ["b", "a", "c"]);
    }

    #[test]
    fn metadata_reidentify_issue_diagnostic_classifies_failures_without_raw_provider_text() {
        let low_confidence = super::MetadataReidentifyError::LowConfidence;
        let diagnostic = metadata_reidentify_issue_diagnostic(&low_confidence);
        assert_eq!(diagnostic.stage, "MATCH");
        assert_eq!(diagnostic.reason_code, "NO_CONFIRMED_CANDIDATE");

        let image_upstream = super::MetadataReidentifyError::Selection(
            crate::application::candidates::MetadataSelectionError::Image(
                crate::application::images::ImageWriteError::UpstreamStatus { status: 502 },
            ),
        );
        let diagnostic = metadata_reidentify_issue_diagnostic(&image_upstream);
        assert_eq!(diagnostic.stage, "IMAGE_WRITE");
        assert_eq!(diagnostic.reason_code, "IMAGE_UPSTREAM_STATUS");
        assert_eq!(diagnostic.upstream_status, Some(502));

        let provider_error = super::MetadataReidentifyError::Scraper(ScraperError::Provider(
            "provider response contains private diagnostic marker".to_owned(),
        ));
        let diagnostic = metadata_reidentify_issue_diagnostic(&provider_error);
        assert_eq!(diagnostic.reason_code, "PROVIDER_ERROR");
        assert!(!format!("{diagnostic:?}").contains("private diagnostic marker"));

        let plugin_timeout = super::MetadataReidentifyError::Scraper(ScraperError::Plugin(
            crate::application::plugins::PluginServiceError::Runtime(
                crate::application::plugin_runtime::PluginRuntimeError::Timeout,
            ),
        ));
        let diagnostic = metadata_reidentify_issue_diagnostic(&plugin_timeout);
        assert_eq!(diagnostic.stage, "SCRAPER");
        assert_eq!(diagnostic.reason_code, "PLUGIN_TIMEOUT");
    }

    #[test]
    fn metadata_scraper_attempt_log_records_manual_review_without_item_content() {
        let captured_logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(CapturedTraceWriterFactory(Arc::clone(&captured_logs)))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let _trace_guard = tracing::dispatcher::set_default(&dispatch);
        let scraper = super::ResolvedScraper {
            scraper_id: "primary".to_owned(),
            role: LibraryScraperRole::Primary,
            provider: super::ScraperProvider::from_adapter(RoleRecordingAdapter::new(
                "primary",
                Arc::new(Mutex::new(Vec::new())),
            )),
        };

        super::log_metadata_scraper_attempt_issue(
            "metadata-job",
            "media-item",
            super::MetadataRefreshMode::FullRefresh,
            &scraper,
            &super::MetadataReidentifyError::LowConfidence,
            "NEEDS_REVIEW",
        );
        let upstream_error = super::MetadataReidentifyError::Selection(
            crate::application::candidates::MetadataSelectionError::Image(
                crate::application::images::ImageWriteError::UpstreamStatus { status: 502 },
            ),
        );
        super::log_metadata_scraper_attempt_issue(
            "metadata-job",
            "media-item",
            super::MetadataRefreshMode::FullRefresh,
            &scraper,
            &upstream_error,
            "FAILED",
        );

        let logs = String::from_utf8(
            captured_logs
                .lock()
                .expect("trace buffer should not be poisoned")
                .clone(),
        )
        .expect("trace output should be valid UTF-8");
        assert!(logs.contains("metadata_reidentify_scraper_attempt_issue"));
        assert!(logs.contains("metadata-job"));
        assert!(logs.contains("media-item"));
        assert!(logs.contains("primary"));
        assert!(logs.contains("NEEDS_REVIEW"));
        assert!(logs.contains("LOW_CONFIDENCE"));
        assert!(logs.contains("NO_CONFIRMED_CANDIDATE"));
        assert!(!logs.contains("Example Movie"));
        let log_events = logs
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("captured logs should be valid JSON lines");
        assert_eq!(log_events.len(), 2);
        assert!(log_events[0]["fields"].get("upstream_status").is_none());
        assert_eq!(log_events[1]["fields"]["upstream_status"], 502);
    }

    #[tokio::test]
    async fn library_refresh_job_and_active_metadata_query_exclude_merged_items()
    -> Result<(), Box<dyn Error>> {
        let (_temp_dir, _config, database, item_ids) = two_movie_fixture().await?;
        let library_id = fixture_library_id(&database, &item_ids[0]).await?;
        sqlx::query("UPDATE media_items SET merged_into_item_id = ? WHERE id = ?")
            .bind(&item_ids[0])
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;

        let active = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        assert_eq!(active.len(), 1);
        assert!(active.contains_key(&item_ids[0]));
        assert!(!active.contains_key(&item_ids[1]));

        let service = super::MetadataReidentifyService::new(
            database.clone(),
            super::ScraperProvider::unconfigured(),
        );
        let job = service
            .create_library_refresh_job(&library_id, MetadataRefreshMode::FillMissing)
            .await?;
        assert_eq!(job.total_count, 1);
        assert_eq!(job.items.len(), 1);
        assert_eq!(job.items[0].item_id, item_ids[0]);
        assert!(
            database
                .list_metadata_refresh_item_ids(&item_ids[1])
                .await?
                .is_empty()
        );
        assert!(matches!(
            service
                .create_fill_missing_job(vec![item_ids[1].clone()])
                .await,
            Err(super::MetadataReidentifyError::ItemNotFound(id)) if id == item_ids[1]
        ));
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_skips_items_merged_or_removed_while_queued() -> Result<(), Box<dyn Error>>
    {
        let (_temp_dir, config, database, item_ids) = two_movie_fixture().await?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let scraper = RoleRecordingAdapter::new("tmdb", Arc::clone(&calls));
        let selection = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new(database.clone())?,
            config.config_dir.clone(),
        );
        let service = super::MetadataReidentifyService::with_selection(
            database.clone(),
            super::ScraperProvider::from_adapter(scraper.clone()),
            Some(selection.clone()),
        );
        let job = service.create_fill_missing_job(item_ids.clone()).await?;

        // Simulate one item being merged away (sources moved) and one being soft-deleted while
        // the job sits in the queue.
        sqlx::query("DELETE FROM media_sources WHERE item_id IN (?, ?)")
            .bind(&item_ids[0])
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE media_items SET merged_into_item_id = ? WHERE id = ?")
            .bind(&item_ids[1])
            .bind(&item_ids[0])
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE media_items SET removed_at = 1 WHERE id = ?")
            .bind(&item_ids[1])
            .execute(database.pool())
            .await?;

        service.run(&job.id).await;

        let finished = service.get_job(&job.id).await?;
        assert_eq!(finished.status, "COMPLETED");
        assert_eq!(finished.total_count, 2);
        assert_eq!(finished.processed_count, 2);
        assert!(finished.error.is_none());
        assert_eq!(
            metadata_job_item_rows(&database, &job.id).await?,
            vec![
                ("COMPLETED".to_owned(), 0_i64, None),
                ("COMPLETED".to_owned(), 0_i64, None),
            ]
        );
        for inactive_id in [&item_ids[0], &item_ids[1]] {
            assert!(matches!(
                service
                    .create_fill_missing_job(vec![inactive_id.clone()])
                    .await,
                Err(super::MetadataReidentifyError::ItemNotFound(id)) if &id == inactive_id
            ));
        }
        assert!(
            calls
                .lock()
                .expect("scraper call list should not be poisoned")
                .is_empty()
        );

        // Truly missing rows still report ItemNotFound rather than being silently skipped.
        assert!(
            database
                .find_media_item_metadata_with_active_state("truly-missing-item")
                .await?
                .is_none()
        );
        assert!(matches!(
            service
                .create_fill_missing_job(vec!["truly-missing-item".to_owned()])
                .await,
            Err(super::MetadataReidentifyError::ItemNotFound(id)) if id == "truly-missing-item"
        ));

        // A root-level series still completes FILL_MISSING without IMAGE_ITEM_NOT_FOUND or
        // NFO_WRITE_FAILED even though it has no dedicated per-series folder.
        let shows_root = _temp_dir.path().join("Shows");
        tokio::fs::create_dir_all(&shows_root).await?;
        tokio::fs::write(
            shows_root.join("Example.Movie.S01E01.strm"),
            b"http://example.invalid/stray\n",
        )
        .await?;
        let shows_lib = LibraryService::new(database.clone())
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(shows_lib.id, shows_root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(shows_lib.id)
            .await?;
        let series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'SERIES' LIMIT 1",
        )
        .bind(shows_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE media_items SET title = 'Example Movie', production_year = 2020 WHERE id = ?",
        )
        .bind(&series_id)
        .execute(database.pool())
        .await?;
        let series_job = service
            .create_fill_missing_job(vec![series_id.clone()])
            .await?;
        service.run(&series_job.id).await;
        let series_finished = service.get_job(&series_job.id).await?;
        assert_eq!(series_finished.status, "COMPLETED");
        assert!(series_finished.error.is_none());
        assert_eq!(
            metadata_job_item_rows(&database, &series_job.id).await?,
            vec![("COMPLETED".to_owned(), 1_i64, None)]
        );
        let series_updated = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("root series should remain readable")?;
        assert_eq!(series_updated.identification_status, "ONLINE_CONFIRMED");
        database.close().await;
        Ok(())
    }

    #[test]
    fn provider_not_found_errors_are_classified_as_normal_misses() {
        let not_found_scraper =
            ScraperError::Plugin(crate::application::plugins::PluginServiceError::Runtime(
                crate::application::plugin_runtime::PluginRuntimeError::Plugin {
                    code: "PLUGIN_PROVIDER_NOT_FOUND".to_owned(),
                    message: "not found".to_owned(),
                },
            ));
        assert!(super::is_provider_not_found_attempt(
            &super::MetadataReidentifyError::Scraper(not_found_scraper)
        ));
        let candidate_not_found = super::MetadataReidentifyError::Candidate(
            crate::application::candidates::MetadataCandidateError::Scraper(ScraperError::Plugin(
                crate::application::plugins::PluginServiceError::Runtime(
                    crate::application::plugin_runtime::PluginRuntimeError::Plugin {
                        code: "PLUGIN_PROVIDER_NOT_FOUND".to_owned(),
                        message: "cached scraper result was not found".to_owned(),
                    },
                ),
            )),
        );
        assert!(super::is_provider_not_found_attempt(&candidate_not_found));
        assert!(super::is_provider_not_found_attempt(
            &super::MetadataReidentifyError::NoCandidate
        ));

        let real_error = super::MetadataReidentifyError::Scraper(ScraperError::Provider(
            "upstream 502".to_owned(),
        ));
        assert!(!super::is_provider_not_found_attempt(&real_error));
    }

    #[tokio::test]
    async fn scraper_client_filters_by_declared_supported_item_types() -> Result<(), Box<dyn Error>>
    {
        let dir = tempfile::tempdir()?;
        let config_dir = dir.path().join("config");
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let plugins = crate::application::plugins::PluginService::new(database.clone(), config_dir);
        let douban_client = crate::application::scraper::ScraperPluginClient::new_with_provider_key_and_capabilities(
            plugins.clone(),
            "org.lux.douban",
            "douban",
            vec!["douban".to_owned()],
            None,
            plugins.provider_cache(),
        )
        .with_supported_item_types(vec![
            "Movie".to_owned(),
            "Series".to_owned(),
            "Season".to_owned(),
        ]);
        let resolved = super::ResolvedScraper {
            scraper_id: "org.lux.douban".to_owned(),
            role: LibraryScraperRole::Both,
            provider: super::ScraperProvider::from_scraper(douban_client),
        };
        assert!(resolved.supports_item_type("MOVIE"));
        assert!(resolved.supports_item_type("SERIES"));
        assert!(resolved.supports_item_type("SEASON"));
        assert!(!resolved.supports_item_type("EPISODE"));

        // Unspecified supportedItemTypes stays permissive for backward compatibility.
        let unrestricted = crate::application::scraper::ScraperPluginClient::new_with_provider_key_and_capabilities(
            plugins.clone(),
            "org.lux.custom",
            "custom",
            Vec::new(),
            None,
            plugins.provider_cache(),
        );
        assert!(unrestricted.supports_item_type("EPISODE"));
        database.close().await;
        Ok(())
    }
}
