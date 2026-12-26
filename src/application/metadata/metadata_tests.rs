use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn namespaced_nfo_set_ids_update_the_collection_reference_idempotently()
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
        let movie_dir = directory.path().join("Movies").join("Fly With You (2019)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Fly.With.You.2019.mkv"), b"media").await?;
        let nfo_path = movie_dir.join("movie.nfo");
        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>tmdb:1281825</setid></movie>",
        )
        .await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(
                library.id,
                directory
                    .path()
                    .join("Movies")
                    .to_str()
                    .ok_or("non-UTF8 root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));

        enricher.enrich_movie_library(library.id).await?;
        enricher.enrich_movie_library(library.id).await?;
        let tmdb_reference: (String, String, String, Option<i64>) = sqlx::query_as(
            "SELECT movie_provider, movie_provider_id, collection_provider, sort_order
             FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            tmdb_reference,
            (
                "tmdb".to_owned(),
                "movie-599".to_owned(),
                "tmdb".to_owned(),
                Some(2019)
            )
        );
        let stable_collection_id: String = sqlx::query_scalar(
            "SELECT collection_provider_id FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(stable_collection_id, "1281825");

        sqlx::query("DELETE FROM collection_item_references WHERE item_id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        enricher.enrich_movie_library(library.id).await?;
        let backfilled_collection_id: String = sqlx::query_scalar(
            "SELECT collection_provider_id FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(backfilled_collection_id, "1281825");

        sqlx::query("DELETE FROM collection_item_references WHERE item_id = ?")
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        MetadataEnricher::new(database.clone())
            .enrich_movie_library(library.id)
            .await?;
        let uncached_backfilled_collection_id: String = sqlx::query_scalar(
            "SELECT collection_provider_id FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(uncached_backfilled_collection_id, "1281825");

        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>1281825</setid></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;
        let unqualified_reference: (String, String, String) = sqlx::query_as(
            "SELECT movie_provider, movie_provider_id, collection_provider
             FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            unqualified_reference,
            ("tmdb".to_owned(), "movie-599".to_owned(), "tmdb".to_owned())
        );

        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><imdbid>tt0000599</imdbid><set>飞驰人生</set><setid>imdb:1281825</setid></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;
        let other_namespace: (String, String) = sqlx::query_as(
            "SELECT collection_provider, collection_provider_id
             FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(other_namespace, ("imdb".to_owned(), "1281825".to_owned()));

        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;
        let missing_reference_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_item_references WHERE item_id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(missing_reference_count, 0);

        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>tmdb:1281825</setid></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;

        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>tmdb:bad/id</setid></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;
        let reference_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_item_references WHERE item_id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(reference_count, 0);

        Ok(())
    }

    /// M4: rescanning an unchanged NFO must not rewrite the derived collection reference.
    ///
    /// The reference row and the `collection_sync_outbox` generation are the observable side
    /// effects; the old path always ran `DELETE` + `INSERT`, which reset the row's `updated_at`
    /// and bumped the generation (one global collection re-derivation) per scanned movie.
    #[tokio::test]
    async fn rescanning_an_unchanged_nfo_does_not_rewrite_the_collection_reference()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{libraries::LibraryService, scanner::LibraryScanner},
            config::Config,
            library::LibraryKind,
        };

        /// A `DELETE` + `INSERT` re-creates the row with `unixepoch()`, never with this stamp.
        const WRITE_STAMP: i64 = 4_242_424;

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let movie_dir = directory.path().join("Movies").join("Fly With You (2019)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Fly.With.You.2019.mkv"), b"media").await?;
        let nfo_path = movie_dir.join("movie.nfo");
        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>tmdb:1281825</setid></movie>",
        )
        .await?;

        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        LibraryService::new(database.clone())
            .add_root(
                library.id,
                directory
                    .path()
                    .join("Movies")
                    .to_str()
                    .ok_or("non-UTF8 root")?,
            )
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
        enricher.enrich_movie_library(library.id).await?;

        // Pin every derived write target so a rewrite cannot hide behind equal values.
        sqlx::query("UPDATE collection_item_references SET updated_at = ? WHERE item_id = ?")
            .bind(WRITE_STAMP)
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE media_items SET updated_at = ? WHERE id = ?")
            .bind(WRITE_STAMP)
            .bind(&item_id)
            .execute(database.pool())
            .await?;
        let catalog_outbox_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM catalog_outbox WHERE item_id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        let generation_before: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = '1281825'",
        )
        .fetch_one(database.pool())
        .await?;

        let report = enricher.enrich_movie_library(library.id).await?;
        assert_eq!(report.nfo_skipped, 1, "the unchanged NFO must be skipped");
        let reference: (String, i64) = sqlx::query_as(
            "SELECT collection_provider_id, updated_at
             FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(reference.0, "1281825");
        assert_eq!(
            reference.1, WRITE_STAMP,
            "an unchanged NFO must not delete and re-insert the collection reference"
        );
        let item_stamp: i64 = sqlx::query_scalar("SELECT updated_at FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(
            item_stamp, WRITE_STAMP,
            "an unchanged NFO must not rewrite the media item"
        );
        let catalog_outbox_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM catalog_outbox WHERE item_id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            catalog_outbox_after, catalog_outbox_before,
            "an unchanged NFO must not queue catalog work"
        );
        let generation_after: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = '1281825'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            generation_after, generation_before,
            "an unchanged NFO must not queue another collection sync"
        );

        // A real NFO change must still replace the reference and queue the new collection.
        tokio::fs::write(
            &nfo_path,
            "<movie><title>飞驰人生</title><year>2019</year><tmdbid>movie-599</tmdbid><set>飞驰人生</set><setid>tmdb:1281826</setid></movie>",
        )
        .await?;
        enricher.enrich_movie_library(library.id).await?;
        let changed: (String, i64) = sqlx::query_as(
            "SELECT collection_provider_id, updated_at
             FROM collection_item_references WHERE item_id = ?",
        )
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(changed.0, "1281826");
        assert_ne!(
            changed.1, WRITE_STAMP,
            "a changed NFO must still rewrite the collection reference"
        );
        let new_generation: Option<i64> = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = '1281826'",
        )
        .fetch_optional(database.pool())
        .await?;
        assert!(
            new_generation.is_some_and(|generation| generation >= 1),
            "a changed NFO must still queue the new collection"
        );
        Ok(())
    }

    #[tokio::test]
    async fn bounded_task_helper_caps_concurrency_and_preserves_input_order() {
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let results = run_bounded_tasks_in_order((0..12).collect(), 4, {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            move |value| {
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                async move {
                    let running = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    max_active.fetch_max(running, std::sync::atomic::Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    value * 2
                }
            }
        })
        .await;

        assert_eq!(max_active.load(std::sync::atomic::Ordering::SeqCst), 4);
        let results = results
            .into_iter()
            .map(|result| result.expect("bounded task should finish"))
            .collect::<Vec<_>>();
        assert_eq!(results, (0..12).map(|value| value * 2).collect::<Vec<_>>());
    }

    #[test]
    fn local_image_indexes_avoid_registered_and_assigned_indexes() {
        let indexed_image =
            |image_type: &str, image_index: i64, local_path: &str| StoredItemImage {
                id: format!("{image_type}-{image_index}"),
                item_id: "item".to_owned(),
                image_type: image_type.to_owned(),
                image_index,
                local_path: local_path.to_owned(),
                file_size: None,
                content_tag: None,
                source: "LOCAL".to_owned(),
                root_path: None,
            };
        let indexed = vec![
            indexed_image("FANART", 0, "/media/fanart.jpg"),
            indexed_image("FANART", 1, "/media/fanart1.jpg"),
            indexed_image("FANART", 2, "/media/fanart2.jpg"),
            indexed_image("FANART", 3, "/media/fanart3.jpg"),
        ];
        let mut assigned = BTreeMap::<&'static str, BTreeSet<i64>>::new();

        // A file that is already registered keeps its index across a rescan.
        assert_eq!(
            next_local_image_index(
                ImageType::Fanart,
                Path::new("/media/fanart2.jpg"),
                &indexed,
                &mut assigned,
            ),
            2
        );
        // A new file never takes an index that points at another file.
        assert_eq!(
            next_local_image_index(
                ImageType::Fanart,
                Path::new("/media/new.jpg"),
                &indexed,
                &mut assigned,
            ),
            4
        );
        assert_eq!(
            next_local_image_index(
                ImageType::Fanart,
                Path::new("/media/another.jpg"),
                &indexed,
                &mut assigned,
            ),
            5
        );
        // Other types keep the single canonical index the scanner assigns.
        assert_eq!(
            next_local_image_index(
                ImageType::Poster,
                Path::new("/media/poster.jpg"),
                &indexed,
                &mut assigned,
            ),
            0
        );
    }

    #[tokio::test]
    async fn movie_library_image_registration_batches_multiple_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        let mut fanart_png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([0, 255, 0, 255]),
        ))
        .write_to(&mut fanart_png, image::ImageFormat::Png)?;
        for (folder, stem) in [
            ("Movie One (2024)", "Movie.One.2024"),
            ("Movie Two (2024)", "Movie.Two.2024"),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(movie_dir.join("fanart.png"), fanart_png.get_ref()).await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let enricher = MetadataEnricher::new(database.clone());
        database.reset_query_count();
        let report = enricher.enrich_movie_library(library.id).await?;

        assert_eq!(report.items_processed, 2);
        assert_eq!(report.images_found, 2);
        assert_eq!(
            database.query_count(),
            3,
            "one source page query, one registered-image read for stable indexes, and one shared \
             image insert should cover both movies"
        );
        let images: Vec<(String, String)> = sqlx::query_as(
            "SELECT media_items.title, item_images.image_type
             FROM item_images
             JOIN media_items ON media_items.id = item_images.item_id
             ORDER BY media_items.title",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            images,
            vec![
                ("Movie One".to_owned(), "FANART".to_owned()),
                ("Movie Two".to_owned(), "FANART".to_owned())
            ]
        );

        let item_ids: Vec<(String, String)> =
            sqlx::query_as("SELECT id, title FROM media_items WHERE library_id = ? ORDER BY title")
                .bind(library.id.to_string())
                .fetch_all(database.pool())
                .await?;
        let blocked_item_id = item_ids.first().ok_or("missing first movie")?.0.clone();
        sqlx::query(
            "CREATE TRIGGER reject_one_movie_image BEFORE INSERT ON item_images
             WHEN NEW.item_id = (SELECT id FROM media_items WHERE title = 'Movie One')
             BEGIN SELECT RAISE(ABORT, 'injected item image failure'); END",
        )
        .execute(database.pool())
        .await?;
        let mut changed_fanart = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([0, 0, 255, 255]),
        ))
        .write_to(&mut changed_fanart, image::ImageFormat::Png)?;
        tokio::fs::write(
            media_root.join("Movie Two (2024)").join("fanart.png"),
            changed_fanart.get_ref(),
        )
        .await?;

        let recovery_report = enricher.enrich_movie_library(library.id).await?;
        assert_eq!(recovery_report.images_found, 1);
        assert!(recovery_report.failed_item_ids.contains(&blocked_item_id));
        Ok(())
    }

    #[tokio::test]
    async fn movie_library_keeps_nfo_errors_isolated_per_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        for (folder, stem, nfo) in [
            (
                "Broken Movie (2024)",
                "Broken.Movie.2024",
                "<movie><title>Broken</movie>",
            ),
            (
                "Healthy Movie (2024)",
                "Healthy.Movie.2024",
                "<movie><title>Healthy From NFO</title></movie>",
            ),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.nfo")), nfo).await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids: HashMap<String, String> =
            sqlx::query_as("SELECT id, title FROM media_items WHERE library_id = ?")
                .bind(library.id.to_string())
                .fetch_all(database.pool())
                .await?
                .into_iter()
                .map(|(item_id, title)| (title, item_id))
                .collect();

        let report = MetadataEnricher::new(database.clone())
            .enrich_movie_library(library.id)
            .await?;

        assert_eq!(report.items_processed, 2);
        assert_eq!(report.nfo_loaded, 1);
        assert_eq!(report.nfo_failed, 1);
        assert_eq!(
            report.failed_item_ids,
            vec![item_ids.get("Broken Movie").ok_or("broken item")?.clone()]
        );
        let healthy_title: String =
            sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
                .bind(item_ids.get("Healthy Movie").ok_or("healthy item")?)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(healthy_title, "Healthy From NFO");
        Ok(())
    }

    #[tokio::test]
    async fn series_library_image_registration_batches_multiple_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Series");
        let mut poster_png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut poster_png, image::ImageFormat::Png)?;
        for (series, episode) in [
            ("First Show", "First.Show.S01E01"),
            ("Second Show", "Second.Show.S01E01"),
        ] {
            let series_dir = media_root.join(series);
            let season_dir = series_dir.join("Season 01");
            tokio::fs::create_dir_all(&season_dir).await?;
            tokio::fs::write(series_dir.join("poster.png"), poster_png.get_ref()).await?;
            tokio::fs::write(season_dir.join(format!("{episode}.mkv")), b"media").await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Series", crate::library::LibraryKind::Series, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;

        let enricher = MetadataEnricher::new(database.clone());
        database.reset_query_count();
        let report = enricher.enrich_series_library(library.id).await?;

        assert_eq!(report.items_processed, 2);
        assert_eq!(report.images_found, 2);
        assert_eq!(
            database.query_count(),
            4,
            "one source page query, one existing-image read, one shared insert, and one fallback update should cover both series"
        );
        let images: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT media_items.title, item_images.image_type, item_images.local_path
             FROM item_images
             JOIN media_items ON media_items.id = item_images.item_id
             ORDER BY media_items.title",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(images.len(), 2);
        assert!(images.iter().all(|(title, image_type, path)| {
            image_type == "POSTER"
                && path.ends_with("poster.png")
                && (title == "First Show" || title == "Second Show")
        }));

        let first_series_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND title = 'First Show'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        let first_tag_before: Option<String> = sqlx::query_scalar(
            "SELECT content_tag FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&first_series_id)
        .fetch_one(database.pool())
        .await?;
        let second_tag_before: Option<String> = sqlx::query_scalar(
            "SELECT content_tag FROM item_images
             WHERE item_id = (SELECT id FROM media_items WHERE library_id = ? AND title = 'Second Show')
               AND image_type = 'POSTER'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER reject_one_series_image BEFORE INSERT ON item_images
             WHEN NEW.item_id = (SELECT id FROM media_items WHERE title = 'First Show')
             BEGIN SELECT RAISE(ABORT, 'injected series image failure'); END",
        )
        .execute(database.pool())
        .await?;
        let mut changed_poster = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([0, 0, 255, 255]),
        ))
        .write_to(&mut changed_poster, image::ImageFormat::Png)?;
        for series in ["First Show", "Second Show"] {
            tokio::fs::write(
                media_root.join(series).join("poster.png"),
                changed_poster.get_ref(),
            )
            .await?;
        }

        let recovery_report = enricher.enrich_series_library(library.id).await?;
        assert_eq!(recovery_report.images_found, 1);
        assert!(recovery_report.failed_item_ids.contains(&first_series_id));
        let first_tag_after: Option<String> = sqlx::query_scalar(
            "SELECT content_tag FROM item_images WHERE item_id = ? AND image_type = 'POSTER'",
        )
        .bind(&first_series_id)
        .fetch_one(database.pool())
        .await?;
        let second_tag_after: Option<String> = sqlx::query_scalar(
            "SELECT content_tag FROM item_images
             WHERE item_id = (SELECT id FROM media_items WHERE library_id = ? AND title = 'Second Show')
               AND image_type = 'POSTER'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(first_tag_after, first_tag_before);
        assert_ne!(second_tag_after, second_tag_before);
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_retains_home_video_path_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let blocking_parent = directory.path().join("not-a-directory");
        tokio::fs::write(&blocking_parent, b"file").await?;
        let source = StoredScanLocalMetadataSource {
            source_id: "source-1".to_owned(),
            item_id: "video-1".to_owned(),
            item_type: "VIDEO".to_owned(),
            probe_status: "READY".to_owned(),
            series_id: None,
            season_id: None,
            season_number: None,
            root_path: directory
                .path()
                .to_str()
                .ok_or("non-UTF8 temporary path")?
                .to_owned(),
            relative_path: "not-a-directory/video.mp4".to_owned(),
        };

        let lookups = scan_local_metadata_nfo_paths(&[source]).await;

        assert!(matches!(
            lookups.nfo_errors_by_item.get("video-1"),
            Some(MetadataError::Io { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_caches_shared_episode_sidecar_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let season_dir = directory.path().join("Series").join("Season 01");
        tokio::fs::create_dir_all(&season_dir).await?;
        let series_nfo = directory.path().join("Series").join("tvshow.nfo");
        tokio::fs::write(&series_nfo, "<tvshow />").await?;
        let season_nfo = season_dir.join("season01.nfo");
        tokio::fs::write(&season_nfo, "<season />").await?;
        let shared_nfo = season_dir.join("episode.nfo");
        tokio::fs::write(&shared_nfo, "<episodedetails />").await?;
        let named_nfo = season_dir.join("Episode 03.nfo");
        tokio::fs::write(
            &named_nfo,
            "<episodedetails><title>Named</title></episodedetails>",
        )
        .await?;
        let root_path = directory
            .path()
            .to_str()
            .ok_or("non-UTF8 temporary path")?
            .to_owned();
        let episode_source = |item_id: &str, episode_name: &str| StoredScanLocalMetadataSource {
            source_id: format!("source-{item_id}"),
            item_id: item_id.to_owned(),
            item_type: "EPISODE".to_owned(),
            probe_status: "READY".to_owned(),
            series_id: Some("series-1".to_owned()),
            season_id: Some("season-1".to_owned()),
            season_number: Some(1),
            root_path: root_path.clone(),
            relative_path: format!("Series/Season 01/{episode_name}.mkv"),
        };
        let sources = [
            episode_source("episode-1", "Episode 01"),
            episode_source("episode-2", "Episode 02"),
            episode_source("episode-3", "Episode 03"),
        ];

        let snapshot = scan_local_metadata_nfo_paths(&sources).await;

        assert_eq!(
            snapshot.nfo_paths_by_item.get("episode-1"),
            Some(&shared_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("episode-2"),
            Some(&shared_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("episode-3"),
            Some(&named_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("series-1"),
            Some(&series_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("season-1"),
            Some(&season_nfo)
        );
        assert_eq!(snapshot.nfo_candidate_probe_count, 6);
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_caches_repeated_hierarchy_candidate_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let season_dir = directory.path().join("Series").join("Season 01");
        tokio::fs::create_dir_all(&season_dir).await?;
        let series_nfo = directory.path().join("Series").join("tvshow.nfo");
        tokio::fs::write(&series_nfo, "<tvshow />").await?;
        let season_nfo = season_dir.join("season01.nfo");
        tokio::fs::write(&season_nfo, "<season />").await?;
        let shared_episode_nfo = season_dir.join("episode.nfo");
        tokio::fs::write(&shared_episode_nfo, "<episodedetails />").await?;
        let root_path = directory
            .path()
            .to_str()
            .ok_or("non-UTF8 temporary path")?
            .to_owned();
        let sources = [
            StoredScanLocalMetadataSource {
                source_id: "source-first".to_owned(),
                item_id: "episode-first".to_owned(),
                item_type: "EPISODE".to_owned(),
                probe_status: "READY".to_owned(),
                series_id: Some("series-first".to_owned()),
                season_id: Some("season-first".to_owned()),
                season_number: Some(1),
                root_path: root_path.clone(),
                relative_path: "Series/Season 01/Episode 01.mkv".to_owned(),
            },
            StoredScanLocalMetadataSource {
                source_id: "source-second".to_owned(),
                item_id: "episode-second".to_owned(),
                item_type: "EPISODE".to_owned(),
                probe_status: "READY".to_owned(),
                series_id: Some("series-second".to_owned()),
                season_id: Some("season-second".to_owned()),
                season_number: Some(1),
                root_path,
                relative_path: "Series/Season 01/Episode 02.mkv".to_owned(),
            },
        ];

        let snapshot = scan_local_metadata_nfo_paths(&sources).await;

        assert_eq!(
            snapshot.nfo_paths_by_item.get("series-first"),
            Some(&series_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("series-second"),
            Some(&series_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("season-first"),
            Some(&season_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("season-second"),
            Some(&season_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("episode-first"),
            Some(&shared_episode_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("episode-second"),
            Some(&shared_episode_nfo)
        );
        assert_eq!(snapshot.nfo_candidate_probe_count, 5);
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_path_discovery_has_bounded_concurrency()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let season_dir = directory.path().join("Series").join("Season 01");
        tokio::fs::create_dir_all(&season_dir).await?;
        let shared_nfo = season_dir.join("episode.nfo");
        tokio::fs::write(&shared_nfo, "<episodedetails />").await?;
        let root_path = directory
            .path()
            .to_str()
            .ok_or("non-UTF8 temporary path")?
            .to_owned();
        let sources = (0..12)
            .map(|index| StoredScanLocalMetadataSource {
                source_id: format!("source-{index}"),
                item_id: format!("episode-{index}"),
                item_type: "EPISODE".to_owned(),
                probe_status: "READY".to_owned(),
                series_id: None,
                season_id: None,
                season_number: None,
                root_path: root_path.clone(),
                relative_path: format!("Series/Season 01/Episode {index:02}.mkv"),
            })
            .collect::<Vec<_>>();

        let snapshot = scan_local_metadata_nfo_paths(&sources).await;

        assert_eq!(snapshot.nfo_candidate_probe_count, 13);
        assert!(snapshot.nfo_candidate_max_concurrency > 1);
        assert!(snapshot.nfo_candidate_max_concurrency <= 4);
        for source in &sources {
            assert_eq!(
                snapshot.nfo_paths_by_item.get(&source.item_id),
                Some(&shared_nfo)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_hierarchy_keeps_first_source_selection()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let first_root = directory.path().join("first");
        let second_root = directory.path().join("second");
        let first_season = first_root.join("Series").join("Season 01");
        let second_season = second_root.join("Series").join("Season 01");
        tokio::fs::create_dir_all(&first_season).await?;
        tokio::fs::create_dir_all(&second_season).await?;
        let first_series_nfo = first_root.join("Series").join("tvshow.nfo");
        let second_series_nfo = second_root.join("Series").join("tvshow.nfo");
        let first_season_nfo = first_season.join("season01.nfo");
        let second_season_nfo = second_season.join("season01.nfo");
        tokio::fs::write(&first_series_nfo, "<tvshow><title>First</title></tvshow>").await?;
        tokio::fs::write(&second_series_nfo, "<tvshow><title>Second</title></tvshow>").await?;
        tokio::fs::write(&first_season_nfo, "<season><title>First</title></season>").await?;
        tokio::fs::write(&second_season_nfo, "<season><title>Second</title></season>").await?;
        let sources = [
            StoredScanLocalMetadataSource {
                source_id: "source-first".to_owned(),
                item_id: "episode-first".to_owned(),
                item_type: "EPISODE".to_owned(),
                probe_status: "READY".to_owned(),
                series_id: Some("series-shared".to_owned()),
                season_id: Some("season-shared".to_owned()),
                season_number: Some(1),
                root_path: first_root.to_str().ok_or("non-UTF8 first root")?.to_owned(),
                relative_path: "Series/Season 01/Episode 01.mkv".to_owned(),
            },
            StoredScanLocalMetadataSource {
                source_id: "source-second".to_owned(),
                item_id: "episode-second".to_owned(),
                item_type: "EPISODE".to_owned(),
                probe_status: "READY".to_owned(),
                series_id: Some("series-shared".to_owned()),
                season_id: Some("season-shared".to_owned()),
                season_number: Some(1),
                root_path: second_root
                    .to_str()
                    .ok_or("non-UTF8 second root")?
                    .to_owned(),
                relative_path: "Series/Season 01/Episode 02.mkv".to_owned(),
            },
        ];

        let snapshot = scan_local_metadata_nfo_paths(&sources).await;

        assert_eq!(
            snapshot.nfo_paths_by_item.get("series-shared"),
            Some(&first_series_nfo)
        );
        assert_eq!(
            snapshot.nfo_paths_by_item.get("season-shared"),
            Some(&first_season_nfo)
        );
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_metadata_nfo_reuses_the_image_stage_source_lookup()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        for (folder, stem, title) in [
            ("Movie One (2024)", "Movie.One.2024", "Movie One"),
            ("Movie Two (2024)", "Movie.Two.2024", "Movie Two"),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(
                movie_dir.join(format!("{stem}.nfo")),
                format!("<movie><title>{title}</title></movie>"),
            )
            .await?;
        }
        let no_nfo_dir = media_root.join("Movie Three (2024)");
        tokio::fs::create_dir_all(&no_nfo_dir).await?;
        tokio::fs::write(no_nfo_dir.join("Movie.Three.2024.mkv"), b"media").await?;

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let entry_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM filesystem_entries
             WHERE relative_path LIKE 'Movie % (2024)/%.mkv' ORDER BY relative_path",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), 3);

        let enricher = MetadataEnricher::new(database.clone());
        let image_batch = enricher
            .index_scan_local_metadata_batch_images(&entry_ids)
            .await?;
        database.reset_query_count();

        let batch = enricher
            .enrich_scan_local_metadata_batch_nfo(image_batch.sources, &[])
            .await?;

        assert_eq!(batch.report.items_processed, 3);
        assert_eq!(batch.report.nfo_loaded, 2);
        assert_eq!(
            database.query_count(),
            6,
            "two NFOs share metadata and source lookups plus one reference refresh each"
        );

        let no_nfo_entry_id: String = sqlx::query_scalar(
            "SELECT id FROM filesystem_entries WHERE relative_path LIKE 'Movie Three %' LIMIT 1",
        )
        .fetch_one(database.pool())
        .await?;
        let no_nfo_image_batch = enricher
            .index_scan_local_metadata_batch_images(std::slice::from_ref(&no_nfo_entry_id))
            .await?;
        database.reset_query_count();
        let no_nfo_batch = enricher
            .enrich_scan_local_metadata_batch_nfo(no_nfo_image_batch.sources, &[])
            .await?;
        assert_eq!(no_nfo_batch.report.items_processed, 1);
        assert_eq!(no_nfo_batch.report.nfo_loaded, 0);
        assert_eq!(
            database.query_count(),
            1,
            "a batch without NFO files should skip the media metadata lookup"
        );

        let stale_image_batch = enricher
            .index_scan_local_metadata_batch_images(std::slice::from_ref(&entry_ids[0]))
            .await?;
        sqlx::query(
            "UPDATE filesystem_entries SET is_missing = 1
             WHERE id = ?",
        )
        .bind(&entry_ids[0])
        .execute(database.pool())
        .await?;
        database.reset_query_count();
        let stale_nfo_batch = enricher
            .enrich_scan_local_metadata_batch_nfo(stale_image_batch.sources, &[])
            .await?;
        assert_eq!(stale_nfo_batch.report.items_processed, 0);
        assert!(stale_nfo_batch.source_identities.is_empty());
        assert_eq!(
            database.query_count(),
            1,
            "stale preferred sources should be rejected by the same bounded validation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_nfo_page_flushes_actor_credits_and_isolates_invalid_nfo()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        let entries = [
            (
                "Movie One (2024)",
                "Movie.One.2024",
                "<movie><title>broken nfo",
            ),
            (
                "Movie Two (2024)",
                "Movie.Two.2024",
                "<movie><title>Movie Two</title><actor><name>演员甲</name><tmdbid>101</tmdbid><order>0</order></actor></movie>",
            ),
            (
                "Movie Three (2024)",
                "Movie.Three.2024",
                "<movie><title>Movie Three</title><actor><name>演员乙</name><tmdbid>102</tmdbid><order>0</order></actor></movie>",
            ),
        ];
        for (folder, stem, nfo) in entries {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.nfo")), nfo).await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let entry_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM filesystem_entries
             WHERE relative_path LIKE 'Movie % (2024)/%.mkv' ORDER BY relative_path",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), entries.len());

        let people = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
        let resources = ResourceMetrics::new();
        let concurrency_probe = ScanLocalMovieNfoConcurrencyProbe::new();
        let mut enricher = MetadataEnricher::new(database.clone())
            .with_people(people.clone())
            .with_resource_metrics(resources.clone());
        enricher.scan_local_movie_nfo_concurrency_probe = Some(concurrency_probe.clone());
        let image_batch = enricher
            .index_scan_local_metadata_batch_images(&entry_ids)
            .await?;
        let invalid_item_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND title = 'Movie One'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER reject_nfo_person_credit BEFORE INSERT ON person_credit_links
             BEGIN SELECT RAISE(ABORT, 'injected actor credit failure'); END",
        )
        .execute(database.pool())
        .await?;
        let batch = enricher
            .enrich_scan_local_metadata_batch_nfo(image_batch.sources, &[])
            .await?;

        assert_eq!(batch.report.items_processed, 3);
        assert_eq!(batch.report.nfo_loaded, 2);
        assert_eq!(batch.report.nfo_failed, 1);
        let max_nfo_concurrency = concurrency_probe
            .peak
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (2..=LOCAL_MOVIE_NFO_ENRICH_CONCURRENCY).contains(&max_nfo_concurrency),
            "scan-local movie NFO enrichment should overlap while staying within the configured limit; observed {max_nfo_concurrency}"
        );
        assert!(batch.report.failed_item_ids.contains(&invalid_item_id));
        for title in ["Movie Two", "Movie Three"] {
            let item_id: String =
                sqlx::query_scalar("SELECT id FROM media_items WHERE library_id = ? AND title = ?")
                    .bind(library.id.to_string())
                    .bind(title)
                    .fetch_one(database.pool())
                    .await?;
            assert!(
                batch.report.failed_item_ids.contains(&item_id),
                "expected item {item_id} ({title}) to fail as part of the actor-credit batch; failed IDs: {:?}",
                batch.report.failed_item_ids,
            );
        }
        let failed_chunk_items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM person_index_item_state
             WHERE item_id IN (
                 SELECT id FROM media_items WHERE library_id = ? AND title IN ('Movie Two', 'Movie Three')
             )",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            failed_chunk_items, 0,
            "the failed chunk should roll back atomically"
        );
        let failed_chunk_credits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM person_credit_links pcl
             JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
             WHERE pci.item_id IN (
                 SELECT id FROM media_items WHERE library_id = ? AND title IN ('Movie Two', 'Movie Three')
             )",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(failed_chunk_credits, 0);
        sqlx::query("DROP TRIGGER reject_nfo_person_credit")
            .execute(database.pool())
            .await?;
        let retry_sources = database
            .list_scan_local_metadata_sources(&entry_ids)
            .await?;
        let retry_batch = enricher
            .enrich_scan_local_metadata_batch_nfo(retry_sources, &[])
            .await?;
        assert_eq!(retry_batch.report.nfo_failed, 1);
        assert_eq!(retry_batch.report.failed_item_ids, vec![invalid_item_id]);
        let metrics = resources.snapshot().await;
        assert_eq!(metrics.metadata.counters["batch.local_nfo_page.count"], 2);
        assert_eq!(metrics.metadata.counters["batch.local_nfo_page.items"], 6);
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_page.max_items"],
            3
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_page.error.count"],
            2
        );
        assert!(metrics.metadata.stage_p95_ms.contains_key("local_nfo_page"));
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.count"],
            2
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.items"],
            4
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.max_items"],
            2
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.credit_entries"],
            4
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.success.count"],
            1
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_actor_credits_tx.error.count"],
            1
        );
        assert!(
            metrics
                .metadata
                .stage_p95_ms
                .contains_key("local_nfo_actor_credits_tx")
        );
        let indexed_items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM person_index_item_state
             WHERE item_id IN (
                 SELECT id FROM media_items WHERE library_id = ? AND title IN ('Movie Two', 'Movie Three')
             )",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            indexed_items, 2,
            "valid item credits should flush as one page batch"
        );
        let credits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM person_credit_links pcl
             JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
             WHERE pci.item_id IN (
                 SELECT id FROM media_items WHERE library_id = ? AND title IN ('Movie Two', 'Movie Three')
             )",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(credits, 2);

        for title in ["Movie Two", "Movie Three"] {
            let item_id: String =
                sqlx::query_scalar("SELECT id FROM media_items WHERE library_id = ? AND title = ?")
                    .bind(library.id.to_string())
                    .bind(title)
                    .fetch_one(database.pool())
                    .await?;
            let nfo_path = media_root
                .join(format!("{title} (2024)"))
                .join(format!("{}.2024.nfo", title.replace(' ', ".")));
            let fingerprint = nfo_content_fingerprint(&tokio::fs::read(nfo_path).await?);
            assert!(
                people
                    .item_actor_relation_is_current(&item_id, &fingerprint)
                    .await?
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn scan_local_movie_page_serializes_conflicting_identity_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        for (folder, stem, nfo) in [
            (
                "Identity Alpha (1985)",
                "Identity.Alpha.1985",
                "<movie><title>Shared Page Identity</title><year>1999</year></movie>",
            ),
            (
                "Identity Beta (1986)",
                "Identity.Beta.1986",
                "<movie><title>Shared Page Identity</title><year>1999</year></movie>",
            ),
            (
                "Identity Regular (2000)",
                "Identity.Regular.2000",
                "<movie><title>Identity Regular</title><year>2000</year><plot>Ordinary NFO overview</plot></movie>",
            ),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(movie_dir.join("movie.nfo"), nfo).await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let original_items: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT id, title, production_year FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY production_year",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert_eq!(original_items.len(), 3);
        let conflict_items = original_items
            .iter()
            .filter(|(_, _, year)| matches!(year, 1985 | 1986))
            .map(|(item_id, _, _)| item_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(conflict_items.len(), 2);
        let regular_item_id = original_items
            .iter()
            .find(|(_, _, year)| *year == 2000)
            .ok_or("regular movie")?
            .0
            .clone();
        let entry_ids = sqlx::query_scalar::<_, String>(
            "SELECT source.filesystem_entry_id FROM media_sources source
             JOIN media_items item ON item.id = source.item_id
             WHERE item.library_id = ? AND source.filesystem_entry_id IS NOT NULL
             ORDER BY item.production_year",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), 3);
        let sources = database
            .list_scan_local_metadata_sources(&entry_ids)
            .await?;
        assert_eq!(sources.len(), 3);

        let concurrency_probe =
            ScanLocalMovieNfoConcurrencyProbe::new().with_identity_conflict_gate(2);
        let identity_gate = Arc::clone(
            concurrency_probe
                .identity_conflict_gate
                .as_ref()
                .ok_or("identity conflict gate")?,
        );
        let resources = ResourceMetrics::new();
        let mut enricher =
            MetadataEnricher::new(database.clone()).with_resource_metrics(resources.clone());
        enricher.scan_local_movie_nfo_concurrency_probe = Some(concurrency_probe);
        let batch_task = tokio::spawn(async move {
            enricher
                .enrich_scan_local_metadata_batch_nfo(sources, &[])
                .await
        });

        // The changed-identity tasks wait at the test gate. The ordinary movie can
        // therefore enqueue its update first, making an early page flush observable.
        let ordinary_update = identity_gate.metadata_updates_pushed.acquire().await?;
        ordinary_update.forget();
        for _ in 0..2 {
            let ready = identity_gate.ready_contenders.acquire().await?;
            ready.forget();
        }
        identity_gate.release_contenders.add_permits(2);
        let first_check = identity_gate.conflict_checks_passed.acquire().await?;
        first_check.forget();
        let identity_guard_held_during_check = identity_gate
            .identity_guard_held_after_first_check
            .load(std::sync::atomic::Ordering::SeqCst);
        let transactions_while_check_is_held = resources.snapshot().await;
        identity_gate.release_first_check.add_permits(1);
        assert!(
            identity_guard_held_during_check,
            "the page identity guard must remain held after the database check"
        );
        assert_eq!(
            transactions_while_check_is_held
                .metadata
                .counters
                .get("batch.local_nfo_state_tx.count")
                .copied()
                .unwrap_or_default(),
            0,
            "identity conflict checks must not flush pending page metadata updates"
        );

        let batch = batch_task.await??;
        assert_eq!(batch.report.items_processed, 3);
        assert_eq!(batch.report.nfo_loaded, 2);
        assert_eq!(batch.report.nfo_failed, 1);
        assert_eq!(batch.report.non_retryable_failed_item_ids.len(), 1);
        let failed_conflict_id = &batch.report.non_retryable_failed_item_ids[0];
        assert!(conflict_items.contains(failed_conflict_id));
        assert!(!batch.report.failed_item_ids.contains(&regular_item_id));

        let shared_identity_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE'
               AND title = 'Shared Page Identity' AND production_year = 1999",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(shared_identity_count, 1);
        let unchanged_conflict_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items
             WHERE id IN (?, ?) AND title <> 'Shared Page Identity'",
        )
        .bind(&conflict_items[0])
        .bind(&conflict_items[1])
        .fetch_one(database.pool())
        .await?;
        assert_eq!(unchanged_conflict_count, 1);
        let regular_metadata: (String, Option<String>) =
            sqlx::query_as("SELECT title, overview FROM media_items WHERE id = ?")
                .bind(&regular_item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(regular_metadata.0, "Identity Regular");
        assert_eq!(regular_metadata.1.as_deref(), Some("Ordinary NFO overview"));
        let final_metrics = resources.snapshot().await;
        assert_eq!(
            final_metrics
                .metadata
                .counters
                .get("batch.local_nfo_state_tx.count")
                .copied()
                .unwrap_or_default(),
            1,
            "ordinary and accepted identity metadata updates should share the page-end flush"
        );
        assert_eq!(
            final_metrics
                .metadata
                .counters
                .get("batch.local_nfo_state_tx.metadata_updates")
                .copied()
                .unwrap_or_default(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn series_image_registration_rolls_back_when_fallback_update_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Artwork", crate::library::LibraryKind::Series, false)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title,
                identification_status, poster_fallback_required)
             VALUES ('artwork-item', ?, 'SERIES', 'Show', 'show', 'LOCAL_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER reject_artwork_fallback BEFORE UPDATE OF poster_fallback_required
             ON media_items BEGIN SELECT RAISE(ABORT, 'fallback failure'); END",
        )
        .execute(database.pool())
        .await?;
        let poster = directory.path().join("poster.jpg");
        let mut poster_png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([21, 43, 65, 255]),
        ))
        .write_to(&mut poster_png, image::ImageFormat::Png)?;
        tokio::fs::write(&poster, poster_png.get_ref()).await?;
        let enricher = MetadataEnricher::new(database.clone());
        let mut report = MetadataReport::default();
        assert!(
            enricher
                .index_images(
                    "artwork-item",
                    vec![LocalImage {
                        image_type: ImageType::Poster,
                        path: poster.clone(),
                    }],
                    &mut report,
                    false,
                )
                .await
                .is_err()
        );
        assert!(database.list_item_images("artwork-item").await?.is_empty());
        sqlx::query("DROP TRIGGER reject_artwork_fallback")
            .execute(database.pool())
            .await?;
        assert_eq!(
            enricher
                .index_images(
                    "artwork-item",
                    vec![LocalImage {
                        image_type: ImageType::Poster,
                        path: poster,
                    }],
                    &mut report,
                    false,
                )
                .await?,
            1
        );
        let fallback: i64 = sqlx::query_scalar(
            "SELECT poster_fallback_required FROM media_items WHERE id = 'artwork-item'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(fallback, 0);
        Ok(())
    }

    #[tokio::test]
    async fn scan_local_nfo_metadata_batch_falls_back_per_item_after_transaction_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("Movies");
        for (folder, stem, title) in [
            ("Movie One (2024)", "Movie.One.2024", "Updated One"),
            ("Movie Two (2024)", "Movie.Two.2024", "Updated Two"),
        ] {
            let movie_dir = media_root.join(folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join(format!("{stem}.mkv")), b"media").await?;
            tokio::fs::write(
                movie_dir.join(format!("{stem}.nfo")),
                format!("<movie><title>{title}</title><year>2024</year></movie>"),
            )
            .await?;
        }

        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let entry_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM filesystem_entries
             WHERE relative_path LIKE 'Movie % (2024)/%.mkv' ORDER BY relative_path",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), 2);

        let failed_item_id: String = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND title = 'Movie Two'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER reject_second_local_nfo_metadata_update
             BEFORE UPDATE OF title ON media_items
             WHEN OLD.title = 'Movie Two'
             BEGIN SELECT RAISE(ABORT, 'injected metadata failure'); END",
        )
        .execute(database.pool())
        .await?;

        let resources = ResourceMetrics::new();
        let enricher =
            MetadataEnricher::new(database.clone()).with_resource_metrics(resources.clone());
        let image_batch = enricher
            .index_scan_local_metadata_batch_images(&entry_ids)
            .await?;
        let batch = enricher
            .enrich_scan_local_metadata_batch_nfo(image_batch.sources, &[])
            .await?;

        assert_eq!(batch.report.nfo_loaded, 1);
        assert_eq!(batch.report.nfo_failed, 1);
        assert_eq!(batch.report.failed_item_ids, [failed_item_id.as_str()]);
        let metrics = resources.snapshot().await;
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.count"], 3,
            "page transaction and fallback writes must all be recorded: {:?}",
            metrics.metadata.counters
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.items"], 4,
            "the failed page batch contains both items, then each item is retried"
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.metadata_updates"],
            4
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.default_repairs"],
            0
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.success.count"],
            1
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.error.count"],
            2
        );
        assert!(
            metrics
                .metadata
                .stage_p95_ms
                .contains_key("local_nfo_state_tx")
        );
        let titles: Vec<String> = sqlx::query_scalar(
            "SELECT title FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY title",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert_eq!(titles, ["Movie Two", "Updated One"]);
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_nfo_defaults_share_the_page_state_write_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::nfo::LocalNfoDetails;

        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        let item_id = "unchanged-nfo-defaults-item";
        let nfo_path = directory.path().join("movie.nfo");
        let nfo_bytes = b"<movie><title>Local title</title><tmdbid>42</tmdbid><premiered>2026-01-02</premiered></movie>";
        tokio::fs::write(&nfo_path, nfo_bytes).await?;
        let fingerprint = nfo_fingerprint(&nfo_path).await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                provider_ids_json, metadata_fingerprint, nfo_collection_reference_key
             ) VALUES (?, ?, 'MOVIE', 'Local title', 'local title', 'LOCAL_CONFIRMED', '{}', ?, '')",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(&fingerprint)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('deferred-metadata-item', ?, 'MOVIE', 'Before', 'before', 'LOCAL_CONFIRMED')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        let details = LocalNfoDetails {
            premiered: Some("2026-01-02".to_owned()),
            provider_ids: BTreeMap::from([("tmdb".to_owned(), "42".to_owned())]),
            ..LocalNfoDetails::default()
        };
        let local_nfo = LocalNfoMetadataStore::new(database.clone());
        let (_, semantic_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(nfo_bytes)?;
        let raw_content_fingerprint = nfo_content_fingerprint(nfo_bytes);
        local_nfo
            .write_item_with_semantic_fingerprint(
                item_id,
                &raw_content_fingerprint,
                Some(&semantic_fingerprint),
                Some(&raw_content_fingerprint),
                &details,
            )
            .await?;
        sqlx::query("UPDATE media_items SET nfo_collection_reference_key = '' WHERE id = ?")
            .bind(item_id)
            .execute(database.pool())
            .await?;
        let metadata = database
            .find_media_item_metadata(item_id)
            .await?
            .ok_or("unchanged media metadata should exist")?;
        let resources = ResourceMetrics::new();
        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(local_nfo)
            .with_resource_metrics(resources.clone());
        let deferred = DeferredLocalNfoMetadataUpdates::default();
        database.reset_query_count();
        let report = enricher
            .enrich_nfo_item_with_metadata(
                item_id,
                &nfo_path,
                Some(metadata),
                None,
                Some(deferred.clone()),
                false,
            )
            .await?;
        assert_eq!(report.nfo_skipped, 1);
        assert_eq!(
            database.query_count(),
            1,
            "the unchanged NFO should read its rich cache and skip redundant movie collection reconciliation"
        );
        let defaults_before_flush: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT provider_ids_json, premiere_date FROM media_items WHERE id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(defaults_before_flush, (Some("{}".to_owned()), None));

        let metadata_fingerprint = [8_u8; 32];
        deferred
            .push(
                MediaMetadataUpdate {
                    item_id: "deferred-metadata-item",
                    title: "After",
                    original_title: None,
                    overview: None,
                    production_year: None,
                    premiere_date: None,
                    rating: None,
                    rating_source: None,
                    provider_ids_json: None,
                    metadata_fingerprint: &metadata_fingerprint,
                    provenance_json: "{}",
                    locked_fields_json: "{}",
                },
                None,
                None,
                None,
            )
            .await;
        enricher
            .flush_deferred_local_nfo_metadata_updates(&deferred)
            .await;
        assert!(deferred.take_failures().await.is_empty());
        let metrics = resources.snapshot().await;
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.count"],
            1
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.items"],
            2
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.metadata_updates"],
            1
        );
        assert_eq!(
            metrics.metadata.counters["batch.local_nfo_state_tx.default_repairs"],
            1
        );
        assert!(
            metrics
                .metadata
                .stage_p95_ms
                .contains_key("local_nfo_state_tx")
        );

        let defaults_after_flush: (String, Option<String>) =
            sqlx::query_as("SELECT provider_ids_json, premiere_date FROM media_items WHERE id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?;
        let updated_title: String =
            sqlx::query_scalar("SELECT title FROM media_items WHERE id = 'deferred-metadata-item'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            defaults_after_flush,
            (r#"{"tmdb":"42"}"#.to_owned(), Some("2026-01-02".to_owned()))
        );
        assert_eq!(updated_title, "After");
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_nfo_with_complete_defaults_skips_repair_query()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::nfo::LocalNfoDetails;

        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        let item_id = "unchanged-nfo-item";
        let nfo_path = directory.path().join("movie.nfo");
        let nfo_bytes = b"<movie><title>Local title</title><tmdbid>42</tmdbid><premiered>2026-01-02</premiered></movie>";
        tokio::fs::write(&nfo_path, nfo_bytes).await?;
        let fingerprint = nfo_fingerprint(&nfo_path).await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                provider_ids_json, premiere_date, metadata_fingerprint,
                nfo_collection_reference_key
             ) VALUES (?, ?, 'MOVIE', 'Local title', 'local title', 'LOCAL_CONFIRMED', ?, ?, ?, '')",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(r#"{"tmdb":"99"}"#)
        .bind("2025-01-02")
        .bind(fingerprint)
        .execute(database.pool())
        .await?;

        let details = LocalNfoDetails {
            premiered: Some("2026-01-02".to_owned()),
            provider_ids: BTreeMap::from([("tmdb".to_owned(), "42".to_owned())]),
            ..LocalNfoDetails::default()
        };
        let (_, semantic_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(nfo_bytes)?;
        let raw_content_fingerprint = nfo_content_fingerprint(nfo_bytes);
        LocalNfoMetadataStore::new(database.clone())
            .write_item_with_semantic_fingerprint(
                item_id,
                &raw_content_fingerprint,
                Some(&semantic_fingerprint),
                Some(&raw_content_fingerprint),
                &details,
            )
            .await?;
        sqlx::query("UPDATE media_items SET nfo_collection_reference_key = '' WHERE id = ?")
            .bind(item_id)
            .execute(database.pool())
            .await?;

        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
        database.reset_query_count();
        let report = enricher.enrich_nfo_item(item_id, &nfo_path).await?;

        assert_eq!(report.nfo_skipped, 1);
        assert_eq!(
            database.query_count(),
            2,
            "unchanged NFO should read metadata and cache, skipping redundant movie collection reconciliation"
        );
        let retained_provider_ids: String =
            sqlx::query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(retained_provider_ids, r#"{"tmdb":"99"}"#);
        let retained_premiere_date: Option<String> =
            sqlx::query_scalar("SELECT premiere_date FROM media_items WHERE id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(retained_premiere_date.as_deref(), Some("2025-01-02"));
        Ok(())
    }

    #[tokio::test]
    async fn identical_nfo_content_at_a_new_path_reuses_the_rich_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::nfo::LocalNfoDetails;

        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = crate::application::libraries::LibraryService::new(database.clone())
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        let item_id = "same-content-new-path-item";
        let original_path = directory.path().join("original.nfo");
        let moved_path = directory.path().join("moved.nfo");
        let nfo_bytes = b"<movie><title>Local title</title><tmdbid>42</tmdbid><premiered>2026-01-02</premiered></movie>";
        tokio::fs::write(&original_path, nfo_bytes).await?;
        tokio::fs::write(&moved_path, nfo_bytes).await?;
        let original_fingerprint = nfo_fingerprint(&original_path).await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                provider_ids_json, premiere_date, metadata_fingerprint
             ) VALUES (?, ?, 'MOVIE', 'Local title', 'local title', 'LOCAL_CONFIRMED', ?, ?, ?)",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(r#"{"tmdb":"99"}"#)
        .bind("2025-01-02")
        .bind(original_fingerprint)
        .execute(database.pool())
        .await?;

        let details = LocalNfoDetails {
            premiered: Some("2026-01-02".to_owned()),
            provider_ids: BTreeMap::from([("tmdb".to_owned(), "42".to_owned())]),
            ..LocalNfoDetails::default()
        };
        let (_, semantic_fingerprint) =
            parse_local_nfo_projection_with_semantic_fingerprint(nfo_bytes)?;
        let raw_content_fingerprint = nfo_content_fingerprint(nfo_bytes);
        LocalNfoMetadataStore::new(database.clone())
            .write_item_with_semantic_fingerprint(
                item_id,
                &raw_content_fingerprint,
                Some(&semantic_fingerprint),
                Some(&raw_content_fingerprint),
                &details,
            )
            .await?;

        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
        database.reset_query_count();
        let report = enricher.enrich_nfo_item(item_id, &moved_path).await?;

        assert_eq!(report.nfo_skipped, 1);
        assert_eq!(report.nfo_loaded, 0);
        assert_eq!(
            database.query_count(),
            4,
            "identical content should reuse its cache while syncing the stat and collection state"
        );
        let stored_fingerprint: Vec<u8> =
            sqlx::query_scalar("SELECT metadata_fingerprint FROM media_items WHERE id = ?")
                .bind(item_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(stored_fingerprint, nfo_fingerprint(&moved_path).await?);

        tokio::fs::write(
            &moved_path,
            b"<movie><title>Changed title</title><tmdbid>42</tmdbid><premiered>2026-01-02</premiered></movie>",
        )
        .await?;
        let changed_report = enricher.enrich_nfo_item(item_id, &moved_path).await?;
        assert_eq!(changed_report.nfo_loaded, 1);
        assert_eq!(changed_report.nfo_skipped, 0);
        let title: String = sqlx::query_scalar("SELECT title FROM media_items WHERE id = ?")
            .bind(item_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(title, "Changed title");
        Ok(())
    }

    #[test]
    fn merges_only_new_provider_ids() {
        let current = Some(r#"{"tmdb":"603"}"#);
        let incoming = BTreeMap::from([
            ("TMDB".to_owned(), "999".to_owned()),
            ("imdb".to_owned(), "tt0133093".to_owned()),
        ]);

        assert_eq!(
            merged_provider_ids_json(current, &incoming).as_deref(),
            Some(r#"{"imdb":"tt0133093","tmdb":"603"}"#)
        );
    }

    #[test]
    fn returns_none_when_incoming_ids_are_already_known() {
        let current = Some(r#"{"tmdb":"603"}"#);
        let incoming = BTreeMap::from([(String::from("TMDB"), String::from("603"))]);

        assert!(merged_provider_ids_json(current, &incoming).is_none());
    }

    #[test]
    fn merged_provider_ids_json_normalizes_and_self_heals_duplicate_case_keys() {
        let mixed = Some(r#"{"Tmdb":"603"}"#);
        let incoming = BTreeMap::from([("Imdb".to_owned(), "tt0133093".to_owned())]);
        assert_eq!(
            merged_provider_ids_json(mixed, &incoming).as_deref(),
            Some(r#"{"imdb":"tt0133093","tmdb":"603"}"#)
        );

        let dirty_duplicates = Some(r#"{"Tmdb":"32798","tmdb":"91097"}"#);
        let same_incoming = BTreeMap::from([("tmdb".to_owned(), "91097".to_owned())]);
        assert_eq!(
            merged_provider_ids_json(dirty_duplicates, &same_incoming).as_deref(),
            Some(r#"{"tmdb":"91097"}"#)
        );
    }

    #[test]
    fn provider_ids_conflict_checks_tmdb_first_and_imdb_fallback() {
        let tmdb_91097 = BTreeMap::from([("Tmdb".to_owned(), " 91097 ".to_owned())]);
        let tmdb_32798 = BTreeMap::from([("tmdb".to_owned(), "32798".to_owned())]);
        assert!(provider_ids_conflict(&tmdb_91097, &tmdb_32798));

        let matching_tmdb_different_imdb = BTreeMap::from([
            ("tmdb".to_owned(), "91097".to_owned()),
            ("imdb".to_owned(), "tt1".to_owned()),
        ]);
        let same_tmdb_other_imdb = BTreeMap::from([
            ("TMDB".to_owned(), "91097".to_owned()),
            ("imdb".to_owned(), "tt2".to_owned()),
        ]);
        assert!(!provider_ids_conflict(
            &matching_tmdb_different_imdb,
            &same_tmdb_other_imdb
        ));

        let imdb_only_left = BTreeMap::from([("Imdb".to_owned(), "TT0133093".to_owned())]);
        let imdb_only_right_diff = BTreeMap::from([
            ("tmdb".to_owned(), "32798".to_owned()),
            ("imdb".to_owned(), "tt0118480".to_owned()),
        ]);
        let imdb_only_right_same = BTreeMap::from([("imdb".to_owned(), "tt0133093".to_owned())]);
        assert!(provider_ids_conflict(
            &imdb_only_left,
            &imdb_only_right_diff
        ));
        assert!(!provider_ids_conflict(
            &imdb_only_left,
            &imdb_only_right_same
        ));

        let missing_overlap = BTreeMap::from([("tmdb".to_owned(), "91097".to_owned())]);
        let only_imdb = BTreeMap::from([("imdb".to_owned(), "tt0118480".to_owned())]);
        assert!(!provider_ids_conflict(&missing_overlap, &only_imdb));
    }

    #[tokio::test]
    async fn directory_path_cache_reuses_a_directory_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let directory = temp_dir.path().join("series");
        tokio::fs::create_dir(&directory).await?;
        tokio::fs::write(directory.join("episode-1.mkv"), b"episode").await?;

        let mut cache = DirectoryPathCache::default();
        let initial = cache.get(&directory).await?.to_vec();
        tokio::fs::write(directory.join("episode-2.mkv"), b"episode").await?;
        let cached = cache.get(&directory).await?.to_vec();

        assert_eq!(cache.len(), 1);
        assert_eq!(cached, initial);
        Ok(())
    }

    #[test]
    fn conflicting_movie_identity_error_is_non_retryable_and_names_both_items() {
        let error = MetadataError::ConflictingMovieIdentity {
            item_id: "current-item".to_owned(),
            conflicting_item_id: "conflicting-item".to_owned(),
        };
        let message = error.to_string();
        assert!(!error.is_retryable());
        assert!(message.contains("current_item_id=current-item"));
        assert!(message.contains("conflicting_item_id=conflicting-item"));
        assert!(!MetadataError::NfoCache(LocalNfoMetadataStoreError::TooLarge).is_retryable());
        assert!(
            !MetadataError::FileSizeOutOfRange {
                path: PathBuf::from("/media/too-large.nfo"),
                size: u64::MAX,
            }
            .is_retryable()
        );
    }

    #[tokio::test]
    async fn malformed_local_nfo_is_classified_as_non_retryable_for_movies_and_episodes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let media_root = directory.path().join("series");
        let season_dir = media_root.join("Show (2024)").join("Season 1");
        tokio::fs::create_dir_all(&season_dir).await?;
        tokio::fs::write(season_dir.join("Show - S01E01.mkv"), b"ep1").await?;
        tokio::fs::write(
            season_dir.join("Show - S01E01.nfo"),
            b"<episodedetails><title>Good Ep</title></episodedetails>",
        )
        .await?;
        tokio::fs::write(season_dir.join("Show - S01E02.mkv"), b"ep2").await?;
        tokio::fs::write(
            season_dir.join("Show - S01E02.nfo"),
            b"<episodedetails><title>Broken Ep",
        )
        .await?;

        let database = Database::connect(&config).await?;
        let library_service = crate::application::libraries::LibraryService::new(database.clone());
        let library = library_service
            .create_library("Series", crate::library::LibraryKind::Series, false)
            .await?;
        library_service
            .add_root(
                library.id,
                media_root.to_str().ok_or("non-UTF8 media root")?,
            )
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_series_library(library.id)
            .await?;

        let entry_ids: Vec<String> = sqlx::query_scalar(
            "SELECT entry.id FROM filesystem_entries entry
             JOIN media_sources source ON source.filesystem_entry_id = entry.id
             WHERE entry.entry_kind = 'FILE'
             ORDER BY entry.relative_path",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(entry_ids.len(), 2);

        let broken_item_id: String = sqlx::query_scalar(
            "SELECT source.item_id FROM media_sources source
             JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
             WHERE entry.relative_path LIKE '%S01E02.mkv'",
        )
        .fetch_one(database.pool())
        .await?;

        let enricher = MetadataEnricher::new(database.clone())
            .with_nfo_store(LocalNfoMetadataStore::new(database.clone()));
        let image_batch = enricher
            .index_scan_local_metadata_batch_images(&entry_ids)
            .await?;
        let batch = enricher
            .enrich_scan_local_metadata_batch_nfo(image_batch.sources, &[])
            .await?;

        assert_eq!(batch.report.nfo_loaded, 1);
        assert_eq!(batch.report.nfo_failed, 1);
        assert_eq!(batch.report.failed_item_ids, vec![broken_item_id.clone()]);
        assert_eq!(
            batch.report.non_retryable_failed_item_ids,
            vec![broken_item_id]
        );
        assert_eq!(
            batch.report.retryable_failed_item_count(),
            0,
            "deterministic NFO XML parse failures must not wedge backfill/outbox retries"
        );
        Ok(())
    }

    #[test]
    fn series_directory_stops_at_a_labelled_season_directory() {
        let root = Path::new("/media/shows");
        for season in [
            "Season 1",
            "S1",
            "Season 01 (1)",
            "Specials",
            "Season 1 DV",
            "Season1 SDR",
            "S01 HDR",
            "Season 1 - CMCTV",
            "Season 2 - HHWEB",
            "S01 - HDR",
            "Season 1-CMCTV",
        ] {
            assert_eq!(
                series_directory(
                    root,
                    &format!("国产剧集/剧 (2025) {{tmdbid-278577}}/{season}/剧.S01E01.mkv"),
                ),
                Some(root.join("国产剧集/剧 (2025) {tmdbid-278577}")),
                "season directory '{season}' must resolve to the series directory"
            );
        }
        for directory in [
            "Season 1DV",
            "Season 1 Part Two",
            "Season 1 - Part Two",
            "Season 1-2",
            "Season 1 - 2",
            "Season DV",
            "Extras",
        ] {
            assert_eq!(
                series_directory(root, &format!("剧 (2025)/{directory}/ep.mkv")),
                None,
                "'{directory}' is not a season directory"
            );
        }
    }
}
