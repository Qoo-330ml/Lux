use super::*;

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicU64, AtomicUsize},
        time::{Duration, Instant},
    };

    use tokio::sync::Mutex;

    use crate::{
        application::access::AccessPrincipal,
        application::recommendations::daily_recommendation_items, storage::Database,
    };

    use super::{
        CatalogFilter, CatalogItem, CatalogItemProjection, CatalogSource, LibraryPageCacheEntry,
        LibraryPageCacheKey, LibraryPageRequest, MAX_LIBRARY_PAGE_REFRESH_ENTRIES,
        SearchFlightHandle, SearchFlightKey, SearchFlightRegistry, arrange_source_parts,
        belongs_to_default_version, catalog_source_file_name, catalog_source_part_count,
        reorder_catalog_items, take_recent_entries,
    };

    fn catalog_source(id: &str, edition: Option<&str>, is_default: bool) -> CatalogSource {
        CatalogSource {
            id: id.to_owned(),
            source_kind: "LOCAL_FILE".to_owned(),
            file_name: Some(format!("{id}.mkv")),
            container: None,
            size: None,
            external_url: None,
            edition_name: edition.map(str::to_owned),
            quality_label: None,
            bitrate: None,
            duration_ticks: None,
            is_default,
            probe_status: "READY".to_owned(),
            streams: Vec::new(),
            chapters: Vec::new(),
        }
    }

    fn file_source(
        id: &str,
        file_name: &str,
        quality: Option<&str>,
        is_default: bool,
    ) -> CatalogSource {
        CatalogSource {
            file_name: Some(file_name.to_owned()),
            quality_label: quality.map(str::to_owned),
            ..catalog_source(id, None, is_default)
        }
    }

    #[test]
    fn search_like_patterns_escape_wildcards_with_the_sql_escape_character() {
        assert_eq!(
            super::normalize_search_like_query("100%"),
            Some("%100!%%".to_owned())
        );
        assert_eq!(
            super::normalize_search_like_query("a_b"),
            Some("%a!_b%".to_owned())
        );
        assert_eq!(
            super::normalize_search_like_query("a!b"),
            Some("%a!!b%".to_owned())
        );
        assert_eq!(super::normalize_search_like_query("   "), None);
    }

    #[test]
    fn two_multi_part_versions_named_only_by_file_name_stay_apart() {
        // The filename parser leaves edition_name empty here; the resolution is the only
        // difference and must keep the two versions apart.
        let mut sources = vec![
            file_source("hd-cd1", "Movie.1080p.cd1.mkv", Some("1080p"), false),
            file_source("uhd-cd1", "Movie.4K.cd1.mkv", Some("4K"), false),
            file_source("hd-cd2", "Movie.1080p.cd2.mkv", Some("1080p"), false),
            file_source("uhd-cd2", "Movie.4K.cd2.mkv", Some("4K"), true),
        ];
        arrange_source_parts(&mut sources);
        let ids = sources
            .iter()
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["hd-cd1", "hd-cd2", "uhd-cd1", "uhd-cd2"]);
        let defaults = sources
            .iter()
            .filter(|source| source.is_default)
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(defaults, ["uhd-cd1"], "the default stays in the 4K version");
        assert_eq!(catalog_source_part_count(&sources, &sources[0]), 2);
        assert_eq!(catalog_source_part_count(&sources, &sources[2]), 2);

        // Without a quality label the rest of the file name still tells them apart.
        let mut sources = vec![
            file_source("a-cd1", "Movie Theatrical cd1.mkv", None, true),
            file_source("b-cd1", "Movie Extended cd1.mkv", None, false),
            file_source("a-cd2", "Movie Theatrical cd2.mkv", None, false),
            file_source("b-cd2", "Movie Extended cd2.mkv", None, false),
        ];
        arrange_source_parts(&mut sources);
        let ids = sources
            .iter()
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["a-cd1", "a-cd2", "b-cd1", "b-cd2"]);
    }

    #[test]
    fn a_complete_single_file_reports_one_part_next_to_a_multi_part_version() {
        let mut sources = vec![
            file_source("whole", "Movie.mkv", None, true),
            file_source("part-1", "Movie.cd1.mkv", None, false),
            file_source("part-2", "Movie.cd2.mkv", None, false),
        ];
        arrange_source_parts(&mut sources);
        let whole = sources
            .iter()
            .find(|source| source.id == "whole")
            .expect("whole file");
        assert_eq!(catalog_source_part_count(&sources, whole), 1);
        let part = sources
            .iter()
            .find(|source| source.id == "part-1")
            .expect("first part");
        assert_eq!(catalog_source_part_count(&sources, part), 2);
        assert!(belongs_to_default_version(&sources, whole));
        assert!(!belongs_to_default_version(&sources, part));
    }

    #[test]
    fn parts_of_one_version_stay_together_and_only_the_first_can_be_default() {
        let mut sources = vec![
            catalog_source("a-cd2", Some("A 4K cd2"), false),
            catalog_source("b", Some("B"), false),
            catalog_source("a-cd1", Some("A 4K cd1"), true),
            catalog_source("a-cd3", Some("A 4K cd3"), false),
            catalog_source("plain-cd2", None, false),
        ];
        // Mirror the file-name fallback: the plain file's stem carries the marker.
        sources[4].file_name = Some("Movie cd2.mkv".to_owned());
        arrange_source_parts(&mut sources);
        let ids = sources
            .iter()
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["a-cd1", "a-cd2", "a-cd3", "b", "plain-cd2"]);
        let defaults = sources
            .iter()
            .filter(|source| source.is_default)
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(defaults, ["a-cd1"]);
        assert_eq!(catalog_source_part_count(&sources, &sources[0]), 3);
        assert_eq!(catalog_source_part_count(&sources, &sources[3]), 1);
    }

    #[test]
    fn a_later_part_marked_default_moves_the_default_to_the_first_part() {
        let mut sources = vec![
            catalog_source("x-cd1", Some("X cd1"), false),
            catalog_source("x-cd2", Some("X cd2"), true),
            catalog_source("y", Some("Y"), false),
        ];
        arrange_source_parts(&mut sources);
        let defaults = sources
            .iter()
            .filter(|source| source.is_default)
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(defaults, ["x-cd1"]);
    }

    #[test]
    fn items_without_parts_keep_their_order_and_single_default() {
        let mut sources = vec![
            catalog_source("one", Some("Directors Cut"), false),
            catalog_source("two", None, true),
            catalog_source("three", Some("4K"), true),
        ];
        arrange_source_parts(&mut sources);
        let ids = sources
            .iter()
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["one", "two", "three"]);
        let defaults = sources
            .iter()
            .filter(|source| source.is_default)
            .map(|source| source.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(defaults, ["two"]);
    }

    fn catalog_item(id: &str) -> CatalogItem {
        CatalogItem {
            id: id.to_owned(),
            library_id: "library-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            parent_id: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            title: id.to_owned(),
            sort_title: id.to_owned(),
            original_title: None,
            overview: None,
            premiere_date: None,
            last_air_date: None,
            status: None,
            original_language: None,
            provider_ids: BTreeMap::new(),
            season_count: None,
            episode_count: None,
            production_year: None,
            rating: None,
            rating_source: None,
            runtime_ticks: None,
            added_at: 0,
            updated_at: 0,
            poster_image_tag: None,
            series_primary_image_tag: None,
            series_fanart_image_tags: Vec::new(),
            series_logo_image_tag: None,
            series_thumb_image_tag: None,
            fanart_image_tag: None,
            fanart_image_tags: Vec::new(),
            thumb_image_tag: None,
            logo_image_tag: None,
            banner_image_tag: None,
            disc_image_tag: None,
            art_image_tag: None,
            wallpaper_image_tag: None,
            media_sources: Vec::new(),
            has_recent_playback: false,
            recent_arrival_rank: None,
        }
    }

    #[test]
    fn catalog_source_file_name_uses_only_the_last_path_component() {
        assert_eq!(
            catalog_source_file_name(Some("Series/Season 01/Show.S01E01.2160p.WEB-DL.mkv",)),
            Some("Show.S01E01.2160p.WEB-DL.mkv".to_owned())
        );
        assert_eq!(catalog_source_file_name(None), None);
    }

    #[test]
    fn batched_recent_items_keep_recent_order() {
        let requested_ids = ["recent-1".to_owned(), "recent-2".to_owned()];
        let items = vec![catalog_item("recent-2"), catalog_item("recent-1")];

        let ordered = reorder_catalog_items(items, &requested_ids);

        assert_eq!(
            ordered
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["recent-1", "recent-2"]
        );
    }

    #[test]
    fn daily_recommendations_are_stable_for_one_day_and_change_next_day() {
        let items = || {
            (0..6)
                .map(|index| catalog_item(&format!("item-{index}")))
                .collect::<Vec<_>>()
        };

        let day_one = daily_recommendation_items(items(), "user-1", 20, 3, 6);
        let same_day = daily_recommendation_items(items(), "user-1", 20, 3, 6);
        assert_eq!(day_one, same_day);
        let distinct = (20..30)
            .map(|batch_key| {
                daily_recommendation_items(items(), "user-1", batch_key, 3, 6)
                    .iter()
                    .take(3)
                    .map(|item| item.id.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert!(
            distinct.windows(2).any(|pair| pair[0] != pair[1]),
            "a new batch must change the recommendation"
        );
        assert!(
            distinct.windows(2).any(|pair| pair[0][0] != pair[1][0]),
            "the leading carousel slot must also rotate across batches"
        );
    }

    #[test]
    fn library_page_refresh_is_bounded_to_recent_entries() {
        let now = Instant::now();
        let entries = (0..(MAX_LIBRARY_PAGE_REFRESH_ENTRIES + 1))
            .map(|index| {
                (
                    now - Duration::from_secs(index as u64),
                    format!("page-{index}"),
                )
            })
            .collect();

        let selected = take_recent_entries(entries, MAX_LIBRARY_PAGE_REFRESH_ENTRIES);

        assert_eq!(selected.len(), MAX_LIBRARY_PAGE_REFRESH_ENTRIES);
        assert_eq!(selected.first().map(String::as_str), Some("page-0"));
        assert!(!selected.iter().any(|page| page == "page-64"));
    }

    #[tokio::test]
    async fn failed_search_flight_does_not_leave_waiters_blocked() {
        let registry = SearchFlightRegistry::new();
        let key = SearchFlightKey {
            include_total: true,
            scoped_user_id: None,
            library_ids: Some(vec!["library-1".to_owned()]),
            parent_item_id: None,
            query: "query".to_owned(),
            like_query: "%query%".to_owned(),
            item_types: vec!["MOVIE".to_owned(), "SERIES".to_owned()],
            content_restriction_version: None,
            offset: 0,
            limit: 50,
        };
        let (key, handle) = registry.begin(key).await;
        let SearchFlightHandle::Leader(flight) = handle else {
            panic!("first request must become the search flight leader");
        };

        registry.finish(&key, &flight, None).await;

        let result = tokio::time::timeout(std::time::Duration::from_millis(50), flight.wait())
            .await
            .expect("a failed search flight must wake waiters");
        assert!(result.is_none());
    }

    #[test]
    fn library_page_cache_key_shares_unrestricted_pages_and_isolates_user_scoped_requests() {
        use crate::application::access::AccessPrincipal;
        use crate::domain::ids::UserId;
        use crate::storage::UserContentRestrictions;

        let admin_id = UserId::new();
        let user_a_id = UserId::new();
        let user_b_id = UserId::new();
        let make_request =
            |user: UserId,
             is_admin: bool,
             filter: CatalogFilter,
             content_restrictions: Option<UserContentRestrictions>| {
                LibraryPageRequest {
                    principal: AccessPrincipal::new(user, is_admin),
                    library_id: "lib-1".to_owned(),
                    filter,
                    parent_scope: None,
                    offset: 0,
                    limit: 50,
                    content_restrictions,
                    projection: CatalogItemProjection::Card,
                }
            };

        let admin_unrestricted = LibraryPageCacheKey::from_request(&make_request(
            admin_id,
            true,
            CatalogFilter::default(),
            None,
        ));
        let user_unrestricted = LibraryPageCacheKey::from_request(&make_request(
            user_a_id,
            false,
            CatalogFilter::default(),
            None,
        ));
        assert_eq!(admin_unrestricted, user_unrestricted);
        assert_eq!(admin_unrestricted.scoped_user_id, None);

        let played_a = LibraryPageCacheKey::from_request(&make_request(
            user_a_id,
            false,
            CatalogFilter {
                is_played: Some(true),
                ..CatalogFilter::default()
            },
            None,
        ));
        let played_b = LibraryPageCacheKey::from_request(&make_request(
            user_b_id,
            false,
            CatalogFilter {
                is_played: Some(true),
                ..CatalogFilter::default()
            },
            None,
        ));
        assert_ne!(played_a, played_b);
        assert_eq!(
            played_a.scoped_user_id.as_deref(),
            Some(user_a_id.to_string().as_str())
        );

        let fav_a = LibraryPageCacheKey::from_request(&make_request(
            user_a_id,
            false,
            CatalogFilter {
                is_favorite: Some(true),
                ..CatalogFilter::default()
            },
            None,
        ));
        assert_eq!(
            fav_a.scoped_user_id.as_deref(),
            Some(user_a_id.to_string().as_str())
        );

        let resumable_a = LibraryPageCacheKey::from_request(&make_request(
            user_a_id,
            false,
            CatalogFilter {
                is_resumable: true,
                ..CatalogFilter::default()
            },
            None,
        ));
        assert_eq!(
            resumable_a.scoped_user_id.as_deref(),
            Some(user_a_id.to_string().as_str())
        );

        let make_restrictions = || UserContentRestrictions {
            rating_system: "US".to_owned(),
            maximum_rating: Some("PG-13".to_owned()),
            allow_unrated: false,
            allowed_tags: Vec::new(),
            blocked_tags: Vec::new(),
            version: 7,
            updated_at: 1_760_000_000,
        };
        let restricted_a = LibraryPageCacheKey::from_request(&make_request(
            user_a_id,
            false,
            CatalogFilter::default(),
            Some(make_restrictions()),
        ));
        let restricted_b = LibraryPageCacheKey::from_request(&make_request(
            user_b_id,
            false,
            CatalogFilter::default(),
            Some(make_restrictions()),
        ));
        assert_ne!(restricted_a, restricted_b);
        assert_eq!(
            restricted_a.scoped_user_id.as_deref(),
            Some(user_a_id.to_string().as_str())
        );
        assert_eq!(
            restricted_b.scoped_user_id.as_deref(),
            Some(user_b_id.to_string().as_str())
        );
    }

    #[test]
    fn library_page_cache_entry_touch_is_lock_free_and_monotonic() {
        use crate::application::access::AccessPrincipal;
        use crate::domain::ids::UserId;

        let entry = LibraryPageCacheEntry {
            request: LibraryPageRequest {
                principal: AccessPrincipal::new(UserId::new(), false),
                library_id: "lib-1".to_owned(),
                filter: CatalogFilter::default(),
                parent_scope: None,
                offset: 0,
                limit: 20,
                content_restrictions: None,
                projection: CatalogItemProjection::Card,
            },
            value: Mutex::new(None),
            compute_lock: Mutex::new(()),
            last_accessed_ns: AtomicU64::new(10),
            estimated_bytes: AtomicUsize::new(0),
        };
        assert_eq!(entry.last_accessed_ns(), 10);
        entry.touch(42);
        assert_eq!(entry.last_accessed_ns(), 42);
    }

    #[tokio::test]
    async fn resume_visibility_is_user_scoped_and_filtered_before_series_ranking()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{
                access::{AccessPrincipal, MediaAccessService},
                libraries::LibraryService,
            },
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::Database,
        };
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let users = UserStore::new(database.clone())?;
        let owner = users
            .create_user("resume-owner", "Owner", "test password", true)
            .await?;
        let other = users
            .create_user("resume-other", "Other", "test password", true)
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Series", LibraryKind::Series, false)
            .await?;
        let series_id = uuid::Uuid::now_v7().to_string();
        sqlx::query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                     VALUES (?, ?, 'SERIES', 'Series', 'series', 'LOCAL_CONFIRMED')")
            .bind(&series_id).bind(library.id.to_string()).execute(database.pool()).await?;
        let mut episodes = Vec::new();
        for number in [1_i64, 2] {
            let item_id = uuid::Uuid::now_v7().to_string();
            sqlx::query("INSERT INTO media_items (id, library_id, item_type, series_id, season_number,
                         episode_number, title, sort_title, runtime_ticks, identification_status, has_available_source)
                         VALUES (?, ?, 'EPISODE', ?, 1, ?, 'Episode', 'episode', 36000000000, 'LOCAL_CONFIRMED', 1)")
                .bind(&item_id).bind(library.id.to_string()).bind(&series_id).bind(number)
                .execute(database.pool()).await?;
            for user_id in [owner.id, other.id] {
                sqlx::query("INSERT INTO user_item_state (user_id, item_id, position_ticks, is_favorite, last_played_at)
                             VALUES (?, ?, 6000000000, 1, 12345)")
                    .bind(user_id.to_string()).bind(&item_id).execute(database.pool()).await?;
            }
            episodes.push(item_id);
        }
        let catalog =
            super::CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
        let principal = AccessPrincipal::new(owner.id, true);
        // The marked episode must not suppress the earlier eligible episode.
        let hidden = catalog
            .set_resume_hidden(principal, &episodes[1], true)
            .await?
            .ok_or("missing state")?;
        let duplicate = catalog
            .set_resume_hidden(principal, &episodes[1], true)
            .await?
            .ok_or("missing state")?;
        assert_eq!(hidden, duplicate);
        assert_eq!(hidden.position_ticks, 6_000_000_000);
        assert!(hidden.is_favorite);
        assert!(!hidden.is_played);
        let page = catalog
            .list_continue_watching(principal, &owner.id.to_string(), 0, 1)
            .await?;
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, episodes[0]);
        let other_page = catalog
            .list_continue_watching(
                AccessPrincipal::new(other.id, true),
                &other.id.to_string(),
                0,
                1,
            )
            .await?;
        assert_eq!(other_page.items[0].id, episodes[1]);
        catalog
            .set_resume_hidden(principal, &episodes[0], true)
            .await?;
        let empty = catalog
            .list_continue_watching(principal, &owner.id.to_string(), 10, 1)
            .await?;
        assert_eq!(empty.total, 0);
        assert!(empty.items.is_empty());
        let restored = catalog
            .set_resume_hidden(principal, &episodes[1], false)
            .await?
            .ok_or("missing state")?;
        assert_eq!(restored.position_ticks, hidden.position_ticks);
        assert_eq!(restored.last_played_at, hidden.last_played_at);
        let page = catalog
            .list_continue_watching(principal, &owner.id.to_string(), 0, 1)
            .await?;
        assert_eq!(page.items[0].id, episodes[1]);
        let empty = catalog
            .list_continue_watching(principal, &owner.id.to_string(), 10, 1)
            .await?;
        assert_eq!(empty.total, 1);
        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_catalog_uses_visible_source_libraries()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{
                Database, GLOBAL_COLLECTION_LIBRARY_ID, NewUserContentRestrictions,
                UserContentRestrictionsCasResult,
            },
        };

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
        let user = UserStore::new(database.clone())?
            .create_user("catalog-viewer", "Catalog Viewer", "test password", false)
            .await?;
        database
            .set_user_library_access(&user.id.to_string(), &visible_library.id.to_string(), true)
            .await?;

        for (item_id, library_id, movie_id, collection_id, collection_title, year) in [
            (
                "catalog-visible-movie",
                visible_library.id.to_string(),
                "movie-visible",
                "catalog-series",
                "Catalog Series",
                2020,
            ),
            (
                "catalog-hidden-movie",
                hidden_library.id.to_string(),
                "movie-hidden",
                "catalog-series",
                "Catalog Series",
                2020,
            ),
            (
                "catalog-unindexed-movie",
                visible_library.id.to_string(),
                "movie-unindexed",
                "catalog-series",
                "Catalog Series",
                2021,
            ),
            (
                "catalog-visible-restricted-copy",
                visible_library.id.to_string(),
                "movie-visible",
                "catalog-series",
                "Catalog Series",
                2020,
            ),
            (
                "catalog-restricted-only-movie",
                visible_library.id.to_string(),
                "movie-restricted",
                "restricted-series",
                "Restricted Series",
                2024,
            ),
            (
                "catalog-restricted-only-movie-two",
                visible_library.id.to_string(),
                "movie-restricted-two",
                "restricted-series",
                "Restricted Series",
                2025,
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
            .bind(item_id)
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
             VALUES ('catalog-visible-poster', 'catalog-visible-movie', 'POSTER', 0, '/visible.jpg'),
                    ('catalog-hidden-poster', 'catalog-hidden-movie', 'POSTER', 0, '/hidden.jpg'),
                    ('catalog-restricted-poster', 'catalog-visible-restricted-copy', 'POSTER', 0, '/restricted.jpg')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES ('catalog-visible-movie', 'PG'),
                    ('catalog-visible-restricted-copy', 'R'),
                    ('catalog-restricted-only-movie', 'R'),
                    ('catalog-restricted-only-movie-two', 'R')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('catalog-visible-movie', 'family'),
                    ('catalog-visible-restricted-copy', 'family'),
                    ('catalog-visible-restricted-copy', 'violent'),
                    ('catalog-restricted-only-movie', 'family'),
                    ('catalog-restricted-only-movie', 'violent'),
                    ('catalog-restricted-only-movie-two', 'family'),
                    ('catalog-restricted-only-movie-two', 'violent')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, is_default, probe_status)
             VALUES ('catalog-visible-source', 'catalog-visible-movie', 'LOCAL_FILE', 1, 'READY'),
                    ('catalog-restricted-source', 'catalog-visible-restricted-copy', 'LOCAL_FILE', 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        let allowed_tags = vec!["family".to_owned()];
        let blocked_tags = vec!["violent".to_owned()];
        let policy = database
            .compare_and_swap_user_content_restrictions(
                &user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &allowed_tags,
                    blocked_tags: &blocked_tags,
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let collection_item_id: String = sqlx::query_scalar(
            "SELECT item_id FROM collections WHERE library_id = ? AND provider_id = 'catalog-series'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        let restricted_work_item_id: String = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items WHERE movie_provider_id = 'movie-restricted'",
        )
        .fetch_one(database.pool())
        .await?;
        let restricted_collection_item_id: String = sqlx::query_scalar(
            "SELECT item_id FROM collections WHERE library_id = ? AND provider_id = 'restricted-series'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        let hidden_work_item_id: String = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items WHERE movie_provider_id = 'movie-hidden'",
        )
        .fetch_one(database.pool())
        .await?;

        let access = crate::application::access::MediaAccessService::new(database.clone());
        let catalog = super::CatalogService::new(database.clone(), access.clone());
        let principal = AccessPrincipal::new(user.id, false);
        let physical_library_ids = access.accessible_library_ids(principal).await?;
        assert_eq!(physical_library_ids, vec![visible_library.id.to_string()]);
        assert!(
            !access
                .can_view_library(principal, GLOBAL_COLLECTION_LIBRARY_ID)
                .await?
        );

        let page = catalog
            .list_global_collection_cards(principal, 0, 10)
            .await?;
        assert_eq!(page.total, 1);
        assert_eq!(page.cards.len(), 1);
        assert_eq!(page.cards[0].item.id, collection_item_id);
        assert_eq!(page.cards[0].member_count, 1);
        assert_eq!(
            page.cards[0].poster_item_id.as_deref(),
            Some("catalog-visible-movie")
        );
        assert_eq!(
            page.cards[0].item.poster_image_tag.as_deref(),
            Some("catalog-visible-poster")
        );
        let counts = catalog
            .count_item_types(principal, &user.id.to_string(), None)
            .await?;
        assert_eq!(counts.box_set_count, 1);
        let recent_page = catalog
            .list_recent_global_collection_cards(principal, 0, 10)
            .await?;
        assert_eq!(recent_page.total, 1);
        assert_eq!(recent_page.cards[0].member_count, 1);

        assert!(
            catalog
                .find_item(principal, &collection_item_id)
                .await?
                .is_some()
        );
        assert!(
            catalog
                .find_item(principal, &hidden_work_item_id)
                .await?
                .is_none()
        );
        let members = catalog
            .list_collection_items(principal, &collection_item_id, 0, 10)
            .await?;
        assert_eq!(members.total, 1);
        assert_eq!(members.items.len(), 1);
        assert_eq!(members.items[0].library_id, GLOBAL_COLLECTION_LIBRARY_ID);
        let detailed_card = catalog
            .find_global_collection_card(principal, &collection_item_id)
            .await?
            .ok_or("expected a visible global collection")?;
        assert_eq!(
            detailed_card.poster_item_id.as_deref(),
            Some("catalog-visible-movie")
        );
        let detailed_members = catalog
            .list_global_collection_members(principal, &collection_item_id, 0, 10)
            .await?;
        assert_eq!(detailed_members.total, 1);
        assert_eq!(detailed_members.members[0].sources.len(), 1);
        assert_eq!(
            detailed_members.members[0].sources[0].item_id,
            "catalog-visible-movie"
        );
        assert!(matches!(
            catalog
                .set_global_collection_source_preference(
                    principal,
                    &collection_item_id,
                    &detailed_members.members[0].item.id,
                    "catalog-visible-restricted-copy",
                    None,
                )
                .await,
            Err(super::CatalogError::AccessDenied)
        ));
        let playback_sources = catalog
            .global_collection_playback_sources(principal, &detailed_members.members[0].item.id)
            .await?
            .ok_or("expected visible playback sources")?;
        // This fixture has no filesystem entries, so visible metadata works have no playable copy.
        assert!(playback_sources.copies.is_empty());
        assert!(
            catalog
                .global_collection_playback_sources(principal, &restricted_work_item_id)
                .await?
                .is_none()
        );
        assert!(matches!(
            catalog
                .list_global_collection_members(principal, &restricted_collection_item_id, 0, 10)
                .await,
            Err(super::CatalogError::AccessDenied)
        ));
        assert!(matches!(
            catalog
                .find_global_collection_card(principal, &restricted_collection_item_id)
                .await,
            Ok(None)
        ));

        let admin_principal = AccessPrincipal::new(user.id, true);
        assert!(
            catalog
                .content_restrictions_for_principal(admin_principal)
                .await?
                .is_none()
        );
        let (_, raw_admin_total) = database
            .list_global_collection_cards_page(&user.id.to_string(), true, 0, 10)
            .await?;
        assert_eq!(raw_admin_total, 2);
        let admin_page = catalog
            .list_global_collection_cards(admin_principal, 0, 10)
            .await?;
        assert_eq!(admin_page.total, 2);
        assert_eq!(
            admin_page.cards[0].member_count, 2,
            "a user-scoped admin bypasses content restrictions but still honors library ACL"
        );
        let admin_counts = catalog
            .count_item_types(admin_principal, &user.id.to_string(), None)
            .await?;
        assert_eq!(admin_counts.box_set_count, 2);

        let server_admin_page = catalog
            .list_global_collection_cards(AccessPrincipal::server_admin(None), 0, 10)
            .await?;
        assert_eq!(server_admin_page.total, 2);
        assert_eq!(
            server_admin_page.cards[0].member_count, 3,
            "an unscoped server admin sees members across every enabled library"
        );

        let unrestricted_user = UserStore::new(database.clone())?
            .create_user(
                "catalog-unrestricted",
                "Catalog Unrestricted",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(
                &unrestricted_user.id.to_string(),
                &visible_library.id.to_string(),
                true,
            )
            .await?;
        let unrestricted_page = catalog
            .list_global_collection_cards(AccessPrincipal::new(unrestricted_user.id, false), 0, 10)
            .await?;
        assert_eq!(unrestricted_page.total, 2);
        assert_eq!(unrestricted_page.cards[0].member_count, 2);
        let unrestricted_counts = catalog
            .count_item_types(
                AccessPrincipal::new(unrestricted_user.id, false),
                &unrestricted_user.id.to_string(),
                None,
            )
            .await?;
        assert_eq!(unrestricted_counts.box_set_count, 2);
        let open_policy = database
            .compare_and_swap_user_content_restrictions(
                &unrestricted_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            open_policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let open_policy_page = catalog
            .list_global_collection_cards(AccessPrincipal::new(unrestricted_user.id, false), 0, 10)
            .await?;
        assert_eq!(open_policy_page.total, 2);
        let open_policy_counts = catalog
            .count_item_types(
                AccessPrincipal::new(unrestricted_user.id, false),
                &unrestricted_user.id.to_string(),
                None,
            )
            .await?;
        assert_eq!(open_policy_counts.box_set_count, 2);
        Ok(())
    }

    #[tokio::test]
    async fn manual_collection_items_apply_content_restrictions_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Manual Collection Movies", LibraryKind::Movie, false)
            .await?;
        let restricted_user = UserStore::new(database.clone())?
            .create_user("manual-collection-viewer", "Viewer", "test password", false)
            .await?;
        let unrestricted_user = UserStore::new(database.clone())?
            .create_user(
                "manual-collection-open",
                "Open Viewer",
                "test password",
                false,
            )
            .await?;
        for user_id in [restricted_user.id, unrestricted_user.id] {
            database
                .set_user_library_access(&user_id.to_string(), &library.id.to_string(), true)
                .await?;
        }

        for (item_id, item_type, title) in [
            ("manual-collection", "BOX_SET", "Manual Collection"),
            ("manual-visible-movie", "MOVIE", "Allowed movie"),
            ("manual-restricted-movie", "MOVIE", "Restricted movie"),
            ("manual-unindexed-movie", "MOVIE", "Unindexed movie"),
            ("manual-parent-series", "SERIES", "Restricted series"),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(item_type)
            .bind(title)
            .bind(title.to_lowercase())
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, series_id, episode_number, title, sort_title,
                 identification_status, has_available_source
             ) VALUES (?, ?, 'EPISODE', 'manual-parent-series', 1,
                       'Allowed rated episode', 'allowed rated episode', 'LOCAL_CONFIRMED', 1)",
        )
        .bind("manual-parent-restricted-episode")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES ('manual-hidden-collection', ?, 'BOX_SET', 'Hidden Collection',
                       'hidden collection', 'LOCAL_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collections (id, item_id, library_id, provider, provider_id, title)
             VALUES ('manual-collection-row', 'manual-collection', ?, 'manual',
                     'manual-collection', 'Manual Collection'),
                    ('manual-hidden-collection-row', 'manual-hidden-collection', ?, 'manual',
                     'manual-hidden-collection', 'Hidden Collection')",
        )
        .bind(library.id.to_string())
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_items (collection_id, item_id, sort_order)
             VALUES ('manual-collection-row', 'manual-restricted-movie', 1),
                    ('manual-collection-row', 'manual-unindexed-movie', 2),
                    ('manual-collection-row', 'manual-parent-restricted-episode', 3),
                    ('manual-collection-row', 'manual-visible-movie', 4)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_items (collection_id, item_id, sort_order)
             VALUES ('manual-hidden-collection-row', 'manual-restricted-movie', 1),
                    ('manual-hidden-collection-row', 'manual-unindexed-movie', 2),
                    ('manual-hidden-collection-row', 'manual-parent-restricted-episode', 3)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES ('manual-collection', 'PG'),
                    ('manual-visible-movie', 'PG'),
                    ('manual-restricted-movie', 'R'),
                    ('manual-parent-series', 'R'),
                    ('manual-parent-restricted-episode', 'PG')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('manual-collection', 'family'),
                    ('manual-visible-movie', 'family'),
                    ('manual-restricted-movie', 'family'),
                    ('manual-restricted-movie', 'violent'),
                    ('manual-parent-series', 'family'),
                    ('manual-parent-restricted-episode', 'family')",
        )
        .execute(database.pool())
        .await?;
        database
            .compare_and_swap_user_content_restrictions(
                &restricted_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &["family".to_owned()],
                    blocked_tags: &["violent".to_owned()],
                },
            )
            .await?;

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let direct_access = crate::application::access::MediaAccessService::new(database.clone());
        assert!(
            !direct_access
                .can_view_item(
                    AccessPrincipal::new(restricted_user.id, false),
                    "manual-collection",
                )
                .await?
        );
        assert!(
            catalog
                .find_item(
                    AccessPrincipal::new(restricted_user.id, false),
                    "manual-collection",
                )
                .await?
                .is_some()
        );
        let page = catalog
            .list_collection_items(
                AccessPrincipal::new(restricted_user.id, false),
                "manual-collection",
                0,
                1,
            )
            .await?;
        assert_eq!(page.total, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "manual-visible-movie");
        assert!(
            catalog
                .find_item(
                    AccessPrincipal::new(restricted_user.id, false),
                    "manual-hidden-collection",
                )
                .await?
                .is_none()
        );

        let unrestricted_page = catalog
            .list_collection_items(
                AccessPrincipal::new(unrestricted_user.id, false),
                "manual-collection",
                0,
                10,
            )
            .await?;
        assert_eq!(unrestricted_page.total, 4);
        assert_eq!(unrestricted_page.items.len(), 4);
        let admin_page = catalog
            .list_collection_items(
                AccessPrincipal::new(restricted_user.id, true),
                "manual-collection",
                0,
                10,
            )
            .await?;
        assert_eq!(admin_page.total, 4);
        assert_eq!(admin_page.items.len(), 4);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn hierarchy_child_lists_apply_content_restrictions_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Hierarchy Restrictions", LibraryKind::Series, false)
            .await?;
        let restricted_user = UserStore::new(database.clone())?
            .create_user(
                "hierarchy-restriction-viewer",
                "Viewer",
                "test password",
                false,
            )
            .await?;
        let unrestricted_user = UserStore::new(database.clone())?
            .create_user(
                "hierarchy-open-viewer",
                "Open Viewer",
                "test password",
                false,
            )
            .await?;
        for user_id in [restricted_user.id, unrestricted_user.id] {
            database
                .set_user_library_access(&user_id.to_string(), &library.id.to_string(), true)
                .await?;
        }

        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('hierarchy-series', ?, 'SERIES', 'Series', 'series',
                       'LOCAL_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        for (season_id, season_number, title) in [
            ("hierarchy-visible-season", 1_i64, "Visible season"),
            ("hierarchy-restricted-season", 2_i64, "Restricted season"),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     title, sort_title, identification_status, has_available_source
                 ) VALUES (?, ?, 'SEASON', 'hierarchy-series', 'hierarchy-series', ?, ?, ?,
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(season_id)
            .bind(library.id.to_string())
            .bind(season_number)
            .bind(title)
            .bind(title.to_lowercase())
            .execute(database.pool())
            .await?;
        }
        for (episode_id, season_id, season_number, episode_number) in [
            (
                "hierarchy-restricted-episode",
                "hierarchy-visible-season",
                1_i64,
                1_i64,
            ),
            (
                "hierarchy-unindexed-episode",
                "hierarchy-visible-season",
                1,
                2,
            ),
            (
                "hierarchy-visible-episode",
                "hierarchy-visible-season",
                1,
                3,
            ),
            (
                "hierarchy-parent-restricted-episode",
                "hierarchy-restricted-season",
                2,
                1,
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (?, ?, 'EPISODE', ?, 'hierarchy-series', ?, ?, ?, ?,
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(episode_id)
            .bind(library.id.to_string())
            .bind(season_id)
            .bind(season_number)
            .bind(episode_number)
            .bind(episode_id)
            .bind(episode_id)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES ('hierarchy-series', 'PG'),
                    ('hierarchy-visible-season', 'PG'),
                    ('hierarchy-restricted-season', 'R'),
                    ('hierarchy-restricted-episode', 'R'),
                    ('hierarchy-visible-episode', 'PG'),
                    ('hierarchy-parent-restricted-episode', 'PG')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('hierarchy-series', 'family'),
                    ('hierarchy-visible-season', 'family'),
                    ('hierarchy-restricted-season', 'family'),
                    ('hierarchy-restricted-episode', 'family'),
                    ('hierarchy-restricted-episode', 'violent'),
                    ('hierarchy-visible-episode', 'family'),
                    ('hierarchy-parent-restricted-episode', 'family')",
        )
        .execute(database.pool())
        .await?;
        database
            .compare_and_swap_user_content_restrictions(
                &restricted_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &["family".to_owned()],
                    blocked_tags: &["violent".to_owned()],
                },
            )
            .await?;

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let restricted_principal = AccessPrincipal::new(restricted_user.id, false);
        let seasons = catalog
            .list_children(restricted_principal, "hierarchy-series", "SEASON", 0, 10)
            .await?;
        assert_eq!(seasons.total, 1);
        assert_eq!(seasons.items[0].id, "hierarchy-visible-season");
        let children = catalog
            .list_children(
                restricted_principal,
                "hierarchy-visible-season",
                "EPISODE",
                0,
                1,
            )
            .await?;
        assert_eq!(children.total, 1);
        assert_eq!(children.items[0].id, "hierarchy-visible-episode");
        let series_episodes = catalog
            .list_series_episodes(
                restricted_principal,
                "hierarchy-series",
                Some("hierarchy-visible-season"),
                0,
                1,
            )
            .await?;
        assert_eq!(series_episodes.total, 1);
        assert_eq!(series_episodes.items[0].id, "hierarchy-visible-episode");
        let parent_restricted = catalog
            .list_series_episodes(
                restricted_principal,
                "hierarchy-series",
                Some("hierarchy-restricted-season"),
                0,
                1,
            )
            .await?;
        assert_eq!(parent_restricted.total, 0);
        assert!(parent_restricted.items.is_empty());

        let unrestricted_principal = AccessPrincipal::new(unrestricted_user.id, false);
        let unrestricted_seasons = catalog
            .list_children(unrestricted_principal, "hierarchy-series", "SEASON", 0, 10)
            .await?;
        assert_eq!(unrestricted_seasons.total, 2);
        let unrestricted_episodes = catalog
            .list_series_episodes(
                unrestricted_principal,
                "hierarchy-series",
                Some("hierarchy-visible-season"),
                0,
                10,
            )
            .await?;
        assert_eq!(unrestricted_episodes.total, 3);
        let admin_episodes = catalog
            .list_series_episodes(
                AccessPrincipal::new(restricted_user.id, true),
                "hierarchy-series",
                Some("hierarchy-visible-season"),
                0,
                10,
            )
            .await?;
        assert_eq!(admin_episodes.total, 3);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn content_restricted_catalog_counts_and_episode_counts_match_visible_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Content Count", LibraryKind::Series, false)
            .await?;
        let root_path = directory.path().join("media-root");
        tokio::fs::create_dir_all(&root_path).await?;
        libraries
            .add_root(library.id, root_path.to_str().ok_or("non-utf8 path")?)
            .await?;
        let root_id: String =
            sqlx::query_scalar("SELECT id FROM library_roots WHERE library_id = ?")
                .bind(library.id.to_string())
                .fetch_one(database.pool())
                .await?;
        let restricted_user = UserStore::new(database.clone())?
            .create_user("content-count-viewer", "Viewer", "test password", false)
            .await?;
        let open_user = UserStore::new(database.clone())?
            .create_user("content-count-open", "Open Viewer", "test password", false)
            .await?;
        for user_id in [restricted_user.id, open_user.id] {
            database
                .set_user_library_access(&user_id.to_string(), &library.id.to_string(), true)
                .await?;
        }

        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('content-count-series', ?, 'SERIES', 'Series', 'series',
                       'LOCAL_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number,
                 title, sort_title, identification_status, has_available_source
             ) VALUES ('content-count-season', ?, 'SEASON', 'content-count-series',
                       'content-count-series', 1, 'Season', 'season', 'LOCAL_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        for (item_id, episode_number) in [
            ("content-count-restricted", 1_i64),
            ("content-count-unindexed", 2_i64),
            ("content-count-visible", 3_i64),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (?, ?, 'EPISODE', 'content-count-season', 'content-count-series',
                           1, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(episode_number)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
            let entry_id = format!("entry-{item_id}");
            let source_id = format!("source-{item_id}");
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES (?, ?, ?, 'FILE', 1, 1, 'content-count-generation')",
            )
            .bind(&entry_id)
            .bind(&root_id)
            .bind(format!("{item_id}.mkv"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
                 ) VALUES (?, ?, 'LOCAL_FILE', ?, 1, 'READY')",
            )
            .bind(&source_id)
            .bind(item_id)
            .bind(&entry_id)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES ('content-count-series', 'PG'),
                    ('content-count-season', 'PG'),
                    ('content-count-restricted', 'R'),
                    ('content-count-visible', 'PG')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('content-count-series', 'family'),
                    ('content-count-season', 'family'),
                    ('content-count-restricted', 'family'),
                    ('content-count-restricted', 'violent'),
                    ('content-count-visible', 'family')",
        )
        .execute(database.pool())
        .await?;
        for (collection_id, item_id, title, member_id) in [
            (
                "content-count-box-visible",
                "content-count-box-visible-item",
                "Visible Collection",
                "content-count-visible",
            ),
            (
                "content-count-box-hidden",
                "content-count-box-hidden-item",
                "Restricted Collection",
                "content-count-restricted",
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (?, ?, 'BOX_SET', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(title)
            .bind(title.to_lowercase())
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collections (id, item_id, library_id, provider, provider_id, title)
                 VALUES (?, ?, ?, 'manual', ?, ?)",
            )
            .bind(collection_id)
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(collection_id)
            .bind(title)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES (?, ?, 0)",
            )
            .bind(collection_id)
            .bind(member_id)
            .execute(database.pool())
            .await?;
        }
        database
            .compare_and_swap_user_content_restrictions(
                &restricted_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &["family".to_owned()],
                    blocked_tags: &["violent".to_owned()],
                },
            )
            .await?;

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let restricted_principal = AccessPrincipal::new(restricted_user.id, false);
        let restricted_counts = catalog
            .count_item_types(restricted_principal, &restricted_user.id.to_string(), None)
            .await?;
        assert_eq!(restricted_counts.series_count, 1);
        assert_eq!(restricted_counts.episode_count, 1);
        assert_eq!(restricted_counts.box_set_count, 1);
        assert_eq!(restricted_counts.item_count, 4);
        let seasons = catalog
            .list_children(
                restricted_principal,
                "content-count-series",
                "SEASON",
                0,
                10,
            )
            .await?;
        assert_eq!(seasons.items[0].episode_count, Some(1));
        let library_items = catalog
            .list_library_items_filtered(
                restricted_principal,
                &library.id.to_string(),
                &super::CatalogFilter::default(),
                0,
                10,
            )
            .await?;
        let series_card = library_items
            .items
            .iter()
            .find(|item| item.id == "content-count-series")
            .ok_or("visible series card should remain in the library page")?;
        assert_eq!(series_card.episode_count, Some(1));
        let series = catalog
            .find_item(restricted_principal, "content-count-series")
            .await?
            .ok_or("visible series should remain accessible")?;
        assert_eq!(series.episode_count, Some(1));
        let season = catalog
            .find_item(restricted_principal, "content-count-season")
            .await?
            .ok_or("visible season should remain accessible")?;
        assert_eq!(season.episode_count, Some(1));

        let open_principal = AccessPrincipal::new(open_user.id, false);
        let open_counts = catalog
            .count_item_types(open_principal, &open_user.id.to_string(), None)
            .await?;
        assert_eq!(open_counts.episode_count, 3);
        assert_eq!(open_counts.box_set_count, 2);
        assert_eq!(open_counts.item_count, 7);
        let admin_counts = catalog
            .count_item_types(
                AccessPrincipal::new(restricted_user.id, true),
                &restricted_user.id.to_string(),
                None,
            )
            .await?;
        assert_eq!(admin_counts.episode_count, 3);
        assert_eq!(admin_counts.box_set_count, 2);
        assert_eq!(admin_counts.item_count, 7);

        let open_policy = database
            .compare_and_swap_user_content_restrictions(
                &open_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            open_policy,
            crate::storage::UserContentRestrictionsCasResult::Updated(_)
        ));
        let open_policy_counts = catalog
            .count_item_types(open_principal, &open_user.id.to_string(), None)
            .await?;
        assert_eq!(open_policy_counts.episode_count, 3);
        assert_eq!(open_policy_counts.box_set_count, 2);
        assert_eq!(open_policy_counts.item_count, 7);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn library_page_applies_user_policy_and_uses_policy_version_in_cache_key()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions, UserContentRestrictionsCasResult},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user("policy-viewer", "Policy Viewer", "test password", false)
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Restricted movies", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        for item_id in ["policy-visible", "policy-blocked-after-update"] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, 'PG')",
            )
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('policy-visible', 'family'),
                    ('policy-blocked-after-update', 'violent')",
        )
        .execute(database.pool())
        .await?;

        let initial = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            initial,
            UserContentRestrictionsCasResult::Updated(_)
        ));

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let filter = super::CatalogFilter::default();
        let initial_page = catalog
            .list_library_items_filtered(principal, &library_id, &filter, 0, 10)
            .await?;
        assert_eq!(initial_page.total, 2);

        let updated = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                1,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &[],
                    blocked_tags: &["violent".to_owned()],
                },
            )
            .await?;
        assert!(matches!(
            updated,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let updated_page = catalog
            .list_library_items_filtered(principal, &library_id, &filter, 0, 10)
            .await?;
        assert_eq!(updated_page.total, 1);
        assert_eq!(updated_page.items[0].id, "policy-visible");
        Ok(())
    }

    #[tokio::test]
    async fn library_search_applies_content_restrictions_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions, UserContentRestrictionsCasResult},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "search-policy-viewer",
                "Search Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Search policy movies", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        for (item_id, title, certification, tags) in [
            (
                "search-policy-visible",
                "Policy Visible Film",
                "PG",
                &["approved"][..],
            ),
            (
                "search-policy-hidden",
                "Policy Hidden Film",
                "R",
                &["approved"][..],
            ),
            (
                "search-policy-blocked-tag",
                "Policy Blocked Tag Film",
                "PG",
                &["approved", "violent"][..],
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(title)
            .bind(title)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(certification)
            .execute(database.pool())
            .await?;
            for tag in tags {
                sqlx::query(
                    "INSERT INTO media_content_restriction_tags (item_id, tag) VALUES (?, ?)",
                )
                .bind(item_id)
                .bind(tag)
                .execute(database.pool())
                .await?;
            }
        }
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let item_types = vec!["MOVIE".to_owned()];
        let before_policy = catalog
            .search_items_with_types(principal, "policy", "%Policy%", item_types.clone(), 0, 10)
            .await?;
        assert_eq!(before_policy.total, 3);

        let allowed_tags = vec!["approved".to_owned()];
        let blocked_tags = vec!["violent".to_owned()];
        let policy = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &allowed_tags,
                    blocked_tags: &blocked_tags,
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let restricted_page = catalog
            .search_items_with_types(principal, "policy", "%Policy%", item_types, 0, 1)
            .await?;
        assert_eq!(restricted_page.total, 1);
        assert_eq!(restricted_page.items.len(), 1);
        assert_eq!(restricted_page.items[0].id, "search-policy-visible");
        let like_fallback = catalog
            .search_items_with_types(principal, "oli", "%oli%", vec!["MOVIE".to_owned()], 0, 10)
            .await?;
        assert_eq!(like_fallback.total, 1);
        assert_eq!(like_fallback.items[0].id, "search-policy-visible");
        let past_end = catalog
            .search_items_with_types(
                principal,
                "policy",
                "%Policy%",
                vec!["MOVIE".to_owned()],
                1,
                1,
            )
            .await?;
        assert!(past_end.items.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn continue_watching_applies_content_restrictions_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions, UserContentRestrictionsCasResult},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "resume-policy-viewer",
                "Resume Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Resume policy", LibraryKind::Series, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;

        for (item_id, certification) in [
            ("resume-policy-visible-movie", "PG"),
            ("resume-policy-hidden-movie", "R"),
            ("resume-policy-open-series", "PG"),
            ("resume-policy-blocked-series", "R"),
        ] {
            let item_type = if item_id.ends_with("series") {
                "SERIES"
            } else {
                "MOVIE"
            };
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, runtime_ticks,
                     identification_status, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, 36000000000, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_type)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(certification)
            .execute(database.pool())
            .await?;
            if item_type == "MOVIE" {
                sqlx::query(
                    "INSERT INTO user_item_state (
                         user_id, item_id, is_played, position_ticks, last_played_at
                     ) VALUES (?, ?, 0, 6000000000, 30)",
                )
                .bind(&user_id)
                .bind(item_id)
                .execute(database.pool())
                .await?;
            }
        }
        sqlx::query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('resume-policy-hidden-movie', 'violent')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES (
                 'resume-policy-unindexed-movie', ?, 'MOVIE',
                 'Unindexed Movie', 'unindexed movie', 36000000000,
                 'LOCAL_CONFIRMED', 1
             )",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, is_played, position_ticks, last_played_at
             ) VALUES (?, 'resume-policy-unindexed-movie', 0, 6000000000, 25)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;

        for (series_id, prefix) in [
            ("resume-policy-open-series", "resume-policy-open"),
            ("resume-policy-blocked-series", "resume-policy-blocked"),
        ] {
            for (episode_number, played) in [(1_i64, true), (2_i64, false)] {
                let item_id = format!("{prefix}-episode-{episode_number}");
                sqlx::query(
                    "INSERT INTO media_items (
                         id, library_id, item_type, series_id, season_number,
                         episode_number, title, sort_title, runtime_ticks,
                         identification_status, has_available_source
                     ) VALUES (?, ?, 'EPISODE', ?, 1, ?, ?, ?, 36000000000, 'LOCAL_CONFIRMED', 1)",
                )
                .bind(&item_id)
                .bind(&library_id)
                .bind(series_id)
                .bind(episode_number)
                .bind(&item_id)
                .bind(&item_id)
                .execute(database.pool())
                .await?;
                sqlx::query(
                    "INSERT INTO media_content_restriction_index (item_id, certification_code)
                     VALUES (?, 'PG')",
                )
                .bind(&item_id)
                .execute(database.pool())
                .await?;
                if played {
                    sqlx::query(
                        "INSERT INTO user_item_state (
                             user_id, item_id, is_played, position_ticks, last_played_at
                         ) VALUES (?, ?, 1, 36000000000, 20)",
                    )
                    .bind(&user_id)
                    .bind(&item_id)
                    .execute(database.pool())
                    .await?;
                }
            }
        }

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let before_policy = catalog
            .list_continue_watching(principal, &user_id, 0, 10)
            .await?;
        assert_eq!(
            before_policy.total,
            5,
            "before policy: {:?}",
            before_policy
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
        );

        let blocked_tags = vec!["violent".to_owned()];
        let policy = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &[],
                    blocked_tags: &blocked_tags,
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));

        let restricted_page = catalog
            .list_continue_watching(principal, &user_id, 0, 1)
            .await?;
        assert_eq!(restricted_page.total, 2);
        assert_eq!(restricted_page.items.len(), 1);
        assert_eq!(restricted_page.items[0].id, "resume-policy-visible-movie");
        let home_page = catalog
            .list_home_continue_watching(principal, &user_id, 0, 10)
            .await?;
        assert_eq!(home_page.total, 2);
        assert!(
            home_page
                .items
                .iter()
                .any(|item| item.id == "resume-policy-visible-movie")
        );
        assert!(
            home_page
                .items
                .iter()
                .any(|item| item.id == "resume-policy-open-episode-2")
        );
        let home = crate::application::home::HomeService::new(
            catalog.clone(),
            LibraryService::new(database.clone()),
        );
        let snapshot = home.snapshot(principal, vec![library_id.clone()]).await?;
        assert_eq!(snapshot.continue_watching.total, 2);
        assert!(snapshot.continue_watching.items.iter().all(|item| {
            item.id != "resume-policy-hidden-movie"
                && item.id != "resume-policy-unindexed-movie"
                && item.id != "resume-policy-blocked-episode-2"
        }));
        let second_page = catalog
            .list_continue_watching(principal, &user_id, 1, 1)
            .await?;
        assert_eq!(second_page.total, 2);
        assert_eq!(second_page.items.len(), 1);
        assert_eq!(second_page.items[0].id, "resume-policy-open-episode-2");
        Ok(())
    }

    #[tokio::test]
    async fn continue_watching_switch_matches_the_legacy_page()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::Database,
        };

        const RUNTIME: i64 = 36_000_000_000;

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "resume-switch-viewer",
                "Resume Switch Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Resume switch", LibraryKind::Series, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES ('resume-switch-series', ?, 'SERIES', 'Switch Series',
                       'switch series', 0, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        for (item_id, episode_number) in [("resume-switch-ep1", 1_i64), ("resume-switch-ep2", 2)] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, series_id, season_number, episode_number,
                     title, sort_title, runtime_ticks, identification_status,
                     has_available_source
                 ) VALUES (?, ?, 'EPISODE', 'resume-switch-series', 1, ?, ?, ?, ?, 
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(episode_number)
            .bind(item_id)
            .bind(item_id)
            .bind(RUNTIME)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES ('resume-switch-movie', ?, 'MOVIE', 'Switch Movie',
                       'switch movie', ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&library_id)
        .bind(RUNTIME)
        .execute(database.pool())
        .await?;
        for (item_id, position_ticks, is_played, last_played_at) in [
            ("resume-switch-ep1", RUNTIME, 1, 10),
            ("resume-switch-ep2", 6_000_000_000, 0, 20),
            ("resume-switch-movie", 9_000_000_000, 0, 30),
        ] {
            sqlx::query(
                "INSERT INTO user_item_state (
                     user_id, item_id, position_ticks, is_played, last_played_at
                 ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&user_id)
            .bind(item_id)
            .bind(position_ticks)
            .bind(is_played)
            .bind(last_played_at)
            .execute(database.pool())
            .await?;
        }

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let legacy = catalog
            .list_continue_watching(principal, &user_id, 0, 10)
            .await?;
        let legacy_ids = legacy
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            legacy_ids,
            vec![
                "resume-switch-movie".to_owned(),
                "resume-switch-ep2".to_owned()
            ]
        );

        // Without a built read model the `on` switch keeps the authoritative page.
        let pending = catalog
            .clone()
            .with_read_model_mode(super::ReadModelMode::On);
        let pending_page = pending
            .list_continue_watching(principal, &user_id, 0, 10)
            .await?;
        assert_eq!(pending_page.total, legacy.total);
        assert_eq!(
            pending_page
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            legacy_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );

        database.rebuild_user_series_next().await?;
        database.rebuild_catalog_items_batch(None, 100).await?;
        let switched = catalog
            .clone()
            .with_read_model_mode(super::ReadModelMode::On);
        let page = switched
            .list_continue_watching(principal, &user_id, 0, 10)
            .await?;
        assert_eq!(page.total, legacy.total);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            legacy_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        let home = switched
            .list_home_continue_watching(principal, &user_id, 0, 10)
            .await?;
        assert_eq!(home.total, legacy.total);
        let second_page = switched
            .list_continue_watching(principal, &user_id, 1, 1)
            .await?;
        assert_eq!(second_page.items.len(), 1);
        assert_eq!(second_page.items[0].id, "resume-switch-ep2");
        Ok(())
    }

    #[tokio::test]
    async fn recently_added_switch_matches_the_legacy_page()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::Database,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "recent-switch-viewer",
                "Recent Switch Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Recent switch", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        for (item_id, has_source, added_at) in [
            ("recent-switch-one", 1_i64, 10_i64),
            ("recent-switch-two", 1, 20),
            ("recent-switch-missing", 0, 30),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source, added_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .bind(has_source)
            .bind(added_at)
            .execute(database.pool())
            .await?;
        }

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let legacy = catalog.list_recently_added(principal, 0, 10).await?;
        let legacy_ids = legacy
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            legacy_ids,
            vec![
                "recent-switch-two".to_owned(),
                "recent-switch-one".to_owned()
            ]
        );

        // Without a built read model the `on` switch keeps the authoritative page.
        let pending = catalog
            .clone()
            .with_read_model_mode(super::ReadModelMode::On);
        let pending_page = pending.list_recently_added(principal, 0, 10).await?;
        assert_eq!(
            pending_page
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            legacy_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );

        database.rebuild_catalog_items_batch(None, 100).await?;
        let switched = catalog
            .clone()
            .with_read_model_mode(super::ReadModelMode::On);
        let page = switched.list_recently_added(principal, 0, 10).await?;
        assert_eq!(page.total, legacy.total);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            legacy_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(page.items[0].media_sources.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn recommendations_apply_content_restrictions_before_candidate_pool()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions, UserContentRestrictionsCasResult},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "recommendation-policy-viewer",
                "Recommendation Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Recommendation policy", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        let hidden_count = usize::try_from(
            crate::application::recommendations::RECOMMENDATION_CANDIDATE_POOL_PER_TYPE,
        )? + 5;
        let mut candidates = (0..hidden_count)
            .map(|index| {
                (
                    format!("recommendation-policy-hidden-{index:03}"),
                    "R",
                    1_000_000_000_i64,
                )
            })
            .collect::<Vec<_>>();
        candidates.push(("recommendation-policy-visible".to_owned(), "PG", 0));
        for (item_id, certification, added_at) in candidates {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source, added_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1, ?)",
            )
            .bind(&item_id)
            .bind(&library_id)
            .bind(&item_id)
            .bind(&item_id)
            .bind(added_at)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)",
            )
            .bind(&item_id)
            .bind(certification)
            .execute(database.pool())
            .await?;
        }
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let before_policy = catalog.list_recommended(principal, &user_id, 10).await?;
        assert_eq!(before_policy.len(), 10);
        assert!(
            before_policy
                .iter()
                .all(|item| item.id != "recommendation-policy-visible")
        );

        let policy = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let restricted = catalog.list_recommended(principal, &user_id, 10).await?;
        assert_eq!(restricted.len(), 1);
        assert_eq!(restricted[0].id, "recommendation-policy-visible");

        let admin = AccessPrincipal::new(user.id, true);
        let admin_recommendations = catalog.list_recommended(admin, &user_id, 10).await?;
        assert_eq!(admin_recommendations.len(), 10);
        assert_eq!(
            admin_recommendations
                .iter()
                .map(|item| &item.id)
                .collect::<Vec<_>>(),
            before_policy
                .iter()
                .map(|item| &item.id)
                .collect::<Vec<_>>()
        );

        let unrestricted_policy = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                1,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            unrestricted_policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let unrestricted_recommendations =
            catalog.list_recommended(principal, &user_id, 10).await?;
        assert_eq!(unrestricted_recommendations.len(), 10);
        assert_eq!(
            unrestricted_recommendations
                .iter()
                .map(|item| &item.id)
                .collect::<Vec<_>>(),
            before_policy
                .iter()
                .map(|item| &item.id)
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn home_recently_added_applies_content_restrictions_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::{Database, NewUserContentRestrictions, UserContentRestrictionsCasResult},
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "recent-policy-viewer",
                "Recent Policy Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Recent policy", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        for (item_id, certification, added_at) in [
            ("recent-policy-hidden", Some("R"), 30_i64),
            ("recent-policy-unindexed", None, 20_i64),
            ("recent-policy-visible", Some("PG"), 10_i64),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source, added_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1, ?)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .bind(added_at)
            .execute(database.pool())
            .await?;
            if let Some(certification) = certification {
                sqlx::query(
                    "INSERT INTO media_content_restriction_index (item_id, certification_code)
                     VALUES (?, ?)",
                )
                .bind(item_id)
                .bind(certification)
                .execute(database.pool())
                .await?;
            }
        }
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source, added_at
             ) VALUES (
                 'recent-policy-blocked-series', ?, 'SERIES',
                 'Blocked Series', 'blocked series', 'LOCAL_CONFIRMED', 0, 40
             )",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id,
                 title, sort_title, identification_status, has_available_source, added_at
             ) VALUES (
                 'recent-policy-blocked-episode', ?, 'EPISODE',
                 'recent-policy-blocked-series', 'recent-policy-blocked-series',
                 'Blocked Episode', 'blocked episode', 'LOCAL_CONFIRMED', 1, 50
             )",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        for (item_id, certification) in [
            ("recent-policy-blocked-series", "R"),
            ("recent-policy-blocked-episode", "PG"),
        ] {
            sqlx::query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(certification)
            .execute(database.pool())
            .await?;
        }
        for (item_id, tag) in [
            ("recent-policy-hidden", "violent"),
            ("recent-policy-visible", "family"),
            ("recent-policy-blocked-series", "family"),
            ("recent-policy-blocked-episode", "family"),
        ] {
            sqlx::query("INSERT INTO media_content_restriction_tags (item_id, tag) VALUES (?, ?)")
                .bind(item_id)
                .bind(tag)
                .execute(database.pool())
                .await?;
        }
        let allowed_tags = vec!["family".to_owned()];
        let blocked_tags = vec!["violent".to_owned()];
        let policy = database
            .compare_and_swap_user_content_restrictions(
                &user_id,
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &allowed_tags,
                    blocked_tags: &blocked_tags,
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let principal = AccessPrincipal::new(user.id, false);
        let recent = catalog.list_recently_added(principal, 0, 1).await?;
        assert_eq!(recent.total, 1);
        assert_eq!(recent.items.len(), 1);
        assert_eq!(recent.items[0].id, "recent-policy-visible");

        let home = crate::application::home::HomeService::new(
            catalog.clone(),
            LibraryService::new(database.clone()),
        );
        let snapshot = home.snapshot(principal, vec![library_id.clone()]).await?;
        assert_eq!(snapshot.recently_added.total, 1);
        assert_eq!(snapshot.recently_added.items.len(), 1);
        assert_eq!(snapshot.recently_added.items[0].id, "recent-policy-visible");
        assert_eq!(snapshot.latest_groups.len(), 1);
        assert_eq!(snapshot.latest_groups[0].1.len(), 1);
        assert_eq!(snapshot.latest_groups[0].1[0].id, "recent-policy-visible");

        let admin_page = catalog
            .list_recently_added(AccessPrincipal::new(user.id, true), 0, 1)
            .await?;
        assert_eq!(admin_page.total, 5);

        let unconfigured_user = UserStore::new(database.clone())?
            .create_user(
                "recent-policy-unconfigured",
                "Recent Policy Unconfigured",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(&unconfigured_user.id.to_string(), &library_id, true)
            .await?;
        let unconfigured_principal = AccessPrincipal::new(unconfigured_user.id, false);
        let unconfigured_page = catalog
            .list_recently_added(unconfigured_principal, 0, 1)
            .await?;
        assert_eq!(unconfigured_page.total, 5);

        let unrestricted_policy = database
            .compare_and_swap_user_content_restrictions(
                &unconfigured_user.id.to_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;
        assert!(matches!(
            unrestricted_policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
        let unrestricted_page = catalog
            .list_recently_added(unconfigured_principal, 0, 1)
            .await?;
        assert_eq!(unrestricted_page.total, 5);
        Ok(())
    }

    /// The library grid asks for the card projection, which has no `mediaSources`. The projection
    /// has to reach the derived read-model page too: the read-model source query then stops
    /// joining `media_streams` and stops reading `details_json`, while the full projection keeps
    /// both. Both pages are served from the same `catalog_items` rows.
    #[tokio::test]
    async fn library_card_page_uses_the_summary_projection_on_the_read_model()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::{access::AccessPrincipal, libraries::LibraryService},
            auth::users::UserStore,
            config::Config,
            library::LibraryKind,
            storage::Database,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "summary-read-model-viewer",
                "Summary Read Model Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Summary read model", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('summary-read-model-root', ?, '/summary', '/summary', 1, 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, fingerprint, last_seen_generation, last_seen_change_kind
             ) VALUES ('summary-read-model-fe', 'summary-read-model-root', 'Summary.mkv',
                       'FILE', 1, 1, 1, 1, X'00', 'g1', 'NEW')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, overview, added_at,
                 runtime_ticks, identification_status, has_available_source
             ) VALUES ('summary-read-model-item', ?, 'MOVIE', 'Summary Read Model',
                       'summary read model', 'Grid overview', 10, 7200000000,
                       'LOCAL_CONFIRMED', 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, quality_label, container,
                 size, bitrate, duration_ticks, is_default, probe_status
             ) VALUES ('summary-read-model-source', 'summary-read-model-item', 'LOCAL_FILE',
                       'summary-read-model-fe', '1080p', 'mkv', 1000, 8000000,
                       7200000000, 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_streams (
                 id, media_source_id, stream_index, stream_type, codec, details_json,
                 is_default
             ) VALUES ('summary-read-model-video', 'summary-read-model-source', 0, 'VIDEO',
                       'h264', '{\"Width\":\"1920\"}', 1),
                      ('summary-read-model-audio', 'summary-read-model-source', 1, 'AUDIO',
                       'aac', '{\"Channels\":\"2\"}', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('summary-read-model-poster', 'summary-read-model-item', 'POSTER', 0,
                     '/summary/poster.jpg')",
        )
        .execute(database.pool())
        .await?;
        database.rebuild_catalog_items_batch(None, 100).await?;
        // The `on` switch only serves the derived page once the consumer watermark exists.
        database
            .advance_catalog_consumer(
                &crate::application::catalog_read_model::catalog_items_consumer(),
                0,
            )
            .await?;
        // Only the derived row is renamed, so a page that renders "Derived title" proves it was
        // served by the read model and not by the authoritative fallback.
        sqlx::query(
            "UPDATE catalog_items SET title = 'Derived title'
             WHERE item_id = 'summary-read-model-item'",
        )
        .execute(database.pool())
        .await?;

        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        )
        .with_read_model_mode(super::ReadModelMode::On);
        let principal = AccessPrincipal::new(user.id, false);
        let filter = super::CatalogFilter {
            sort_by: super::CatalogSort::Name,
            include_total: false,
            ..super::CatalogFilter::default()
        };

        let card_page = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Card,
            )
            .await?;
        assert_eq!(card_page.items.len(), 1);
        let card_item = &card_page.items[0];
        assert_eq!(card_item.id, "summary-read-model-item");
        assert_eq!(
            card_item.title, "Derived title",
            "the card page must be served by the read model"
        );
        assert_eq!(
            card_item.poster_image_tag.as_deref(),
            Some("summary-read-model-poster")
        );
        let card_source = card_item
            .media_sources
            .first()
            .ok_or("the read-model card page lost the media source")?;
        assert_eq!(card_source.duration_ticks, Some(7_200_000_000));
        assert!(card_source.is_default);
        assert!(
            card_source.streams.is_empty(),
            "the read-model card page must not read media streams"
        );

        let full_page = catalog
            .list_library_items_in_scope(principal, &library_id, &filter, None, 0, 10)
            .await?;
        assert_eq!(full_page.items.len(), 1);
        let full_item = &full_page.items[0];
        assert_eq!(full_item.id, card_item.id);
        assert_eq!(
            full_item.title, "Derived title",
            "the full page must be served by the read model"
        );
        assert_eq!(full_item.overview, card_item.overview);
        assert_eq!(full_item.poster_image_tag, card_item.poster_image_tag);
        assert_eq!(full_item.media_sources.len(), card_item.media_sources.len());
        let full_source = &full_item.media_sources[0];
        assert_eq!(full_source.id, card_source.id);
        assert_eq!(full_source.duration_ticks, card_source.duration_ticks);
        assert_eq!(full_source.is_default, card_source.is_default);
        assert_eq!(
            full_source
                .streams
                .iter()
                .map(|stream| (stream.index, stream.codec.as_deref()))
                .collect::<Vec<_>>(),
            [(0, Some("h264")), (1, Some("aac"))],
            "the read-model full page keeps the streams"
        );
        assert_eq!(
            full_source.streams[0]
                .details
                .get("Width")
                .and_then(serde_json::Value::as_str),
            Some("1920"),
            "the read-model full page keeps details_json"
        );
        Ok(())
    }

    /// One movie in one library with a built read model and the consumer watermark advanced.
    ///
    /// The authoritative row and the derived row carry different titles, so a page that renders
    /// one of them names the source it was read from.
    async fn read_model_library_page_fixture()
    -> Result<(tempfile::TempDir, Database, AccessPrincipal, String), Box<dyn std::error::Error>>
    {
        use crate::{
            application::libraries::LibraryService, auth::users::UserStore, config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user(
                "refresh-mode-viewer",
                "Refresh Mode Viewer",
                "test password",
                false,
            )
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Refresh mode", LibraryKind::Movie, false)
            .await?;
        let user_id = user.id.to_string();
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('refresh-mode-root', ?, '/refresh', '/refresh', 1, 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, fingerprint, last_seen_generation, last_seen_change_kind
             ) VALUES ('refresh-mode-fe', 'refresh-mode-root', 'Refresh.mkv', 'FILE', 1, 1,
                       1, 1, X'00', 'g1', 'NEW')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, added_at, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES ('refresh-mode-item', ?, 'MOVIE', 'Authoritative title', 'refresh mode',
                       10, 7200000000, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, quality_label, container,
                 size, bitrate, duration_ticks, is_default, probe_status
             ) VALUES ('refresh-mode-source', 'refresh-mode-item', 'LOCAL_FILE',
                       'refresh-mode-fe', '1080p', 'mkv', 1000, 8000000, 7200000000, 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        database.rebuild_catalog_items_batch(None, 100).await?;
        // The `on` switch only serves the derived page once the consumer watermark exists.
        database
            .advance_catalog_consumer(
                &crate::application::catalog_read_model::catalog_items_consumer(),
                0,
            )
            .await?;
        sqlx::query(
            "UPDATE catalog_items SET title = 'Derived title'
             WHERE item_id = 'refresh-mode-item'",
        )
        .execute(database.pool())
        .await?;
        Ok((
            directory,
            database,
            AccessPrincipal::new(user.id, false),
            library_id,
        ))
    }

    fn refresh_mode_filter() -> super::CatalogFilter {
        super::CatalogFilter {
            sort_by: super::CatalogSort::Name,
            include_total: false,
            ..super::CatalogFilter::default()
        }
    }

    /// The library page cache warms pages from a service of its own. That service has to run with
    /// the mode its owner was configured with, otherwise `LUX_READ_MODEL_MODE=on` serves the
    /// derived page on the request path and then quietly replaces it with the authoritative page
    /// on the next background refresh.
    #[tokio::test]
    async fn library_page_refresh_uses_the_configured_read_model_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, principal, library_id) =
            read_model_library_page_fixture().await?;
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        )
        .with_read_model_mode(super::ReadModelMode::On);
        let cache = catalog.library_page_cache.clone();
        let filter = refresh_mode_filter();

        let seeded = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert_eq!(
            seeded.items[0].title, "Derived title",
            "the request path must serve the read-model page"
        );

        // Rename both sources so the refreshed page names the source it was read from.
        sqlx::query(
            "UPDATE media_items SET title = 'Authoritative v2' WHERE id = 'refresh-mode-item'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE catalog_items SET title = 'Derived v2'
             WHERE item_id = 'refresh-mode-item'",
        )
        .execute(database.pool())
        .await?;

        catalog.invalidate_library_pages();
        cache.refresh_all().await;

        let refreshed = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert_eq!(
            refreshed.items[0].title, "Derived v2",
            "the background refresh must keep reading the read model when the service runs with mode=on"
        );
        Ok(())
    }

    /// `shadow` serves the authoritative page, so the warm-up keeps that same source; running the
    /// comparison there would add a second page query per warmed entry for a log nobody reads.
    #[tokio::test]
    async fn library_page_refresh_skips_the_shadow_comparison()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, principal, library_id) =
            read_model_library_page_fixture().await?;
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        )
        .with_read_model_mode(super::ReadModelMode::Shadow);
        let cache = catalog.library_page_cache.clone();
        assert_eq!(
            cache.refresh_read_model_mode(),
            super::ReadModelMode::Off,
            "the warm-up must not pay the shadow comparison query"
        );
        let filter = refresh_mode_filter();

        let seeded = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert_eq!(
            seeded.items[0].title, "Authoritative title",
            "shadow serves the authoritative page"
        );

        sqlx::query(
            "UPDATE media_items SET title = 'Authoritative v2' WHERE id = 'refresh-mode-item'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE catalog_items SET title = 'Derived v2'
             WHERE item_id = 'refresh-mode-item'",
        )
        .execute(database.pool())
        .await?;

        catalog.invalidate_library_pages();
        cache.refresh_all().await;

        let refreshed = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert_eq!(
            refreshed.items[0].title, "Authoritative v2",
            "a shadow warm-up keeps the authoritative page and skips the comparison"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cold_library_pages_are_cleared_without_background_sql_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, principal, library_id) =
            read_model_library_page_fixture().await?;
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        let cache = catalog.library_page_cache.clone();
        let filter = refresh_mode_filter();

        let _ = catalog
            .list_library_items_in_scope_with_projection(
                principal,
                &library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert!(cache.cached_total_bytes() > 0);

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        catalog.invalidate_library_pages();
        database.reset_query_count();

        cache
            .refresh_entries_with_window(&catalog, std::time::Duration::from_millis(15))
            .await;

        assert_eq!(
            database.query_count(),
            0,
            "cold library pages outside the active warm window must not execute background SQL"
        );
        assert_eq!(
            cache.cached_total_bytes(),
            0,
            "cold invalidated library pages must release their stale bytes"
        );
        Ok(())
    }

    /// Yamby's home screen asks each library for its newest items as
    /// `Items/Latest?ParentId=<library>&GroupItems=true&MediaTypes=Video&Limit=16`, which Lux turns
    /// into `item_types = [MOVIE, SERIES]` ordered by `DateCreated` descending. A series owns no
    /// media source, so the read-model page has to keep it through its visible children.
    #[tokio::test]
    async fn read_model_library_page_returns_series_for_the_latest_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::libraries::LibraryService, auth::users::UserStore, config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let user = UserStore::new(database.clone())?
            .create_user("latest-viewer", "Latest Viewer", "test password", false)
            .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Latest TV", LibraryKind::Series, false)
            .await?;
        let library_id = library.id.to_string();
        database
            .set_user_library_access(&user.id.to_string(), &library_id, true)
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('latest-root', ?, '/tv', '/tv', 1, 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, fingerprint, last_seen_generation, last_seen_change_kind
             ) VALUES ('latest-fe', 'latest-root', 'Show/S01E01.mkv', 'FILE', 1, 1,
                       1, 1, X'00', 'g1', 'NEW')",
        )
        .execute(database.pool())
        .await?;
        for (id, item_type, parent_id, series_id, added_at, has_source) in [
            ("latest-series", "SERIES", None, None, 10_i64, 0_i64),
            (
                "latest-season",
                "SEASON",
                Some("latest-series"),
                Some("latest-series"),
                11,
                0,
            ),
            (
                "latest-episode",
                "EPISODE",
                Some("latest-season"),
                Some("latest-series"),
                12,
                1,
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     added_at, identification_status, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?)",
            )
            .bind(id)
            .bind(&library_id)
            .bind(item_type)
            .bind(parent_id)
            .bind(series_id)
            .bind(id)
            .bind(id)
            .bind(added_at)
            .bind(has_source)
            .execute(database.pool())
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, quality_label, container,
                 size, bitrate, duration_ticks, is_default, probe_status
             ) VALUES ('latest-source', 'latest-episode', 'LOCAL_FILE', 'latest-fe',
                       '1080p', 'mkv', 1000, 8000000, 7200000000, 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        database.rebuild_catalog_items_batch(None, 100).await?;
        database
            .advance_catalog_consumer(
                &crate::application::catalog_read_model::catalog_items_consumer(),
                0,
            )
            .await?;

        let filter = super::CatalogFilter {
            item_types: vec!["MOVIE".to_owned(), "SERIES".to_owned()],
            sort_by: super::CatalogSort::DateCreated,
            descending: true,
            include_total: true,
            ..super::CatalogFilter::default()
        };
        let principal = AccessPrincipal::new(user.id, false);
        let read_model_page = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        )
        .with_read_model_mode(super::ReadModelMode::On)
        .list_library_items_filtered(principal, &library_id, &filter, 0, 16)
        .await?;
        let authoritative_page = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database),
        )
        .with_read_model_mode(super::ReadModelMode::Off)
        .list_library_items_filtered(principal, &library_id, &filter, 0, 16)
        .await?;

        assert_eq!(
            authoritative_page
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["latest-series"],
            "the authoritative page lists the series through its episode"
        );
        assert_eq!(
            read_model_page
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["latest-series"],
            "the read-model page must answer the Latest request like the authoritative query"
        );
        assert_eq!(read_model_page.total, authoritative_page.total);
        Ok(())
    }

    #[test]
    fn tag_page_limit_is_clamped_to_the_server_bound() {
        // The service clamps instead of asserting: a caller that forgot its own validation gets a
        // bounded page rather than an unbounded storage query or a panic.
        assert_eq!(super::clamped_tags_page_limit(-1), 0);
        assert_eq!(super::clamped_tags_page_limit(0), 0);
        assert_eq!(super::clamped_tags_page_limit(25), 25);
        assert_eq!(
            super::clamped_tags_page_limit(super::TAGS_MAX_PAGE_LIMIT),
            super::TAGS_MAX_PAGE_LIMIT
        );
        assert_eq!(
            super::clamped_tags_page_limit(super::TAGS_MAX_PAGE_LIMIT * 4),
            super::TAGS_MAX_PAGE_LIMIT,
            "an oversized limit never reaches the storage query"
        );
    }

    async fn tag_test_setup() -> Result<
        (
            tempfile::TempDir,
            Database,
            super::CatalogService,
            AccessPrincipal,
            String,
            String,
        ),
        Box<dyn std::error::Error>,
    > {
        use crate::{
            application::libraries::LibraryService, auth::users::UserStore, config::Config,
            library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let visible_library = libraries
            .create_library("Tag Visible", LibraryKind::Movie, false)
            .await?;
        let hidden_library = libraries
            .create_library("Tag Hidden", LibraryKind::Movie, false)
            .await?;
        let user = UserStore::new(database.clone())?
            .create_user("tag-viewer", "Tag Viewer", "test password", false)
            .await?;
        database
            .set_user_library_access(&user.id.to_string(), &visible_library.id.to_string(), true)
            .await?;
        let catalog = super::CatalogService::new(
            database.clone(),
            crate::application::access::MediaAccessService::new(database.clone()),
        );
        Ok((
            directory,
            database,
            catalog,
            AccessPrincipal::new(user.id, false),
            visible_library.id.to_string(),
            hidden_library.id.to_string(),
        ))
    }

    /// One visible movie per entry, each with one TAG facet and one content-restriction rating.
    async fn insert_tag_item(
        database: &Database,
        item_id: &str,
        library_id: &str,
        tag: &str,
        certification_code: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        insert_tag_item_of_type(
            database,
            item_id,
            library_id,
            "MOVIE",
            tag,
            certification_code,
        )
        .await
    }

    /// The same projection for an explicit `item_type`, so type filters can be exercised.
    async fn insert_tag_item_of_type(
        database: &Database,
        item_id: &str,
        library_id: &str,
        item_type: &str,
        tag: &str,
        certification_code: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, identification_status,
              has_available_source)
             VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(library_id)
        .bind(item_type)
        .bind(item_id)
        .bind(item_id.to_lowercase())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES (?, 'TAG', ?, ?)",
        )
        .bind(item_id)
        .bind(tag.to_lowercase())
        .bind(tag)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES (?, ?)",
        )
        .bind(item_id)
        .bind(certification_code)
        .execute(database.pool())
        .await?;
        Ok(())
    }

    fn tag_names(tags: &[crate::storage::StoredMediaFacet]) -> Vec<&str> {
        tags.iter().map(|tag| tag.name.as_str()).collect()
    }

    #[tokio::test]
    async fn list_tags_applies_library_acl_and_content_restrictions()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::NewUserContentRestrictions;

        let (_directory, database, catalog, principal, visible_library_id, hidden_library_id) =
            tag_test_setup().await?;
        insert_tag_item(&database, "tag-visible", &visible_library_id, "Space", "PG").await?;
        insert_tag_item(
            &database,
            "tag-restricted",
            &visible_library_id,
            "Gore",
            "R",
        )
        .await?;
        insert_tag_item(
            &database,
            "tag-elsewhere",
            &hidden_library_id,
            "Elsewhere",
            "PG",
        )
        .await?;
        database
            .compare_and_swap_user_content_restrictions(
                &principal.user_id_string(),
                0,
                NewUserContentRestrictions {
                    rating_system: "MPA",
                    maximum_rating: Some("PG-13"),
                    allow_unrated: false,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?;

        let (unscoped, unscoped_total) = catalog.list_tags(principal, None, &[], 0, 10).await?;
        assert_eq!(
            tag_names(&unscoped),
            ["Space"],
            "the hidden library and the R-rated item contribute no tags"
        );
        assert_eq!(unscoped_total, 1);

        let (scoped, scoped_total) = catalog
            .list_tags(principal, Some(&visible_library_id), &[], 0, 10)
            .await?;
        assert_eq!(tag_names(&scoped), ["Space"]);
        assert_eq!(scoped_total, 1);

        assert!(
            matches!(
                catalog
                    .list_tags(principal, Some(&hidden_library_id), &[], 0, 10)
                    .await,
                Err(super::CatalogError::LibraryNotFound)
            ),
            "an inaccessible library is answered as not found, not as an empty page"
        );
        assert!(matches!(
            catalog
                .list_tags(principal, Some("missing-library"), &[], 0, 10)
                .await,
            Err(super::CatalogError::LibraryNotFound)
        ));

        let admin_principal = AccessPrincipal::new(
            principal
                .user_id
                .ok_or("the test principal has a user id")?,
            true,
        );
        let (admin_tags, admin_total) =
            catalog.list_tags(admin_principal, None, &[], 0, 10).await?;
        assert_eq!(
            tag_names(&admin_tags),
            ["Gore", "Space"],
            "a user-scoped admin ignores content restrictions while still honoring library ACL"
        );
        assert_eq!(admin_total, 2);

        let (server_admin_tags, server_admin_total) = catalog
            .list_tags(AccessPrincipal::server_admin(None), None, &[], 0, 10)
            .await?;
        assert_eq!(
            tag_names(&server_admin_tags),
            ["Elsewhere", "Gore", "Space"],
            "an unscoped server admin sees every enabled library and ignores content restrictions"
        );
        assert_eq!(server_admin_total, 3);
        Ok(())
    }

    #[tokio::test]
    async fn list_tags_pages_and_clamps_an_oversized_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, catalog, principal, visible_library_id, _hidden) =
            tag_test_setup().await?;
        insert_tag_item(&database, "tag-alpha", &visible_library_id, "Alpha", "PG").await?;
        insert_tag_item(&database, "tag-bravo", &visible_library_id, "Bravo", "PG").await?;
        insert_tag_item(
            &database,
            "tag-charlie",
            &visible_library_id,
            "Charlie",
            "PG",
        )
        .await?;

        let (first_page, total) = catalog.list_tags(principal, None, &[], 0, 2).await?;
        assert_eq!(
            total, 3,
            "the total describes the whole tag list, not the page"
        );
        assert_eq!(tag_names(&first_page), ["Alpha", "Bravo"]);
        let (second_page, second_total) = catalog.list_tags(principal, None, &[], 2, 2).await?;
        assert_eq!(second_total, 3);
        assert_eq!(tag_names(&second_page), ["Charlie"]);

        // An oversized limit is clamped by the service (see `clamped_tags_page_limit`): the
        // request still answers, bounded to `TAGS_MAX_PAGE_LIMIT`.
        let (clamped, clamped_total) = catalog
            .list_tags(principal, None, &[], 0, super::TAGS_MAX_PAGE_LIMIT * 4)
            .await?;
        assert_eq!(clamped_total, 3);
        assert_eq!(clamped.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn list_tags_filters_by_item_type() -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, catalog, principal, visible_library_id, _hidden) =
            tag_test_setup().await?;
        insert_tag_item_of_type(
            &database,
            "tag-movie",
            &visible_library_id,
            "MOVIE",
            "Movie Only",
            "PG",
        )
        .await?;
        insert_tag_item_of_type(
            &database,
            "tag-series",
            &visible_library_id,
            "SERIES",
            "Series Only",
            "PG",
        )
        .await?;

        let all = vec!["MOVIE".to_owned(), "SERIES".to_owned()];
        let (tags, total) = catalog.list_tags(principal, None, &all, 0, 10).await?;
        assert_eq!(tag_names(&tags), ["Movie Only", "Series Only"]);
        assert_eq!(total, 2);

        let only_movies = vec!["MOVIE".to_owned()];
        let (tags, total) = catalog
            .list_tags(principal, None, &only_movies, 0, 10)
            .await?;
        assert_eq!(
            tag_names(&tags),
            ["Movie Only"],
            "`IncludeItemTypes` narrows the tag list through the shared item-type predicate"
        );
        assert_eq!(total, 1);

        let only_series = vec!["SERIES".to_owned()];
        let (tags, total) = catalog
            .list_tags(principal, None, &only_series, 0, 10)
            .await?;
        assert_eq!(tag_names(&tags), ["Series Only"]);
        assert_eq!(total, 1);
        Ok(())
    }

    #[tokio::test]
    async fn library_page_cache_shares_arc_without_deep_cloning_and_evicts_by_byte_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database, catalog, principal, visible_library_id, _hidden) =
            tag_test_setup().await?;
        insert_tag_item(&database, "cache-alpha", &visible_library_id, "Alpha", "PG").await?;
        insert_tag_item(&database, "cache-bravo", &visible_library_id, "Bravo", "PG").await?;

        let filter = super::CatalogFilter::default();
        let first = catalog
            .list_library_items_in_scope_with_projection_shared(
                principal,
                &visible_library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        let second = catalog
            .list_library_items_in_scope_with_projection_shared(
                principal,
                &visible_library_id,
                &filter,
                None,
                0,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;

        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "cache hits must return the shared Arc<CatalogPage> without deep-cloning the page"
        );
        let one_page_bytes = catalog.library_page_cache.cached_total_bytes();
        assert!(one_page_bytes > 0);

        // Set a byte cap that fits one page but forces eviction when a second distinct page arrives.
        catalog
            .library_page_cache
            .set_max_bytes_for_tests(one_page_bytes);
        let third = catalog
            .list_library_items_in_scope_with_projection_shared(
                principal,
                &visible_library_id,
                &filter,
                None,
                1,
                10,
                super::CatalogItemProjection::Full,
            )
            .await?;
        assert_eq!(third.items.len(), 1);
        assert_eq!(
            catalog.library_page_cache.cached_entry_count().await,
            1,
            "byte-budget eviction must drop the least-recently-accessed page instead of growing unboundedly"
        );
        assert!(
            catalog.library_page_cache.cached_total_bytes() <= one_page_bytes,
            "cached total bytes must stay within the configured budget"
        );
        Ok(())
    }

    #[test]
    fn strm_container_filesystem_path_handles_nested_standard_flat_and_root_layouts() {
        let root = "/strm-mediary/shows";
        assert_eq!(
            super::strm_container_filesystem_path(
                "SERIES",
                root,
                "2019/灵笼 (2019) {tmdb-91097}/Season 02/灵笼 S02E01.strm"
            ),
            Some("/strm-mediary/shows/2019/灵笼 (2019) {tmdb-91097}".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path(
                "SEASON",
                root,
                "2019/灵笼 (2019) {tmdb-91097}/Season 02/灵笼 S02E01.strm"
            ),
            Some("/strm-mediary/shows/2019/灵笼 (2019) {tmdb-91097}/Season 02".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path(
                "SERIES",
                root,
                "Show (2019)/Season 01/S01E01.strm"
            ),
            Some("/strm-mediary/shows/Show (2019)".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path(
                "SEASON",
                root,
                "Show (2019)/Season 01/S01E01.strm"
            ),
            Some("/strm-mediary/shows/Show (2019)/Season 01".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path(
                "SERIES",
                root,
                "Show (2019)/Specials/S00E01.strm"
            ),
            Some("/strm-mediary/shows/Show (2019)".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path(
                "SEASON",
                root,
                "Show (2019)/Specials/S00E01.strm"
            ),
            Some("/strm-mediary/shows/Show (2019)/Specials".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path("SERIES", root, "Show (2019)/S01E01.strm"),
            Some("/strm-mediary/shows/Show (2019)".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path("SEASON", root, "Show (2019)/S01E01.strm"),
            Some("/strm-mediary/shows/Show (2019)".to_owned())
        );
        // Never expose the library root itself or escaped/relative paths.
        assert_eq!(
            super::strm_container_filesystem_path("SERIES", root, "S01E01.strm"),
            None
        );
        assert_eq!(
            super::strm_container_filesystem_path("SEASON", root, "S01E01.strm"),
            None
        );
        assert_eq!(
            super::strm_container_filesystem_path("SERIES", root, "Season 01/S01E01.strm"),
            None
        );
        assert_eq!(
            super::strm_container_filesystem_path("SEASON", root, "Season 01/S01E01.strm"),
            Some("/strm-mediary/shows/Season 01".to_owned())
        );
        assert_eq!(
            super::strm_container_filesystem_path("SERIES", root, "../escape/Season 01/ep.strm"),
            None
        );
        assert_eq!(
            super::strm_container_filesystem_path("SERIES", "relative/root", "Show/S01E01.strm"),
            None
        );
    }

    #[tokio::test]
    async fn strm_item_filesystem_paths_resolves_movies_episodes_and_strm_containers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            application::access::MediaAccessService, application::libraries::LibraryService,
            config::Config, library::LibraryKind,
        };

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Mixed Shows", LibraryKind::Series, false)
            .await?;
        let library_id = library.id.to_string();
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('app-root', ?, '/strm-mediary/tv', '/strm-mediary/tv', 1, 1)",
        )
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number, episode_number,
                 title, sort_title, identification_status, has_available_source
             ) VALUES
                 ('app-movie-strm', ?, 'MOVIE', NULL, NULL, NULL, NULL, 'Strm Movie', 'strm movie', 'LOCAL_CONFIRMED', 1),
                 ('app-series-strm', ?, 'SERIES', NULL, NULL, NULL, NULL, 'Nested Show', 'nested show', 'LOCAL_CONFIRMED', 1),
                 ('app-season-strm', ?, 'SEASON', 'app-series-strm', 'app-series-strm', 2, NULL, 'Season 02', 'season 02', 'LOCAL_CONFIRMED', 1),
                 ('app-ep-strm', ?, 'EPISODE', 'app-season-strm', 'app-series-strm', 2, 1, 'S02E01', 's02e01', 'LOCAL_CONFIRMED', 1),
                 ('app-series-local', ?, 'SERIES', NULL, NULL, NULL, NULL, 'Local Show', 'local show', 'LOCAL_CONFIRMED', 1),
                 ('app-season-local', ?, 'SEASON', 'app-series-local', 'app-series-local', 1, NULL, 'Local S01', 'local s01', 'LOCAL_CONFIRMED', 1),
                 ('app-ep-local', ?, 'EPISODE', 'app-season-local', 'app-series-local', 1, 1, 'Local E01', 'local e01', 'LOCAL_CONFIRMED', 1),
                 ('app-series-empty', ?, 'SERIES', NULL, NULL, NULL, NULL, 'Empty Show', 'empty show', 'LOCAL_CONFIRMED', 0)",
        )
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES
                 ('app-fe-movie', 'app-root', 'Movies/Film.strm', 'FILE', 1, 1, 'g1', 0),
                 ('app-fe-ep-strm', 'app-root', '2019/Nested Show (2019) {tmdb-91097}/Season 02/Nested Show.S02E01.strm', 'FILE', 1, 1, 'g1', 0),
                 ('app-fe-ep-local', 'app-root', 'Local Show/Season 01/Local.S01E01.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default, probe_status
             ) VALUES
                 ('app-src-movie', 'app-movie-strm', 'STRM_URL', 'app-fe-movie', 'https://example.invalid/film', 1, 'READY'),
                 ('app-src-ep-strm', 'app-ep-strm', 'STRM_URL', 'app-fe-ep-strm', 'https://example.invalid/s02e01', 1, 'READY'),
                 ('app-src-ep-local', 'app-ep-local', 'LOCAL_FILE', 'app-fe-ep-local', NULL, 1, 'READY')",
        )
        .execute(database.pool())
        .await?;

        let catalog =
            super::CatalogService::new(database.clone(), MediaAccessService::new(database));
        let mut movie_strm = catalog_item("app-movie-strm");
        movie_strm.media_sources.push(CatalogSource {
            source_kind: "STRM_URL".to_owned(),
            ..catalog_source("app-src-movie", None, true)
        });
        let mut ep_strm = catalog_item("app-ep-strm");
        ep_strm.item_type = "EPISODE".to_owned();
        ep_strm.media_sources.push(CatalogSource {
            source_kind: "STRM_URL".to_owned(),
            ..catalog_source("app-src-ep-strm", None, true)
        });
        let mut series_strm = catalog_item("app-series-strm");
        series_strm.item_type = "SERIES".to_owned();
        let mut season_strm = catalog_item("app-season-strm");
        season_strm.item_type = "SEASON".to_owned();
        let mut series_local = catalog_item("app-series-local");
        series_local.item_type = "SERIES".to_owned();
        let mut season_local = catalog_item("app-season-local");
        season_local.item_type = "SEASON".to_owned();
        let mut series_empty = catalog_item("app-series-empty");
        series_empty.item_type = "SERIES".to_owned();

        let paths = catalog
            .strm_item_filesystem_paths(&[
                movie_strm,
                ep_strm,
                series_strm,
                season_strm,
                series_local,
                season_local,
                series_empty,
            ])
            .await?;

        assert_eq!(
            paths.get("app-movie-strm").map(String::as_str),
            Some("/strm-mediary/tv/Movies/Film.strm")
        );
        assert_eq!(
            paths.get("app-ep-strm").map(String::as_str),
            Some(
                "/strm-mediary/tv/2019/Nested Show (2019) {tmdb-91097}/Season 02/Nested Show.S02E01.strm"
            )
        );
        assert_eq!(
            paths.get("app-series-strm").map(String::as_str),
            Some("/strm-mediary/tv/2019/Nested Show (2019) {tmdb-91097}")
        );
        assert_eq!(
            paths.get("app-season-strm").map(String::as_str),
            Some("/strm-mediary/tv/2019/Nested Show (2019) {tmdb-91097}/Season 02")
        );
        assert!(!paths.contains_key("app-series-local"));
        assert!(!paths.contains_key("app-season-local"));
        assert!(!paths.contains_key("app-series-empty"));
        Ok(())
    }
}
