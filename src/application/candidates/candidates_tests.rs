use super::*;

#[cfg(test)]
mod tests {
    use super::{
        ACTOR_METADATA_FETCH_CONCURRENCY, ArtworkOverwrite, COMPLETENESS_PLAN_ITEM_CONCURRENCY,
        EpisodeImagePolicy, FillMissingRequestPlan, ImageLevel, ImageSelectionPolicy,
        MAX_ACTOR_DETAIL_FETCHES, MetadataCandidateError, MetadataCandidateService,
        MetadataRequestPlan, MetadataSelectionMode, MetadataSelectionService, SCRAPER_IMAGE_TYPES,
        ScraperRoles, SelectionInputs, candidate_actor_credits, candidate_actors,
        candidate_disc_urls, candidate_images_by_type, candidate_payload, capability_needs_request,
        completeness_capabilities, credits_need_actor_relation_check,
        default_image_selection_policy, enrich_actor_metadata, explicitly_unavailable_image_types,
        explicitly_unavailable_image_types_for_plan, generic_candidate_actors,
        image_attempt_identities, local_metadata_completeness_plan, merge_actor_values,
        merge_supplemental_movie_nfo, metadata_completeness_fingerprint, metadata_match_score,
        metadata_request_plan, metadata_request_plan_has_work, parse_image_selection_policy,
        replace_provider_id_with_candidate, run_bounded_completeness_plan_tasks,
        selected_scraper_provider_id,
    };
    use crate::application::images::ImageWriteService;
    use crate::application::scraper::{
        ScraperActorCredit, ScraperAdapter, ScraperCreditsResponse, ScraperError,
        ScraperExternalIdsResponse, ScraperFuture, ScraperGetRequest, ScraperImage,
        ScraperImageRequest, ScraperImagesResponse, ScraperItemType, ScraperMetadata,
        ScraperMetadataBundle, ScraperProvider, ScraperSearchRequest, ScraperSearchResponse,
        ScraperSearchResult, ScraperTrailersResponse,
    };
    use crate::application::thumbnail_policy::ThumbnailScrapingMode;
    use crate::storage::{Database, StoredMediaMetadata, StoredMetadataCapabilityAttempt};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::{Duration, sleep};

    #[test]
    fn candidate_provider_ids_replace_stale_case_variants() {
        let mut provider_ids = BTreeMap::from([
            ("imdb".to_owned(), "tt0093773".to_owned()),
            ("tmdb".to_owned(), "48193".to_owned()),
            ("douban".to_owned(), "1291543".to_owned()),
            ("Tmdb".to_owned(), "99999".to_owned()),
        ]);

        replace_provider_id_with_candidate(&mut provider_ids, "Imdb", "tt3829266");
        replace_provider_id_with_candidate(&mut provider_ids, "Tmdb", "346910");

        assert_eq!(
            provider_ids.get("imdb").map(String::as_str),
            Some("tt3829266")
        );
        assert_eq!(provider_ids.get("tmdb").map(String::as_str), Some("346910"));
        assert!(!provider_ids.contains_key("Imdb"));
        assert!(!provider_ids.contains_key("Tmdb"));
        assert_eq!(
            provider_ids.get("douban").map(String::as_str),
            Some("1291543")
        );
    }

    #[test]
    fn current_provider_ids_normalizes_and_deduplicates_mixed_case_json() {
        let current = StoredMediaMetadata {
            library_id: "lib".to_owned(),
            item_type: "SERIES".to_owned(),
            title: "灵笼".to_owned(),
            original_title: None,
            overview: None,
            production_year: Some(2019),
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            rating: None,
            provider_ids_json: Some(
                r#"{"Tmdb":"32798","tmdb":"91097","Imdb":"tt1","imdb":"tt2"}"#.to_owned(),
            ),
            metadata_scraper_id: None,
            identification_status: "PENDING".to_owned(),
            scraper_id: None,
            provenance_json: None,
            locked_fields_json: None,
            nfo_metadata_json: None,
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };
        let ids = super::current_provider_ids(&current);
        assert_eq!(
            ids,
            BTreeMap::from([
                ("imdb".to_owned(), "tt2".to_owned()),
                ("tmdb".to_owned(), "91097".to_owned()),
            ])
        );
    }

    #[test]
    fn candidate_provider_id_ignores_empty_values() {
        let mut provider_ids = BTreeMap::from([("imdb".to_owned(), "tt0093773".to_owned())]);
        replace_provider_id_with_candidate(&mut provider_ids, "imdb", " ");
        replace_provider_id_with_candidate(&mut provider_ids, "", "tt3829266");
        assert_eq!(
            provider_ids.get("imdb").map(String::as_str),
            Some("tt0093773")
        );
    }

    #[test]
    fn confirmed_scraper_candidate_keeps_collection_provider_namespace() {
        let candidate = super::StoredMetadataCandidate {
            id: "candidate".to_owned(),
            item_id: "movie".to_owned(),
            provider: "TMDB".to_owned(),
            provider_id: "movie-599".to_owned(),
            candidate_json: json!({
                "title": "飞驰人生",
                "productionYear": 2019,
                "collectionName": "飞驰人生",
                "collectionProviderId": "1281825",
                "providerIds": {"Tmdb": "movie-599"}
            })
            .to_string(),
            score: 1.0,
            status: "PENDING".to_owned(),
            expires_at: None,
            item_title: "飞驰人生".to_owned(),
        };
        let payload = candidate_payload(&candidate).expect("candidate payload");
        assert!(payload.movie_nfo.set_name.is_none());
        assert!(payload.movie_nfo.set_id.is_none());
        let reference = crate::storage::GlobalMovieCollectionReference::from_scraper(
            &candidate.provider,
            &candidate.provider_id,
            payload
                .collection_provider_id
                .as_deref()
                .or(payload.movie_nfo.set_id.as_deref()),
            payload
                .collection_name
                .as_deref()
                .or(payload.movie_nfo.set_name.as_deref()),
            payload.metadata.production_year.map(i64::from),
        )
        .expect("confirmed candidate collection reference");

        assert_eq!(reference.movie_provider, "tmdb");
        assert_eq!(reference.movie_provider_id, "movie-599");
        assert_eq!(reference.collection_provider, "tmdb");
        assert_eq!(reference.collection_provider_id, "1281825");
        assert_eq!(reference.collection_title, "飞驰人生");
        assert_eq!(reference.sort_order, Some(2019));
    }

    #[tokio::test]
    async fn local_completeness_page_shares_movie_projection_and_relation_caches()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("movies");
        tokio::fs::create_dir_all(&root).await?;
        tokio::fs::write(root.join("First.mkv"), b"one").await?;
        tokio::fs::write(root.join("Second.mkv"), b"two").await?;
        tokio::fs::write(
            root.join("movie.nfo"),
            b"<movie><title>Shared movie</title><director>Director</director><writer>Writer</writer></movie>",
        )
        .await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM media_items WHERE item_type = 'MOVIE' ORDER BY id",
        )
        .fetch_all(database.pool())
        .await?;
        let metadata_by_item = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        let plan_inputs = item_ids
            .iter()
            .filter_map(|item_id| {
                metadata_by_item
                    .get(item_id)
                    .map(|(_, current)| (item_id.as_str(), current))
            })
            .collect::<Vec<_>>();
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );

        let plans = service
            .local_metadata_completeness_plans(&plan_inputs)
            .await?;
        let first_item_id = item_ids.first().ok_or("movie fixture has no items")?;
        let (_, stored_current) = metadata_by_item
            .get(first_item_id)
            .ok_or("movie metadata row missing")?;
        let mut current_with_projection = stored_current.clone();
        current_with_projection.nfo_metadata_json =
            Some(json!({"directors": [], "writers": []}).to_string());
        let mut contexts = database
            .list_media_item_writeback_contexts_by_ids(&item_ids)
            .await?;
        let mut context = contexts
            .remove(first_item_id)
            .ok_or("movie writeback context missing")?;
        context
            .source
            .as_mut()
            .ok_or("movie source path missing")?
            .root_path = root.join("missing-root").to_string_lossy().into_owned();
        let (database_projection_plan, _, _) = service
            .actual_request_plan_for_current(
                first_item_id,
                &current_with_projection,
                super::ImageSelectionPolicy::default(),
                0,
                Some(&context),
                Some(super::LocalCompletenessPlanningCaches::new([
                    first_item_id.clone()
                ])),
            )
            .await?;
        assert!(
            database_projection_plan.needs_credits,
            "a parsed database projection should avoid the invalid sidecar source"
        );

        for item_id in item_ids {
            let plan = plans
                .get(&item_id)
                .and_then(Option::as_ref)
                .ok_or("movie completeness plan missing")?;
            assert!(
                plan.capabilities
                    .iter()
                    .any(|(name, missing)| { name == "CREDITS" && *missing })
            );
        }
        Ok(())
    }

    #[derive(Clone)]
    struct DelayedActorAdapter {
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
    }

    impl ScraperAdapter for DelayedActorAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperSearchResponse::default())))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            let active = Arc::clone(&self.active);
            let maximum = Arc::clone(&self.maximum);
            Box::pin(async move {
                let active_count = active.fetch_add(1, Ordering::SeqCst) + 1;
                maximum.fetch_max(active_count, Ordering::SeqCst);
                sleep(Duration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(ScraperMetadata {
                    item_type: Some("Person".to_owned()),
                    title: Some(request.provider_id),
                    overview: Some("Biography".to_owned()),
                    ..ScraperMetadata::default()
                })
            })
        }

        fn bundle(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Err(
                ScraperError::UnsupportedCapability("metadata.bundle".to_owned()),
            )))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    /// Search results for every resolution step, so the candidate loop runs to completion.
    struct ManyCandidateAdapter {
        candidates: usize,
    }

    impl ScraperAdapter for ManyCandidateAdapter {
        fn provider_key(&self) -> &str {
            "tmdb"
        }

        fn search(
            &self,
            _request: ScraperSearchRequest,
        ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
            let items = (0..self.candidates)
                .map(|index| ScraperSearchResult {
                    item_type: Some("Movie".to_owned()),
                    title: Some(format!("Example {index}")),
                    original_title: Some(format!("Example {index}")),
                    provider_ids: BTreeMap::from([("tmdb".to_owned(), format!("movie-{index}"))]),
                    ..ScraperSearchResult::default()
                })
                .collect();
            Box::pin(std::future::ready(Ok(ScraperSearchResponse { items })))
        }

        fn get(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadata {
                title: Some(request.provider_id),
                ..ScraperMetadata::default()
            })))
        }

        fn bundle(
            &self,
            request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperMetadataBundle {
                metadata: ScraperMetadata {
                    title: Some(format!("Bundle {}", request.provider_id)),
                    ..ScraperMetadata::default()
                },
                // A non-empty image list keeps the search on the normal path; the empty-list
                // `NO_IMAGE` fallback still commits per candidate (out of S1's scope).
                images: ScraperImagesResponse {
                    images: vec![ScraperImage {
                        image_type: "POSTER".to_owned(),
                        url: "https://images.example.test/poster.jpg".to_owned(),
                        ..ScraperImage::default()
                    }],
                    original_language_mode: false,
                },
                ..ScraperMetadataBundle::default()
            })))
        }

        fn images(
            &self,
            _request: ScraperImageRequest,
        ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
        }

        fn credits(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
        }

        fn external_ids(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
            Box::pin(std::future::ready(
                Ok(ScraperExternalIdsResponse::default()),
            ))
        }

        fn trailers(
            &self,
            _request: ScraperGetRequest,
        ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
            Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
        }
    }

    /// Runs one fill-missing selection on a fresh library and reports its statement count and the
    /// title stored afterwards.
    ///
    /// A fresh fixture per run keeps the comparison honest: the first selection writes the NFO
    /// projection, which would change the second selection's statement shape.
    async fn selection_statement_count(
        use_snapshot: bool,
    ) -> Result<(usize, String), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
            storage::NewMetadataCandidate,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"movie").await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        sqlx::query("UPDATE media_items SET title = 'Database Title' WHERE id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        let candidate_json =
            json!({"providerIds": {"tmdb": "movie-9"}, "metadataFetched": true, "images": {}})
                .to_string();
        database
            .insert_metadata_candidates(&[NewMetadataCandidate {
                id: "snapshot-candidate",
                item_id: &item_id,
                provider: "tmdb",
                provider_id: "movie-9",
                candidate_json: &candidate_json,
                score: 90.0,
                expires_at: None,
            }])
            .await?;
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir.clone(),
        );
        let snapshot = if use_snapshot {
            let mut snapshot = database
                .find_media_item_metadata(&item_id)
                .await?
                .ok_or("item metadata missing")?;
            snapshot.title = "Snapshot Title".to_owned();
            Some(snapshot)
        } else {
            None
        };

        database.reset_query_count();
        service
            .select_with_scraper_and_policy(
                &item_id,
                "snapshot-candidate",
                MetadataSelectionMode::FillMissing,
                None,
                false,
                SelectionInputs {
                    image_policy: None,
                    current: snapshot.as_ref(),
                },
            )
            .await?;
        let statements = database.query_count();
        let title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
        database.close().await;
        Ok((statements, title))
    }

    #[tokio::test]
    async fn selection_reuses_the_callers_item_snapshot() -> Result<(), Box<dyn std::error::Error>>
    {
        let (with_snapshot, snapshot_title) = selection_statement_count(true).await?;
        let (without_snapshot, database_title) = selection_statement_count(false).await?;

        assert_eq!(
            snapshot_title, "Snapshot Title",
            "the selection must use the caller's snapshot instead of re-reading the row"
        );
        assert_eq!(database_title, "Database Title");
        assert_eq!(
            with_snapshot + 1,
            without_snapshot,
            "a snapshot selection must save exactly the media_items re-read"
        );
        Ok(())
    }

    /// A scanned movie library with one unconfirmed item, plus the config directory.
    async fn candidate_search_fixture()
    -> Result<(Database, String, tempfile::TempDir), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path().join("Movies");
        let movie_dir = root.join("Example Movie (2020)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"movie").await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        Ok((database, item_id, directory))
    }

    /// Runs one manual 20-candidate search and reports its statement count and stored scores.
    async fn manual_search_statements(
        use_snapshot: bool,
    ) -> Result<(usize, Vec<(String, f64)>), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let adapter = ManyCandidateAdapter { candidates: 20 };
        let scraper = ScraperProvider::from_adapter(adapter);

        database.reset_metadata_write_transaction_count();
        database.reset_query_count();
        let page = if use_snapshot {
            let current = database
                .find_media_item_metadata(&item_id)
                .await?
                .ok_or("item metadata missing")?;
            database.reset_query_count();
            service
                .search_and_store_for_current(&item_id, "Example", None, &scraper, &current)
                .await?
        } else {
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await?
        };
        let statements = database.query_count();
        assert_eq!(page.items.len(), 20);
        let scores: Vec<(String, f64)> = sqlx::query_as(
            "SELECT provider_id, score FROM metadata_candidates
             WHERE item_id = ? ORDER BY provider_id",
        )
        .bind(&item_id)
        .fetch_all(database.pool())
        .await?;
        database.close().await;
        Ok((statements, scores))
    }

    #[tokio::test]
    async fn manual_candidate_search_commits_capability_rows_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());

        database.reset_metadata_write_transaction_count();
        let page = service
            .search_and_store(
                &item_id,
                "Example",
                None,
                &ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 20 }),
            )
            .await?;

        assert_eq!(page.items.len(), 20);
        // One transaction for the capability rows of all 20 candidates, one for the candidates
        // themselves (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` S1).
        assert_eq!(
            database.metadata_write_transaction_count(),
            2,
            "a 20-candidate manual search must not commit once per candidate"
        );
        let capability_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metadata_capability_attempts
             WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(capability_rows, 60);
        database.close().await;
        Ok(())
    }

    /// Soft-deletes every catalog item in the fixture's database.
    async fn soft_delete_fixture_items(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("UPDATE media_items SET removed_at = unixepoch()")
            .execute(database.pool())
            .await?;
        Ok(())
    }

    /// Disables the fixture's library without touching its items.
    async fn disable_fixture_library(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("UPDATE libraries SET is_enabled = 0")
            .execute(database.pool())
            .await?;
        Ok(())
    }

    /// Inserts a plain season row in the fixture's library, enough to reach the child branch.
    async fn insert_season_item(database: &Database) -> Result<String, Box<dyn std::error::Error>> {
        let library_id: String = sqlx::query_scalar("SELECT library_id FROM media_items LIMIT 1")
            .fetch_one(database.pool())
            .await?;
        let item_id = "season-for-availability".to_owned();
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, season_number,
                    identification_status, has_available_source
                 ) VALUES (?, ?, 'SEASON', 'Season 1', 'season 1', 1, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        Ok(item_id)
    }

    async fn stored_candidate_count(
        database: &Database,
        item_id: &str,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?,
        )
    }

    // Manual searches used to reject soft-deleted items and items in disabled libraries through
    // the media-strategy lookup that also supplied the (now removed) width policy. Only the
    // availability result of that lookup must survive.

    #[tokio::test]
    async fn manual_movie_search_rejects_a_soft_deleted_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        soft_delete_fixture_items(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &item_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_movie_search_rejects_an_item_in_a_disabled_library()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, item_id, _directory) = candidate_search_fixture().await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        disable_fixture_library(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&item_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &item_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_search_rejects_a_soft_deleted_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, _movie_id, _directory) = candidate_search_fixture().await?;
        let season_id = insert_season_item(&database).await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        soft_delete_fixture_items(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&season_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &season_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_search_rejects_an_item_in_a_disabled_library()
    -> Result<(), Box<dyn std::error::Error>> {
        let (database, _movie_id, _directory) = candidate_search_fixture().await?;
        let season_id = insert_season_item(&database).await?;
        let service = MetadataCandidateService::new(database.clone());
        let scraper = ScraperProvider::from_adapter(ManyCandidateAdapter { candidates: 1 });

        disable_fixture_library(&database).await?;
        assert!(matches!(
            service
                .search_and_store(&season_id, "Example", None, &scraper)
                .await,
            Err(MetadataCandidateError::ItemNotFound)
        ));
        assert_eq!(stored_candidate_count(&database, &season_id).await?, 0);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_search_with_the_callers_snapshot_skips_item_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let (with_snapshot, snapshot_scores) = manual_search_statements(true).await?;
        let (without_snapshot, database_scores) = manual_search_statements(false).await?;

        // The same rows, so the caller's snapshot changed nothing observable.
        assert_eq!(snapshot_scores, database_scores);
        // S3: the public entry point reads the item and then re-reads it for the returned page;
        // the snapshot entry point does neither.
        assert_eq!(
            with_snapshot + 2,
            without_snapshot,
            "passing the caller's snapshot must save the item read and the page re-read"
        );
        Ok(())
    }

    #[tokio::test]
    async fn actor_metadata_fetches_are_bounded_and_parallel() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter {
            active: Arc::clone(&active),
            maximum: Arc::clone(&maximum),
        });
        let mut actors = (0..8)
            .map(|index| super::ActorCredit {
                id: index.to_string(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: format!("Actor {index}"),
                character: None,
                order: Some(index),
                profile_url: None,
                person: None,
            })
            .collect::<Vec<_>>();

        enrich_actor_metadata(&scraper, &mut actors).await;

        assert!(actors.iter().all(|actor| actor.person.is_some()));
        assert!(maximum.load(Ordering::SeqCst) > 1);
        assert!(maximum.load(Ordering::SeqCst) <= ACTOR_METADATA_FETCH_CONCURRENCY);
    }

    #[tokio::test]
    async fn completeness_plan_page_tasks_are_bounded_and_keep_input_order() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let tasks = (0..12)
            .map(|index| {
                let active = Arc::clone(&active);
                let maximum = Arc::clone(&maximum);
                (
                    index,
                    Box::pin(async move {
                        let active_count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(active_count, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        index
                    }) as super::CompletenessPlanTask<usize>,
                )
            })
            .collect();

        let results = run_bounded_completeness_plan_tasks(tasks)
            .await
            .expect("bounded completeness planning tasks should join");

        assert_eq!(
            results.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            (0..12).collect::<Vec<_>>()
        );
        assert_eq!(
            results.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
            (0..12).collect::<Vec<_>>()
        );
        assert!(maximum.load(Ordering::SeqCst) > 1);
        assert!(maximum.load(Ordering::SeqCst) <= COMPLETENESS_PLAN_ITEM_CONCURRENCY);

        let error_tasks = (0..3)
            .map(|index| {
                (
                    index,
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(if index == 0 { 20 } else { 1 }))
                            .await;
                        Err::<usize, _>(if index == 0 {
                            "first input error"
                        } else {
                            "later error"
                        })
                    })
                        as super::CompletenessPlanTask<Result<usize, &'static str>>,
                )
            })
            .collect();
        let error_results = run_bounded_completeness_plan_tasks(error_tasks)
            .await
            .expect("bounded error tasks should join");
        let first_error = error_results
            .into_iter()
            .map(|(_, result)| result)
            .collect::<Result<Vec<_>, _>>()
            .expect_err("input-order error should be preserved");
        assert_eq!(first_error, "first input error");
    }

    #[tokio::test]
    async fn actor_metadata_enrichment_keeps_the_cast_limit_separate_from_detail_fetches() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter { active, maximum });
        let mut actors = (0..100)
            .map(|index| super::ActorCredit {
                id: index.to_string(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: format!("Actor {index}"),
                character: None,
                order: Some(index),
                profile_url: None,
                person: None,
            })
            .collect::<Vec<_>>();

        enrich_actor_metadata(&scraper, &mut actors).await;

        assert!(
            actors
                .iter()
                .take(MAX_ACTOR_DETAIL_FETCHES)
                .all(|actor| actor.person.is_some())
        );
        assert!(
            actors
                .iter()
                .skip(MAX_ACTOR_DETAIL_FETCHES)
                .all(|actor| actor.person.is_none())
        );
    }

    #[test]
    fn actor_enrichment_decodes_only_the_candidate_cast() {
        let actors = candidate_actor_credits(
            r#"{"actors":[{"id":"9","name":" Actor ","character":"Role","order":2}],"images":{"FANART":["https://example.test/backdrop.jpg"]},"largeUnusedField":{"value":"ignored"}}"#,
        )
        .expect("decode candidate cast");

        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].id, "9");
        assert_eq!(actors[0].name, "Actor");
        assert_eq!(actors[0].character.as_deref(), Some("Role"));
        assert_eq!(actors[0].order, Some(2));
    }

    #[test]
    fn cached_candidate_value_is_merged_without_reparsing_its_json() {
        let candidate = json!({
            "title": "Example",
            "providerIds": {"tmdb": "7"},
            "unknownField": {"preserved": true},
            "metadataFetched": false
        });
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &candidate
        ));

        let merged = MetadataCandidateService::merge_scraper_metadata_into_candidate(
            candidate,
            &ScraperMetadata {
                overview: Some("Fetched summary".to_owned()),
                provider_ids: BTreeMap::from([("imdb".to_owned(), "tt7".to_owned())]),
                ..ScraperMetadata::default()
            },
        )
        .expect("merge cached candidate value");

        assert_eq!(merged["overview"], "Fetched summary");
        assert_eq!(merged["providerIds"]["tmdb"], "7");
        assert_eq!(merged["providerIds"]["imdb"], "tt7");
        assert_eq!(merged["unknownField"]["preserved"], true);
        assert!(MetadataCandidateService::candidate_metadata_was_fetched(
            &merged
        ));
    }

    #[test]
    fn metadata_refresh_keeps_backdrop_images_as_fanart() {
        let enabled_types = default_image_selection_policy()
            .enabled_types()
            .collect::<Vec<_>>();

        assert!(enabled_types.contains(&"FANART"));
    }

    #[test]
    fn none_thumbnail_mode_removes_only_poster_and_thumb_from_scraper_types() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"NONE","poster":true,"thumbnail":true,"logo":true}}"#,
        )
        .expect("strategy JSON is valid");
        let enabled_types = policy.enabled_types().collect::<Vec<_>>();

        assert!(!enabled_types.contains(&"POSTER"));
        assert!(!enabled_types.contains(&"THUMB"));
        assert!(enabled_types.contains(&"FANART"));
        assert!(enabled_types.contains(&"LOGO"));
    }

    #[test]
    fn thumbnail_retry_uses_actual_missing_images_from_the_request_plan() {
        let mut policy = default_image_selection_policy();
        policy.thumbnail_scraping_mode = ThumbnailScrapingMode::ScraperFirst;
        let request_plan = FillMissingRequestPlan {
            requestable: MetadataRequestPlan {
                image_policy: Some(policy),
                missing_image_mask: 0,
                ..MetadataRequestPlan::default()
            },
            actual_missing_image_mask: 1,
        };
        assert!(MetadataSelectionService::should_schedule_thumbnail_scraper_retry(request_plan));

        assert!(
            !MetadataSelectionService::should_schedule_thumbnail_scraper_retry(
                FillMissingRequestPlan {
                    actual_missing_image_mask: 0,
                    ..request_plan
                }
            )
        );
        assert!(
            !MetadataSelectionService::should_schedule_thumbnail_scraper_retry(
                FillMissingRequestPlan {
                    requestable: MetadataRequestPlan {
                        image_policy: Some(ImageSelectionPolicy {
                            thumbnail_scraping_mode: ThumbnailScrapingMode::ScreenshotFirst,
                            ..policy
                        }),
                        ..request_plan.requestable
                    },
                    ..request_plan
                }
            )
        );
    }

    #[test]
    fn episode_stills_are_not_duplicated_into_other_backdrop_types() {
        let images = candidate_images_by_type(
            &[ScraperImage {
                image_type: "Backdrop".to_owned(),
                url: "https://images.example/episode.jpg".to_owned(),
                ..ScraperImage::default()
            }],
            ScraperItemType::Episode,
        );

        assert_eq!(
            images.get("FANART"),
            Some(&vec!["https://images.example/episode.jpg".to_owned()])
        );
        assert!(!images.contains_key("THUMB"));
        assert!(!images.contains_key("BANNER"));
    }

    #[test]
    fn empty_typed_images_only_settle_types_without_a_fallback_url() {
        // The provider returned nothing at all: every scraper image type stays settled.
        assert_eq!(
            explicitly_unavailable_image_types(None, None),
            SCRAPER_IMAGE_TYPES.to_vec()
        );
        // A poster URL keeps the poster-derived types requestable.
        let with_poster =
            explicitly_unavailable_image_types(Some("https://example.invalid/poster.jpg"), None);
        assert!(!with_poster.contains(&"POSTER"));
        assert!(!with_poster.contains(&"DISC"));
        assert!(with_poster.contains(&"FANART"));
        assert!(with_poster.contains(&"LOGO"));
        // A backdrop URL keeps every backdrop-derived type requestable.
        let with_backdrop =
            explicitly_unavailable_image_types(None, Some("https://example.invalid/backdrop.jpg"));
        for image_type in ["FANART", "THUMB", "BANNER", "ART", "WALLPAPER"] {
            assert!(
                !with_backdrop.contains(&image_type),
                "{image_type} should stay requestable"
            );
        }
        assert!(with_backdrop.contains(&"POSTER"));
        // Blank URLs are not artwork.
        assert_eq!(
            explicitly_unavailable_image_types(Some("  "), Some("")),
            SCRAPER_IMAGE_TYPES.to_vec()
        );
        // Both URLs present: only LOGO has no metadata fallback.
        assert_eq!(
            explicitly_unavailable_image_types(
                Some("https://example.invalid/poster.jpg"),
                Some("https://example.invalid/backdrop.jpg")
            ),
            vec!["LOGO"]
        );
    }

    #[test]
    fn explicitly_unavailable_image_types_respects_plan_missing_mask_and_policy() {
        let default_policy = ImageSelectionPolicy::from_json(None, None);
        let fanart_bit = 1_u16
            << SCRAPER_IMAGE_TYPES
                .iter()
                .position(|image_type| *image_type == "FANART")
                .expect("FANART bit");
        let thumb_bit = 1_u16
            << SCRAPER_IMAGE_TYPES
                .iter()
                .position(|image_type| *image_type == "THUMB")
                .expect("THUMB bit");
        let plan_with_mask = MetadataRequestPlan {
            needs_images: true,
            image_policy: Some(default_policy),
            missing_image_mask: fanart_bit | thumb_bit,
            ..MetadataRequestPlan::default()
        };
        assert_eq!(
            explicitly_unavailable_image_types_for_plan(plan_with_mask, "EPISODE", None, None),
            vec!["FANART", "THUMB"]
        );

        let plan_with_policy_only = MetadataRequestPlan {
            needs_images: true,
            image_policy: Some(default_policy),
            missing_image_mask: 0,
            ..MetadataRequestPlan::default()
        };
        let policy_types = explicitly_unavailable_image_types_for_plan(
            plan_with_policy_only,
            "EPISODE",
            None,
            None,
        );
        for disabled in ["BANNER", "DISC", "ART", "WALLPAPER"] {
            assert!(
                !policy_types.contains(&disabled),
                "disabled default type {disabled} must not be recorded as UNAVAILABLE"
            );
        }
        assert!(policy_types.contains(&"FANART"));
    }

    #[test]
    fn fill_missing_request_plan_only_keeps_missing_capabilities() {
        let mut current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: Some("Example Movie".to_owned()),
            overview: Some("Overview".to_owned()),
            production_year: Some(2020),
            premiere_date: Some("2020-01-01".to_owned()),
            last_air_date: None,
            status: None,
            original_language: Some("en".to_owned()),
            rating: Some(8.0),
            provider_ids_json: Some(json!({"tmdb": "1", "imdb": "tt1"}).to_string()),
            metadata_scraper_id: Some("tmdb".to_owned()),
            identification_status: "ONLINE_CONFIRMED".to_owned(),
            scraper_id: Some("tmdb".to_owned()),
            provenance_json: Some(
                json!({
                    "title": "LOCAL_NFO",
                    "originalTitle": "LOCAL_NFO",
                    "overview": "LOCAL_NFO",
                    "productionYear": "LOCAL_NFO"
                })
                .to_string(),
            ),
            locked_fields_json: Some("[]".to_owned()),
            nfo_metadata_json: Some(
                json!({
                    "rating": 8.0,
                    "releaseDate": "2020-01-01",
                    "originalLanguage": "en",
                    "trailers": ["https://example.invalid/trailer"]
                })
                .to_string(),
            ),
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };

        let details = crate::application::nfo::LocalNfoDetails {
            trailers: vec!["https://example.invalid/trailer".to_owned()],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let plan = metadata_request_plan(&current, true, false, Some(&details));
        assert!(!plan.needs_metadata);
        assert!(plan.needs_images);
        assert!(!plan.needs_credits);
        assert!(!plan.needs_external_ids);
        assert!(!plan.needs_trailers);
        // Existing items are not re-scraped solely because their local NFO lacks
        // optional rich fields. A user-triggered full refresh still uses the full plan.
        let explicit_full_plan = MetadataRequestPlan::full();
        assert!(explicit_full_plan.needs_metadata);
        assert!(explicit_full_plan.needs_external_ids);
        assert!(explicit_full_plan.needs_trailers);

        let complete_provider_ids = current.provider_ids_json.clone();
        current.provider_ids_json = Some(json!({"tmdb": "1"}).to_string());
        let optional_details = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            writers: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "writer-1".to_owned(),
                name: "Writer".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        assert!(optional_details.tagline.is_none());
        assert!(optional_details.website.is_none());
        assert!(optional_details.certification.is_none());
        assert!(optional_details.countries.is_empty());
        assert!(optional_details.genres.is_empty());
        assert!(optional_details.studios.is_empty());
        let optional_details_plan =
            metadata_request_plan(&current, false, false, Some(&optional_details));
        assert!(!optional_details_plan.needs_metadata);
        assert!(optional_details_plan.needs_external_ids);
        assert!(optional_details_plan.needs_trailers);
        assert!(metadata_request_plan_has_work(optional_details_plan));
        let optional_details_completeness = local_metadata_completeness_plan(
            "movie-1",
            &current,
            optional_details_plan,
            optional_details_plan,
        )
        .expect("movie completeness plan is supported");
        assert!(
            !optional_details_completeness.has_requestable_capability,
            "optional trailers and external IDs must not alone enqueue automatic FILL_MISSING"
        );
        assert!(
            optional_details_completeness
                .capabilities
                .contains(&("EXTERNAL_IDS".to_owned(), true))
        );
        assert!(
            optional_details_completeness
                .capabilities
                .contains(&("TRAILERS".to_owned(), true))
        );
        let required_work_completeness = local_metadata_completeness_plan(
            "movie-1",
            &current,
            MetadataRequestPlan {
                needs_credits: true,
                ..optional_details_plan
            },
            MetadataRequestPlan {
                needs_credits: true,
                ..optional_details_plan
            },
        )
        .expect("movie completeness plan is supported");
        assert!(
            required_work_completeness.has_requestable_capability,
            "optional provider extras may accompany required automatic fill work"
        );
        current.provider_ids_json = complete_provider_ids;

        let poster_index = SCRAPER_IMAGE_TYPES
            .iter()
            .position(|image_type| *image_type == "POSTER")
            .expect("poster capability index");
        let fanart_index = SCRAPER_IMAGE_TYPES
            .iter()
            .position(|image_type| *image_type == "FANART")
            .expect("fanart capability index");
        let mut actual_plan = plan;
        actual_plan.image_policy = Some(default_image_selection_policy());
        actual_plan.missing_image_mask = (1_u16 << poster_index) | (1_u16 << fanart_index);
        let mut requestable_plan = actual_plan;
        requestable_plan.missing_image_mask = 1_u16 << poster_index;
        requestable_plan.needs_images = true;

        let completeness =
            local_metadata_completeness_plan("movie-1", &current, actual_plan, requestable_plan)
                .expect("movie completeness plan is supported");
        assert!(completeness.has_requestable_capability);
        assert_eq!(completeness.input_fingerprint.len(), 32);
        assert!(
            completeness
                .capabilities
                .contains(&("POSTER".to_owned(), true))
        );
        assert!(
            completeness
                .capabilities
                .contains(&("FANART".to_owned(), true))
        );
        assert!(
            completeness
                .capabilities
                .contains(&("METADATA".to_owned(), false))
        );
        assert_eq!(
            completeness.input_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,)
        );

        let mut poster_disabled_policy = default_image_selection_policy();
        poster_disabled_policy.poster = false;
        let mut poster_disabled_plan = actual_plan;
        poster_disabled_plan.image_policy = Some(poster_disabled_policy);
        let disabled_capabilities = completeness_capabilities(&current, poster_disabled_plan);
        assert!(
            !disabled_capabilities
                .iter()
                .any(|(capability, _)| capability == "POSTER")
        );
        assert!(disabled_capabilities.contains(&("FANART".to_owned(), true)));
        assert_ne!(
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            metadata_completeness_fingerprint(
                "movie-1",
                &current,
                poster_disabled_plan,
                requestable_plan,
            ),
            "an image policy change updates the input fingerprint"
        );

        let no_requestable_image_plan = local_metadata_completeness_plan(
            "movie-1",
            &current,
            actual_plan,
            MetadataRequestPlan {
                needs_metadata: false,
                needs_images: false,
                missing_image_mask: 0,
                ..actual_plan
            },
        )
        .expect("movie completeness plan is supported");
        assert!(
            no_requestable_image_plan
                .capabilities
                .contains(&("POSTER".to_owned(), true))
        );
        assert!(!no_requestable_image_plan.has_requestable_capability);
        let unavailable_attempts = [StoredMetadataCapabilityAttempt {
            provider: "tmdb".to_owned(),
            provider_id: "1".to_owned(),
            capability: "CREDITS".to_owned(),
            status: "UNAVAILABLE".to_owned(),
            next_retry_at: None,
        }];
        let identity = ("tmdb".to_owned(), "1".to_owned());
        assert!(!capability_needs_request(
            &unavailable_attempts,
            Some(&identity),
            "CREDITS"
        ));
        assert!(capability_needs_request(
            &unavailable_attempts,
            Some(&identity),
            "TRAILERS"
        ));
        assert!(
            capability_needs_request(&unavailable_attempts, None, "CREDITS"),
            "attempt history cannot apply until a provider identity is selected"
        );
        assert!(
            image_attempt_identities(None).is_empty(),
            "image attempt history cannot apply until a provider identity is selected"
        );

        let first_fingerprint = completeness.input_fingerprint;
        current.overview = Some("Updated local overview".to_owned());
        assert_eq!(
            first_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            "unrelated metadata changes must not requeue every missing capability"
        );
        current.provider_ids_json = Some(serde_json::json!({"tmdb": "changed"}).to_string());
        assert_ne!(
            first_fingerprint,
            metadata_completeness_fingerprint("movie-1", &current, actual_plan, requestable_plan,),
            "provider identity changes must update the input fingerprint"
        );
        current.item_type = "VIDEO".to_owned();
        assert!(
            local_metadata_completeness_plan("movie-1", &current, actual_plan, requestable_plan,)
                .is_none(),
            "unsupported video types do not create online completeness plans"
        );
    }

    #[test]
    fn old_candidate_metadata_cache_is_not_treated_as_complete_details() {
        let missing_version =
            serde_json::from_str::<serde_json::Value>(r#"{"metadataFetched":true}"#)
                .expect("valid candidate JSON");
        let not_fetched = serde_json::from_str::<serde_json::Value>(
            r#"{"metadataFetched":false,"metadataDetailsVersion":2}"#,
        )
        .expect("valid candidate JSON");
        let current_details = serde_json::from_str::<serde_json::Value>(
            r#"{"metadataFetched":true,"metadataDetailsVersion":2}"#,
        )
        .expect("valid candidate JSON");
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &missing_version
        ));
        assert!(!MetadataCandidateService::candidate_metadata_was_fetched(
            &not_fetched
        ));
        assert!(MetadataCandidateService::candidate_metadata_was_fetched(
            &current_details
        ));
    }

    #[test]
    fn fill_missing_reuses_provider_id_when_item_scraper_is_not_persisted() {
        let current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: None,
            overview: None,
            production_year: Some(2020),
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            rating: None,
            provider_ids_json: Some(json!({"tmdb": "603"}).to_string()),
            metadata_scraper_id: None,
            identification_status: "LOCAL_CONFIRMED".to_owned(),
            scraper_id: None,
            provenance_json: None,
            locked_fields_json: None,
            nfo_metadata_json: None,
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };
        let scraper = ScraperProvider::from_adapter(DelayedActorAdapter {
            active: Arc::new(AtomicUsize::new(0)),
            maximum: Arc::new(AtomicUsize::new(0)),
        });

        assert_eq!(
            selected_scraper_provider_id(&current, &scraper).as_deref(),
            Some("603")
        );
    }

    #[test]
    fn locked_missing_fields_do_not_keep_metadata_requests_pending() {
        let current = StoredMediaMetadata {
            library_id: "library".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "Example Movie".to_owned(),
            original_title: Some("Example Movie".to_owned()),
            overview: None,
            production_year: Some(2020),
            premiere_date: Some("2020-01-01".to_owned()),
            last_air_date: None,
            status: None,
            original_language: Some("en".to_owned()),
            rating: Some(8.0),
            provider_ids_json: Some(json!({"tmdb": "1", "imdb": "tt1"}).to_string()),
            metadata_scraper_id: Some("tmdb".to_owned()),
            identification_status: "ONLINE_CONFIRMED".to_owned(),
            scraper_id: Some("tmdb".to_owned()),
            provenance_json: Some(
                json!({
                    "title": "LOCAL_NFO",
                    "originalTitle": "LOCAL_NFO",
                    "productionYear": "LOCAL_NFO"
                })
                .to_string(),
            ),
            locked_fields_json: Some(json!(["overview"]).to_string()),
            nfo_metadata_json: None,
            metadata_fingerprint: None,
            nfo_collection_reference_key: None,
            collection_reference_identity_key: None,
            series_item_id: None,
            series_title: None,
            series_production_year: None,
            series_provider_name: None,
            series_provider_id: None,
            season_number: None,
            episode_number: None,
        };
        let details = crate::application::nfo::LocalNfoDetails {
            trailers: vec!["https://example.invalid/trailer".to_owned()],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let plan = metadata_request_plan(&current, false, false, Some(&details));
        assert!(!plan.needs_metadata);
    }

    #[test]
    fn credits_relation_check_is_needed_only_when_local_crew_details_are_complete() {
        let missing_director = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };
        let complete_crew = crate::application::nfo::LocalNfoDetails {
            directors: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "Director".to_owned(),
            }],
            writers: vec![crate::application::nfo::LocalNfoCredit {
                provider_id: "writer-1".to_owned(),
                name: "Writer".to_owned(),
            }],
            ..crate::application::nfo::LocalNfoDetails::default()
        };

        assert!(!credits_need_actor_relation_check(None));
        assert!(!credits_need_actor_relation_check(Some(&missing_director)));
        assert!(credits_need_actor_relation_check(Some(&complete_crew)));
    }

    #[test]
    fn scraper_cast_becomes_ordered_candidate_actor_data() {
        let actors = candidate_actors(&json!({
            "actors": [
                {
                    "id": "person-9",
                    "provider": "douban",
                    "name": " 演员甲 ",
                    "character": "角色甲",
                    "profileUrl": "https://images.example/profile.jpg",
                    "order": 0
                },
                {"id": "person-10", "name": "演员乙", "order": 1}
            ]
        }))
        .expect("scraper cast should parse");

        assert_eq!(actors[0].name, "演员甲");
        assert_eq!(actors[0].character.as_deref(), Some("角色甲"));
        assert_eq!(
            actors[0].profile_url.as_deref(),
            Some("https://images.example/profile.jpg")
        );
        assert_eq!(actors[1].id, "person-10");
    }

    #[test]
    fn movie_candidate_cast_is_bounded_to_100_and_keeps_provider_order() {
        let credits = (0..105)
            .map(|order| ScraperActorCredit {
                provider_id: order.to_string(),
                name: Some(format!("Actor {order}")),
                character: Some(format!("Character {order}")),
                order: Some(order),
                profile_url: None,
            })
            .collect::<Vec<_>>();

        let actors = generic_candidate_actors(&credits);

        assert_eq!(actors.len(), 100);
        assert_eq!(actors[0].name, "Actor 0");
        assert_eq!(actors[99].name, "Actor 99");
        assert_eq!(actors[99].order, Some(99));

        let candidate_values = (0..105)
            .map(|order| {
                json!({
                    "id": format!("person-{order}"),
                    "provider": "tmdb",
                    "name": format!("Actor {order}"),
                    "character": format!("Character {order}"),
                    "order": order
                })
            })
            .collect::<Vec<_>>();
        let parsed = candidate_actors(&json!({ "actors": candidate_values }))
            .expect("bounded candidate cast should parse");
        assert_eq!(parsed.len(), 100);
        assert_eq!(parsed[99].name, "Actor 99");
        assert_eq!(parsed[99].order, Some(99));
    }

    #[test]
    fn candidate_actors_allow_provider_scoped_ids() {
        let result = candidate_actors(&json!({
            "actors": [{"id": "person-9", "name": "演员甲"}]
        }));

        let actors = result.expect("provider-scoped actor ID");
        assert_eq!(actors[0].id, "person-9");
    }

    #[test]
    fn candidate_actors_allow_missing_provider_ids() {
        let result = candidate_actors(&json!({
            "actors": [{"name": "本地演员", "character": "本地角色"}]
        }))
        .expect("actor name is enough for display");

        assert_eq!(result.len(), 1);
        assert!(result[0].id.is_empty());
        assert_eq!(result[0].name, "本地演员");
    }

    #[test]
    fn metadata_match_score_requires_title_agreement_before_year_bonus() {
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Other Movie"),
                None,
                Some(2020),
            ),
            0.0
        );
    }

    #[test]
    fn metadata_match_score_keeps_missing_year_below_auto_match_threshold() {
        assert_eq!(
            metadata_match_score("Example Movie", None, Some("Example Movie"), None, None),
            65.0
        );
    }

    #[test]
    fn metadata_match_score_rewards_same_or_nearby_years() {
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2020),
            ),
            95.0
        );
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2021),
            ),
            85.0
        );
        assert_eq!(
            metadata_match_score(
                "Example Movie",
                Some(2020),
                Some("Example Movie"),
                None,
                Some(2015),
            ),
            45.0
        );
    }

    #[test]
    fn supplemental_merge_appends_unique_lists_and_keeps_existing_first() {
        let mut candidate = crate::application::nfo::MovieNfoMetadata {
            genres: vec!["动作".to_owned(), "科幻".to_owned()],
            studios: vec!["主制作公司".to_owned()],
            directors: vec![crate::application::nfo::MovieNfoCredit {
                provider_id: "director-1".to_owned(),
                name: "主导演".to_owned(),
            }],
            actors: vec![super::ActorCredit {
                id: "actor-2".to_owned(),
                provider: Some("supplement".to_owned()),
                identities: Vec::new(),
                name: "补充演员".to_owned(),
                character: None,
                order: Some(1),
                profile_url: None,
                person: None,
            }],
            provider_ids: [
                ("tmdb".to_owned(), "main-1".to_owned()),
                ("imdb".to_owned(), "tt-supplement".to_owned()),
            ]
            .into_iter()
            .collect(),
            trailers: vec!["https://video.example/supplement".to_owned()],
            ..Default::default()
        };
        let existing = crate::application::nfo::LocalNfoProjection {
            details: crate::application::nfo::LocalNfoDetails {
                genres: vec!["动作".to_owned(), "本地类型".to_owned()],
                studios: vec!["主制作公司".to_owned(), "本地制作公司".to_owned()],
                directors: vec![crate::application::nfo::LocalNfoCredit {
                    provider_id: "director-1".to_owned(),
                    name: "主导演".to_owned(),
                }],
                provider_ids: [
                    ("tmdb".to_owned(), "main-1".to_owned()),
                    ("tvdb".to_owned(), "local-tvdb".to_owned()),
                ]
                .into_iter()
                .collect(),
                trailers: vec!["https://video.example/main".to_owned()],
                ..Default::default()
            },
            actors: vec![super::ActorCredit {
                id: "actor-1".to_owned(),
                provider: Some("main".to_owned()),
                identities: Vec::new(),
                name: "主演员".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
            ..Default::default()
        };

        let skipped =
            merge_supplemental_movie_nfo(&mut candidate, "tmdb", "main-1", Some(&existing), true);
        assert!(!skipped);

        assert_eq!(candidate.genres, ["动作", "本地类型", "科幻"]);
        assert_eq!(candidate.studios, ["主制作公司", "本地制作公司"]);
        assert_eq!(candidate.directors.len(), 1);
        assert_eq!(
            candidate.trailers,
            [
                "https://video.example/main",
                "https://video.example/supplement"
            ]
        );
        assert_eq!(candidate.actors.len(), 2);
        assert_eq!(candidate.provider_ids["tmdb"], "main-1");
        assert_eq!(candidate.provider_ids["imdb"], "tt-supplement");
        assert_eq!(candidate.provider_ids["tvdb"], "local-tvdb");
    }

    #[test]
    fn merge_supplemental_movie_nfo_skips_conflicting_local_nfo_in_fill_missing_and_supplemental() {
        for append_lists in [false, true] {
            let mut candidate = crate::application::nfo::MovieNfoMetadata {
                rating: Some(8.6),
                genres: vec!["科幻".to_owned()],
                provider_ids: BTreeMap::from([("Tmdb".to_owned(), "91097".to_owned())]),
                actors: vec![super::ActorCredit {
                    id: "2001".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "黄莺".to_owned(),
                    character: Some("冉冰".to_owned()),
                    order: Some(0),
                    profile_url: None,
                    person: None,
                }],
                ..Default::default()
            };
            let conflicting_existing = crate::application::nfo::LocalNfoProjection {
                details: crate::application::nfo::LocalNfoDetails {
                    rating: Some(7.9),
                    genres: vec!["犯罪".to_owned()],
                    directors: vec![crate::application::nfo::LocalNfoCredit {
                        provider_id: "99".to_owned(),
                        name: "错配导演".to_owned(),
                    }],
                    provider_ids: BTreeMap::from([
                        ("tmdb".to_owned(), "32798".to_owned()),
                        ("imdb".to_owned(), "tt0118480".to_owned()),
                        ("tvdb".to_owned(), "73068".to_owned()),
                    ]),
                    ..Default::default()
                },
                actors: vec![super::ActorCredit {
                    id: "999001".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "矢岛晶子".to_owned(),
                    character: Some("错配角色".to_owned()),
                    order: Some(0),
                    profile_url: None,
                    person: None,
                }],
                ..Default::default()
            };

            let skipped = merge_supplemental_movie_nfo(
                &mut candidate,
                "TMDB",
                "91097",
                Some(&conflicting_existing),
                append_lists,
            );
            assert!(skipped, "append_lists={append_lists}");
            assert_eq!(candidate.actors.len(), 1);
            assert_eq!(candidate.actors[0].name, "黄莺");
            assert!(candidate.directors.is_empty());
            assert_eq!(candidate.genres, vec!["科幻".to_owned()]);
            assert_eq!(
                candidate.provider_ids,
                BTreeMap::from([("tmdb".to_owned(), "91097".to_owned())])
            );
        }
    }

    #[test]
    fn supplemental_actor_merge_fills_missing_fields_without_duplicate() {
        let existing = [super::ActorCredit {
            id: "actor-1".to_owned(),
            provider: Some("main".to_owned()),
            identities: Vec::new(),
            name: "主演员".to_owned(),
            character: None,
            order: Some(0),
            profile_url: None,
            person: None,
        }];
        let incoming = [super::ActorCredit {
            id: "actor-1".to_owned(),
            provider: Some("main".to_owned()),
            identities: Vec::new(),
            name: "补充来源演员名".to_owned(),
            character: Some("补充角色".to_owned()),
            order: Some(4),
            profile_url: Some("https://images.example/actor-1.jpg".to_owned()),
            person: Some(crate::application::people::PersonMetadata {
                biography: Some("补充人物简介".to_owned()),
                ..Default::default()
            }),
        }];

        let merged = merge_actor_values(&existing, &incoming);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "主演员");
        assert_eq!(merged[0].character.as_deref(), Some("补充角色"));
        assert_eq!(merged[0].order, Some(0));
        assert_eq!(
            merged[0].profile_url.as_deref(),
            Some("https://images.example/actor-1.jpg")
        );
        assert_eq!(
            merged[0]
                .person
                .as_ref()
                .and_then(|person| person.biography.as_deref()),
            Some("补充人物简介")
        );
    }

    #[test]
    fn fill_missing_movie_nfo_fills_actor_profile_urls_and_identities_without_appending_new_actors()
    {
        let mut candidate = crate::application::nfo::MovieNfoMetadata {
            actors: vec![
                super::ActorCredit {
                    id: "6384".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Keanu Reeves".to_owned(),
                    character: Some("Neo".to_owned()),
                    order: Some(0),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/keanu.jpg".to_owned()),
                    person: None,
                },
                super::ActorCredit {
                    id: "2975".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Laurence Fishburne".to_owned(),
                    character: Some("Morpheus".to_owned()),
                    order: Some(1),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/laurence.jpg".to_owned()),
                    person: None,
                },
                super::ActorCredit {
                    id: "530".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Carrie-Anne Moss".to_owned(),
                    character: Some("Trinity".to_owned()),
                    order: Some(2),
                    profile_url: Some("https://image.tmdb.org/t/p/w500/carrie.jpg".to_owned()),
                    person: None,
                },
            ],
            ..Default::default()
        };
        let existing = crate::application::nfo::LocalNfoProjection {
            actors: vec![
                super::ActorCredit {
                    id: "6384".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: vec![crate::application::people::PersonIdentity {
                        provider: "tmdb".to_owned(),
                        id: "6384".to_owned(),
                    }],
                    name: "基努·里维斯".to_owned(),
                    character: Some("尼奥".to_owned()),
                    order: Some(0),
                    profile_url: None,
                    person: None,
                },
                super::ActorCredit {
                    id: String::new(),
                    provider: None,
                    identities: Vec::new(),
                    name: "Laurence Fishburne".to_owned(),
                    character: Some("墨菲斯".to_owned()),
                    order: Some(1),
                    profile_url: None,
                    person: None,
                },
            ],
            ..Default::default()
        };

        let skipped =
            merge_supplemental_movie_nfo(&mut candidate, "tmdb", "603", Some(&existing), false);
        assert!(!skipped);

        assert_eq!(
            candidate.actors.len(),
            2,
            "fill-missing must keep the existing NFO actor list without appending extra online actors"
        );
        assert_eq!(candidate.actors[0].name, "基努·里维斯");
        assert_eq!(candidate.actors[0].character.as_deref(), Some("尼奥"));
        assert_eq!(
            candidate.actors[0].profile_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/keanu.jpg")
        );
        assert_eq!(candidate.actors[1].name, "Laurence Fishburne");
        assert_eq!(candidate.actors[1].character.as_deref(), Some("墨菲斯"));
        assert_eq!(candidate.actors[1].id, "2975");
        assert_eq!(candidate.actors[1].provider.as_deref(), Some("tmdb"));
        assert!(
            candidate.actors[1].profile_url.as_deref()
                == Some("https://image.tmdb.org/t/p/w500/laurence.jpg")
        );
    }

    #[test]
    fn requestable_metadata_plan_controls_actor_profile_retries_by_credits_and_backoff() {
        let identity = ("tmdb".to_owned(), "603".to_owned());
        let actual_plan = MetadataRequestPlan {
            needs_actor_profiles: true,
            ..MetadataRequestPlan::default()
        };
        let available_credits = (
            vec![crate::storage::StoredMetadataCapabilityAttempt {
                provider: "tmdb".to_owned(),
                provider_id: "603".to_owned(),
                capability: "CREDITS".to_owned(),
                status: "AVAILABLE".to_owned(),
                next_retry_at: None,
            }],
            Vec::new(),
        );
        let plan_with_available = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            None,
        );
        assert!(
            plan_with_available.needs_actor_profiles,
            "an existing AVAILABLE credits attempt must still allow syncing missing actor profiles"
        );

        let unavailable_credits = (
            vec![crate::storage::StoredMetadataCapabilityAttempt {
                provider: "tmdb".to_owned(),
                provider_id: "603".to_owned(),
                capability: "CREDITS".to_owned(),
                status: "UNAVAILABLE".to_owned(),
                next_retry_at: None,
            }],
            Vec::new(),
        );
        let plan_with_unavailable = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&unavailable_credits),
            None,
        );
        assert!(
            !plan_with_unavailable.needs_actor_profiles,
            "an explicit UNAVAILABLE credits attempt must suppress actor profile fetches"
        );

        let plan_in_backoff = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            Some(i64::MAX),
        );
        assert!(
            !plan_in_backoff.needs_actor_profiles,
            "an unexpired profile sync backoff must suppress actor profile retries"
        );

        let plan_after_backoff = super::requestable_metadata_plan(
            actual_plan,
            &[],
            Some(&identity),
            Some(&available_credits),
            Some(0),
        );
        assert!(
            plan_after_backoff.needs_actor_profiles,
            "an expired profile sync backoff must allow retrying actor profile downloads"
        );
    }

    #[test]
    fn level_policies_match_the_flat_switches_when_no_levels_are_stored() {
        let strategies = [
            default_image_selection_policy(),
            parse_image_selection_policy(
                r#"{"images":{"poster":true,"thumbnailScrapingMode":"NONE","thumbnail":true,"logo":true}}"#,
            )
            .expect("strategy JSON is valid"),
            parse_image_selection_policy(
                r#"{"images":{"poster":false,"backdrop":false,"artwork":true,"banner":true,"logo":false,"thumbnail":false,"disc":true,"wallpaper":true,"thumbnailScrapingMode":"SCREENSHOT_FIRST"}}"#,
            )
            .expect("strategy JSON is valid"),
        ];
        for policy in strategies {
            let flat = policy.enabled_types().collect::<Vec<_>>();
            for level in ImageLevel::ALL {
                assert_eq!(
                    policy.enabled_types_for(level).collect::<Vec<_>>(),
                    flat,
                    "level {level:?} must inherit the flat switches"
                );
            }
        }
    }

    #[test]
    fn level_overrides_do_not_leak_into_other_levels() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"poster":true,"logo":true,"thumbnail":true,"levels":{"season":{"artworks":{"poster":{"enabled":false},"logo":{"enabled":true}}}}}}"#,
        )
        .expect("strategy JSON is valid");

        assert!(
            !policy
                .enabled_types_for(ImageLevel::Season)
                .any(|image_type| image_type == "POSTER")
        );
        assert!(
            policy
                .enabled_types_for(ImageLevel::Season)
                .any(|image_type| image_type == "LOGO")
        );
        for level in [ImageLevel::Movie, ImageLevel::Series, ImageLevel::Episode] {
            assert!(
                policy
                    .enabled_types_for(level)
                    .any(|image_type| image_type == "POSTER"),
                "level {level:?} must keep the inherited poster switch"
            );
        }
        assert!(
            policy
                .enabled_types()
                .any(|image_type| image_type == "POSTER")
        );
    }

    #[test]
    fn backdrop_switch_controls_fanart_for_every_level() {
        let policy =
            parse_image_selection_policy(r#"{"images":{"backdrop":false}}"#).expect("valid JSON");

        assert!(
            !policy
                .enabled_types()
                .any(|image_type| image_type == "FANART")
        );
        for level in ImageLevel::ALL {
            assert!(
                !policy
                    .enabled_types_for(level)
                    .any(|image_type| image_type == "FANART")
            );
            let cell = policy.type_policy(level, "FANART").expect("fanart cell");
            assert!(!cell.enabled);
        }
    }

    #[test]
    fn type_policy_defaults_come_from_the_flat_limits_and_level_values_win() {
        // Strategies saved by older versions still carry `minDownloadWidth` / `minWidth`;
        // they are accepted and ignored, so only the remaining flat and cell limits apply.
        let policy = parse_image_selection_policy(
            r#"{"images":{"poster":true,"artwork":true,"maxBackdropCount":3,"minDownloadWidth":1920,
                 "levels":{"series":{"artworks":{"artwork":{"maxCount":1,"minWidth":720,"overwrite":"KEEP","sources":["SCRAPER"],"scraperRoles":["PRIMARY"]}}}}}}"#,
        )
        .expect("strategy JSON is valid");

        let movie_art = policy
            .type_policy(ImageLevel::Movie, "ART")
            .expect("art cell");
        assert_eq!(movie_art.max_count, 3);
        assert_eq!(movie_art.overwrite, ArtworkOverwrite::Inherit);
        assert!(movie_art.sources.scraper && movie_art.sources.screenshot);

        let series_art = policy
            .type_policy(ImageLevel::Series, "ART")
            .expect("art cell");
        assert_eq!(series_art.max_count, 1);
        assert_eq!(series_art.overwrite, ArtworkOverwrite::Keep);
        assert!(series_art.sources.scraper);
        assert!(!series_art.sources.screenshot);
        assert!(series_art.scraper_roles.primary);
        assert!(!series_art.scraper_roles.backup);

        let poster = policy
            .type_policy(ImageLevel::Movie, "POSTER")
            .expect("poster cell");
        assert_eq!(poster.max_count, 1);
    }

    #[test]
    fn episode_image_policy_defaults_from_the_thumbnail_mode_and_respects_overrides() {
        let scraper_first =
            parse_image_selection_policy(r#"{"images":{"thumbnailScrapingMode":"SCRAPER_FIRST"}}"#)
                .expect("valid JSON");
        assert_eq!(
            scraper_first.episode_image_policy(),
            EpisodeImagePolicy::ScraperStill
        );

        let screenshots = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"SCREENSHOT_FIRST"}}"#,
        )
        .expect("valid JSON");
        assert_eq!(
            screenshots.episode_image_policy(),
            EpisodeImagePolicy::LocalScreenshot
        );

        let disabled =
            parse_image_selection_policy(r#"{"images":{"thumbnailScrapingMode":"NONE"}}"#)
                .expect("valid JSON");
        assert_eq!(disabled.episode_image_policy(), EpisodeImagePolicy::None);

        let overridden = parse_image_selection_policy(
            r#"{"images":{"thumbnailScrapingMode":"SCRAPER_FIRST","levels":{"episode":{"episodeImagePolicy":"LOCAL_SCREENSHOT"}}}}"#,
        )
        .expect("valid JSON");
        assert_eq!(
            overridden.episode_image_policy(),
            EpisodeImagePolicy::LocalScreenshot
        );
    }

    #[test]
    fn unknown_level_and_type_keys_are_ignored_at_parse_time() {
        let policy = parse_image_selection_policy(
            r#"{"images":{"levels":{"collection":{"artworks":{"poster":{"enabled":false}}},"movie":{"artworks":{"scene":{"enabled":false}}}}}}"#,
        )
        .expect("valid JSON");

        assert!(
            policy
                .enabled_types_for(ImageLevel::Movie)
                .any(|image_type| image_type == "POSTER")
        );
    }

    #[test]
    fn image_selection_policy_stays_small_enough_to_copy() {
        let size = std::mem::size_of::<ImageSelectionPolicy>();
        assert!(size <= 512, "image selection policy grew to {size} bytes");
    }

    #[test]
    fn candidate_images_keep_low_width_urls_for_every_level() {
        let images = vec![
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-small".to_owned(),
                width: Some(640),
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-large".to_owned(),
                width: Some(2000),
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Poster".to_owned(),
                url: "https://images.example/poster-unknown".to_owned(),
                width: None,
                ..ScraperImage::default()
            },
            ScraperImage {
                image_type: "Backdrop".to_owned(),
                url: "https://images.example/backdrop".to_owned(),
                width: Some(1280),
                ..ScraperImage::default()
            },
        ];

        let movie = candidate_images_by_type(&images, ScraperItemType::Movie);
        assert_eq!(
            movie.get("POSTER"),
            Some(&vec![
                "https://images.example/poster-small".to_owned(),
                "https://images.example/poster-large".to_owned(),
                "https://images.example/poster-unknown".to_owned()
            ]),
            "a 640px poster must no longer be dropped before it is stored"
        );
        assert_eq!(
            movie.get("FANART"),
            Some(&vec!["https://images.example/backdrop".to_owned()])
        );
        let movie_disc = candidate_disc_urls(&movie);
        assert!(
            movie_disc.explicit.is_empty(),
            "a poster typed image must not become explicit disc artwork"
        );
        assert_eq!(
            movie_disc.poster_fallback,
            movie.get("POSTER").cloned().unwrap_or_default(),
            "poster typed images only reach DISC as a fallback"
        );

        let episode = candidate_images_by_type(&images, ScraperItemType::Episode);
        assert_eq!(
            episode.get("FANART"),
            Some(&vec!["https://images.example/backdrop".to_owned()])
        );
        assert!(
            !episode.contains_key("THUMB"),
            "episode stills are not duplicated into other backdrop types"
        );
    }

    #[test]
    fn explicit_disc_candidates_keep_the_poster_fallback_for_a_later_attempt() {
        let poster = "https://images.example/poster".to_owned();
        let disc = "https://images.example/disc".to_owned();
        let mut combined = BTreeMap::new();
        combined.insert("POSTER".to_owned(), vec![poster.clone()]);
        combined.insert("DISC".to_owned(), vec![poster.clone(), disc.clone()]);
        let urls = candidate_disc_urls(&combined);
        assert_eq!(urls.explicit, vec![disc.clone()]);
        assert_eq!(
            urls.poster_fallback,
            vec![poster.clone()],
            "the poster URLs must stay available when every explicit Disc URL fails"
        );

        let mut explicit_only = BTreeMap::new();
        explicit_only.insert("DISC".to_owned(), vec![disc.clone()]);
        let urls = candidate_disc_urls(&explicit_only);
        assert_eq!(urls.explicit, vec![disc]);
        assert!(urls.poster_fallback.is_empty());

        let mut poster_only = BTreeMap::new();
        poster_only.insert("POSTER".to_owned(), vec![poster.clone()]);
        poster_only.insert("DISC".to_owned(), vec![poster.clone()]);
        let urls = candidate_disc_urls(&poster_only);
        assert!(urls.explicit.is_empty());
        assert_eq!(urls.poster_fallback, vec![poster]);

        let urls = candidate_disc_urls(&BTreeMap::new());
        assert!(urls.explicit.is_empty());
        assert!(urls.poster_fallback.is_empty());
    }

    #[test]
    fn scraper_role_policy_accepts_the_configured_roles() {
        let primary_only = ScraperRoles {
            primary: true,
            backup: false,
            supplement: false,
        };
        assert!(primary_only.allows("PRIMARY"));
        assert!(primary_only.allows("BOTH"));
        assert!(!primary_only.allows("BACKUP"));
        assert!(!primary_only.allows("SUPPLEMENT"));
        assert!(primary_only.allows("UNKNOWN-ROLE"));

        let supplement_only = ScraperRoles {
            primary: false,
            backup: false,
            supplement: true,
        };
        assert!(!supplement_only.allows("PRIMARY"));
        assert!(!supplement_only.allows("BOTH"));
        assert!(supplement_only.allows("SUPPLEMENT"));
    }

    #[tokio::test]
    async fn local_metadata_completeness_plans_succeed_for_hyphen_season_and_flat_series_strm()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let root = directory.path().join("Shows");
        let hyphen_season = root
            .join("2019")
            .join("优雅的母女 (2019) {tmdb-94952}")
            .join("Season 1 - CMCTV");
        let flat_series = root.join("Flat Show (2025)");
        tokio::fs::create_dir_all(&hyphen_season).await?;
        tokio::fs::create_dir_all(&flat_series).await?;
        tokio::fs::write(
            hyphen_season.join("优雅的母女-S01E01-1080p-H.265.25fps-AAC 2.0-CMCTV.strm"),
            "http://example.invalid/1\n",
        )
        .await?;
        tokio::fs::write(
            flat_series.join("Flat.Show.S01E01.strm"),
            "http://example.invalid/2\n",
        )
        .await?;
        tokio::fs::write(root.join("Stray.S01E01.strm"), "http://example.invalid/3\n").await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(library.id, root.to_str().ok_or("non-UTF8 media root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;

        let item_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM media_items WHERE library_id = ? ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert!(!item_ids.is_empty());
        let metadata_by_item = database
            .list_active_media_item_metadata_with_libraries(&item_ids)
            .await?;
        let plan_inputs = item_ids
            .iter()
            .filter_map(|item_id| {
                metadata_by_item
                    .get(item_id)
                    .map(|(_, current)| (item_id.as_str(), current))
            })
            .collect::<Vec<_>>();
        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );

        let plans = service
            .local_metadata_completeness_plans(&plan_inputs)
            .await?;
        assert_eq!(plans.len(), item_ids.len());
        Ok(())
    }

    #[tokio::test]
    async fn fill_missing_plan_and_selection_succeed_for_root_series_and_missing_source()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let shows_root = directory.path().join("Shows");
        let movies_root = directory.path().join("Movies");
        let movie_dir = movies_root.join("Missing Source (2020)");
        tokio::fs::create_dir_all(&shows_root).await?;
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            shows_root.join("Stray.S01E01.strm"),
            "http://example.invalid/1\n",
        )
        .await?;
        tokio::fs::write(movie_dir.join("Missing.Source.2020.mkv"), b"movie").await?;

        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let shows_lib = libraries
            .create_library("Shows", LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(
                shows_lib.id,
                shows_root.to_str().ok_or("non-utf8 media root")?,
            )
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

        let movies_lib = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                movies_lib.id,
                movies_root.to_str().ok_or("non-utf8 media root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(movies_lib.id)
            .await?;
        let movie_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
        )
        .bind(movies_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE filesystem_entries
             SET is_missing = 1
             WHERE id IN (SELECT filesystem_entry_id FROM media_sources WHERE item_id = ?)",
        )
        .bind(&movie_id)
        .execute(database.pool())
        .await?;

        let service = MetadataSelectionService::with_config_dir(
            database.clone(),
            ImageWriteService::new_with_config_dir(database.clone(), config.config_dir.clone())?,
            config.config_dir,
        );
        let series_current = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("root series metadata missing")?;
        let movie_current = database
            .find_media_item_metadata(&movie_id)
            .await?
            .ok_or("missing-source movie metadata missing")?;

        let series_plan = service
            .fill_missing_request_plan_for_current(&series_id, &series_current, None)
            .await?;
        assert!(series_plan.requestable.needs_metadata);
        let movie_plan = service
            .fill_missing_request_plan_for_current(&movie_id, &movie_current, None)
            .await?;
        assert!(movie_plan.requestable.needs_metadata);

        let candidate_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'tmdb', '999', ?, 100.0, 'PENDING')",
        )
        .bind(&candidate_id)
        .bind(&series_id)
        .bind(
            json!({
                "title": "Stray",
                "overview": "Root-level series overview",
                "productionYear": 2025,
                "posterUrl": "https://example.invalid/poster.jpg",
                "genres": ["Drama"]
            })
            .to_string(),
        )
        .execute(database.pool())
        .await?;

        let report = service
            .select(
                &series_id,
                &candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await?;
        assert_eq!(report.status, "ONLINE_CONFIRMED");
        assert!(report.image_types.is_empty());

        let updated = database
            .find_media_item_metadata(&series_id)
            .await?
            .ok_or("updated root series metadata missing")?;
        assert_eq!(updated.identification_status, "ONLINE_CONFIRMED");
        assert_eq!(
            updated.overview.as_deref(),
            Some("Root-level series overview")
        );
        assert!(updated.nfo_metadata_json.is_some());
        let item_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert!(item_nfo_fingerprint.is_none());
        let cache_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert!(cache_nfo_fingerprint.is_none());

        // Updating only the fingerprint on an identical cached NFO JSON snapshot must refresh
        // `media_item_nfo_cache.fingerprint` instead of leaving NULL/stale bytes behind.
        let new_cache_fingerprint = vec![9_u8; 32];
        database
            .update_media_item_nfo_metadata(
                &series_id,
                updated.nfo_metadata_json.as_deref(),
                Some(&new_cache_fingerprint),
            )
            .await?;
        let updated_cache_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&series_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            updated_cache_fingerprint.as_deref(),
            Some(new_cache_fingerprint.as_slice())
        );

        // Selecting metadata when the local media source is missing (`nfo_report == None`)
        // preserves an existing non-null `media_items.nfo_metadata_fingerprint` via `COALESCE`.
        let preserved_fingerprint = vec![7_u8; 32];
        sqlx::query("UPDATE media_items SET nfo_metadata_fingerprint = ? WHERE id = ?")
            .bind(&preserved_fingerprint)
            .bind(&movie_id)
            .execute(database.pool())
            .await?;
        let movie_candidate_id = uuid::Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'tmdb', '998', ?, 100.0, 'PENDING')",
        )
        .bind(&movie_candidate_id)
        .bind(&movie_id)
        .bind(
            json!({
                "title": "Missing Source",
                "overview": "Missing-source movie overview",
                "productionYear": 2020,
                "genres": ["Action"]
            })
            .to_string(),
        )
        .execute(database.pool())
        .await?;
        let movie_report = service
            .select(
                &movie_id,
                &movie_candidate_id,
                MetadataSelectionMode::FillMissing,
            )
            .await?;
        assert_eq!(movie_report.status, "ONLINE_CONFIRMED");
        let movie_nfo_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?")
                .bind(&movie_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            movie_nfo_fingerprint.as_deref(),
            Some(preserved_fingerprint.as_slice())
        );
        let movie_cache_fingerprint: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(&movie_id)
                .fetch_one(database.pool())
                .await?;
        assert!(movie_cache_fingerprint.is_none());
        database.close().await;
        Ok(())
    }

    #[test]
    fn exact_identifier_match_verification_and_anti_spoof_guards() {
        struct JavStubAdapter;

        impl ScraperAdapter for JavStubAdapter {
            fn provider_key(&self) -> &str {
                "jav"
            }

            fn search(
                &self,
                _request: ScraperSearchRequest,
            ) -> ScraperFuture<'_, Result<ScraperSearchResponse, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperSearchResponse::default())))
            }

            fn get(
                &self,
                _request: ScraperGetRequest,
            ) -> ScraperFuture<'_, Result<ScraperMetadata, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperMetadata::default())))
            }

            fn bundle(
                &self,
                _request: ScraperGetRequest,
            ) -> ScraperFuture<'_, Result<ScraperMetadataBundle, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperMetadataBundle::default())))
            }

            fn images(
                &self,
                _request: ScraperImageRequest,
            ) -> ScraperFuture<'_, Result<ScraperImagesResponse, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperImagesResponse::default())))
            }

            fn credits(
                &self,
                _request: ScraperGetRequest,
            ) -> ScraperFuture<'_, Result<ScraperCreditsResponse, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperCreditsResponse::default())))
            }

            fn external_ids(
                &self,
                _request: ScraperGetRequest,
            ) -> ScraperFuture<'_, Result<ScraperExternalIdsResponse, ScraperError>> {
                Box::pin(std::future::ready(
                    Ok(ScraperExternalIdsResponse::default()),
                ))
            }

            fn trailers(
                &self,
                _request: ScraperGetRequest,
            ) -> ScraperFuture<'_, Result<ScraperTrailersResponse, ScraperError>> {
                Box::pin(std::future::ready(Ok(ScraperTrailersResponse::default())))
            }
        }

        let scraper = ScraperProvider::from_adapter(JavStubAdapter);

        let exact_ssis = ScraperSearchResult {
            item_type: Some("Movie".to_owned()),
            title: Some("SSIS-001 Sample Title".to_owned()),
            provider_ids: BTreeMap::from([("jav".to_owned(), "SSIS-001".to_owned())]),
            exact_match: true,
            ..ScraperSearchResult::default()
        };
        assert!(
            super::candidate_service::is_verified_exact_identifier_match(
                "SSIS-001-C",
                "SSIS-001-C",
                &scraper,
                &exact_ssis,
            )
        );
        assert!(
            super::candidate_service::is_verified_exact_identifier_match(
                "SSIS-0001",
                "SSIS-0001",
                &scraper,
                &exact_ssis,
            )
        );

        // Spoofed exactMatch where provider_id does not appear in query/title is rejected.
        let spoofed = ScraperSearchResult {
            exact_match: true,
            provider_ids: BTreeMap::from([("jav".to_owned(), "ABP-999".to_owned())]),
            ..ScraperSearchResult::default()
        };
        assert!(
            !super::candidate_service::is_verified_exact_identifier_match(
                "SSIS-001", "SSIS-001", &scraper, &spoofed,
            )
        );

        // Non-digit bare word ID is rejected even when contained in title.
        let bare_word = ScraperSearchResult {
            exact_match: true,
            provider_ids: BTreeMap::from([("jav".to_owned(), "hello".to_owned())]),
            ..ScraperSearchResult::default()
        };
        assert!(
            !super::candidate_service::is_verified_exact_identifier_match(
                "Hello World",
                "Hello World",
                &scraper,
                &bare_word,
            )
        );

        // FC2-PPV-123456 matches FC2-123456 query.
        let fc2 = ScraperSearchResult {
            exact_match: true,
            provider_ids: BTreeMap::from([("jav".to_owned(), "FC2-PPV-1234567".to_owned())]),
            ..ScraperSearchResult::default()
        };
        assert!(
            super::candidate_service::is_verified_exact_identifier_match(
                "FC2-1234567",
                "FC2-1234567",
                &scraper,
                &fc2,
            )
        );

        // exact_match = false is never elevated.
        let non_exact = ScraperSearchResult {
            exact_match: false,
            provider_ids: BTreeMap::from([("jav".to_owned(), "SSIS-001".to_owned())]),
            ..ScraperSearchResult::default()
        };
        assert!(
            !super::candidate_service::is_verified_exact_identifier_match(
                "SSIS-001", "SSIS-001", &scraper, &non_exact,
            )
        );
    }

    #[test]
    fn candidate_image_crops_are_keyed_by_type_and_preserved_in_payload() {
        use crate::application::scraper::ScraperImageCrop;

        let shared_url = "https://pics.example.invalid/ssis001pl.jpg".to_owned();
        let response = ScraperImagesResponse {
            images: vec![
                ScraperImage {
                    image_type: "Primary".to_owned(),
                    url: shared_url.clone(),
                    crop: Some(ScraperImageCrop::RightHalf),
                    ..ScraperImage::default()
                },
                ScraperImage {
                    image_type: "Backdrop".to_owned(),
                    url: shared_url.clone(),
                    crop: None,
                    ..ScraperImage::default()
                },
                ScraperImage {
                    image_type: "Thumb".to_owned(),
                    url: "https://pics.example.invalid/invalid.jpg".to_owned(),
                    crop: Some(ScraperImageCrop::Rect {
                        x: 0.8,
                        y: 0.0,
                        width: 0.5,
                        height: 1.0,
                    }),
                    ..ScraperImage::default()
                },
            ],
            original_language_mode: false,
        };

        let crops = super::candidate_service::candidate_image_crops(
            &response.images,
            ScraperItemType::Movie,
        );
        assert_eq!(
            crops.get(&super::candidate_service::image_crop_key(
                "POSTER",
                &shared_url
            )),
            Some(&ScraperImageCrop::RightHalf)
        );
        assert_eq!(
            crops.get(&super::candidate_service::image_crop_key(
                "DISC",
                &shared_url
            )),
            Some(&ScraperImageCrop::RightHalf)
        );
        assert!(
            !crops.contains_key(&super::candidate_service::image_crop_key(
                "FANART",
                &shared_url
            )),
            "FANART sharing the same jacket URL must stay uncropped"
        );
        assert!(
            !crops.contains_key(&super::candidate_service::image_crop_key(
                "THUMB",
                "https://pics.example.invalid/invalid.jpg"
            )),
            "invalid rect crop must be dropped"
        );
        assert_eq!(
            crops.len(),
            2,
            "only valid POSTER/DISC crops should be kept"
        );

        let candidate = super::StoredMetadataCandidate {
            id: "cand-1".to_owned(),
            item_id: "item-1".to_owned(),
            provider: "jav".to_owned(),
            provider_id: "SSIS-001".to_owned(),
            candidate_json: json!({
                "title": "SSIS-001 Sample",
                "posterUrl": shared_url,
                "fanartUrl": shared_url,
                "images": {
                    "POSTER": [shared_url],
                    "FANART": [shared_url]
                },
                "imageCrops": {
                    "POSTER|https://pics.example.invalid/ssis001pl.jpg": { "mode": "right_half" },
                    "THUMB|https://pics.example.invalid/bad.jpg": { "mode": "rect", "x": 0.9, "y": 0.0, "width": 0.5, "height": 1.0 }
                }
            })
            .to_string(),
            score: 100.0,
            status: "PENDING".to_owned(),
            expires_at: None,
            item_title: "SSIS-001".to_owned(),
        };
        let payload = candidate_payload(&candidate).expect("candidate payload");
        assert_eq!(
            payload
                .image_crops
                .get("POSTER|https://pics.example.invalid/ssis001pl.jpg"),
            Some(&ScraperImageCrop::RightHalf)
        );
        assert_eq!(payload.image_crops.len(), 1);
    }

    #[test]
    fn image_selection_policy_from_json_cached_reuses_deserialized_policies() {
        let mut cache = std::collections::HashMap::new();
        let lib_a = r#"{"images":{"poster":true,"backdrop":false}}"#;
        let lib_b = r#"{"images":{"poster":false,"backdrop":true}}"#;
        let global = r#"{"images":{"logo":false}}"#;

        let first = ImageSelectionPolicy::from_json_cached(&mut cache, Some(lib_a), Some(global));
        let second = ImageSelectionPolicy::from_json_cached(&mut cache, Some(lib_a), Some(global));
        let third = ImageSelectionPolicy::from_json_cached(&mut cache, Some(lib_b), Some(global));

        assert_eq!(first, second);
        assert!(first.poster);
        assert!(!first.backdrop);
        assert!(!third.poster);
        assert!(third.backdrop);
        assert_eq!(cache.len(), 2);
    }
}
