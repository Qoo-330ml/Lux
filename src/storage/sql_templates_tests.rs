use super::*;
use crate::config::DatabaseBackend;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;

fn key(backend: DatabaseBackend, capacity: u16) -> TemplateKey {
    TemplateKey::new(
        TemplateFamily::FilesystemEntries,
        backend,
        TemplateVersion::V1,
        TemplateShape::InCapacity(capacity),
    )
    .expect("valid filesystem path capacity")
}

fn build_path_query(cache: &SqlTemplateCache, key: TemplateKey) -> Result<Arc<str>, TemplateError> {
    filesystem_entries_by_paths_template(
        cache,
        match key.backend {
            TemplateBackend::Sqlite => DatabaseBackend::Sqlite,
            TemplateBackend::Postgres => DatabaseBackend::Postgres,
        },
        u16::try_from(key.in_capacity().ok_or(TemplateError::InvalidShape)?)
            .map_err(|_| TemplateError::InvalidShape)?,
    )
}

#[test]
fn backend_templates_emit_complete_sql_and_numbered_postgres_bindings() {
    let cache = SqlTemplateCache::default();
    let sqlite =
        build_path_query(&cache, key(DatabaseBackend::Sqlite, 4)).expect("SQLite template");
    assert_eq!(
        sqlite.as_ref(),
        "SELECT id FROM filesystem_entries WHERE library_root_id = ? AND relative_path IN (?, ?, ?, ?)"
    );

    let postgres =
        build_path_query(&cache, key(DatabaseBackend::Postgres, 16)).expect("PostgreSQL template");
    assert_eq!(
        postgres.as_ref(),
        "SELECT id FROM filesystem_entries WHERE library_root_id = $1 AND relative_path IN ($2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)"
    );
}

#[test]
fn filesystem_entry_record_template_keeps_the_full_projection_and_bind_order() {
    let cache = SqlTemplateCache::default();
    let sqlite = filesystem_entry_records_by_paths_template(&cache, DatabaseBackend::Sqlite, 2)
        .expect("SQLite filesystem row template");
    assert_eq!(
        sqlite.as_ref(),
        r#"SELECT fe.id, fe.relative_path, fe.entry_kind, fe.size, fe.modified_at,
                    fe.device, fe.inode, fe.fingerprint, fe.last_seen_generation,
                    fe.is_missing, ms.item_id,
                    CASE WHEN parent.removed_at IS NULL THEN parent.identity_key END
                        AS parent_identity_key,
                    item.item_type AS item_type,
                    CASE WHEN item.removed_at IS NULL THEN item.identity_key END
                        AS item_identity_key,
                    series.provider_ids_json AS series_provider_ids_json
             FROM filesystem_entries fe
             LEFT JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
             LEFT JOIN media_items item ON item.id = ms.item_id
             LEFT JOIN media_items parent ON parent.id = item.parent_id
             LEFT JOIN media_items series ON series.id = item.series_id
             WHERE fe.library_root_id = ? AND fe.relative_path IN (?, ?)"#
    );

    let postgres = filesystem_entry_records_by_paths_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL filesystem row template");
    assert!(postgres.ends_with("WHERE fe.library_root_id = $1 AND fe.relative_path IN ($2, $3)"));
    assert!(postgres.contains("series.provider_ids_json AS series_provider_ids_json"));
}

#[test]
fn manifest_baseline_templates_respect_backend_limits_and_bind_order() {
    let cache = SqlTemplateCache::default();
    let sqlite =
        manifest_filesystem_baselines_by_paths_template(&cache, DatabaseBackend::Sqlite, 4)
            .expect("SQLite manifest baseline template");
    assert_eq!(
        sqlite.as_ref(),
        "SELECT id, relative_path, entry_kind, size, modified_at, device, inode, fingerprint, is_missing FROM filesystem_entries WHERE library_root_id = ? AND relative_path IN (?, ?, ?, ?)"
    );

    let postgres =
        manifest_filesystem_baselines_by_paths_template(&cache, DatabaseBackend::Postgres, 4)
            .expect("PostgreSQL manifest baseline template");
    assert!(postgres.ends_with("WHERE library_root_id = $1 AND relative_path IN ($2, $3, $4, $5)"));

    let sqlite_max =
        manifest_filesystem_baselines_by_paths_template(&cache, DatabaseBackend::Sqlite, 2_900)
            .expect("SQLite maximum manifest baseline template");
    assert_eq!(sqlite_max.matches('?').count(), 2_901);
    let postgres_max =
        manifest_filesystem_baselines_by_paths_template(&cache, DatabaseBackend::Postgres, 5_000)
            .expect("PostgreSQL maximum manifest baseline template");
    assert!(postgres_max.ends_with("$5001)"));
    assert_eq!(postgres_max.matches('$').count(), 5_001);

    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Sqlite, 3),
        Ok(4)
    );
    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Sqlite, 2_049),
        Ok(2_900)
    );
    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Sqlite, 2_901),
        Err(TemplateError::InvalidShape)
    );
    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Postgres, 4_097),
        Ok(5_000)
    );
    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Postgres, 0),
        Err(TemplateError::InvalidShape)
    );
    assert_eq!(
        manifest_filesystem_baselines_by_paths_capacity(DatabaseBackend::Postgres, 5_001),
        Err(TemplateError::InvalidShape)
    );
}

#[test]
fn invalid_shapes_and_placeholder_budget_are_rejected_before_publication() {
    let cache = SqlTemplateCache::default();
    assert!(
        TemplateKey::new(
            TemplateFamily::FilesystemEntries,
            DatabaseBackend::Sqlite,
            TemplateVersion::V1,
            TemplateShape::InCapacity(0),
        )
        .is_err()
    );
    assert!(
        TemplateKey::new(
            TemplateFamily::FilesystemEntries,
            DatabaseBackend::Sqlite,
            TemplateVersion::V1,
            TemplateShape::InCapacity(3),
        )
        .is_err()
    );
    assert!(
        TemplateKey::new(
            TemplateFamily::FilesystemEntries,
            DatabaseBackend::Postgres,
            TemplateVersion::V1,
            TemplateShape::InCapacity(1024),
        )
        .is_err()
    );
    assert!(
        TemplateKey::new(
            TemplateFamily::FilesystemEntries,
            DatabaseBackend::Postgres,
            TemplateVersion::V1,
            TemplateShape::InCapacity(512),
        )
        .is_err()
    );
    assert!(key(DatabaseBackend::Postgres, 500).is_full_batch());

    let missing_bind = key(DatabaseBackend::Postgres, 2);
    let error = cache
        .get_or_build(missing_bind, |builder| {
            builder.push_static("SELECT $");
            builder.push_bind()?;
            Ok(())
        })
        .expect_err("missing bindings must fail");
    assert!(matches!(error, TemplateError::BindingCountMismatch { .. }));

    let extra_bind = key(DatabaseBackend::Postgres, 2);
    let error = cache
        .get_or_build(extra_bind, |builder| {
            builder.push_static("SELECT ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            Ok(())
        })
        .expect_err("extra bindings must fail");
    assert_eq!(error, TemplateError::BindingBudgetExceeded);
    assert_eq!(cache.entry_count(), 0);
}

#[test]
fn in_capacity_uses_power_of_two_buckets_and_the_original_batch_limit() {
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Sqlite, 1),
        Ok(1)
    );
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Postgres, 3),
        Ok(4)
    );
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Sqlite, 257),
        Ok(500)
    );
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Postgres, 500),
        Ok(500)
    );
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Sqlite, 0),
        Err(TemplateError::InvalidShape)
    );
    assert_eq!(
        filesystem_entries_by_paths_capacity(DatabaseBackend::Postgres, 501),
        Err(TemplateError::InvalidShape)
    );
}

#[test]
fn repeated_keys_reuse_the_same_arc_and_skip_the_builder() {
    let cache = SqlTemplateCache::default();
    let query_key = key(DatabaseBackend::Postgres, 8);
    let builds = AtomicUsize::new(0);
    let first = cache
        .get_or_build(query_key, |builder| {
            builds.fetch_add(1, Ordering::Relaxed);
            builder.push_static("SELECT ");
            for index in 0..query_key.binding_count() {
                if index > 0 {
                    builder.push_static(", ");
                }
                builder.push_bind()?;
            }
            Ok(())
        })
        .expect("first build");
    let second = cache
        .get_or_build(query_key, |_| {
            builds.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .expect("cache hit");

    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(builds.load(Ordering::Relaxed), 1);
}

#[test]
fn concurrent_misses_publish_one_shared_arc() {
    let cache = Arc::new(SqlTemplateCache::default());
    let start = Arc::new(Barrier::new(9));
    let builds = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();

    for _ in 0..8 {
        let cache = Arc::clone(&cache);
        let start = Arc::clone(&start);
        let builds = Arc::clone(&builds);
        workers.push(thread::spawn(move || {
            start.wait();
            let query_key = key(DatabaseBackend::Postgres, 64);
            cache
                .get_or_build(query_key, |builder| {
                    builds.fetch_add(1, Ordering::Relaxed);
                    builder.push_static("SELECT ");
                    for index in 0..query_key.binding_count() {
                        if index > 0 {
                            builder.push_static(", ");
                        }
                        builder.push_bind()?;
                    }
                    Ok(())
                })
                .expect("template build or publication")
        }));
    }
    start.wait();
    let results = workers
        .into_iter()
        .map(|worker| worker.join().expect("worker completed"))
        .collect::<Vec<_>>();

    assert!(
        results
            .iter()
            .all(|result| Arc::ptr_eq(&results[0], result))
    );
    assert!((1..=8).contains(&builds.load(Ordering::Relaxed)));
}

#[test]
fn builder_runs_without_holding_the_cache_lock() {
    let cache = SqlTemplateCache::default();
    let query_key = key(DatabaseBackend::Postgres, 2);
    cache
        .get_or_build(query_key, |builder| {
            let lock = cache
                .state
                .try_lock()
                .expect("builder runs outside the lock");
            drop(lock);
            builder.push_static("SELECT ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            Ok(())
        })
        .expect("template build");
}

#[test]
fn cache_enforces_text_and_entry_budgets_and_skips_oversized_text() {
    let cache = SqlTemplateCache::with_limits(8, 2);
    let oversized_key = key(DatabaseBackend::Postgres, 2);
    let builds = AtomicUsize::new(0);
    let build_oversized = || {
        cache.get_or_build(oversized_key, |builder| {
            builds.fetch_add(1, Ordering::Relaxed);
            builder.push_static("12345678 ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            builder.push_static(", ");
            builder.push_bind()?;
            Ok(())
        })
    };
    let first = build_oversized().expect("oversized template remains usable");
    let second = build_oversized().expect("uncached oversized template remains usable");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(builds.load(Ordering::Relaxed), 2);
    assert_eq!(cache.cached_text_bytes(), 0);

    let bounded_cache = SqlTemplateCache::with_limits(128, 2);
    let build_key = |capacity| {
        let query_key = key(DatabaseBackend::Postgres, capacity);
        bounded_cache
            .get_or_build(query_key, |builder| {
                builder.push_static("SELECT ");
                for index in 0..query_key.binding_count() {
                    if index > 0 {
                        builder.push_static(", ");
                    }
                    builder.push_bind()?;
                }
                Ok(())
            })
            .expect("bounded template")
    };
    build_key(1);
    build_key(2);
    build_key(4);
    assert_eq!(bounded_cache.entry_count(), 2);
    assert!(bounded_cache.cached_text_bytes() <= 128);
}

#[test]
fn each_template_keeps_one_full_batch_and_at_most_four_tail_shapes() {
    let cache = SqlTemplateCache::default();
    let full_batch = key(DatabaseBackend::Postgres, 500);
    for query_key in [full_batch, key(DatabaseBackend::Postgres, 1)]
        .into_iter()
        .chain([2, 4, 8, 16].map(|capacity| key(DatabaseBackend::Postgres, capacity)))
    {
        cache
            .get_or_build(query_key, |builder| {
                builder.push_static("SELECT ");
                for index in 0..query_key.binding_count() {
                    if index > 0 {
                        builder.push_static(", ");
                    }
                    builder.push_bind()?;
                }
                Ok(())
            })
            .expect("valid finite shape");
    }

    let state = cache.state.lock().expect("cache state");
    assert_eq!(state.entries.len(), 5);
    assert!(state.entries.contains_key(&full_batch));
    assert!(
        !state
            .entries
            .contains_key(&key(DatabaseBackend::Postgres, 1))
    );
    assert!(state.cached_text_bytes <= MAX_CACHED_TEMPLATE_TEXT_BYTES);
}

#[test]
fn manifest_discovery_templates_keep_versions_and_bind_order() {
    let cache = SqlTemplateCache::default();
    let sqlite_v3 = manifest_discovery_known_paths_template(&cache, DatabaseBackend::Sqlite, 3, 2)
        .expect("SQLite format-3 known paths");
    assert_eq!(
        sqlite_v3.as_ref(),
        "WITH incoming(relative_path) AS (VALUES (?), (?)) SELECT incoming.relative_path FROM incoming WHERE EXISTS (SELECT 1 FROM filesystem_entries entry WHERE entry.library_root_id = ? AND entry.relative_path = incoming.relative_path AND entry.last_seen_generation = ?)"
    );

    let postgres_legacy =
        manifest_discovery_known_paths_template(&cache, DatabaseBackend::Postgres, 2, 3)
            .expect("PostgreSQL legacy known paths");
    assert_eq!(
        postgres_legacy.as_ref(),
        "SELECT DISTINCT relative_path FROM scan_manifest_entries WHERE manifest_id = $1 AND library_root_id = $2 AND entry_kind = 'FILE' AND relative_path IN ($3, $4, $5)"
    );

    let postgres_v3 =
        manifest_discovery_known_paths_template(&cache, DatabaseBackend::Postgres, 3, 2)
            .expect("PostgreSQL format-3 known paths");
    assert!(postgres_v3.contains("VALUES ($1), ($2)"));
    assert!(postgres_v3.ends_with(
        "entry.library_root_id = $3 AND entry.relative_path = incoming.relative_path AND entry.last_seen_generation = $4)"
    ));
    assert!(!Arc::ptr_eq(&sqlite_v3, &postgres_v3));
}

#[test]
fn manifest_presence_templates_keep_exact_rows_and_postgres_numbering() {
    let cache = SqlTemplateCache::default();
    let sqlite_update = manifest_presence_update_template(&cache, DatabaseBackend::Sqlite, 2)
        .expect("SQLite presence update");
    assert!(sqlite_update.starts_with(
        "WITH incoming(filesystem_entry_id, relative_path, fingerprint, size, modified_at, device, inode) AS (VALUES (?, ?, ?, ?, ?, ?, ?), (?, ?, ?, ?, ?, ?, ?)), matching(filesystem_entry_id) AS ("
    ));
    assert!(sqlite_update.ends_with(
        "last_seen_generation = ?, last_seen_change_kind = NULL WHERE id IN (SELECT filesystem_entry_id FROM matching)"
    ));

    let postgres_update = manifest_presence_update_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL presence update");
    assert!(postgres_update.starts_with(
        "WITH incoming(filesystem_entry_id, relative_path, fingerprint, size, modified_at, device, inode) AS (VALUES ($1, $2, $3, $4, $5, $6, $7), ($8, $9, $10, $11, $12, $13, $14))"
    ));
    assert!(postgres_update.ends_with(
        "last_seen_generation = $15, last_seen_change_kind = NULL FROM incoming WHERE current.id = incoming.filesystem_entry_id AND current.library_root_id = $16 AND current.relative_path = incoming.relative_path AND current.fingerprint = incoming.fingerprint AND current.entry_kind = 'FILE' AND current.is_missing = 0"
    ));

    let readback = manifest_presence_readback_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL presence readback");
    assert_eq!(
        readback.as_ref(),
        "WITH incoming(filesystem_entry_id, relative_path, fingerprint) AS (VALUES ($1, $2, $3), ($4, $5, $6)) SELECT incoming.relative_path FROM incoming JOIN filesystem_entries entry ON entry.id = incoming.filesystem_entry_id AND entry.relative_path = incoming.relative_path WHERE entry.library_root_id = $7 AND entry.entry_kind = 'FILE' AND entry.is_missing = 0 AND entry.last_seen_generation = $8 AND entry.fingerprint = incoming.fingerprint"
    );

    let ledger = manifest_seen_paths_insert_template(&cache, DatabaseBackend::Sqlite, 2)
        .expect("SQLite seen-path insert");
    assert_eq!(
        ledger.as_ref(),
        "WITH incoming_seen_paths(relative_path) AS (VALUES (?), (?)) INSERT INTO scan_manifest_seen_paths (manifest_id, library_root_id, relative_path) SELECT ?, ?, incoming_seen_paths.relative_path FROM incoming_seen_paths WHERE TRUE ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING"
    );
    let postgres_ledger = manifest_seen_paths_insert_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL seen-path insert");
    assert!(postgres_ledger.starts_with(
        "WITH incoming_seen_paths(relative_path) AS (VALUES ($1), ($2)) INSERT INTO scan_manifest_seen_paths"
    ));
    assert!(postgres_ledger.contains("SELECT $3, $4, incoming_seen_paths.relative_path"));

    let repeated = manifest_presence_update_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("reused PostgreSQL presence template");
    assert!(Arc::ptr_eq(&postgres_update, &repeated));
}

#[test]
fn manifest_presence_templates_allow_backend_batch_bind_limits() {
    let cache = SqlTemplateCache::default();
    let postgres = manifest_presence_update_template(&cache, DatabaseBackend::Postgres, 5_000)
        .expect("PostgreSQL maximum presence batch");
    assert_eq!(postgres.matches('$').count(), 35_002);
    assert!(postgres.ends_with("current.is_missing = 0"));
    assert_eq!(
        manifest_presence_update_template(&cache, DatabaseBackend::Postgres, 5_001),
        Err(TemplateError::InvalidShape)
    );

    let sqlite = manifest_presence_update_template(&cache, DatabaseBackend::Sqlite, 2_900)
        .expect("SQLite maximum presence batch");
    assert_eq!(sqlite.matches('?').count(), 20_302);
    assert_eq!(
        manifest_presence_update_template(&cache, DatabaseBackend::Sqlite, 2_901),
        Err(TemplateError::InvalidShape)
    );
    assert_eq!(cache.entry_count(), 2);

    let tail_cache = SqlTemplateCache::default();
    for rows in [5_000, 1, 2, 3, 4, 5] {
        manifest_seen_paths_insert_template(&tail_cache, DatabaseBackend::Postgres, rows)
            .expect("bounded exact-row insert template");
    }
    assert_eq!(tail_cache.entry_count(), 5);
    let full_key = TemplateKey::new(
        TemplateFamily::ManifestSeenPathsInsert,
        DatabaseBackend::Postgres,
        TemplateVersion::V1,
        TemplateShape::ExactRows(5_000),
    )
    .expect("maximum exact-row key");
    let evicted_tail_key = TemplateKey::new(
        TemplateFamily::ManifestSeenPathsInsert,
        DatabaseBackend::Postgres,
        TemplateVersion::V1,
        TemplateShape::ExactRows(1),
    )
    .expect("first exact-row tail key");
    let state = tail_cache.state.lock().expect("exact-row cache state");
    assert!(state.entries.contains_key(&full_key));
    assert!(!state.entries.contains_key(&evicted_tail_key));
}

#[test]
fn manifest_directory_frontier_templates_preserve_sql_and_bind_order() {
    let cache = SqlTemplateCache::default();
    let sqlite_insert =
        manifest_directory_frontier_insert_template(&cache, DatabaseBackend::Sqlite, 2)
            .expect("SQLite directory insert template");
    assert_eq!(
        sqlite_insert.as_ref(),
        "INSERT INTO scan_manifest_directories (manifest_id, library_root_id, relative_path, state) VALUES (?, ?, ?, 'PENDING'), (?, ?, ?, 'PENDING') ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING"
    );

    let postgres_insert =
        manifest_directory_frontier_insert_template(&cache, DatabaseBackend::Postgres, 2)
            .expect("PostgreSQL directory insert template");
    assert!(postgres_insert.ends_with(
        "VALUES ($1, $2, $3, 'PENDING'), ($4, $5, $6, 'PENDING') ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING"
    ));

    let sqlite_complete =
        manifest_directory_frontier_complete_template(&cache, DatabaseBackend::Sqlite, 3)
            .expect("SQLite directory completion template");
    assert_eq!(
        sqlite_complete.as_ref(),
        "UPDATE scan_manifest_directories SET state = 'COMPLETE', error = NULL, updated_at = unixepoch() WHERE manifest_id = ? AND library_root_id = ? AND state <> 'COMPLETE' AND relative_path IN (?, ?, ?)"
    );

    let postgres_complete =
        manifest_directory_frontier_complete_template(&cache, DatabaseBackend::Postgres, 3)
            .expect("PostgreSQL directory completion template");
    assert!(postgres_complete.ends_with(
        "WHERE manifest_id = $1 AND library_root_id = $2 AND state <> 'COMPLETE' AND relative_path IN ($3, $4, $5)"
    ));
    assert!(Arc::ptr_eq(
        &postgres_complete,
        &manifest_directory_frontier_complete_template(&cache, DatabaseBackend::Postgres, 3,)
            .expect("reused PostgreSQL directory completion template")
    ));
    assert_eq!(cache.entry_count(), 4);
}

#[test]
fn manifest_directory_frontier_templates_enforce_exact_batch_bounds() {
    let cache = SqlTemplateCache::default();
    assert_eq!(
        manifest_directory_frontier_insert_template(&cache, DatabaseBackend::Sqlite, 1)
            .expect("SQLite single-directory insert")
            .as_ref(),
        "INSERT INTO scan_manifest_directories (manifest_id, library_root_id, relative_path, state) VALUES (?, ?, ?, 'PENDING') ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING"
    );
    assert_eq!(
        manifest_directory_frontier_complete_template(&cache, DatabaseBackend::Postgres, 1)
            .expect("PostgreSQL single-directory completion")
            .as_ref(),
        "UPDATE scan_manifest_directories SET state = 'COMPLETE', error = NULL, updated_at = unixepoch() WHERE manifest_id = $1 AND library_root_id = $2 AND state <> 'COMPLETE' AND relative_path IN ($3)"
    );
    let sqlite_insert =
        manifest_directory_frontier_insert_template(&cache, DatabaseBackend::Sqlite, 200)
            .expect("SQLite maximum directory insert batch");
    assert_eq!(sqlite_insert.matches('?').count(), 600);
    let postgres_complete =
        manifest_directory_frontier_complete_template(&cache, DatabaseBackend::Postgres, 200)
            .expect("PostgreSQL maximum directory completion batch");
    assert_eq!(postgres_complete.matches('$').count(), 202);
    assert!(postgres_complete.contains("relative_path IN ($3, $4, $5, $6, $7, $8"));
    assert!(postgres_complete.contains("$201, $202)"));

    for backend in [DatabaseBackend::Sqlite, DatabaseBackend::Postgres] {
        assert_eq!(
            manifest_directory_frontier_insert_template(&cache, backend, 0),
            Err(TemplateError::InvalidShape)
        );
        assert_eq!(
            manifest_directory_frontier_insert_template(&cache, backend, 201),
            Err(TemplateError::InvalidShape)
        );
        assert_eq!(
            manifest_directory_frontier_complete_template(&cache, backend, 0),
            Err(TemplateError::InvalidShape)
        );
        assert_eq!(
            manifest_directory_frontier_complete_template(&cache, backend, 201),
            Err(TemplateError::InvalidShape)
        );
    }
}

#[test]
fn manifest_delta_templates_preserve_sql_and_postgres_bind_order() {
    let cache = SqlTemplateCache::default();
    let verify = manifest_delta_verify_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL delta baseline verification");
    assert!(
        verify.starts_with(
            "WITH incoming (id, library_root_id, relative_path, observation_sequence,"
        )
    );
    assert!(
        verify.contains("VALUES ($1, $2, $3, $4, $5, $6, $7), ($8, $9, $10, $11, $12, $13, $14)")
    );
    assert!(verify.contains("stored.manifest_id = $15"));
    assert!(verify.ends_with("LIMIT 1"));
    assert_eq!(verify.matches('$').count(), 15);

    let insert = manifest_delta_insert_template(&cache, DatabaseBackend::Sqlite, 1)
        .expect("SQLite delta insert");
    assert!(insert.starts_with("INSERT INTO scan_manifest_deltas ("));
    assert!(insert.contains("VALUES (?, ?, ?, ?, ?, ?, ?, ?)"));
    assert!(insert.ends_with(
        "ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING\n                 RETURNING delta_kind"
    ));
    let postgres_insert = manifest_delta_insert_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL delta insert");
    assert!(postgres_insert.contains(
        "VALUES ($1, $2, $3, $4, $5, $6, $7, $8), ($9, $10, $11, $12, $13, $14, $15, $16)"
    ));
    assert!(postgres_insert.ends_with("RETURNING delta_kind"));
    assert_eq!(postgres_insert.matches('$').count(), 16);
    assert!(Arc::ptr_eq(
        &postgres_insert,
        &manifest_delta_insert_template(&cache, DatabaseBackend::Postgres, 2)
            .expect("reused PostgreSQL delta insert")
    ));

    let finalize = manifest_delta_finalize_template(&cache, DatabaseBackend::Postgres, 2)
        .expect("PostgreSQL delta finalizer");
    let finalize_compact = finalize.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        finalize_compact,
        "UPDATE scan_manifest_deltas SET state = CASE id WHEN $1 THEN $2 WHEN $3 THEN $4 ELSE state END, error = CASE id WHEN $5 THEN $6 WHEN $7 THEN $8 ELSE error END, attempt_count = attempt_count + 1, updated_at = unixepoch() WHERE manifest_id = $9 AND state = 'PENDING' AND id IN ($10, $11)"
    );
}

#[test]
fn manifest_delta_templates_enforce_exact_batch_and_tail_cache_bounds() {
    let cache = SqlTemplateCache::default();
    let verify = manifest_delta_verify_template(&cache, DatabaseBackend::Sqlite, 100)
        .expect("full SQLite delta verification batch");
    assert_eq!(verify.matches('?').count(), 701);
    let insert = manifest_delta_insert_template(&cache, DatabaseBackend::Sqlite, 100)
        .expect("full SQLite delta insert batch");
    assert_eq!(insert.matches('?').count(), 800);
    let finalize = manifest_delta_finalize_template(&cache, DatabaseBackend::Sqlite, 100)
        .expect("full SQLite delta finalizer batch");
    assert_eq!(finalize.matches('?').count(), 501);

    for backend in [DatabaseBackend::Sqlite, DatabaseBackend::Postgres] {
        assert_eq!(
            manifest_delta_verify_template(&cache, backend, 0),
            Err(TemplateError::InvalidShape)
        );
        assert_eq!(
            manifest_delta_insert_template(&cache, backend, 101),
            Err(TemplateError::InvalidShape)
        );
        assert_eq!(
            manifest_delta_finalize_template(&cache, backend, 101),
            Err(TemplateError::InvalidShape)
        );
    }

    let tail_cache = SqlTemplateCache::default();
    for rows in [100, 1, 2, 3, 4, 5] {
        manifest_delta_insert_template(&tail_cache, DatabaseBackend::Postgres, rows)
            .expect("bounded PostgreSQL delta insert shape");
    }
    assert_eq!(tail_cache.entry_count(), 5);
    let evicted_tail_key = TemplateKey::new(
        TemplateFamily::ManifestDeltaInsert,
        DatabaseBackend::Postgres,
        TemplateVersion::V1,
        TemplateShape::ExactRows(1),
    )
    .expect("first delta tail key");
    let full_key = TemplateKey::new(
        TemplateFamily::ManifestDeltaInsert,
        DatabaseBackend::Postgres,
        TemplateVersion::V1,
        TemplateShape::ExactRows(100),
    )
    .expect("full delta key");
    let state = tail_cache.state.lock().expect("delta cache state");
    assert!(!state.entries.contains_key(&evicted_tail_key));
    assert!(state.entries.contains_key(&full_key));
}

#[test]
fn poisoned_cache_falls_back_to_uncached_construction() {
    let cache = Arc::new(SqlTemplateCache::default());
    let poison_cache = Arc::clone(&cache);
    let _ = thread::spawn(move || {
        let _guard = poison_cache.state.lock().expect("fresh cache lock");
        panic!("poison test lock");
    })
    .join();

    let query_key = key(DatabaseBackend::Postgres, 1);
    let builds = AtomicUsize::new(0);
    for _ in 0..2 {
        cache
            .get_or_build(query_key, |builder| {
                builds.fetch_add(1, Ordering::Relaxed);
                builder.push_static("SELECT ");
                builder.push_bind()?;
                builder.push_static(", ");
                builder.push_bind()?;
                Ok(())
            })
            .expect("poisoned cache must remain usable");
    }
    assert_eq!(builds.load(Ordering::Relaxed), 2);
}
