use super::*;

#[cfg(test)]
mod tests {
    #[test]
    fn postgres_nfo_reconciliation_lock_targets_only_the_item_row() {
        assert_eq!(
            super::nfo_reconciliation_lock_clause(true),
            " FOR UPDATE OF item"
        );
        assert_eq!(super::nfo_reconciliation_lock_clause(false), "");
    }

    use super::super::recommendations::{
        RECOMMENDATION_STATS_CLEANUP_QUERY, RECOMMENDATION_STATS_FINGERPRINT_QUERY,
    };
    use super::{
        CatalogRowProjection, Database, GLOBAL_COLLECTION_LIBRARY_ID, StoredCatalogRow,
        filtered_catalog_list_query, postgres_recent_catalog_rows_by_library_query,
        sqlite_recent_catalog_rows_by_library_query,
    };
    use crate::storage::repository::{CatalogFilterQuery, CatalogSort};

    #[test]
    fn recommendation_stats_fingerprint_casts_sums_to_bigint() {
        assert_eq!(
            RECOMMENDATION_STATS_FINGERPRINT_QUERY
                .matches("SUM(")
                .count(),
            1
        );
        assert!(
            RECOMMENDATION_STATS_FINGERPRINT_QUERY
                .contains("CAST(COALESCE(SUM(version), 0) AS BIGINT)")
        );
    }

    #[test]
    fn recommendation_stats_cleanup_uses_an_indexable_exists_lookup() {
        assert!(RECOMMENDATION_STATS_CLEANUP_QUERY.contains(
            "WHERE NOT EXISTS (\n                 SELECT 1\n                 FROM media_items\n                 WHERE media_items.id = recommendation_item_stats.item_id"
        ));
        assert!(!RECOMMENDATION_STATS_CLEANUP_QUERY.contains("NOT IN"));
    }

    #[test]
    fn postgres_recent_catalog_limits_each_library_before_loading_details() {
        let query = postgres_recent_catalog_rows_by_library_query(2, "");

        assert!(query.contains("CROSS JOIN LATERAL"));
        assert!(query.contains("VALUES (?), (?)"));
        assert_eq!(query.matches("LIMIT ?").count(), 1);
        assert!(!query.contains("ROW_NUMBER()"));
        assert!(query.contains("home_candidates AS MATERIALIZED"));
    }

    #[test]
    fn postgres_recent_catalog_aggregates_series_and_parent_episode_dates() {
        let query = postgres_recent_catalog_rows_by_library_query(2, "");

        assert!(query.contains("episode_latest_by_root AS MATERIALIZED"));
        assert_eq!(query.matches("MAX(episode.added_at)").count(), 2);
        assert_eq!(query.matches("LEFT JOIN episode_latest_by_root").count(), 1);
        assert!(query.contains("GROUP BY episode.series_id"));
        assert!(query.contains("GROUP BY episode.parent_id"));
        assert!(!query.contains("episode_roots"));
        assert!(!query.contains("MAX(child.added_at)"));
    }

    #[tokio::test]
    async fn ratings_sync_items_page_by_library_type_and_keyset()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('ratings-library', 'Movies', 'MOVIE'),
                     ('other-library', 'Other', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, provider_ids_json,
                      production_year, season_number, episode_number, series_id, removed_at,
                      identification_status)
                 VALUES
                     ('a-movie', 'ratings-library', 'MOVIE', 'A', 'a',
                      '{\"imdb\":\"tt1\",\"tmdb\":2}', 2001, NULL, NULL, NULL, NULL, 'LOCAL_CONFIRMED'),
                     ('b-movie', 'ratings-library', 'MOVIE', 'B', 'b', NULL, NULL, NULL, NULL, NULL,
                      NULL, 'LOCAL_CONFIRMED'),
                     ('c-removed', 'ratings-library', 'MOVIE', 'C', 'c', NULL, NULL, NULL, NULL,
                      NULL, 10, 'LOCAL_CONFIRMED'),
                     ('d-series', 'ratings-library', 'SERIES', 'D', 'd', NULL, NULL, NULL, NULL,
                      NULL, NULL, 'LOCAL_CONFIRMED'),
                     ('e-episode', 'ratings-library', 'EPISODE', 'E', 'e', NULL, NULL, 1, 2,
                      'd-series', NULL, 'LOCAL_CONFIRMED'),
                     ('f-other', 'other-library', 'MOVIE', 'F', 'f', NULL, NULL, NULL, NULL, NULL,
                      NULL, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, merged_into_item_id,
                      identification_status)
                 VALUES ('g-merged', 'ratings-library', 'MOVIE', 'G', 'g', 'a-movie',
                         'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;

        let first_page = database
            .list_ratings_sync_items("ratings-library", "MOVIE", None, 1)
            .await?;
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].id, "a-movie");
        assert_eq!(first_page[0].title, "A");
        assert_eq!(first_page[0].production_year, Some(2001));
        assert_eq!(
            first_page[0].provider_ids_json.as_deref(),
            Some("{\"imdb\":\"tt1\",\"tmdb\":2}")
        );

        let second_page = database
            .list_ratings_sync_items("ratings-library", "MOVIE", Some("a-movie"), 10)
            .await?;
        assert_eq!(
            second_page
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b-movie"],
            "the removed item and other libraries must not appear"
        );

        let episodes = database
            .list_ratings_sync_items("ratings-library", "EPISODE", None, 10)
            .await?;
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].season_number, Some(1));
        assert_eq!(episodes[0].episode_number, Some(2));
        assert_eq!(episodes[0].series_id.as_deref(), Some("d-series"));

        assert!(
            database
                .list_ratings_sync_items("ratings-library", "SEASON", None, 10)
                .await?
                .is_empty(),
            "seasons are not rating-sync candidates"
        );
        Ok(())
    }

    #[tokio::test]
    async fn date_created_sort_uses_the_newest_available_episode_of_a_series()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('series-sort', 'Shows', 'SERIES'), ('movie-sort', 'Movies', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, added_at,
                      has_available_source, identification_status)
                 VALUES
                     ('series-old', 'series-sort', 'SERIES', 'Old Show', 'old show',
                      100, 1, 'LOCAL_CONFIRMED'),
                     ('movie-newer', 'series-sort', 'MOVIE', 'Newer Movie', 'newer movie',
                      300, 1, 'LOCAL_CONFIRMED'),
                     ('episode-new', 'series-sort', 'EPISODE', 'Old Show S02E01',
                      'old show s02e01', 500, 1, 'LOCAL_CONFIRMED'),
                     ('episode-removed', 'series-sort', 'EPISODE', 'Old Show S03E01',
                      'old show s03e01', 900, 1, 'LOCAL_CONFIRMED'),
                     ('other-series', 'series-sort', 'SERIES', 'Other Show', 'other show',
                      50, 1, 'LOCAL_CONFIRMED'),
                     ('episode-missing-file', 'series-sort', 'EPISODE', 'Other Show S01E01',
                      'other show s01e01', 800, 1, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "UPDATE media_items
                 SET series_id = 'series-old'
                 WHERE id IN ('episode-new', 'episode-removed')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query("UPDATE media_items SET series_id = 'other-series' WHERE id = ?")
            .bind("episode-missing-file")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_sources (id, item_id, source_kind, is_default)
                 VALUES ('source-new', 'episode-new', 'LOCAL_FILE', 1),
                        ('source-removed', 'episode-removed', 'LOCAL_FILE', 1),
                        ('source-missing', 'episode-missing-file', 'LOCAL_FILE', 1),
                        ('source-movie', 'movie-newer', 'LOCAL_FILE', 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO library_roots
                     (id, library_id, canonical_path, display_path, is_available, is_writable)
                 VALUES ('sort-root', 'series-sort', '/media/series-sort', '/media/series-sort', 1, 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO filesystem_entries
                     (id, library_root_id, relative_path, entry_kind, size, modified_at,
                      last_seen_generation, is_missing)
                 VALUES ('entry-new', 'sort-root', 'Old Show/S02E01.mkv', 'FILE', 1, 1, 'g', 0),
                        ('entry-removed', 'sort-root', 'Old Show/S03E01.mkv', 'FILE', 1, 1, 'g', 0),
                        ('entry-missing', 'sort-root', 'Other Show/S01E01.mkv', 'FILE', 1, 1, 'g', 1),
                        ('entry-movie', 'sort-root', 'Newer Movie.mkv', 'FILE', 1, 1, 'g', 0)",
            )
            .execute(&database.pool)
            .await?;
        for (source_id, entry_id) in [
            ("source-new", "entry-new"),
            ("source-removed", "entry-removed"),
            ("source-missing", "entry-missing"),
            ("source-movie", "entry-movie"),
        ] {
            database
                .query("UPDATE media_sources SET filesystem_entry_id = ? WHERE id = ?")
                .bind(entry_id)
                .bind(source_id)
                .execute(&database.pool)
                .await?;
        }
        // A removed episode and an episode whose file is missing must not lift their series.
        database
            .query("UPDATE media_items SET removed_at = 1 WHERE id = 'episode-removed'")
            .execute(&database.pool)
            .await?;

        let library_ids = vec!["series-sort".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        };
        let (rows, _) = database.list_filtered_catalog_rows(&filter).await?;
        let ids = rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>();
        let series_position = |item_id: &str| ids.iter().position(|id| *id == item_id);
        assert_eq!(
            series_position("series-old"),
            Some(0),
            "the series with the newest available episode must come first: {ids:?}"
        );
        assert!(
            series_position("movie-newer").is_some(),
            "movies must stay in the page: {ids:?}"
        );
        assert!(
            series_position("movie-newer") < series_position("other-series"),
            "a series added earlier keeps its movie as the sort key: {ids:?}"
        );

        let ascending = CatalogFilterQuery {
            descending: false,
            ..filter
        };
        let (rows, _) = database.list_filtered_catalog_rows(&ascending).await?;
        let ascending_series_position = rows
            .iter()
            .position(|row| row.item_id == "series-old")
            .ok_or("the series must stay in the ascending page")?;
        let ascending_movie_position = rows
            .iter()
            .position(|row| row.item_id == "movie-newer")
            .ok_or("the movie must stay in the ascending page")?;
        assert!(
            ascending_movie_position < ascending_series_position,
            "ascending order must mirror the series rollup: {:?}",
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn multi_library_union_list_preserves_global_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('union-a', 'A', 'MOVIE'), ('union-b', 'B', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, added_at,
                      has_available_source, identification_status)
                 VALUES
                     ('old', 'union-a', 'MOVIE', 'Old', 'old', 100, 1, 'LOCAL_CONFIRMED'),
                     ('newest', 'union-b', 'MOVIE', 'Newest', 'newest', 300, 1, 'LOCAL_CONFIRMED'),
                     ('middle', 'union-a', 'MOVIE', 'Middle', 'middle', 200, 1, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let libraries = vec!["union-a".to_owned(), "union-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 2,
            include_total: true,
        };
        let (rows, total) = database.list_filtered_catalog_rows(&filter).await?;
        assert_eq!(total, 3);
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["newest", "middle"]
        );

        let second_page = CatalogFilterQuery {
            offset: 2,
            ..filter
        };
        let (rows, _) = database.list_filtered_catalog_rows(&second_page).await?;
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["old"]
        );
        Ok(())
    }

    /// A grid page normally needs the item columns, the four image tags and the preferred source,
    /// never the per-source stream rows. The summary projection must therefore return the same
    /// rows (same order, same fields) with the stream group cleared, from the same single
    /// statement, while the full projection keeps the `media_streams` join.
    #[tokio::test]
    async fn summary_projection_keeps_the_full_rows_without_the_stream_join()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let fixture =
            "INSERT INTO libraries (id, name, kind) VALUES ('summary-lib', 'Summary', 'MOVIE');
             INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (
                 'summary-root', 'summary-lib', '/summary', '/summary', 1, 1
             );
             INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation
             ) VALUES
                 ('summary-file-a', 'summary-root', 'One/one-a.mkv', 'FILE', 10, 10, 'gen'),
                 ('summary-file-b', 'summary-root', 'One/one-b.mkv', 'FILE', 20, 10, 'gen'),
                 ('summary-file-two', 'summary-root', 'Two/two.mkv', 'FILE', 30, 10, 'gen');
             INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, overview, added_at,
                 runtime_ticks, identification_status, has_available_source
             ) VALUES
                 ('summary-one', 'summary-lib', 'MOVIE', 'One', 'one', 'First overview',
                  300, 36000000000, 'LOCAL_CONFIRMED', 1),
                 ('summary-two', 'summary-lib', 'MOVIE', 'Two', 'two', NULL,
                  200, NULL, 'LOCAL_CONFIRMED', 1),
                 ('summary-three', 'summary-lib', 'MOVIE', 'Three', 'three', NULL,
                  100, NULL, 'LOCAL_CONFIRMED', 1);
             INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, edition_name, quality_label,
                 container, size, bitrate, duration_ticks, is_default, probe_status
             ) VALUES
                 ('summary-source-a', 'summary-one', 'LOCAL_FILE', 'summary-file-a',
                  'Theatrical', '1080p', 'mkv', 1000, 8000000, 36000000000, 1, 'READY'),
                 ('summary-source-b', 'summary-one', 'LOCAL_FILE', 'summary-file-b',
                  NULL, '2160p', 'mkv', 2000, 16000000, 36000000000, 0, 'READY'),
                 ('summary-source-two', 'summary-two', 'LOCAL_FILE', 'summary-file-two',
                  NULL, NULL, 'mkv', 3000, 4000000, 18000000000, 1, 'READY');
             INSERT INTO media_streams (
                 id, media_source_id, stream_index, stream_type, codec, language, title,
                 details_json, is_external, is_default, is_forced
             ) VALUES
                 ('summary-stream-a0', 'summary-source-a', 0, 'VIDEO', 'h264', 'eng',
                  '1080p H264', '{\"Width\":\"1920\"}', 0, 1, 0),
                 ('summary-stream-a1', 'summary-source-a', 1, 'AUDIO', 'aac', 'eng',
                  'AAC Stereo', '{\"Channels\":\"2\"}', 0, 1, 0),
                 ('summary-stream-b0', 'summary-source-b', 0, 'VIDEO', 'hevc', 'eng',
                  '2160p HEVC', '{\"Width\":\"3840\"}', 0, 1, 0);
             INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('summary-poster', 'summary-one', 'POSTER', 0, '/summary/poster.jpg')";
        database.query(fixture).execute(database.pool()).await?;

        let libraries = vec!["summary-lib".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "summary-user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 24,
            include_total: false,
        };

        database.reset_query_count();
        let (full_rows, _) = database.list_filtered_catalog_rows(&filter).await?;
        assert_eq!(
            database.query_count(),
            1,
            "the full projection is one statement"
        );
        database.reset_query_count();
        let (summary_rows, _) = database
            .list_filtered_catalog_rows_with_projection(&filter, CatalogRowProjection::Summary)
            .await?;
        assert_eq!(
            database.query_count(),
            1,
            "the summary projection must not fan out into a second statement"
        );

        let key = |row: &StoredCatalogRow| (row.item_id.clone(), row.source_id.clone());
        assert_eq!(
            full_rows.iter().map(key).collect::<Vec<_>>(),
            [
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-b".to_owned())
                ),
                (
                    "summary-two".to_owned(),
                    Some("summary-source-two".to_owned())
                ),
                ("summary-three".to_owned(), None),
            ]
        );
        assert_eq!(
            summary_rows.iter().map(key).collect::<Vec<_>>(),
            [
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-b".to_owned())
                ),
                (
                    "summary-two".to_owned(),
                    Some("summary-source-two".to_owned())
                ),
                ("summary-three".to_owned(), None),
            ]
        );
        // Behaviour, not query-plan text: the full projection fans out into one row per stream and
        // carries the stream columns, the summary projection stops at one row per source.
        assert!(
            full_rows.len() > summary_rows.len(),
            "the full projection fans out into one row per stream: {} vs {}",
            full_rows.len(),
            summary_rows.len()
        );
        assert_eq!(
            full_rows[0].stream_id.as_deref(),
            Some("summary-stream-a0"),
            "the full projection still hydrates streams"
        );
        assert_eq!(
            full_rows[0].stream_details_json.as_deref(),
            Some(r#"{"Width":"1920"}"#)
        );
        assert!(
            summary_rows
                .iter()
                .all(|row| row.stream_id.is_none() && row.stream_details_json.is_none()),
            "the summary projection reports no stream row and no details_json"
        );
        // The four image tags still come from the summary projection, unchanged.
        assert_eq!(
            summary_rows[0].poster_image_tag.as_deref(),
            Some("summary-poster")
        );

        // Each summary row is the first full row of its (item, source) group with the stream
        // columns cleared. Any other divergence would be a DTO change.
        let mut expected: Vec<StoredCatalogRow> = Vec::new();
        for row in &full_rows {
            let repeated = expected.last().is_some_and(|previous| {
                previous.item_id == row.item_id && previous.source_id == row.source_id
            });
            if repeated {
                continue;
            }
            let mut row = row.clone();
            row.stream_id = None;
            row.stream_index = None;
            row.stream_type = None;
            row.codec = None;
            row.language = None;
            row.stream_title = None;
            row.stream_details_json = None;
            row.stream_is_external = None;
            row.stream_is_default = None;
            row.stream_is_forced = None;
            expected.push(row);
        }
        assert_eq!(summary_rows, expected);

        // Absence assertion only: the plan must not name `media_streams` at all. This stays true
        // whatever index the planner picks, unlike a positive "the plan mentions the table because
        // its generated index is named after it" check.
        let summary_plan = database
            .explain_filtered_catalog_rows(&filter, CatalogRowProjection::Summary)
            .await?;
        assert!(
            !summary_plan
                .iter()
                .any(|line| line.contains("media_streams")),
            "the summary projection must not read media_streams: {summary_plan:?}"
        );

        let counted = CatalogFilterQuery {
            include_total: true,
            ..filter
        };
        let (_, full_total) = database.list_filtered_catalog_rows(&counted).await?;
        let (_, summary_total) = database
            .list_filtered_catalog_rows_with_projection(&counted, CatalogRowProjection::Summary)
            .await?;
        assert_eq!(full_total, 3);
        assert_eq!(summary_total, full_total);

        database.close().await;
        Ok(())
    }

    #[test]
    fn multi_library_default_date_page_binds_match_placeholders() {
        let libraries = vec!["library-a".to_owned(), "library-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 50,
            limit: 24,
            include_total: false,
        };
        let (query, binds) = filtered_catalog_list_query(&filter, CatalogRowProjection::Full);
        assert!(query.contains("UNION ALL"));
        assert_eq!(
            query.matches('?').count(),
            binds.len(),
            "every placeholder must have exactly one bound value"
        );
    }

    #[test]
    fn multi_library_default_date_list_queries_each_library_separately() {
        let libraries = vec!["library-a".to_owned(), "library-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 24,
            include_total: true,
        };
        let (query, binds) = filtered_catalog_list_query(&filter, CatalogRowProjection::Full);
        assert!(query.contains("UNION ALL"));
        assert_eq!(query.matches("mi.library_id = ?").count(), 2);
        assert_eq!(binds.len(), 6);

        let deep = CatalogFilterQuery {
            offset: 201,
            ..filter
        };
        let (query, _) = filtered_catalog_list_query(&deep, CatalogRowProjection::Full);
        assert!(!query.contains("UNION ALL"));
    }

    #[test]
    fn sqlite_recent_catalog_limits_each_library_before_loading_details() {
        let query = sqlite_recent_catalog_rows_by_library_query(2, "");

        assert!(!query.contains("LATERAL"));
        assert!(!query.contains("ROW_NUMBER()"));
        assert_eq!(query.matches("LIMIT ?").count(), 6);
        assert_eq!(query.matches("UNION ALL").count(), 3);
    }

    #[tokio::test]
    async fn recommendation_refresh_skips_unchanged_inputs_within_the_idle_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Recommendations", LibraryKind::Movie, false)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('recommendation-skip-item', ?, 'MOVIE', 'Skip', 'skip',
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        database
            .query(
                "UPDATE recommendation_stats_state
                 SET batch_key = batch_key - 1, refreshed_at = 0",
            )
            .execute(database.pool())
            .await?;
        assert!(database.refresh_recommendation_stats_if_needed(7).await?);
        let fingerprint: Option<String> = sqlx::query_scalar(
            "SELECT source_fingerprint FROM recommendation_stats_state WHERE id = 1",
        )
        .fetch_one(database.pool())
        .await?;
        assert!(fingerprint.is_some());

        // Next batch, same inputs: skip the materialization.
        sqlx::query("UPDATE recommendation_stats_state SET batch_key = batch_key - 1")
            .execute(database.pool())
            .await?;
        assert!(!database.refresh_recommendation_stats_if_needed(7).await?);

        // A new item changes the fingerprint and forces a refresh.
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('recommendation-skip-item-2', ?, 'MOVIE', 'Skip 2', 'skip 2',
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE recommendation_stats_state SET batch_key = batch_key - 1")
            .execute(database.pool())
            .await?;
        assert!(database.refresh_recommendation_stats_if_needed(7).await?);
        Ok(())
    }

    #[tokio::test]
    async fn dashboard_stats_reuses_a_recent_cache_entry() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database.reset_query_count();
        let first = database.dashboard_stats().await?;
        assert_eq!(database.query_count(), 1);
        let second = database.dashboard_stats().await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(first, second);
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_queue_tracks_reference_replacements_and_removals()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('collection-sync-movie', ?, 'MOVIE', 'Movie', 'movie', 'ONLINE_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title, sort_order
             ) VALUES ('collection-sync-movie', 'tmdb', 'movie-1', 'tmdb', 'series-1', 'Series', 2020)",
        )
        .execute(database.pool())
        .await?;
        let first_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(first_generation, 1);

        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider = 'imdb', collection_provider_id = 'series-1'
             WHERE item_id = 'collection-sync-movie'",
        )
        .execute(database.pool())
        .await?;
        let queued_keys: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT collection_provider, collection_provider_id, generation
             FROM collection_sync_outbox ORDER BY collection_provider",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            queued_keys,
            vec![
                ("imdb".to_owned(), "series-1".to_owned(), 1),
                ("tmdb".to_owned(), "series-1".to_owned(), 2),
            ]
        );
        assert!(
            !database
                .sync_global_collection("tmdb", "series-1", first_generation)
                .await?
        );
        let latest_tmdb_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(latest_tmdb_generation, 2);

        sqlx::query(
            "DELETE FROM collection_item_references WHERE item_id = 'collection-sync-movie'",
        )
        .execute(database.pool())
        .await?;
        let removed_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'imdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(removed_generation, 2);
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title
             ) VALUES ('collection-sync-movie', 'tmdb', 'movie-1', 'imdb', 'series-1', 'Series')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query("DELETE FROM libraries WHERE id = ?")
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let deleted_library_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'imdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert!(deleted_library_generation >= 4);
        let system_library_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM libraries WHERE id = ? AND system_kind = 'COLLECTIONS'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(system_library_exists, 1);
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_reads_filter_members_and_copies_by_accessible_library()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let visible_library = libraries
            .create_library("Visible Movies", LibraryKind::Movie, false)
            .await?;
        let hidden_library = libraries
            .create_library("Hidden Movies", LibraryKind::Movie, false)
            .await?;
        let empty_library = libraries
            .create_library("Empty Movies", LibraryKind::Movie, false)
            .await?;
        let users = crate::auth::users::UserStore::new(database.clone())?;
        let viewer = users
            .create_user(
                "collection-viewer",
                "Collection Viewer",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(
                &viewer.id.to_string(),
                &visible_library.id.to_string(),
                true,
            )
            .await?;

        for (item_id, library_id, movie_id, collection_id, collection_title, year) in [
            (
                "visible-alpha-one",
                visible_library.id.to_string(),
                "movie-one",
                "series-alpha",
                "Alpha Collection",
                2020,
            ),
            (
                "hidden-alpha-one",
                hidden_library.id.to_string(),
                "movie-one",
                "series-alpha",
                "Alpha Collection",
                2020,
            ),
            (
                "hidden-alpha-two",
                hidden_library.id.to_string(),
                "movie-two",
                "series-alpha",
                "Alpha Collection",
                2021,
            ),
            (
                "visible-beta-one",
                visible_library.id.to_string(),
                "movie-three",
                "series-beta",
                "Beta Collection",
                2022,
            ),
            (
                "visible-beta-two",
                visible_library.id.to_string(),
                "movie-four",
                "series-beta",
                "Beta Collection",
                2023,
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library_id)
            .bind(item_id)
            .bind(item_id.to_lowercase())
            .bind(year)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', ?, ?, ?)",
            )
            .bind(item_id)
            .bind(movie_id)
            .bind(collection_id)
            .bind(collection_title)
            .bind(year)
            .execute(database.pool())
            .await?;
        }
        for job in database.list_pending_global_collection_syncs(10).await? {
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?;
        }
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('visible-alpha-poster', 'visible-alpha-one', 'POSTER', 0, '/visible.jpg'),
                    ('hidden-alpha-poster', 'hidden-alpha-two', 'POSTER', 0, '/hidden.jpg')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, last_played_at)
             VALUES (?, 'visible-alpha-one', 10), (?, 'hidden-alpha-one', 20)",
        )
        .bind(viewer.id.to_string())
        .bind(viewer.id.to_string())
        .execute(database.pool())
        .await?;

        let (first_page, first_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 0, 1)
            .await?;
        assert_eq!(first_total, 2);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &viewer.id.to_string(),
                    false,
                    None,
                    None
                )
                .await?,
            first_total,
            "the count-only query must agree with the paged total"
        );
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].title, "Alpha Collection");
        assert_eq!(first_page[0].member_count, 1);
        assert_eq!(
            first_page[0].poster_item_id.as_deref(),
            Some("visible-alpha-one")
        );
        assert_eq!(
            first_page[0].poster_image_tag.as_deref(),
            Some("visible-alpha-poster")
        );
        let (second_page, second_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 1, 1)
            .await?;
        assert_eq!(second_total, 2);
        assert_eq!(second_page[0].title, "Beta Collection");
        assert_eq!(second_page[0].member_count, 2);

        let (alpha_member_ids, alpha_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &viewer.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(alpha_total, 1);
        assert!(
            database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "visible-alpha-one",
                    None,
                )
                .await?
        );
        assert!(
            !database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "hidden-alpha-one",
                    None,
                )
                .await?
        );
        let sources = database
            .list_global_collection_sources_for_works(
                &alpha_member_ids,
                &viewer.id.to_string(),
                false,
            )
            .await?;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_item_id, "visible-alpha-one");
        assert_eq!(sources[0].library_id, visible_library.id.to_string());
        assert_eq!(
            sources[0].preferred_source_item_id.as_deref(),
            Some("visible-alpha-one")
        );
        assert_eq!(sources[0].preferred_media_source_id, None);
        assert_eq!(
            sources[0].poster_image_tag.as_deref(),
            Some("visible-alpha-poster")
        );

        let isolated_user = users
            .create_user(
                "collection-isolated",
                "Collection Isolated",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(
                &isolated_user.id.to_string(),
                &empty_library.id.to_string(),
                true,
            )
            .await?;
        let (hidden_cards, hidden_total) = database
            .list_global_collection_cards_page(&isolated_user.id.to_string(), false, 0, 10)
            .await?;
        assert!(hidden_cards.is_empty());
        assert_eq!(hidden_total, 0);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &isolated_user.id.to_string(),
                    false,
                    None,
                    None
                )
                .await?,
            0
        );
        let (_, hidden_members_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &isolated_user.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(hidden_members_total, 0);
        let (admin_cards, admin_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), true, 0, 10)
            .await?;
        assert_eq!(admin_total, 2);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &viewer.id.to_string(),
                    true,
                    None,
                    None
                )
                .await?,
            admin_total
        );
        assert_eq!(admin_cards[0].member_count, 2);

        sqlx::query("UPDATE users SET library_access_mode = 'NONE' WHERE id = ?")
            .bind(viewer.id.to_string())
            .execute(database.pool())
            .await?;
        let (none_cards, none_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 0, 10)
            .await?;
        assert!(none_cards.is_empty());
        assert_eq!(none_total, 0);
        let (none_recent_cards, none_recent_total) = database
            .list_recent_global_collection_cards_page(&viewer.id.to_string(), false, 0, 10)
            .await?;
        assert!(none_recent_cards.is_empty());
        assert_eq!(none_recent_total, 0);
        let (_, none_members_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &viewer.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(none_members_total, 0);
        assert!(
            database
                .list_global_collection_sources_for_works(
                    &alpha_member_ids,
                    &viewer.id.to_string(),
                    false,
                )
                .await?
                .is_empty()
        );
        assert!(
            !database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "visible-alpha-one",
                    None,
                )
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_deduplicates_copies_and_retains_stable_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8098".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let first_library = libraries
            .create_library("Movies A", LibraryKind::Movie, false)
            .await?;
        let second_library = libraries
            .create_library("Movies B", LibraryKind::Movie, false)
            .await?;
        let movies = [
            ("copy-a", first_library.id.to_string(), "movie-1", "Movie 1"),
            (
                "movie-b",
                first_library.id.to_string(),
                "movie-2",
                "Movie 2",
            ),
            (
                "copy-a-2",
                second_library.id.to_string(),
                "movie-1",
                "Movie 1 alt",
            ),
            (
                "movie-c",
                second_library.id.to_string(),
                "movie-3",
                "Movie 3",
            ),
        ];
        for (item_id, library_id, movie_id, title) in &movies {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 2020, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'series-1', 'Series One', ?)",
            )
            .bind(item_id)
            .bind(movie_id)
            .bind(match *movie_id {
                "movie-1" => 1_i64,
                "movie-2" => 2_i64,
                _ => 3_i64,
            })
            .execute(database.pool())
            .await?;
        }

        let mut pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected one collection sync job")?;
        let first_database = database.clone();
        let second_database = database.clone();
        let (first_sync, second_sync) = tokio::join!(
            first_database.sync_global_collection(
                &job.collection_provider,
                &job.collection_provider_id,
                job.generation,
            ),
            second_database.sync_global_collection(
                &job.collection_provider,
                &job.collection_provider_id,
                job.generation,
            )
        );
        assert_eq!((first_sync?, second_sync?), (true, false));
        let collection_id: String = sqlx::query_scalar(
            "SELECT id FROM collections
             WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'series-1'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        let original_collection_item_id: String =
            sqlx::query_scalar("SELECT item_id FROM collections WHERE id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        let original_work_ids: Vec<String> = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items ORDER BY movie_provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        let initial_counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_items),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(initial_counts, (3, 3, 4));

        sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
            .bind(second_library.id.to_string())
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected disable sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let disabled_library_counts: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(disabled_library_counts, (2, 2));

        sqlx::query("UPDATE media_items SET removed_at = unixepoch() WHERE id = 'movie-b'")
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected removal sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let hidden_member_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(hidden_member_count, 0);

        sqlx::query("UPDATE libraries SET is_enabled = 1 WHERE id = ?")
            .bind(second_library.id.to_string())
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        let job = pending.pop().ok_or("expected enable sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let restored: (String, String, i64) = sqlx::query_as(
            "SELECT collection.id, collection.item_id,
                    (SELECT COUNT(*) FROM collection_items WHERE collection_id = collection.id)
             FROM collections collection WHERE collection.id = ?",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        let restored_work_ids: Vec<String> = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items ORDER BY movie_provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(restored.0, collection_id);
        assert_eq!(restored.1, original_collection_item_id);
        assert_eq!(restored.2, 2);
        assert_eq!(restored_work_ids, original_work_ids);

        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider_id = 'series-2', collection_title = 'Series Two'
             WHERE item_id = 'movie-c'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query("UPDATE media_items SET removed_at = NULL WHERE id = 'movie-b'")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider_id = 'series-2', collection_title = 'Series Two'
             WHERE item_id = 'movie-b'",
        )
        .execute(database.pool())
        .await?;
        let correction_jobs = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(correction_jobs.len(), 2);
        for job in correction_jobs {
            assert!(
                database
                    .sync_global_collection(
                        &job.collection_provider,
                        &job.collection_provider_id,
                        job.generation,
                    )
                    .await?
            );
        }
        let old_series_members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        let corrected_series_counts: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collections
                  WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'series-2'),
                 (SELECT COUNT(*) FROM collection_items member
                  JOIN collections collection ON collection.id = member.collection_id
                  WHERE collection.library_id = ?
                    AND collection.provider = 'tmdb' AND collection.provider_id = 'series-2')",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(old_series_members, 0);
        assert_eq!(corrected_series_counts, (1, 2));
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_failure_keeps_previous_mapping_and_pending_job()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8099".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        for (item_id, movie_id) in [("movie-a", "a"), ("movie-b", "b")] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(format!("Movie {movie_id}"))
            .bind(format!("movie {movie_id}"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'series-1', 'Series One')",
            )
            .bind(item_id)
            .bind(movie_id)
            .execute(database.pool())
            .await?;
        }
        let initial_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected initial sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &initial_job.collection_provider,
                    &initial_job.collection_provider_id,
                    initial_job.generation,
                )
                .await?
        );
        let collection_id: String = sqlx::query_scalar(
            "SELECT id FROM collections WHERE provider = 'tmdb' AND provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE collection_item_references SET sort_order = 8 WHERE item_id = 'movie-a'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER fail_global_collection_member_insert
             BEFORE INSERT ON collection_items
             BEGIN
                 SELECT RAISE(ABORT, 'injected collection sync failure');
             END",
        )
        .execute(database.pool())
        .await?;
        let failed_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected retryable sync job")?;
        let result = database
            .sync_global_collection(
                &failed_job.collection_provider,
                &failed_job.collection_provider_id,
                failed_job.generation,
            )
            .await;
        assert!(result.is_err());
        let preserved_counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_items),
                 (SELECT COUNT(*) FROM collection_sync_outbox)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(preserved_counts, (2, 2, 1));

        sqlx::query("DROP TRIGGER fail_global_collection_member_insert")
            .execute(database.pool())
            .await?;
        let retry_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected sync job to remain pending")?;
        assert!(
            database
                .sync_global_collection(
                    &retry_job.collection_provider,
                    &retry_job.collection_provider_id,
                    retry_job.generation,
                )
                .await?
        );
        let retry_result: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_sync_outbox)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(retry_result, (2, 0));
        Ok(())
    }

    #[tokio::test]
    async fn admin_web_session_page_is_bounded_and_filters_inactive_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::setup::SetupService, config::Config};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup
            .complete("Session Admin", "Session Admin", "admin password")
            .await?;
        let current_token_hash = vec![100_u8; 32];

        for index in 0..101 {
            let token_hash = vec![index as u8; 32];
            database
                .create_web_session(
                    &format!("session-{index:03}"),
                    &user.id.to_string(),
                    &token_hash,
                    &[0_u8; 32],
                    3600,
                )
                .await?;
        }

        let (first_page, total_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &current_token_hash, 500, 0)
            .await?;
        assert_eq!(first_page.len(), 100);
        assert_eq!(total_count, 101);
        assert_eq!(first_page[0].id, "session-100");
        assert!(first_page[0].is_current);

        let (second_page, second_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &[], 500, 100)
            .await?;
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0].id, "session-000");
        assert_eq!(second_count, 101);

        sqlx::query("UPDATE web_sessions SET revoked_at = unixepoch() WHERE id = 'session-100'")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "UPDATE web_sessions SET expires_at = unixepoch() - 1 WHERE id = 'session-099'",
        )
        .execute(database.pool())
        .await?;
        let (active_sessions, active_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &[], 100, 0)
            .await?;
        assert_eq!(active_count, 99);
        assert_eq!(active_sessions.len(), 99);
        assert!(
            active_sessions
                .iter()
                .all(|session| session.id != "session-100" && session.id != "session-099")
        );
        Ok(())
    }

    #[tokio::test]
    async fn admin_current_web_session_guard_checks_full_identity_and_activity()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::setup::SetupService, config::Config};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup
            .complete("Session Admin", "Session Admin", "admin password")
            .await?;
        let user_id = user.id.to_string();
        let session_id = "active-session";
        let token_hash = vec![7_u8; 32];
        database
            .create_web_session(session_id, &user_id, &token_hash, &[0_u8; 32], 3600)
            .await?;

        assert!(
            database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token("other-user", session_id, &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token(&user_id, "other-session", &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &[8_u8; 32])
                .await?
        );

        sqlx::query("UPDATE web_sessions SET expires_at = unixepoch() - 1 WHERE id = ?")
            .bind(session_id)
            .execute(database.pool())
            .await?;
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        sqlx::query(
            "UPDATE web_sessions SET expires_at = unixepoch() + 3600, revoked_at = unixepoch()
             WHERE id = ?",
        )
        .bind(session_id)
        .execute(database.pool())
        .await?;
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_decodes_the_resume_projection_with_series_name()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::auth::users::UserStore;
        use crate::storage::{ResumeItemsQuery, test_database};

        let (_temp, database) = test_database().await?;
        let user_id = UserStore::new(database.clone())?
            .create_initial_admin("Resume", "Resume", "admin password")
            .await?
            .id
            .to_string();
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('resume-lib', 'Resume', 'SERIES')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES
                 ('resume-series', 'resume-lib', 'SERIES', 'Resume Series', 'Resume Series',
                  NULL, 'LOCAL_CONFIRMED', 1),
                 ('resume-episode', 'resume-lib', 'EPISODE', 'Resume Episode', 'Resume Episode',
                  2000000000, 'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE media_items SET series_id = 'resume-series' WHERE id = 'resume-episode'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, is_played, position_ticks, last_played_at)
             VALUES (?, 'resume-episode', 0, 1000000000, 1)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;

        let library_ids = vec!["resume-lib".to_owned()];
        let (rows, total) = database
            .list_resume_items_with_total(
                &ResumeItemsQuery {
                    user_id: &user_id,
                    library_ids: &library_ids,
                    item_types: &["EPISODE"],
                    content_restrictions: None,
                    played_percent: 90,
                    minimum_ticks: 0,
                    offset: 0,
                    limit: 10,
                },
                true,
            )
            .await?;

        // `series_name` and `resume_total` only exist in this projection; both must decode.
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].item_id, "resume-episode");
        assert_eq!(rows[0].series_id.as_deref(), Some("resume-series"));
        assert_eq!(rows[0].series_name.as_deref(), Some("Resume Series"));
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_leaves_the_optional_columns_empty_for_the_list_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('list-lib', 'List', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, added_at,
                 identification_status, has_available_source
             ) VALUES ('list-movie', 'list-lib', 'MOVIE', 'List Movie', 'list movie', 1,
                       'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;

        // The list projection does not select `series_name` or `resume_total`, so decoding must
        // still succeed and report them as absent instead of failing the request.
        let rows = database.find_catalog_rows("list-movie").await?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].item_id, "list-movie");
        assert_eq!(rows[0].title, "List Movie");
        assert_eq!(rows[0].series_name, None);
        assert_eq!(rows[0].source_id, None);
        Ok(())
    }

    /// Seeds one STRM item that resolves to `<root>/Movie.strm`.
    async fn seed_media_source_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('path-lib', 'Path', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES ('path-movie', 'path-lib', 'MOVIE', 'Path Movie', 'path movie',
                       'LOCAL_CONFIRMED', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('path-root', 'path-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('path-entry', 'path-root', 'Movie.strm', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default,
                 probe_status
             ) VALUES ('path-source', 'path-movie', 'STRM_URL', 'path-entry',
                       'https://example.invalid/movie', 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn media_source_path_row_decodes_the_library_page_and_the_strm_lookup()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;

        let page = database
            .list_media_sources_for_library_page("path-lib", 10, 0)
            .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].source_id, "path-source");
        assert_eq!(page[0].item_id, "path-movie");
        assert_eq!(page[0].probe_status, "READY");
        assert_eq!(page[0].root_path, "/media");
        assert_eq!(page[0].relative_path, "Movie.strm");

        let by_path = database
            .find_strm_source_by_absolute_path("/media/Movie.strm")
            .await?;
        assert_eq!(
            by_path.map(|path| path.source_id),
            Some("path-source".to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn writeback_rows_decode_the_source_and_tolerate_an_item_without_one()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES ('path-movie-no-source', 'path-lib', 'MOVIE', 'No Source', 'no source',
                       'LOCAL_CONFIRMED', 1, 2)",
        )
        .execute(database.pool())
        .await?;

        let contexts = database
            .list_media_item_writeback_contexts_by_ids(&[
                "path-movie".to_owned(),
                "path-movie-no-source".to_owned(),
            ])
            .await?;
        let with_source = contexts.get("path-movie").expect("source item context");
        assert_eq!(with_source.item_type, "MOVIE");
        let source = with_source.source.as_ref().expect("writeback source");
        assert_eq!(source.source_id, "path-source");
        assert_eq!(source.item_id, "path-movie");
        assert_eq!(source.relative_path, "Movie.strm");
        let without_source = contexts
            .get("path-movie-no-source")
            .expect("sourceless item context");
        assert!(without_source.source.is_none());

        let (item_type, season_number, sort_title, added_at, source, _library_strategy) = database
            .find_movie_nfo_writeback_context("path-movie")
            .await?
            .expect("movie NFO context");
        assert_eq!(item_type, "MOVIE");
        assert_eq!(season_number, None);
        assert_eq!(sort_title.as_deref(), Some("path movie"));
        assert_eq!(added_at, Some(1));
        assert_eq!(
            source.map(|source| (source.source_id, source.relative_path)),
            Some(("path-source".to_owned(), "Movie.strm".to_owned()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn danmaku_rows_decode_the_item_and_series_titles()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('dmg-lib', 'Dmg', 'SERIES')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, series_id, season_number,
                 episode_number, identification_status, has_available_source
             ) VALUES
                 ('dmg-series', 'dmg-lib', 'SERIES', 'Show', 'Show', NULL, NULL, NULL,
                  'LOCAL_CONFIRMED', 1),
                 ('dmg-episode', 'dmg-lib', 'EPISODE', 'Episode', 'Episode', 'dmg-series', 1, 2,
                  'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('dmg-root', 'dmg-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('dmg-entry', 'dmg-root', 'Show/E02.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
             ) VALUES ('dmg-source', 'dmg-episode', 'LOCAL_FILE', 'dmg-entry', 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO danmaku_tracks (
                 id, media_source_id, relative_path, format, status
             ) VALUES ('dmg-track', 'dmg-source', 'Show/E02.xml', 'XML', 'READY')",
        )
        .execute(database.pool())
        .await?;

        let source = database
            .find_danmaku_source_for_item("dmg-episode", None)
            .await?
            .expect("danmaku source");
        assert_eq!(source.source_id, "dmg-source");
        assert_eq!(source.root_path, "/media");
        assert_eq!(source.relative_path, "Show/E02.mkv");
        assert_eq!(source.item_type.as_deref(), Some("EPISODE"));
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.episode_number, Some(2));
        assert_eq!(source.title.as_deref(), Some("Episode"));
        assert_eq!(source.series_title.as_deref(), Some("Show"));

        let registered = database
            .find_registered_danmaku_source_for_item("dmg-episode", Some("dmg-source"))
            .await?
            .expect("registered danmaku source");
        assert_eq!(registered.source_id, "dmg-source");

        sqlx::query(
            "INSERT INTO danmaku_match_jobs (id, library_id, status, concurrency)
             VALUES ('dmg-job', 'dmg-lib', 'PENDING', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO danmaku_match_job_items (id, job_id, media_source_id, status)
             VALUES ('dmg-job:dmg-source', 'dmg-job', 'dmg-source', 'PENDING')",
        )
        .execute(database.pool())
        .await?;

        let items = database
            .list_pending_danmaku_match_items("dmg-job", 10)
            .await?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "dmg-job:dmg-source");
        assert_eq!(items[0].media_source_id, "dmg-source");
        assert_eq!(items[0].root_path.as_deref(), Some("/media"));
        assert_eq!(items[0].relative_path.as_deref(), Some("Show/E02.mkv"));
        assert_eq!(items[0].series_title.as_deref(), Some("Show"));
        assert_eq!(items[0].episode_number, Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn strm_and_thumbnail_rows_decode_their_pages() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, scraper_id, media_strategy_json)
             VALUES ('flag-lib', 'Flag', 'MOVIE', 'tmdb', '{\"poster\":true}')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, poster_fallback_required,
                 identification_status, has_available_source
             ) VALUES ('flag-movie', 'flag-lib', 'MOVIE', 'Flag Movie', 'flag movie', 1,
                       'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('flag-root', 'flag-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES
                 ('flag-strm-entry', 'flag-root', 'Movie.strm', 'FILE', 1, 1, 'g1', 0),
                 ('flag-local-entry', 'flag-root', 'Movie.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default,
                 probe_status, content_sha1, size
             ) VALUES
                 ('flag-strm-source', 'flag-movie', 'STRM_URL', 'flag-strm-entry',
                  'https://example.invalid/movie', 1, 'NOT_CONFIGURED',
                  'a94a8fe5ccb19ba61c4c0873d391e987982fbbd3', 1073741824),
                 ('flag-local-source', 'flag-movie', 'LOCAL_FILE', 'flag-local-entry',
                  NULL, 0, 'READY', NULL, NULL)",
        )
        .execute(database.pool())
        .await?;

        let strm = database
            .list_strm_media_sources_for_library_page("flag-lib", None, 10)
            .await?;
        assert_eq!(strm.len(), 1);
        assert_eq!(strm[0].source_id, "flag-strm-source");
        assert_eq!(strm[0].item_id, "flag-movie");
        assert!(strm[0].poster_fallback_required);
        assert!(!strm[0].has_media_info);
        assert!(!strm[0].has_strm_thumbnail);
        assert_eq!(
            strm[0].external_url.as_deref(),
            Some("https://example.invalid/movie")
        );
        assert_eq!(
            strm[0].content_sha1.as_deref(),
            Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
        );
        assert_eq!(strm[0].source_size, Some(1_073_741_824));
        assert_eq!(strm[0].root_path, "/media");
        assert_eq!(strm[0].relative_path, "Movie.strm");
        assert_eq!(strm[0].thumbnail_path, None);

        let one = database
            .find_strm_media_source_for_library("flag-lib", "flag-strm-source")
            .await?
            .expect("STRM source");
        assert_eq!(one.source_id, "flag-strm-source");
        assert!(one.poster_fallback_required);
        assert_eq!(
            one.content_sha1.as_deref(),
            Some("a94a8fe5ccb19ba61c4c0873d391e987982fbbd3")
        );
        assert_eq!(one.source_size, Some(1_073_741_824));

        let thumbnails = database
            .list_local_thumbnail_sources_for_library_page("flag-lib", 10, 0)
            .await?;
        assert_eq!(thumbnails.len(), 1);
        assert_eq!(thumbnails[0].item_id, "flag-movie");
        assert_eq!(thumbnails[0].item_type, "MOVIE");
        assert_eq!(thumbnails[0].root_path, "/media");
        assert_eq!(thumbnails[0].relative_path, "Movie.mkv");
        assert_eq!(
            thumbnails[0].library_media_strategy_json.as_deref(),
            Some("{\"poster\":true}")
        );
        assert_eq!(thumbnails[0].scraper_id.as_deref(), Some("tmdb"));

        let counts = database
            .list_strm_media_source_counts_for_libraries(&["flag-lib".to_owned()])
            .await?;
        assert_eq!(counts.get("flag-lib"), Some(&1));
        Ok(())
    }

    #[tokio::test]
    async fn download_playback_and_kind_rows_decode_the_same_source()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;

        let playback = database
            .find_authorized_playback_source("path-movie", None, "admin", true)
            .await?
            .expect("playback source");
        assert_eq!(playback.source_id, "path-source");
        assert_eq!(playback.source_kind, "STRM_URL");
        assert_eq!(playback.container, None);
        assert_eq!(
            playback.external_url.as_deref(),
            Some("https://example.invalid/movie")
        );
        assert_eq!(playback.root_path, "/media");
        assert_eq!(playback.relative_path, "Movie.strm");

        let download = database
            .find_download_source("path-movie")
            .await?
            .expect("download source");
        assert_eq!(download.source_kind, "STRM_URL");
        assert_eq!(download.root_path, "/media");
        assert_eq!(download.relative_path, "Movie.strm");

        let by_id = database
            .find_download_source_by_id("path-movie", "path-source")
            .await?
            .expect("download source by id");
        assert_eq!(by_id.source_kind, "STRM_URL");
        assert_eq!(by_id.relative_path, "Movie.strm");

        let kind = database
            .find_media_item_kind("path-movie")
            .await?
            .expect("item kind");
        assert_eq!(kind.item_type, "MOVIE");
        assert_eq!(kind.season_number, None);
        Ok(())
    }

    /// Playback reads the video height from the stored stream details so a resolution ceiling can be
    /// honoured without running ffprobe inside a user request.
    #[tokio::test]
    async fn playback_and_stats_read_the_probed_video_height()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;
        sqlx::query(
            "INSERT INTO media_streams (
                 id, media_source_id, stream_index, stream_type, codec, details_json
             ) VALUES
                 ('path-audio', 'path-source', 1, 'AUDIO', 'aac',
                  '{\"Height\":100,\"Width\":50}'),
                 ('path-video', 'path-source', 0, 'VIDEO', 'hevc',
                  '{\"Height\":2160,\"Width\":3840}')",
        )
        .execute(database.pool())
        .await?;

        let playback = database
            .find_authorized_playback_source("path-movie", None, "admin", true)
            .await?
            .expect("playback source");
        assert_eq!(
            playback.video_height,
            Some(2160),
            "the first video stream's height comes from details_json"
        );
        let dimensions = database
            .find_media_source_video_dimensions("path-source")
            .await?
            .expect("probed dimensions");
        assert_eq!(dimensions.width, Some(3840));
        assert_eq!(dimensions.height, Some(2160));
        assert_eq!(
            database
                .find_media_source_video_dimensions("unknown-source")
                .await?,
            None
        );

        // NFO sidecars and older rows store the dimension as a string; that still counts.
        sqlx::query(
            "UPDATE media_streams SET details_json = '{\"Height\":\"1080\",\"Width\":\"1920\"}'
             WHERE id = 'path-video'",
        )
        .execute(database.pool())
        .await?;
        assert_eq!(
            database
                .find_media_source_video_dimensions("path-source")
                .await?,
            Some(crate::storage::StoredVideoDimensions {
                width: Some(1920),
                height: Some(1080),
            })
        );
        assert_eq!(
            database
                .find_authorized_playback_source("path-movie", None, "admin", true)
                .await?
                .expect("playback source")
                .video_height,
            Some(1080)
        );

        // A source without a probed video stream reports no height instead of guessing one.
        sqlx::query("DELETE FROM media_streams WHERE media_source_id = 'path-source'")
            .execute(database.pool())
            .await?;
        assert_eq!(
            database
                .find_authorized_playback_source("path-movie", None, "admin", true)
                .await?
                .expect("playback source")
                .video_height,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;
        use sqlx::FromRow;

        let (_temp, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = super::CatalogListRow::from_row(&row)
            .expect_err("a projection without the catalog columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }

    async fn insert_similar_movie(
        database: &Database,
        id: &str,
        title: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, identification_status,
              has_available_source)
             VALUES (?, 'sim-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    async fn insert_similar_genre(
        database: &Database,
        id: &str,
        genre: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES (?, 'GENRE', ?, ?)",
        )
        .bind(id)
        .bind(genre)
        .bind(genre)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    fn similar_filter<'a>(
        library_ids: &'a [String],
        item_types: &'a [String],
    ) -> CatalogFilterQuery<'a> {
        CatalogFilterQuery {
            library_ids,
            user_id: "sim-user",
            item_types,
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::Name,
            descending: false,
            offset: 0,
            limit: 5,
            include_total: true,
        }
    }

    #[tokio::test]
    async fn similar_catalog_query_caps_the_candidate_pool_and_stays_stable()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sim-lib', 'Similar', 'MOVIE')")
            .execute(database.pool())
            .await?;
        let per_genre = super::SIMILAR_CATALOG_CANDIDATES_PER_GENRE;
        // The two-genre item sorts first by id, so it opens both genre pools.
        insert_similar_movie(&database, "sim-a-two", "A Two Genres").await?;
        insert_similar_genre(&database, "sim-a-two", "alpha").await?;
        insert_similar_genre(&database, "sim-a-two", "zeta").await?;
        insert_similar_movie(&database, "sim-source", "Source").await?;
        insert_similar_genre(&database, "sim-source", "alpha").await?;
        insert_similar_genre(&database, "sim-source", "zeta").await?;
        // An invisible item that sorts before every visible bulk item. If the ACL ran after the
        // per-genre LIMIT, it would consume one of the 200 slots and the pool would shrink.
        insert_similar_movie(&database, "sim-bulk-0000", "Bulk 0000").await?;
        insert_similar_genre(&database, "sim-bulk-0000", "alpha").await?;
        database
            .query("UPDATE media_items SET has_available_source = 0 WHERE id = 'sim-bulk-0000'")
            .execute(database.pool())
            .await?;
        // More than K items per genre, all sorting after sim-a-two.
        for index in 1..=(per_genre + 50) {
            let id = format!("sim-bulk-{index:04}");
            insert_similar_movie(&database, &id, &format!("Bulk {index:04}")).await?;
            insert_similar_genre(&database, &id, "alpha").await?;
        }
        for index in 1..=(per_genre + 50) {
            let id = format!("sim-zeta-{index:04}");
            insert_similar_movie(&database, &id, &format!("Zeta {index:04}")).await?;
            insert_similar_genre(&database, &id, "zeta").await?;
        }

        let library_ids = vec!["sim-lib".to_owned()];
        let item_types = vec!["MOVIE".to_owned()];
        let filter = similar_filter(&library_ids, &item_types);
        let (rows, total) = database
            .list_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert_eq!(rows.len(), 5, "the page obeys Limit");
        assert_eq!(rows[0].item_id, "sim-a-two", "two shared genres rank first");
        assert_eq!(rows[1].item_id, "sim-bulk-0001");
        // The pool is one shared item plus K-1 distinct items per genre; the item beyond each
        // per-genre slice never enters the pool.
        assert_eq!(total, per_genre * 2 - 1);
        assert!(total <= per_genre * 2, "total stays inside the pool bound");

        let wide_filter = CatalogFilterQuery {
            limit: 1_000,
            ..similar_filter(&library_ids, &item_types)
        };
        let (all_rows, all_total) = database
            .list_similar_catalog_rows(&wide_filter, "sim-source")
            .await?;
        assert_eq!(all_total, total);
        assert_eq!(all_rows.len() as i64, total);
        let ids = all_rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"sim-bulk-0199"));
        assert!(!ids.contains(&"sim-bulk-0200"));
        assert!(
            !ids.contains(&"sim-bulk-0000"),
            "an invisible item must not take a candidate slot"
        );
        assert!(!ids.contains(&"sim-bulk-0250"));
        assert!(ids.contains(&"sim-zeta-0199"));
        assert!(!ids.contains(&"sim-zeta-0200"));

        // The same request over the same database state returns the same page and total.
        let (stable_rows, stable_total) = database
            .list_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert_eq!(stable_total, total);
        assert_eq!(
            stable_rows
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );

        // Each genre branch reads the facet index in item-id order: no candidate sort, no
        // media_items scan. The aggregate only sees the bounded union.
        let branch_plan = database
            .explain_similar_candidate_branch(&filter, "sim-source", "alpha")
            .await?;
        assert!(
            branch_plan
                .iter()
                .any(|line| line.contains("idx_media_item_facets_lookup")),
            "the genre branch must use the facet index: {branch_plan:?}"
        );
        assert!(
            !branch_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "the genre branch must read the index in order, not sort the genre: {branch_plan:?}"
        );
        assert!(
            !branch_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the genre branch must not scan media_items: {branch_plan:?}"
        );
        let source_plan = database.explain_similar_source_genres("sim-source").await?;
        assert!(
            !source_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE")),
            "the capped source-genre lookup must not sort: {source_plan:?}"
        );
        let (list_plan, count_plan) = database
            .explain_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert!(
            !list_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the page must not scan media_items: {list_plan:?}"
        );
        assert!(
            !count_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the total must not scan media_items: {count_plan:?}"
        );
        let (source_sql, _) = super::similar_catalog_source_genres_query("sim-source");
        assert!(source_sql.contains("LIMIT 10"));
        let (branch_sql, _) = super::similar_catalog_branch_query(&filter, "sim-source", "alpha");
        assert!(branch_sql.contains("LIMIT 200"));
        assert!(branch_sql.contains("ORDER BY facet.item_id"));

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn similar_catalog_query_caps_the_source_genre_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sim-lib', 'Similar', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_similar_movie(&database, "sim-genre-source", "Source").await?;
        for index in 0..12 {
            insert_similar_genre(&database, "sim-genre-source", &format!("g{index:02}")).await?;
        }
        // Shares only the twelfth genre, which is outside the first ten by name_key.
        insert_similar_movie(&database, "sim-last-genre", "Only Twelfth").await?;
        insert_similar_genre(&database, "sim-last-genre", "g11").await?;
        // Shares the first and the twelfth; only the first is inside the capped genre list.
        insert_similar_movie(&database, "sim-first-last", "First And Last").await?;
        insert_similar_genre(&database, "sim-first-last", "g00").await?;
        insert_similar_genre(&database, "sim-first-last", "g11").await?;

        let library_ids = vec!["sim-lib".to_owned()];
        let item_types = vec!["MOVIE".to_owned()];
        let filter = similar_filter(&library_ids, &item_types);
        let (rows, total) = database
            .list_similar_catalog_rows(&filter, "sim-genre-source")
            .await?;
        assert_eq!(total, 1, "only genres inside the cap feed the pool");
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["sim-first-last"]
        );
        assert!(!rows.iter().any(|row| row.item_id == "sim-last-genre"));

        let (stable_rows, stable_total) = database
            .list_similar_catalog_rows(&filter, "sim-genre-source")
            .await?;
        assert_eq!(stable_total, total);
        assert_eq!(
            stable_rows
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );

        database.close().await;
        Ok(())
    }

    async fn insert_tag_movie(
        database: &Database,
        id: &str,
        library_id: &str,
        title: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, identification_status,
              has_available_source)
             VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    async fn insert_item_facet(
        database: &Database,
        item_id: &str,
        kind: &str,
        name_key: &str,
        name: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES (?, ?, ?, ?)",
        )
        .bind(item_id)
        .bind(kind)
        .bind(name_key)
        .bind(name)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    /// The filter the tag list service builds: no item-type narrowing, so the shared visibility
    /// predicate only drops folders on top of the library scope and the content restrictions.
    fn tag_facet_filter<'a>(library_ids: &'a [String]) -> CatalogFilterQuery<'a> {
        CatalogFilterQuery {
            library_ids,
            user_id: "tag-user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::Name,
            descending: false,
            offset: 0,
            limit: 50,
            include_total: true,
        }
    }

    #[tokio::test]
    async fn tag_facet_list_reads_only_tag_rows_and_counts_visible_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::StoredMediaFacet;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-a", "tag-lib", "A").await?;
        insert_tag_movie(&database, "tag-b", "tag-lib", "B").await?;
        // GENRE and STUDIO values share the projection and must never appear in the tag list.
        insert_item_facet(&database, "tag-a", "TAG", "space", "Space").await?;
        insert_item_facet(&database, "tag-b", "TAG", "space", "Space").await?;
        insert_item_facet(&database, "tag-b", "TAG", "noir", "Noir").await?;
        insert_item_facet(&database, "tag-a", "GENRE", "drama", "Drama").await?;
        insert_item_facet(&database, "tag-b", "GENRE", "horror", "Horror").await?;
        insert_item_facet(&database, "tag-a", "STUDIO", "a24", "A24").await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;

        assert_eq!(total, 2);
        assert_eq!(
            tags,
            vec![
                StoredMediaFacet {
                    name_key: "noir".to_owned(),
                    name: "Noir".to_owned(),
                    item_count: 1,
                },
                StoredMediaFacet {
                    name_key: "space".to_owned(),
                    name: "Space".to_owned(),
                    item_count: 2,
                },
            ],
            "one row per tag name, ordered by name_key, GENRE/STUDIO excluded"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_keeps_the_byte_order_smallest_spelling_of_a_shared_name_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        // Two spellings per case-insensitive name, projected in opposite orders. The display name
        // is the byte-order smallest spelling (upper case sorts before lower case), so it is
        // "Sci-Fi"/"Noir" whichever row was written first: neither `MIN(rowid)` nor
        // "first row wins" would answer both of these correctly.
        insert_tag_movie(&database, "tag-first", "tag-lib", "First").await?;
        insert_tag_movie(&database, "tag-second", "tag-lib", "Second").await?;
        insert_tag_movie(&database, "tag-third", "tag-lib", "Third").await?;
        insert_tag_movie(&database, "tag-fourth", "tag-lib", "Fourth").await?;
        insert_item_facet(&database, "tag-first", "TAG", "sci-fi", "sci-fi").await?;
        insert_item_facet(&database, "tag-second", "TAG", "sci-fi", "Sci-Fi").await?;
        insert_item_facet(&database, "tag-third", "TAG", "noir", "Noir").await?;
        insert_item_facet(&database, "tag-fourth", "TAG", "noir", "noir").await?;
        // A locale-aware comparison sorts the lower-case spelling first; only an explicit byte
        // order keeps "Été", which is why the collation is spelled out in the query.
        insert_tag_movie(&database, "tag-fifth", "tag-lib", "Fifth").await?;
        insert_tag_movie(&database, "tag-sixth", "tag-lib", "Sixth").await?;
        insert_item_facet(&database, "tag-fifth", "TAG", "été", "été").await?;
        insert_item_facet(&database, "tag-sixth", "TAG", "été", "Été").await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;

        assert_eq!(total, 3, "one case-insensitive name is one entry");
        assert_eq!(
            tags,
            vec![
                crate::storage::StoredMediaFacet {
                    name_key: "noir".to_owned(),
                    name: "Noir".to_owned(),
                    item_count: 2,
                },
                crate::storage::StoredMediaFacet {
                    name_key: "sci-fi".to_owned(),
                    name: "Sci-Fi".to_owned(),
                    item_count: 2,
                },
                crate::storage::StoredMediaFacet {
                    name_key: "été".to_owned(),
                    name: "Été".to_owned(),
                    item_count: 2,
                },
            ],
            "the byte-order smallest spelling wins, independent of insertion order"
        );

        // Deleting and re-projecting the first row must not rename the tag: the rule ignores
        // storage order entirely.
        database
            .query("DELETE FROM media_items WHERE id = 'tag-first'")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items
                 (id, library_id, item_type, title, sort_title, identification_status,
                  has_available_source)
                 VALUES ('tag-first', 'tag-lib', 'MOVIE', 'First', 'first', 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        insert_item_facet(&database, "tag-first", "TAG", "sci-fi", "sci-fi").await?;
        let (reprojected, reprojected_total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;
        assert_eq!(reprojected_total, 3);
        assert_eq!(reprojected, tags);
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_skips_items_outside_the_library_scope_and_removed_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('tag-lib', 'Tags', 'MOVIE'),
                     ('tag-other-lib', 'Other', 'MOVIE')",
            )
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-visible", "tag-lib", "Visible").await?;
        insert_tag_movie(&database, "tag-elsewhere", "tag-other-lib", "Elsewhere").await?;
        insert_tag_movie(&database, "tag-removed", "tag-lib", "Removed").await?;
        insert_item_facet(&database, "tag-visible", "TAG", "seen", "Seen").await?;
        insert_item_facet(&database, "tag-elsewhere", "TAG", "hidden", "Hidden").await?;
        insert_item_facet(&database, "tag-removed", "TAG", "gone", "Gone").await?;
        database
            .query("UPDATE media_items SET removed_at = unixepoch() WHERE id = 'tag-removed'")
            .execute(database.pool())
            .await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;
        assert_eq!(total, 1);
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Seen");
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_pages_by_name_key_and_reports_the_whole_total()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-paged", "tag-lib", "Paged").await?;
        for index in 0..30 {
            insert_item_facet(
                &database,
                "tag-paged",
                "TAG",
                &format!("tag-{index:02}"),
                &format!("Tag {index:02}"),
            )
            .await?;
        }

        let library_ids = vec!["tag-lib".to_owned()];
        let (first_page, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 10)
            .await?;
        assert_eq!(
            total, 30,
            "the total counts every distinct tag, not the page"
        );
        assert_eq!(first_page.len(), 10);
        assert_eq!(first_page[0].name_key, "tag-00");
        assert_eq!(first_page[9].name_key, "tag-09");

        let (last_page, last_total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 25, 10)
            .await?;
        assert_eq!(last_total, 30);
        assert_eq!(last_page.len(), 5);
        assert_eq!(last_page[4].name_key, "tag-29");

        let (stable_page, _) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 10)
            .await?;
        assert_eq!(
            stable_page, first_page,
            "the same request returns the same page"
        );
        Ok(())
    }
}

/// Decoding tests for the thumbnail retry queue and the local thumbnail source projection.
#[cfg(test)]
mod thumbnail_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn thumbnail_retry_and_source_rows_decode_their_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, scraper_id, media_strategy_json)
                 VALUES ('thumb-lib', 'Thumb', 'MOVIE', 'scraper-a', '{\"preferLocal\":true}');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('thumb-root', 'thumb-lib', '/thumb', '/thumb', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES ('thumb-file', 'thumb-root', 'Movies/movie.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (
                     'thumb-item', 'thumb-lib', 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED', 1
                 );
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES ('thumb-source', 'thumb-item', 'LOCAL_FILE', 'thumb-file', 1)",
            )
            .execute(database.pool())
            .await?;

        let source = database
            .find_local_thumbnail_source("thumb-item")
            .await?
            .expect("local thumbnail source");
        assert_eq!(source.item_id, "thumb-item");
        assert_eq!(source.item_type, "MOVIE");
        assert_eq!(source.root_path, "/thumb");
        assert_eq!(source.relative_path, "Movies/movie.mkv");
        assert_eq!(
            source.library_media_strategy_json.as_deref(),
            Some("{\"preferLocal\":true}")
        );
        assert_eq!(source.scraper_id.as_deref(), Some("scraper-a"));
        assert!(
            database
                .find_local_thumbnail_source("missing")
                .await?
                .is_none()
        );

        assert!(
            database
                .ensure_thumbnail_scraper_retry("thumb-item", 100, 200)
                .await?
        );
        let retry = database
            .find_thumbnail_scraper_retry("thumb-item")
            .await?
            .expect("retry row");
        assert_eq!(retry.status, "PENDING");
        assert_eq!(retry.attempt_count, 1);
        assert_eq!(retry.first_attempt_at, 100);
        assert_eq!(retry.next_retry_at, Some(200));

        let claimed = database
            .claim_due_thumbnail_scraper_retries(200, 300, 10)
            .await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].item_id, "thumb-item");
        assert_eq!(claimed[0].status, "RUNNING");
        assert_eq!(claimed[0].attempt_count, 1);
        assert_eq!(claimed[0].first_attempt_at, 100);
        assert_eq!(claimed[0].next_retry_at, Some(200));
        Ok(())
    }

    #[tokio::test]
    async fn thumbnail_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            ThumbnailScraperRetryRow::from_row(&row).expect_err("retry columns must not decode"),
            StoredThumbnailSource::from_row(&row)
                .expect_err("thumbnail source columns must decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the catalog count projections and the dashboard counters.
#[cfg(test)]
mod catalog_count_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn catalog_count_and_dashboard_rows_decode_their_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, is_enabled)
                 VALUES ('count-lib', 'Count', 'MOVIE', 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('count-movie', 'count-lib', 'MOVIE', 'Movie', 'movie',
                      'LOCAL_CONFIRMED', 1),
                     ('count-series', 'count-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('count-episode', 'count-lib', 'EPISODE', 'Episode', 'episode',
                      'LOCAL_CONFIRMED', 1),
                     ('count-box-set', 'count-lib', 'BOX_SET', 'Box set', 'box set',
                      'LOCAL_CONFIRMED', 1),
                     ('count-folder', 'count-lib', 'FOLDER', 'Folder', 'folder',
                      'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .insert_user("count-user", "count", "Count", "hash", true, false)
            .await?;

        let root_counts = database
            .count_catalog_root_items_by_library(&["count-lib".to_owned()])
            .await?;
        let counts = root_counts.get("count-lib").expect("root counts");
        assert_eq!(counts.movie_count, 1);
        assert_eq!(counts.series_count, 1);
        assert_eq!(counts.item_count, 2);
        assert_eq!(counts.episode_count, 0);

        let item_counts = database
            .count_catalog_item_types(&["count-lib".to_owned()], "count-user", None, None)
            .await?;
        assert_eq!(item_counts.movie_count, 1);
        assert_eq!(item_counts.series_count, 1);
        assert_eq!(item_counts.episode_count, 1);
        assert_eq!(item_counts.box_set_count, 1);
        assert_eq!(item_counts.item_count, 4);

        let stats = database.dashboard_stats().await?;
        assert_eq!(stats.movie_count, 1);
        assert_eq!(stats.series_count, 1);
        assert_eq!(stats.user_count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn catalog_count_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            LibraryCatalogCountRow::from_row(&row).expect_err("count columns must not decode"),
            CatalogItemTypeCountRow::from_row(&row)
                .expect_err("item count columns must not decode"),
            DashboardStats::from_row(&row).expect_err("dashboard columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the two chapter projections of `list_media_chapters_by_source_ids`.
#[cfg(test)]
mod media_chapter_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn chapter_rows_decode_detected_markers_and_probed_chapters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, chapter_source_id)
                 VALUES ('chapter-lib', 'Chapters', 'SERIES', 'plugin-a');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (
                     'chapter-episode', 'chapter-lib', 'EPISODE', 'Episode', 'episode',
                     'LOCAL_CONFIRMED', 1
                 );
                 INSERT INTO media_sources (
                     id, item_id, source_kind, duration_ticks, is_default
                 ) VALUES (
                     'chapter-source', 'chapter-episode', 'LOCAL_FILE', 36000000000, 1
                 );
                 INSERT INTO media_chapters (
                     id, media_source_id, start_position_ticks, name, marker_type,
                     chapter_index, provider_id, confidence
                 ) VALUES
                     ('chapter-intro', 'chapter-source', 100, 'Opening', 'INTRO_START',
                      0, 'plugin-a', 1.0),
                     ('chapter-credits', 'chapter-source', 200, NULL, 'CREDITS_START',
                      2, 'plugin-a', 0.9);
                 INSERT INTO media_info_chapters (
                     id, media_source_id, start_position_ticks, name, chapter_index
                 ) VALUES ('chapter-info-0', 'chapter-source', 50, 'Chapter 1', 0)",
            )
            .execute(database.pool())
            .await?;

        let chapters = database
            .list_media_chapters_by_source_ids(&["chapter-source".to_owned()])
            .await?;
        let chapters = chapters.get("chapter-source").expect("chapter rows");
        assert_eq!(chapters.len(), 3);
        assert_eq!(
            chapters
                .iter()
                .map(|chapter| (chapter.start_position_ticks, chapter.marker_type.as_str()))
                .collect::<Vec<_>>(),
            [
                (100, "INTRO_START"),
                (200, "CREDITS_START"),
                (50, "CHAPTER")
            ]
        );
        let intro = &chapters[0];
        assert_eq!(intro.source_id, "chapter-source");
        assert_eq!(intro.name.as_deref(), Some("Opening"));
        assert_eq!(intro.chapter_index, 0);
        let credits = &chapters[1];
        assert_eq!(credits.name, None);
        assert_eq!(credits.chapter_index, 2);
        let probed = &chapters[2];
        assert_eq!(probed.name.as_deref(), Some("Chapter 1"));
        assert_eq!(probed.chapter_index, 0);
        Ok(())
    }

    #[tokio::test]
    async fn media_chapter_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            StoredMediaChapter::from_row(&row).expect_err("marker columns must not decode"),
            MediaInfoChapterRow::from_row(&row)
                .expect_err("probed chapter columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the series metadata source projection shared by the library page and the
/// incremental-scan page.
#[cfg(test)]
mod series_metadata_source_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn series_metadata_source_rows_decode_the_page_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind)
                 VALUES ('sms-lib', 'Series', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('sms-root', 'sms-lib', '/sms', '/sms', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES ('sms-file', 'sms-root', 'Season 1/episode.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('sms-series', 'sms-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('sms-season', 'sms-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('sms-episode', 'sms-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'sms-series', season_number = 1
                 WHERE id = 'sms-season';
                 UPDATE media_items
                 SET series_id = 'sms-series', parent_id = 'sms-season', season_number = 1
                 WHERE id = 'sms-episode';
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES ('sms-source', 'sms-episode', 'LOCAL_FILE', 'sms-file', 1)",
            )
            .execute(database.pool())
            .await?;

        let sources = database
            .list_series_metadata_sources_page("sms-lib", 10, 0)
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.series_id, "sms-series");
        assert_eq!(source.season_id, "sms-season");
        assert_eq!(source.episode_id, "sms-episode");
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.root_path, "/sms");
        assert_eq!(source.relative_path, "Season 1/episode.mkv");
        Ok(())
    }

    #[tokio::test]
    async fn series_metadata_source_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = StoredSeriesMetadataSource::from_row(&row)
            .expect_err("series metadata columns must not decode");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }
}

/// Decoding tests for the chapter-detection source and pending-item projections.
#[cfg(test)]
mod chapter_detection_row_decoding_tests {
    use super::super::chapters::{ChapterDetectionItemRow, ChapterDetectionSourceRow};
    use super::*;

    async fn insert_detection_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO libraries (id, name, kind)
                 VALUES ('cd-lib', 'Detection', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('cd-root', 'cd-lib', '/cd', '/cd', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, fingerprint
                 ) VALUES (
                     'cd-file', 'cd-root', 'S01E01.mkv', 'FILE', 10, 10, 'gen', X'01'
                 );
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('cd-series', 'cd-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('cd-season', 'cd-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('cd-episode', 'cd-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'cd-series', season_number = 1
                 WHERE id = 'cd-season';
                 UPDATE media_items
                 SET series_id = 'cd-series', parent_id = 'cd-season', season_number = 1,
                     episode_number = 1
                 WHERE id = 'cd-episode';
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, duration_ticks, is_default
                 ) VALUES (
                     'cd-source', 'cd-episode', 'LOCAL_FILE', 'cd-file', 36000000000, 1
                 );
                 INSERT INTO chapter_detection_source_states (
                     source_id, plugin_id, input_fingerprint, status, last_checked_at,
                     next_retry_at, intro_fingerprint
                 ) VALUES (
                     'cd-source', 'plugin-a', X'02', 'FOUND', 500, 600, X'03'
                 );
                 INSERT INTO chapter_detection_jobs (
                     id, library_id, plugin_id, status, concurrency, intro_window_seconds,
                     credits_window_seconds, match_threshold, total_count
                 ) VALUES ('cd-job', 'cd-lib', 'plugin-a', 'PENDING', 2, 15, 15, 0.5, 1);
                 INSERT INTO chapter_detection_job_items (
                     job_id, source_id, item_id, season_id, source_fingerprint, status,
                     input_fingerprint, is_context
                 ) VALUES (
                     'cd-job', 'cd-source', 'cd-episode', 'cd-season', X'01', 'PENDING',
                     X'02', 1
                 )",
            )
            .execute(database.pool())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn chapter_detection_rows_decode_sources_items_and_states()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_detection_fixture(&database).await?;

        let sources = database
            .list_chapter_detection_sources_page(
                "cd-lib",
                "plugin-a",
                None,
                10,
                true,
                &["LOCAL_FILE".to_owned()],
            )
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.source_id, "cd-source");
        assert_eq!(source.item_id, "cd-episode");
        assert_eq!(source.season_id, "cd-season");
        assert_eq!(source.fingerprint.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(source.relative_path, "S01E01.mkv");
        assert_eq!(source.size, 10);
        assert_eq!(source.modified_at, 10);
        assert_eq!(source.duration_ticks, Some(36_000_000_000));
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.episode_number, Some(1));
        let state = source.state.as_ref().expect("detection state");
        assert_eq!(state.input_fingerprint, b"\x02");
        assert_eq!(state.status, "FOUND");
        assert_eq!(state.last_checked_at, 500);
        assert_eq!(state.next_retry_at, Some(600));
        assert_eq!(state.intro_fingerprint.as_deref(), Some(&b"\x03"[..]));

        let items = database
            .list_pending_chapter_detection_items("cd-job", 10, &["LOCAL_FILE".to_owned()], false)
            .await?;
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.source_id, "cd-source");
        assert_eq!(item.season_id, "cd-season");
        assert_eq!(item.source_fingerprint.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(item.input_fingerprint, b"\x02");
        assert!(item.is_context);
        assert_eq!(item.intro_fingerprint.as_deref(), Some(&b"\x03"[..]));
        assert_eq!(item.credits_fingerprint, None);
        assert_eq!(item.duration_ticks, Some(36_000_000_000));
        assert_eq!(item.root_path, "/cd");
        assert_eq!(item.relative_path, "S01E01.mkv");
        assert_eq!(item.season_number, Some(1));
        assert_eq!(item.episode_number, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn chapter_detection_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            ChapterDetectionSourceRow::from_row(&row)
                .expect_err("detection source columns must not decode"),
            ChapterDetectionItemRow::from_row(&row)
                .expect_err("detection item columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the global collection card, source and member projections.
#[cfg(test)]
mod global_collection_row_decoding_tests {
    use super::super::global_collections::GlobalCollectionCardRow;
    use super::*;

    async fn insert_global_collection_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT OR IGNORE INTO libraries (id, name, kind)
                 VALUES ('00000000-0000-7000-8000-000000000538', 'Global', 'MOVIE');
                 INSERT INTO libraries (id, name, kind) VALUES ('gc-lib', 'Movies', 'MOVIE');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('gc-box', '00000000-0000-7000-8000-000000000538', 'BOX_SET', 'Saga',
                      'saga', 'LOCAL_CONFIRMED', 1),
                     ('gc-work', 'gc-lib', 'MOVIE', 'Work', 'work', 'LOCAL_CONFIRMED', 1),
                     ('gc-source', 'gc-lib', 'MOVIE', 'Source', 'source', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO collections (
                     id, item_id, library_id, provider, provider_id, title
                 ) VALUES (
                     'gc-coll', 'gc-box', '00000000-0000-7000-8000-000000000538',
                     'tmdb', '10', 'Saga'
                 );
                 INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES ('gc-coll', 'gc-work', 0);
                 INSERT INTO collection_work_items (work_item_id, movie_provider, movie_provider_id)
                 VALUES ('gc-work', 'tmdb', '20');
                 INSERT INTO collection_work_sources (work_item_id, source_item_id, sort_order)
                 VALUES ('gc-work', 'gc-source', 0);
                 INSERT INTO media_sources (
                     id, item_id, source_kind, edition_name, quality_label, container,
                     is_default
                 ) VALUES (
                     'gc-media-source', 'gc-source', 'LOCAL_FILE', 'Extended', '1080p', 'mkv', 1
                 );
                 INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
                 VALUES ('gc-poster', 'gc-source', 'POSTER', 0, '/gc/poster.jpg')",
            )
            .execute(database.pool())
            .await?;
        database
            .insert_user("gc-user", "gc", "GC", "hash", false, false)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_rows_decode_cards_sources_and_member_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_global_collection_fixture(&database).await?;

        let (cards, total) = database
            .list_global_collection_cards_page_with_restrictions("gc-user", false, 0, 10, None)
            .await?;
        assert_eq!(total, 1);
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.item_id, "gc-box");
        assert_eq!(card.title, "Saga");
        assert_eq!(card.member_count, 1);
        assert_eq!(card.poster_item_id.as_deref(), Some("gc-source"));
        assert_eq!(card.poster_image_tag.as_deref(), Some("gc-poster"));

        let (member_ids, member_total) = database
            .list_global_collection_member_ids_page_with_restrictions(
                "gc-box", "gc-user", false, 0, 10, None,
            )
            .await?;
        assert_eq!(member_total, 1);
        assert_eq!(member_ids, vec!["gc-work".to_owned()]);

        let sources = database
            .list_global_collection_sources_for_works_with_restrictions(
                &["gc-work".to_owned()],
                "gc-user",
                false,
                None,
            )
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.work_item_id, "gc-work");
        assert_eq!(source.source_item_id, "gc-source");
        assert_eq!(source.library_id, "gc-lib");
        assert_eq!(source.library_name, "Movies");
        assert_eq!(source.title, "Source");
        assert_eq!(source.media_source_id.as_deref(), Some("gc-media-source"));
        assert_eq!(source.edition_name.as_deref(), Some("Extended"));
        assert_eq!(source.quality_label.as_deref(), Some("1080p"));
        assert_eq!(source.container.as_deref(), Some("mkv"));
        assert_eq!(source.preferred_source_item_id, None);
        assert_eq!(source.preferred_media_source_id, None);
        assert_eq!(source.poster_image_tag.as_deref(), Some("gc-poster"));
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            GlobalCollectionCardRow::from_row(&row).expect_err("card columns must not decode"),
            StoredGlobalCollectionSource::from_row(&row)
                .expect_err("source columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the NFO cache projections (single and batched).
#[cfg(test)]
mod nfo_cache_row_decoding_tests {
    #[tokio::test]
    async fn nfo_cache_rows_decode_snapshots_and_validity_stamps()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('nfo-lib', 'NFO', 'MOVIE');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('nfo-item', 'nfo-lib', 'MOVIE', 'Item', 'item', 'LOCAL_CONFIRMED', 1),
                     ('nfo-no-fingerprint', 'nfo-lib', 'MOVIE', 'No fingerprint',
                      'no fingerprint', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO media_item_nfo_cache (
                     item_id, fingerprint, json, bytes, updated_at
                 ) VALUES
                     ('nfo-item', X'01', '{\"a\":1}', 7, 100),
                     ('nfo-no-fingerprint', NULL, '{}', 2, 200)",
            )
            .execute(database.pool())
            .await?;

        let snapshot = database
            .media_item_nfo_snapshot("nfo-item")
            .await?
            .expect("single snapshot");
        assert_eq!(snapshot.0, "{\"a\":1}");
        assert_eq!(snapshot.1.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(snapshot.2, 7);
        assert_eq!(snapshot.3, 100);
        assert!(
            database
                .media_item_nfo_snapshot("nfo-missing")
                .await?
                .is_none()
        );

        let item_ids = vec!["nfo-item".to_owned(), "nfo-no-fingerprint".to_owned()];
        let validities = database.media_item_nfo_validities_batch(&item_ids).await?;
        assert_eq!(validities.len(), 1);
        let validity = &validities["nfo-item"];
        assert_eq!(validity.0, b"\x01");
        assert_eq!(validity.1, 7);
        assert_eq!(validity.2, 100);

        let snapshots = database.media_item_nfo_snapshot_batch(&item_ids).await?;
        assert_eq!(snapshots.len(), 2);
        let cached = &snapshots["nfo-no-fingerprint"];
        assert_eq!(cached.0, "{}");
        assert_eq!(cached.1, None);
        assert_eq!(cached.2, 2);
        assert_eq!(cached.3, 200);
        Ok(())
    }
}

/// Decoding test for the content-restriction classification projection.
#[cfg(test)]
mod content_restriction_classification_row_decoding_tests {
    use super::super::nfo_index::ContentRestrictionClassificationRow;

    #[tokio::test]
    async fn classification_rows_decode_related_certifications_and_tags()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('cr-lib', 'Restrictions', 'SERIES');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('cr-series', 'cr-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('cr-season', 'cr-lib', 'SEASON', 'Season', 'season',
                      'LOCAL_CONFIRMED', 1),
                     ('cr-episode', 'cr-lib', 'EPISODE', 'Episode', 'episode',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'cr-series', season_number = 1
                 WHERE id = 'cr-season';
                 UPDATE media_items
                 SET series_id = 'cr-series', parent_id = 'cr-season', season_number = 1,
                     episode_number = 1
                 WHERE id = 'cr-episode';
                 INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES ('cr-episode', 'R'), ('cr-season', 'PG');
                 INSERT INTO media_content_restriction_tags (item_id, tag)
                 VALUES ('cr-episode', 'violence'), ('cr-episode', 'gore')",
            )
            .execute(database.pool())
            .await?;

        let classifications = database
            .media_content_restriction_classifications_for_item("cr-episode")
            .await?;
        assert_eq!(classifications.len(), 3);
        assert_eq!(
            classifications[0],
            (
                Some("R".to_owned()),
                vec!["gore".to_owned(), "violence".to_owned()],
                true
            )
        );
        assert_eq!(
            classifications[1],
            (Some("PG".to_owned()), Vec::new(), true)
        );
        assert_eq!(classifications[2], (None, Vec::new(), false));
        Ok(())
    }

    #[tokio::test]
    async fn classification_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = ContentRestrictionClassificationRow::from_row(&row)
            .expect_err("classification columns must not decode");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }
}

/// Decoding tests for the item-image candidate/conflict/tag projections and the library poster
/// lookup.
#[cfg(test)]
mod item_image_row_decoding_tests {
    use super::super::item_images::CatalogImageTagRow;
    use super::*;

    async fn insert_image_fixture(database: &Database) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('img-lib', 'Images', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('img-root', 'img-lib', '/img', '/img', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('img-series', 'img-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 0),
                     ('img-episode', 'img-lib', 'EPISODE', 'Episode', 'episode',
                      'LOCAL_CONFIRMED', 1);
                 INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, content_tag,
                     source, width, height
                 ) VALUES
                     ('img-series-poster', 'img-series', 'POSTER', 0, '/img/series-poster.jpg',
                      'series-tag', 'LOCAL', 600, 900),
                     ('img-poster', 'img-episode', 'POSTER', 0, '/img/poster.jpg', 'tag',
                      'LOCAL', 800, 600),
                     ('img-fanart', 'img-episode', 'FANART', 0, '/img/shared.jpg', NULL,
                      'LOCAL', NULL, NULL),
                     ('img-thumb', 'img-episode', 'THUMB', 0, '/img/shared.jpg', NULL,
                      'LOCAL', NULL, NULL)",
            )
            .execute(database.pool())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn item_image_rows_decode_candidates_conflicts_tags_and_posters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_image_fixture(&database).await?;

        let candidates = database
            .list_item_image_candidates("img-episode", "POSTER", 0)
            .await?;
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.id, "img-poster");
        assert_eq!(candidate.image_type, "POSTER");
        assert_eq!(candidate.local_path, "/img/poster.jpg");
        assert_eq!(candidate.root_path, "/img");
        assert_eq!(candidate.content_tag.as_deref(), Some("tag"));
        assert_eq!(candidate.width, Some(800));
        assert_eq!(candidate.height, Some(600));

        let dimensions = database
            .find_primary_image_dimensions("img-episode")
            .await?;
        assert_eq!(dimensions, Some((800, 600)));
        assert_eq!(
            database
                .find_primary_image_dimensions("img-missing")
                .await?,
            None
        );

        let conflicts = database.list_item_image_path_conflicts().await?;
        assert_eq!(conflicts.len(), 2);
        assert_eq!(
            conflicts
                .iter()
                .map(|conflict| conflict.id.as_str())
                .collect::<Vec<_>>(),
            ["img-fanart", "img-thumb"]
        );
        assert!(
            conflicts
                .iter()
                .all(|conflict| conflict.item_id == "img-episode")
        );
        assert!(
            conflicts
                .iter()
                .all(|conflict| conflict.local_path == "/img/shared.jpg")
        );

        let tags = database
            .list_catalog_image_tags_by_ids(&["img-episode".to_owned()])
            .await?;
        let tags = tags.get("img-episode").expect("image tags");
        assert_eq!(
            tags.iter()
                .map(|tag| (tag.id.as_str(), tag.image_type.as_str(), tag.image_index))
                .collect::<Vec<_>>(),
            [
                ("img-fanart", "FANART", 0),
                ("img-poster", "POSTER", 0),
                ("img-thumb", "THUMB", 0)
            ]
        );

        let posters = database
            .list_random_library_poster_paths("img-lib", 10)
            .await?;
        assert_eq!(posters.len(), 1);
        assert_eq!(posters[0].item_id, "img-series");
        assert_eq!(posters[0].local_path, "/img/series-poster.jpg");
        assert_eq!(posters[0].root_path, "/img");
        assert_eq!(posters[0].content_tag.as_deref(), Some("series-tag"));
        Ok(())
    }

    #[tokio::test]
    async fn item_image_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            StoredItemImageCandidate::from_row(&row)
                .expect_err("candidate columns must not decode"),
            StoredItemImagePathConflict::from_row(&row)
                .expect_err("conflict columns must not decode"),
            CatalogImageTagRow::from_row(&row).expect_err("image tag columns must not decode"),
            StoredLibraryPoster::from_row(&row)
                .expect_err("library poster columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the web session projection and the two session summary pages.
#[cfg(test)]
mod web_session_row_decoding_tests {
    use super::super::auth_sessions::{WebSessionRow, WebSessionSummaryRow};

    #[tokio::test]
    async fn web_session_rows_decode_authorization_flags_and_summaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .insert_user("ws-user", "ws", "WS", "hash", false, true)
            .await?;
        database
            .query(
                "INSERT INTO web_sessions (
                     id, user_id, session_token_hash, csrf_token_hash, device_id,
                     updated_at, expires_at, last_seen_at
                 ) VALUES
                     ('ws-first', 'ws-user', X'01', X'02', 'device-a', 200,
                      unixepoch() + 3600, 150),
                     ('ws-second', 'ws-user', X'03', X'04', NULL, 100,
                      unixepoch() + 3600, NULL)",
            )
            .execute(database.pool())
            .await?;

        let session = database
            .find_web_session(b"\x01")
            .await?
            .expect("web session");
        assert_eq!(session.csrf_token_hash, b"\x02");
        assert_eq!(session.device_id.as_deref(), Some("device-a"));
        assert_eq!(session.user_id, "ws-user");
        assert_eq!(session.username_normalized, "ws");
        assert_eq!(session.display_name, "WS");
        assert!(session.has_password);
        assert!(!session.is_admin);
        assert!(!session.is_disabled);
        assert_eq!(session.last_login_at, None);
        assert_eq!(session.last_activity_at, None);
        assert!(database.find_web_session(b"\x09").await?.is_none());

        let summaries = database
            .list_web_session_summaries("ws-user", b"\x01")
            .await?;
        assert_eq!(
            summaries
                .iter()
                .map(|summary| (summary.id.as_str(), summary.is_current))
                .collect::<Vec<_>>(),
            [("ws-first", true), ("ws-second", false)]
        );
        let first = &summaries[0];
        assert!(first.created_at > 0);
        assert_eq!(first.updated_at, 200);
        assert_eq!(first.last_seen_at, Some(150));
        assert_eq!(summaries[1].last_seen_at, None);

        let (page, total) = database
            .list_web_session_summaries_page("ws-user", b"\x01", 1, 0)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "ws-first");
        assert!(page[0].is_current);
        Ok(())
    }

    #[tokio::test]
    async fn web_session_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            WebSessionRow::from_row(&row).expect_err("web session columns must not decode"),
            WebSessionSummaryRow::from_row(&row)
                .expect_err("session summary columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the single-column ID pages and the per-parent episode counts.
#[cfg(test)]
mod catalog_id_projection_decoding_tests {
    use crate::storage::{CatalogFilterQuery, CatalogRowProjection, CatalogSort};

    #[tokio::test]
    async fn id_pages_and_episode_counts_decode_their_scalar_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('ids-lib', 'IDs', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('ids-root', 'ids-lib', '/ids', '/ids', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES
                     ('ids-file-1', 'ids-root', 'S01E01.mkv', 'FILE', 10, 10, 'gen'),
                     ('ids-file-2', 'ids-root', 'S01E02.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source, season_number, episode_number
                 ) VALUES
                     ('ids-series', 'ids-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1, NULL, NULL),
                     ('ids-season', 'ids-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1, 1, NULL),
                     ('ids-episode-1', 'ids-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1, 1, 1),
                     ('ids-episode-2', 'ids-lib', 'EPISODE', 'Episode 2', 'episode 2',
                      'LOCAL_CONFIRMED', 1, 1, 2);
                 UPDATE media_items
                 SET series_id = 'ids-series', season_number = 1
                 WHERE id = 'ids-season';
                 UPDATE media_items
                 SET series_id = 'ids-series', parent_id = 'ids-season'
                 WHERE id IN ('ids-episode-1', 'ids-episode-2');
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES
                     ('ids-source-1', 'ids-episode-1', 'LOCAL_FILE', 'ids-file-1', 1),
                     ('ids-source-2', 'ids-episode-2', 'LOCAL_FILE', 'ids-file-2', 1)",
            )
            .execute(database.pool())
            .await?;

        let counts = database
            .list_episode_counts(&["ids-series".to_owned(), "ids-season".to_owned()], None)
            .await?;
        assert_eq!(counts.get("ids-series"), Some(&2));
        assert_eq!(counts.get("ids-season"), Some(&2));

        let (episode_ids, total) = database
            .list_series_episode_ids("ids-series", None, None, 0, 10)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(
            episode_ids,
            vec!["ids-episode-1".to_owned(), "ids-episode-2".to_owned()]
        );

        let (recent_ids, recent_total) = database
            .list_recent_catalog_item_ids(&["ids-lib".to_owned()], 0, 10, true, None)
            .await?;
        assert!(recent_total >= 1);
        assert!(recent_ids.contains(&"ids-series".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn scoped_search_ancestors_and_batched_root_counts_work_without_n_plus_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('lib-movies', 'Movies', 'MOVIE'),
                     ('lib-shows', 'Shows', 'SERIES'),
                     ('lib-home', 'Home Videos', 'HOMEVIDEOS');
                 INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('m-1', 'lib-movies', 'MOVIE', NULL, NULL, 'Signal Movie', 'signal movie', 'LOCAL_CONFIRMED', 1),
                     ('s-1', 'lib-shows', 'SERIES', NULL, NULL, 'Show One', 'show one', 'LOCAL_CONFIRMED', 1),
                     ('se-1', 'lib-shows', 'SEASON', NULL, 's-1', 'Season 1', 'season 1', 'LOCAL_CONFIRMED', 1),
                     ('ep-1', 'lib-shows', 'EPISODE', 'se-1', 's-1', 'Signal Ep One', 'signal ep one', 'LOCAL_CONFIRMED', 1),
                     ('ep-2', 'lib-shows', 'EPISODE', 'se-1', 's-1', 'Signal Ep Two', 'signal ep two', 'LOCAL_CONFIRMED', 1),
                     ('s-2', 'lib-shows', 'SERIES', NULL, NULL, 'Show Two', 'show two', 'LOCAL_CONFIRMED', 1),
                     ('ep-other', 'lib-shows', 'EPISODE', 's-2', 's-2', 'Signal Ep Other', 'signal ep other', 'LOCAL_CONFIRMED', 1),
                     ('hv-folder-1', 'lib-home', 'FOLDER', NULL, NULL, 'Trips', 'trips', 'LOCAL_CONFIRMED', 0),
                     ('hv-folder-2', 'lib-home', 'FOLDER', 'hv-folder-1', NULL, '2024', '2024', 'LOCAL_CONFIRMED', 1),
                     ('hv-video-1', 'lib-home', 'VIDEO', 'hv-folder-2', NULL, 'Signal Clip', 'signal clip', 'LOCAL_CONFIRMED', 1),
                     ('hv-video-2', 'lib-home', 'VIDEO', NULL, NULL, 'Root Clip', 'root clip', 'LOCAL_CONFIRMED', 1);",
            )
            .execute(database.pool())
            .await?;

        // Single batched GROUP BY query covers Movie, Series, and HomeVideos VIDEO counts.
        database.reset_query_count();
        let root_counts = database
            .count_catalog_root_items_by_library(&[
                "lib-movies".to_owned(),
                "lib-shows".to_owned(),
                "lib-home".to_owned(),
            ])
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(root_counts["lib-movies"].movie_count, 1);
        assert_eq!(root_counts["lib-shows"].series_count, 2);
        assert_eq!(root_counts["lib-home"].video_count, 2);

        // Recursive ancestor walk resolves both explicit parent_id and series_id fallback.
        assert_eq!(
            database.list_ancestor_item_ids("ep-1").await?,
            vec!["se-1".to_owned(), "s-1".to_owned()]
        );
        assert_eq!(
            database.list_ancestor_item_ids("hv-video-1").await?,
            vec!["hv-folder-2".to_owned(), "hv-folder-1".to_owned()]
        );
        assert!(database.list_ancestor_item_ids("m-1").await?.is_empty());

        // Scoped search within a series subtree returns only that series's episodes across pages.
        database.drain_search_reindex(100).await?;
        let (ep_ids, ep_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"Signal\"",
                like_query: "%Signal%",
                item_types: &["EPISODE".to_owned()],
                library_ids: Some(&["lib-shows".to_owned()]),
                parent_item_id: Some("s-1"),
                offset: 0,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(ep_total, 2);
        assert_eq!(ep_ids, vec!["ep-1".to_owned(), "ep-2".to_owned()]);

        // Partial substring fallback with offset > 0 (UNION branch) still respects parent_item_id.
        let (paged_ids, paged_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"ign\"",
                like_query: "%ign%",
                item_types: &["EPISODE".to_owned()],
                library_ids: Some(&["lib-shows".to_owned()]),
                parent_item_id: Some("s-1"),
                offset: 1,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(paged_total, 2);
        assert_eq!(paged_ids, vec!["ep-2".to_owned()]);

        // Recursive folder scope finds nested video under hv-folder-1.
        let (folder_ids, folder_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"Signal\"",
                like_query: "%Signal%",
                item_types: &["VIDEO".to_owned()],
                library_ids: Some(&["lib-home".to_owned()]),
                parent_item_id: Some("hv-folder-1"),
                offset: 0,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(folder_total, 1);
        assert_eq!(folder_ids, vec!["hv-video-1".to_owned()]);
        Ok(())
    }

    #[tokio::test]
    async fn container_strm_episode_source_paths_filter_kinds_order_deterministically_and_chunk()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('cstrm-lib', 'Shows', 'SERIES')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('cstrm-root', 'cstrm-lib', '/strm-mediary', '/strm-mediary', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number, episode_number,
                 title, sort_title, identification_status, has_available_source, removed_at,
                 merged_into_item_id
             ) VALUES
                 ('series-strm', 'cstrm-lib', 'SERIES', NULL, NULL, NULL, NULL, 'Strm Show', 'strm show', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('season-strm-s1', 'cstrm-lib', 'SEASON', 'series-strm', 'series-strm', 1, NULL, 'Season 01', 'season 01', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('season-strm-s2', 'cstrm-lib', 'SEASON', 'series-strm', 'series-strm', 2, NULL, 'Season 02', 'season 02', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('ep-strm-s1e2', 'cstrm-lib', 'EPISODE', 'season-strm-s1', 'series-strm', 1, 2, 'Ep 1x02', 'ep 1x02', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('ep-strm-s1e1', 'cstrm-lib', 'EPISODE', 'season-strm-s1', 'series-strm', 1, 1, 'Ep 1x01', 'ep 1x01', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('ep-strm-s2-missing', 'cstrm-lib', 'EPISODE', 'season-strm-s2', 'series-strm', 2, 1, 'Ep 2x01', 'ep 2x01', 'LOCAL_CONFIRMED', 0, NULL, NULL),
                 ('ep-strm-s2-removed', 'cstrm-lib', 'EPISODE', 'season-strm-s2', 'series-strm', 2, 2, 'Ep 2x02', 'ep 2x02', 'LOCAL_CONFIRMED', 1, 100, NULL),
                 ('ep-strm-s2-merged', 'cstrm-lib', 'EPISODE', 'season-strm-s2', 'series-strm', 2, 3, 'Ep 2x03', 'ep 2x03', 'LOCAL_CONFIRMED', 1, NULL, 'ep-strm-s1e1'),
                 ('series-local', 'cstrm-lib', 'SERIES', NULL, NULL, NULL, NULL, 'Local Show', 'local show', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('season-local-s1', 'cstrm-lib', 'SEASON', 'series-local', 'series-local', 1, NULL, 'Local S01', 'local s01', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('ep-local-s1e1', 'cstrm-lib', 'EPISODE', 'season-local-s1', 'series-local', 1, 1, 'Local 1x01', 'local 1x01', 'LOCAL_CONFIRMED', 1, NULL, NULL),
                 ('series-empty', 'cstrm-lib', 'SERIES', NULL, NULL, NULL, NULL, 'Empty Show', 'empty show', 'LOCAL_CONFIRMED', 0, NULL, NULL)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES
                 ('fe-s1e2-nondef', 'cstrm-root', '2019/Strm Show/Season 01/S01E02.strm', 'FILE', 1, 1, 'g1', 0),
                 ('fe-s1e1-nondef', 'cstrm-root', '2019/Strm Show/Season 01/S01E01-alt.strm', 'FILE', 1, 1, 'g1', 0),
                 ('fe-s1e1-def', 'cstrm-root', '2019/Strm Show/Season 01/S01E01.strm', 'FILE', 1, 1, 'g1', 0),
                 ('fe-s2-missing', 'cstrm-root', '2019/Strm Show/Season 02/S02E01.strm', 'FILE', 1, 1, 'g1', 1),
                 ('fe-s2-removed', 'cstrm-root', '2019/Strm Show/Season 02/S02E02.strm', 'FILE', 1, 1, 'g1', 0),
                 ('fe-s2-merged', 'cstrm-root', '2019/Strm Show/Season 02/S02E03.strm', 'FILE', 1, 1, 'g1', 0),
                 ('fe-local', 'cstrm-root', 'Local Show/Season 01/Local.S01E01.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default, probe_status
             ) VALUES
                 ('ms-s1e2-nondef', 'ep-strm-s1e2', 'STRM_URL', 'fe-s1e2-nondef', 'https://example.invalid/2', 0, 'READY'),
                 ('ms-s1e1-nondef', 'ep-strm-s1e1', 'STRM_URL', 'fe-s1e1-nondef', 'https://example.invalid/1a', 0, 'READY'),
                 ('ms-s1e1-def', 'ep-strm-s1e1', 'STRM_URL', 'fe-s1e1-def', 'https://example.invalid/1', 1, 'READY'),
                 ('ms-s2-missing', 'ep-strm-s2-missing', 'STRM_URL', 'fe-s2-missing', 'https://example.invalid/m', 1, 'READY'),
                 ('ms-s2-removed', 'ep-strm-s2-removed', 'STRM_URL', 'fe-s2-removed', 'https://example.invalid/r', 1, 'READY'),
                 ('ms-s2-merged', 'ep-strm-s2-merged', 'STRM_URL', 'fe-s2-merged', 'https://example.invalid/g', 1, 'READY'),
                 ('ms-local', 'ep-local-s1e1', 'LOCAL_FILE', 'fe-local', NULL, 1, 'READY')",
        )
        .execute(database.pool())
        .await?;

        // Build > 500 ids to exercise the 500-item chunk boundary on both series and seasons.
        let mut series_ids: Vec<String> = (0..505).map(|i| format!("missing-series-{i}")).collect();
        series_ids.push("series-strm".to_owned());
        series_ids.push("series-strm".to_owned());
        series_ids.push("series-local".to_owned());
        series_ids.push("series-empty".to_owned());

        let mut season_ids: Vec<String> = (0..505).map(|i| format!("missing-season-{i}")).collect();
        season_ids.push("season-strm-s1".to_owned());
        season_ids.push("season-strm-s2".to_owned());
        season_ids.push("season-local-s1".to_owned());

        let resolved = database
            .list_container_strm_episode_source_paths(&series_ids, &season_ids)
            .await?;

        assert_eq!(resolved.len(), 2);
        let series_path = resolved.get("series-strm").expect("series STRM path");
        assert_eq!(series_path.source_id, "ms-s1e1-def");
        assert_eq!(
            series_path.relative_path,
            "2019/Strm Show/Season 01/S01E01.strm"
        );
        let season_path = resolved.get("season-strm-s1").expect("season STRM path");
        assert_eq!(season_path.source_id, "ms-s1e1-def");
        assert_eq!(
            season_path.relative_path,
            "2019/Strm Show/Season 01/S01E01.strm"
        );
        assert!(
            !resolved.contains_key("season-strm-s2"),
            "missing, removed, and merged-away episodes must not resolve"
        );
        assert!(
            !resolved.contains_key("series-local") && !resolved.contains_key("season-local-s1"),
            "LOCAL_FILE episodes must never resolve container paths"
        );
        assert!(!resolved.contains_key("series-empty"));
        Ok(())
    }

    #[test]
    fn postgres_media_search_trgm_migrations_cover_all_ilike_columns() {
        let base_trgm =
            include_str!("../../../migrations-postgres/0214_media_search_trigram_indexes.sql");
        let sort_title_trgm = include_str!(
            "../../../migrations-postgres/0266_media_search_sort_title_trgm_index.sql"
        );
        let combined = format!("{base_trgm}\n{sort_title_trgm}");

        for expected in [
            "ON media_search USING gin (title gin_trgm_ops)",
            "ON media_search USING gin (original_title gin_trgm_ops)",
            "ON media_search USING gin (sort_title gin_trgm_ops)",
            "ON media_search USING gin (aliases gin_trgm_ops)",
        ] {
            assert!(
                combined.contains(expected),
                "PostgreSQL search ILIKE branch must be backed by a trigram GIN index: {expected}"
            );
        }
    }

    #[tokio::test]
    async fn catalog_list_evaluates_item_images_before_media_streams_fanout()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('fanout-lib', 'Movies', 'MOVIE')",
            )
            .execute(database.pool())
            .await?;

        let library_ids = vec!["fanout-lib".to_owned()];
        let item_types = vec!["MOVIE".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "fanout-user",
            item_types: &item_types,
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::SortName,
            descending: false,
            offset: 0,
            limit: 24,
            include_total: false,
        };
        let plan = database
            .explain_filtered_catalog_rows(&filter, CatalogRowProjection::Full)
            .await?;
        let scan_selected = plan
            .iter()
            .position(|line| line.contains("SCAN selected"))
            .expect("plan must materialize and scan selected");
        assert!(
            plan[..scan_selected]
                .iter()
                .any(|line| line.contains("MATERIALIZE selected")),
            "per-item CTE must be materialized before joining streams: {plan:?}"
        );
        let item_image_lines_before = plan[..scan_selected]
            .iter()
            .filter(|line| line.contains("item_images"))
            .count();
        let item_image_lines_after = plan[scan_selected..]
            .iter()
            .filter(|line| line.contains("item_images"))
            .count();
        assert_eq!(
            item_image_lines_before, 4,
            "all four item_images subqueries must run inside MATERIALIZE selected: {plan:?}"
        );
        assert_eq!(
            item_image_lines_after, 0,
            "no item_images subquery may run after media_streams fanout: {plan:?}"
        );
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn list_episode_and_unplayed_counts_split_series_and_season_branches()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('ep-lib', 'Shows', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('ep-root', 'ep-lib', '/media/shows', '/media/shows', 1, 1);
                 INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES ('ep-user', 'epuser', 'Ep User', 'hash');
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES
                     ('ep-fe-1', 'ep-root', 's1e1.mkv', 'FILE', 1, 1, 'gen-1', 0),
                     ('ep-fe-2', 'ep-root', 's1e2.mkv', 'FILE', 1, 1, 'gen-1', 0),
                     ('ep-fe-3', 'ep-root', 's2e1.mkv', 'FILE', 1, 1, 'gen-1', 0);
                 INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     season_number, episode_number, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('ep-series', 'ep-lib', 'SERIES', NULL, NULL, NULL, NULL, 'Show', 'show', 'LOCAL_CONFIRMED', 0),
                     ('ep-series-empty', 'ep-lib', 'SERIES', NULL, NULL, NULL, NULL, 'Empty Show', 'empty show', 'LOCAL_CONFIRMED', 0),
                     ('ep-s1', 'ep-lib', 'SEASON', 'ep-series', 'ep-series', 1, NULL, 'S1', 's1', 'LOCAL_CONFIRMED', 0),
                     ('ep-s2', 'ep-lib', 'SEASON', 'ep-series', 'ep-series', 2, NULL, 'S2', 's2', 'LOCAL_CONFIRMED', 0),
                     ('ep-s3-empty', 'ep-lib', 'SEASON', 'ep-series', 'ep-series', 3, NULL, 'S3', 's3', 'LOCAL_CONFIRMED', 0),
                     ('ep-1', 'ep-lib', 'EPISODE', 'ep-s1', 'ep-series', 1, 1, 'E1', 'e1', 'LOCAL_CONFIRMED', 1),
                     ('ep-2', 'ep-lib', 'EPISODE', 'ep-s1', 'ep-series', 1, 2, 'E2', 'e2', 'LOCAL_CONFIRMED', 1),
                     ('ep-3', 'ep-lib', 'EPISODE', 'ep-s2', 'ep-series', 2, 1, 'E3', 'e3', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default, probe_status)
                 VALUES
                     ('ep-ms-1', 'ep-1', 'LOCAL_FILE', 'ep-fe-1', 1, 'READY'),
                     ('ep-ms-2', 'ep-2', 'LOCAL_FILE', 'ep-fe-2', 1, 'READY'),
                     ('ep-ms-3', 'ep-3', 'LOCAL_FILE', 'ep-fe-3', 1, 'READY');
                 INSERT INTO user_item_state (user_id, item_id, is_played, position_ticks)
                 VALUES ('ep-user', 'ep-1', 1, 0);",
            )
            .execute(database.pool())
            .await?;

        let ids = vec![
            "ep-series".to_owned(),
            "ep-series-empty".to_owned(),
            "ep-s1".to_owned(),
            "ep-s2".to_owned(),
            "ep-s3-empty".to_owned(),
        ];
        let counts = database.list_episode_counts(&ids, None).await?;
        assert_eq!(counts.get("ep-series"), Some(&3));
        assert_eq!(counts.get("ep-series-empty"), Some(&0));
        assert_eq!(counts.get("ep-s1"), Some(&2));
        assert_eq!(counts.get("ep-s2"), Some(&1));
        assert_eq!(counts.get("ep-s3-empty"), Some(&0));

        let unplayed = database
            .list_unplayed_episode_counts("ep-user", &ids)
            .await?;
        assert_eq!(unplayed.get("ep-series"), Some(&2));
        assert_eq!(unplayed.get("ep-series-empty"), Some(&0));
        assert_eq!(unplayed.get("ep-s1"), Some(&1));
        assert_eq!(unplayed.get("ep-s2"), Some(&1));
        assert_eq!(unplayed.get("ep-s3-empty"), Some(&0));

        database.close().await;
        Ok(())
    }
}
