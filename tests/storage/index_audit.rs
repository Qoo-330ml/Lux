//! Index audit for `media_items` (second-round W4, `docs/INDEX-AUDIT.md`).
//!
//! These tests pin the two things the audit changes: the `media_items` index inventory a database
//! ends up with after `Database::connect` runs the migrations *and* the legacy catalog repair, and
//! the query plans of the lookups that used the two indexes dropped by migration 0242.

use luxd::{config::Config, storage::Database};
use sqlx::Row;

static INDEX_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn test_database(
    temp_dir: &tempfile::TempDir,
) -> Result<Database, Box<dyn std::error::Error>> {
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    Ok(Database::connect(&config).await?)
}

async fn media_item_indexes(
    database: &Database,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'index' AND tbl_name = 'media_items' AND sql IS NOT NULL
         ORDER BY name",
    )
    .fetch_all(database.pool())
    .await?)
}

/// Runs `EXPLAIN QUERY PLAN` and returns the detail column.
///
/// The statements are literals from this file and never carry user input, so asserting the SQL is
/// safe is local to the test.
async fn explain(
    database: &Database,
    sql: impl Into<String>,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql.into()))
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .filter_map(|row| row.try_get::<String, _>(3).ok())
        .collect())
}

/// The complete `media_items` index inventory after a fresh `Database::connect`.
///
/// This is deliberately explicit: the audit found that the legacy catalog repair recreates a
/// hardcoded index list, so the migrated schema and the repaired schema used to differ. The list
/// below is the repaired schema, which is what a new install keeps. `docs/INDEX-AUDIT.md` records
/// the three indexes that only survive because of the repair and the owner decision they need.
const EXPECTED_MEDIA_ITEM_INDEXES: [&str; 21] = [
    "idx_media_items_episode_premiere",
    "idx_media_items_home_unavailable_series",
    "idx_media_items_identity_key",
    "idx_media_items_identity_merge_title",
    "idx_media_items_library_added_visible",
    "idx_media_items_library_name_sort",
    "idx_media_items_library_premiere_sort",
    "idx_media_items_library_rating_sort",
    "idx_media_items_library_sort",
    "idx_media_items_library_sortname_sort",
    "idx_media_items_library_type_visible",
    "idx_media_items_merged_into",
    "idx_media_items_migration_title",
    "idx_media_items_nfo_collection_reference_pending",
    "idx_media_items_parent_available",
    "idx_media_items_parent_episode_latest",
    "idx_media_items_people_visible",
    "idx_media_items_removed_at",
    "idx_media_items_series_available",
    "idx_media_items_series_episode_latest",
    "idx_media_items_updated_at",
];

#[tokio::test]
async fn migrations_run_from_an_empty_database_and_settle_the_audited_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = INDEX_SERIAL.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;

    assert!(
        database.schema_version().await? >= 242,
        "the index audit migration must be applied"
    );

    let indexes = media_item_indexes(&database).await?;
    let expected: Vec<String> = EXPECTED_MEDIA_ITEM_INDEXES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(
        indexes, expected,
        "media_items index inventory drifted from docs/INDEX-AUDIT.md"
    );

    for dropped in [
        "idx_media_items_parent_removed",
        "idx_media_items_series_removed",
    ] {
        assert!(
            !indexes.iter().any(|name| name == dropped),
            "{dropped} is redundant with the wider availability index and must stay dropped"
        );
    }
    Ok(())
}

#[tokio::test]
async fn parent_and_series_child_lookups_use_the_wider_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = INDEX_SERIAL.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;
    let mut transaction = database.pool().begin().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('audit-lib', 'Audit', 'SERIES')")
        .execute(&mut *transaction)
        .await?;
    // Enough rows for the planner to prefer the indexes over a table scan. The mix of item types
    // matters: with episodes as half the table the planner prefers the title index for
    // `item_type = 'EPISODE'` instead of the parent/series index the audit is about.
    for movie in 0..400 {
        let movie_id = format!("audit-movie-{movie:03}");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, added_at, has_available_source
             ) VALUES (?, 'audit-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1_700_000_000, 1)",
        )
        .bind(&movie_id)
        .bind(&movie_id)
        .bind(&movie_id)
        .execute(&mut *transaction)
        .await?;
    }
    for series in 0..4 {
        let series_id = format!("audit-series-{series}");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, added_at, has_available_source
             ) VALUES (?, 'audit-lib', 'SERIES', ?, ?, 'LOCAL_CONFIRMED', 1_700_000_000, 1)",
        )
        .bind(&series_id)
        .bind(&series_id)
        .bind(&series_id)
        .execute(&mut *transaction)
        .await?;
        for season in 0..3 {
            let season_id = format!("audit-season-{series}-{season}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, parent_id, series_id,
                     identification_status, added_at, has_available_source
                 ) VALUES (?, 'audit-lib', 'SEASON', ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1_700_000_000, 1)",
            )
            .bind(&season_id)
            .bind(&season_id)
            .bind(&season_id)
            .bind(&series_id)
            .bind(&series_id)
            .execute(&mut *transaction)
            .await?;
            for episode in 0..20 {
                let episode_id = format!("audit-episode-{series}-{season}-{episode}");
                sqlx::query(
                    "INSERT INTO media_items (
                         id, library_id, item_type, title, sort_title, parent_id, series_id,
                         identification_status, added_at, has_available_source
                     ) VALUES (?, 'audit-lib', 'EPISODE', ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
                )
                .bind(&episode_id)
                .bind(&episode_id)
                .bind(&episode_id)
                .bind(&season_id)
                .bind(&series_id)
                .bind(1_700_000_000_i64 + i64::from(episode))
                .execute(&mut *transaction)
                .await?;
            }
        }
    }
    transaction.commit().await?;
    sqlx::query("ANALYZE").execute(database.pool()).await?;

    // `count_catalog_children`: the shape that used idx_media_items_parent_removed. SQLite picks
    // between idx_media_items_parent_available and idx_media_items_migration_title here depending
    // on the version and the ANALYZE sample, so the assertion is the property that matters: an
    // index on media_items answers the lookup and it never degrades to a table scan.
    let plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         SELECT COUNT(*) FROM media_items mi
         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
         WHERE mi.parent_id = 'audit-season-0-0' AND mi.item_type IN ('EPISODE')
           AND mi.removed_at IS NULL",
    )
    .await?;
    assert!(
        plan.iter()
            .any(|detail| detail.contains("USING INDEX idx_media_items_")),
        "parent lookups must stay on a media_items index: {plan:?}"
    );
    assert!(
        !plan.iter().any(|detail| detail.contains("SCAN mi")),
        "parent lookups must not fall back to a table scan: {plan:?}"
    );

    // `list_series_episode_ids`: the shape that used idx_media_items_series_removed.
    let plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         SELECT mi.id FROM media_items mi
         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
         WHERE mi.series_id = 'audit-series-0' AND mi.item_type = 'EPISODE'
           AND mi.removed_at IS NULL
         ORDER BY mi.season_number, mi.episode_number, mi.sort_title, mi.id
         LIMIT 24 OFFSET 0",
    )
    .await?;
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_media_items_series_available")),
        "series lookups must use idx_media_items_series_available: {plan:?}"
    );

    // `sync_played_container_states_for_scope`: both equality predicates stay on the index.
    let plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         SELECT episode.id FROM media_items episode
         WHERE episode.item_type = 'EPISODE'
           AND episode.removed_at IS NULL
           AND episode.has_available_source = 1
           AND episode.parent_id = 'audit-season-0-0'",
    )
    .await?;
    assert!(
        plan.iter().any(|detail| {
            detail.contains("idx_media_items_parent_available")
                && detail.contains("has_available_source")
        }),
        "the played-container aggregate must keep the availability column on the index: {plan:?}"
    );
    Ok(())
}

/// The redundancy argument itself: the surviving `*_available` indexes answer the narrow
/// `(parent_id, removed_at)` / `(series_id, removed_at)` predicates without a sort or a table scan.
/// `INDEXED BY` forces the plan, so this assertion does not depend on planner heuristics.
#[tokio::test]
async fn the_surviving_availability_indexes_answer_the_dropped_indexes_predicates()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = INDEX_SERIAL.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;

    for (index, column, value) in [
        ("idx_media_items_parent_available", "parent_id", "season-a"),
        ("idx_media_items_series_available", "series_id", "series-a"),
    ] {
        let plan = explain(
            &database,
            format!(
                "EXPLAIN QUERY PLAN
                 SELECT COUNT(*) FROM media_items INDEXED BY {index}
                 WHERE {column} = '{value}' AND removed_at IS NULL"
            ),
        )
        .await?;
        assert!(
            plan.iter()
                .any(|detail| detail.contains(index) && detail.contains("removed_at")),
            "{index} must answer the dropped index predicate: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("USING TEMP B-TREE")),
            "{index} must not need a temporary sort: {plan:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn redundant_fingerprint_stat_and_person_lookup_indexes_stay_consolidated()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = INDEX_SERIAL.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;

    for dropped in [
        "idx_filesystem_entries_scan_fingerprint_stat_lookup",
        "idx_filesystem_entries_local_metadata_backfill",
        "idx_person_credits_person_lookup",
        "idx_item_metadata_completeness_missing",
        "idx_metadata_image_attempts_item",
        "idx_chapter_detection_source_states_retry",
        "idx_danmaku_tracks_status",
        "idx_danmaku_tracks_provider_episode",
        "idx_person_credits_lux_person",
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
        )
        .bind(dropped)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(count, 0, "{dropped} should stay dropped");
    }

    let source_url_plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         SELECT source_url FROM item_images
         WHERE item_id = 'item-a' AND image_type = 'FANART'
           AND source_url IS NOT NULL
           AND source_url IN ('https://example.invalid/a.jpg')",
    )
    .await?;
    assert!(
        source_url_plan
            .iter()
            .any(|detail| detail.contains("idx_item_images_source_url")),
        "partial idx_item_images_source_url must serve source_url lookups: {source_url_plan:?}"
    );

    for (label, sql) in [
        (
            "lux_person_id only lookup",
            "EXPLAIN QUERY PLAN
             SELECT item_id FROM person_credits
             WHERE lux_person_id = 'lux-1'",
        ),
        (
            "person_type + lux_person_id lookup",
            "EXPLAIN QUERY PLAN
             SELECT item_id FROM person_credits
             WHERE person_type = 'Actor' AND lux_person_id = 'lux-1'",
        ),
    ] {
        let plan = explain(&database, sql).await?;
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_person_credits_lux_person_id")),
            "{label} must use consolidated idx_person_credits_lux_person_id: {plan:?}"
        );
    }

    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('idx_person_credits_person_item') ORDER BY seqno",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        columns,
        vec![
            "person_type".to_owned(),
            "person_id".to_owned(),
            "provider".to_owned(),
            "item_id".to_owned()
        ]
    );

    for (label, sql) in [
        (
            "person_type + person_id lookup",
            "EXPLAIN QUERY PLAN
             SELECT item_id FROM person_credits INDEXED BY idx_person_credits_person_item
             WHERE person_type = 'Actor' AND person_id = '12345'",
        ),
        (
            "person_type + provider + person_id lookup",
            "EXPLAIN QUERY PLAN
             SELECT item_id FROM person_credits INDEXED BY idx_person_credits_person_item
             WHERE person_type = 'Actor' AND provider = 'TMDB' AND person_id = '12345'",
        ),
    ] {
        let plan = explain(&database, sql).await?;
        assert!(
            plan.iter()
                .any(|detail| { detail.contains("COVERING INDEX idx_person_credits_person_item") }),
            "{label} must run as a covering scan on idx_person_credits_person_item: {plan:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn round3_scan_collection_recent_and_partial_merged_indexes_exist_and_guide_plans()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = INDEX_SERIAL.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let database = test_database(&temp_dir).await?;

    assert!(
        database.schema_version().await? >= 264,
        "round 3 index migration 0264 must be applied"
    );

    let normalize_sql = |sql: &str| {
        sql.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    };

    // 1. `idx_media_items_merged_into` must remain partial after both migration 0264 and the
    //    legacy SQLite catalog repair pass.
    let merged_into_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master
         WHERE type = 'index' AND name = 'idx_media_items_merged_into'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(
        normalize_sql(&merged_into_sql).contains("where merged_into_item_id is not null"),
        "idx_media_items_merged_into must stay a partial index: {merged_into_sql}"
    );

    // 2. Verify the new indexes and updated column ordering exist after fresh Database::connect.
    let device_inode_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master
         WHERE type = 'index' AND name = 'idx_filesystem_entries_device_inode'",
    )
    .fetch_one(database.pool())
    .await?;
    let normalized_device_inode = normalize_sql(&device_inode_sql);
    assert!(
        normalized_device_inode.contains("entry_kind = 'file'")
            && normalized_device_inode.contains("device is not null")
            && normalized_device_inode.contains("inode is not null"),
        "idx_filesystem_entries_device_inode must carry the partial FILE/non-null predicate: {device_inode_sql}"
    );

    let collection_ref_cols: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('idx_collection_item_references_movie') ORDER BY seqno",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        collection_ref_cols,
        vec![
            "movie_provider".to_owned(),
            "movie_provider_id".to_owned(),
            "item_id".to_owned(),
        ]
    );

    let latest_added_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master
         WHERE type = 'index' AND name = 'idx_catalog_items_latest_added'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(
        normalize_sql(&latest_added_sql).contains("sort_title"),
        "idx_catalog_items_latest_added must include sort_title: {latest_added_sql}"
    );
    let latest_added_cols: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('idx_catalog_items_latest_added') ORDER BY seqno",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        latest_added_cols,
        vec![
            "library_id".to_owned(),
            "latest_added_at".to_owned(),
            "sort_title".to_owned(),
            "item_id".to_owned(),
        ]
    );

    // 3. Populate representative rows + ANALYZE so SQLite exercises realistic cardinalities.
    let mut transaction = database.pool().begin().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('r3-lib', 'Round 3', 'MOVIE')")
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('r3-root', 'r3-lib', '/media/r3', '/media/r3', 1, 0)",
    )
    .execute(&mut *transaction)
    .await?;
    for idx in 0..120_i64 {
        let item_id = format!("r3-movie-{idx:03}");
        let title = format!("Movie {idx:03}");
        let sort_title = format!("movie {idx:03}");
        let added_at = 1_700_000_000_i64 + idx;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, added_at, has_available_source
             ) VALUES (?, 'r3-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(&item_id)
        .bind(&title)
        .bind(&sort_title)
        .bind(added_at)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO catalog_items (
                 item_id, library_id, item_type, title, sort_title,
                 added_at, effective_added_at, has_available_source,
                 latest_added_at, recent_added_at
             ) VALUES (?, 'r3-lib', 'MOVIE', ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(&item_id)
        .bind(&title)
        .bind(&sort_title)
        .bind(added_at)
        .bind(added_at)
        .bind(added_at)
        .bind(added_at)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, last_seen_generation, is_missing, is_symlink
             ) VALUES (?, 'r3-root', ?, 'FILE', 4096, ?, 7, ?, 'gen-r3', 0, 0)",
        )
        .bind(format!("r3-fe-{idx:03}"))
        .bind(format!("movies/movie-{idx:03}.mkv"))
        .bind(added_at)
        .bind(10_000 + idx)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id,
                 collection_provider, collection_provider_id, collection_title, sort_order
             ) VALUES (?, 'tmdb', ?, 'tmdb', 'r3-col', 'Round 3 Collection', ?)",
        )
        .bind(&item_id)
        .bind(format!("movie-{}", idx % 30))
        .bind(idx)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    sqlx::query("ANALYZE").execute(database.pool()).await?;

    // 4. `list_recent_read_model_ids_by_library` must avoid USE TEMP B-TREE via
    //    `idx_catalog_items_latest_added`.
    let recent_plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         SELECT id, library_id FROM (
             SELECT ci.item_id AS id, ci.library_id,
                    ci.latest_added_at,
                    ci.sort_title
             FROM catalog_items ci
             WHERE ci.library_id = 'r3-lib'
               AND ci.removed_at IS NULL AND ci.merged_into IS NULL
               AND ci.item_type IN ('MOVIE', 'SERIES')
               AND (
                   ci.has_available_source = 1
                   OR (ci.item_type = 'SERIES' AND ci.has_available_source = 0 AND (
                       EXISTS (
                           SELECT 1 FROM catalog_items visible_child
                           WHERE visible_child.removed_at IS NULL
                             AND visible_child.merged_into IS NULL
                             AND visible_child.has_available_source = 1
                             AND visible_child.parent_id IS NOT NULL
                             AND visible_child.parent_id = ci.item_id
                       )
                       OR EXISTS (
                           SELECT 1 FROM catalog_items visible_child
                           WHERE visible_child.removed_at IS NULL
                             AND visible_child.merged_into IS NULL
                             AND visible_child.has_available_source = 1
                             AND visible_child.series_id IS NOT NULL
                             AND visible_child.series_id = ci.item_id
                       )
                   ))
               )
             ORDER BY latest_added_at DESC, ci.sort_title, ci.item_id
             LIMIT 12
         )",
    )
    .await?;
    assert!(
        recent_plan
            .iter()
            .any(|detail| detail.contains("idx_catalog_items_latest_added")),
        "list_recent_read_model_ids_by_library must use idx_catalog_items_latest_added: {recent_plan:?}"
    );
    assert!(
        !recent_plan
            .iter()
            .any(|detail| detail.contains("USE TEMP B-TREE")),
        "list_recent_read_model_ids_by_library must not build a temporary B-tree sort: {recent_plan:?}"
    );

    // 5. Symlink `(device, inode)` batched update must probe `idx_filesystem_entries_device_inode`.
    let symlink_plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         WITH incoming(device, inode, relative_path, resolved_path) AS (
             VALUES (7, 10000, 'movies/movie-000.mkv', '/real/movie-000.mkv'),
                    (7, 10001, 'movies/movie-001.mkv', '/real/movie-001.mkv')
         )
         UPDATE filesystem_entries
         SET is_symlink = 1,
             resolved_path = incoming.resolved_path
         FROM incoming
         WHERE filesystem_entries.entry_kind = 'FILE'
           AND filesystem_entries.device IS NOT NULL
           AND filesystem_entries.inode IS NOT NULL
           AND filesystem_entries.device = incoming.device
           AND filesystem_entries.inode = incoming.inode
           AND filesystem_entries.relative_path = incoming.relative_path",
    )
    .await?;
    assert!(
        symlink_plan
            .iter()
            .any(|detail| detail.contains("idx_filesystem_entries_device_inode")),
        "symlink (device, inode) update must use idx_filesystem_entries_device_inode: {symlink_plan:?}"
    );
    assert!(
        !symlink_plan
            .iter()
            .any(|detail| detail.contains("SCAN filesystem_entries")),
        "symlink (device, inode) update must never scan filesystem_entries: {symlink_plan:?}"
    );

    // 6. Batched `collection_item_references(movie_provider, movie_provider_id)` lookup must probe
    //    `idx_collection_item_references_movie`.
    let collection_ref_plan = explain(
        &database,
        "EXPLAIN QUERY PLAN
         WITH requested(movie_provider, movie_provider_id) AS (
             VALUES ('tmdb', 'movie-1'), ('tmdb', 'movie-2')
         )
         SELECT reference.movie_provider, reference.movie_provider_id, reference.item_id
         FROM requested
         JOIN collection_item_references reference
           ON reference.movie_provider = requested.movie_provider
          AND reference.movie_provider_id = requested.movie_provider_id",
    )
    .await?;
    assert!(
        collection_ref_plan
            .iter()
            .any(|detail| detail.contains("idx_collection_item_references_movie")),
        "collection_item_references movie lookup must use idx_collection_item_references_movie: {collection_ref_plan:?}"
    );
    assert!(
        !collection_ref_plan.iter().any(|detail| {
            detail.contains("SCAN collection_item_references") || detail.contains("SCAN reference")
        }),
        "collection_item_references movie lookup must never table-scan: {collection_ref_plan:?}"
    );

    Ok(())
}
