use super::*;
use crate::config::Config;

async fn connect_test_database(
    temp_dir: &tempfile::TempDir,
) -> Result<Database, Box<dyn std::error::Error>> {
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    Ok(Database::connect(&config).await?)
}

#[tokio::test]
async fn restoring_lower_person_id_after_higher_allocation_keeps_sequence_monotonic()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = connect_test_database(&temp_dir).await?;

    let restored_high = database
        .restore_canonical_person("lux-000010", "高位演员", &[("tmdb", "high-10")])
        .await?;
    assert_eq!(restored_high.id, "lux-000010");

    let allocated_high = database
        .resolve_or_create_canonical_person(
            "连续演员甲",
            "tmdb",
            "seq-11",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await?;
    assert_eq!(allocated_high.id, "lux-000011");

    database
        .attach_canonical_person_identity(
            &allocated_high.id,
            "douban",
            "seq-11-split",
            "MANUAL_LINK",
            Some(1.0),
            r#"{"source":"douban"}"#,
        )
        .await?;

    let restored_low = database
        .restore_canonical_person("lux-000003", "低位演员", &[("tmdb", "low-3")])
        .await?;
    assert_eq!(restored_low.id, "lux-000003");

    let created_after_low_restore = database
        .resolve_or_create_canonical_person(
            "连续演员乙",
            "tmdb",
            "seq-12",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await?;
    assert_eq!(created_after_low_restore.id, "lux-000012");

    let split_after_low_restore = database
        .split_canonical_person_identity(
            &allocated_high.id,
            "douban",
            "seq-11-split",
            "拆分演员",
            r#"{"reason":"manual split"}"#,
        )
        .await?;
    assert_eq!(split_after_low_restore.id, "lux-000013");

    let sequences: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM person_id_sequence ORDER BY id ASC")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(sequences, vec![3, 10, 11, 12, 13]);
    Ok(())
}

#[tokio::test]
async fn allocating_and_splitting_after_restoring_higher_person_id_skips_occupied_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = connect_test_database(&temp_dir).await?;

    let seed = database
        .resolve_or_create_canonical_person(
            "初始演员",
            "tmdb",
            "seed-1",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await?;
    assert_eq!(seed.id, "lux-000001");
    database
        .attach_canonical_person_identity(
            &seed.id,
            "imdb",
            "nm-seed-split",
            "MANUAL_LINK",
            Some(1.0),
            r#"{"source":"imdb"}"#,
        )
        .await?;

    let restored_high = database
        .restore_canonical_person("lux-000025", "跳号演员", &[("tmdb", "jump-25")])
        .await?;
    assert_eq!(restored_high.id, "lux-000025");

    // Pre-occupy lux-000026 in `people` without a sequence row to verify allocation skips it.
    sqlx::query(
        "INSERT INTO people (
            id, display_name, directory_name, normalized_name, status, created_at, updated_at
         ) VALUES ('lux-000026', '占位演员', '占位演员', '占位演员', 'ACTIVE', 1, 1)",
    )
    .execute(database.pool())
    .await?;

    let allocated = database
        .resolve_or_create_canonical_person(
            "新演员",
            "tmdb",
            "after-jump",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await?;
    assert_eq!(allocated.id, "lux-000027");

    let split = database
        .split_canonical_person_identity(
            &seed.id,
            "imdb",
            "nm-seed-split",
            "拆分新演员",
            r#"{"reason":"manual split"}"#,
        )
        .await?;
    assert_eq!(split.id, "lux-000028");
    Ok(())
}

#[test]
fn postgres_sequence_sql_is_monotonic_and_uses_non_aborting_conflict_clause() {
    assert_eq!(
        ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
            .matches("pg_sequence_last_value")
            .count(),
        1
    );
    assert!(ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL.contains("GREATEST"));
    assert!(
        ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
            .contains("pg_get_serial_sequence('person_id_sequence', 'id')")
    );
    assert!(
        ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
            .contains("THEN setval(state.name::regclass, state.target, true)")
    );
    assert!(!ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL.contains(
        "setval(\n                        pg_get_serial_sequence('person_id_sequence', 'id')"
    ));

    let rewritten = super::adapt_postgres_sql_uncached(ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL);
    assert!(rewritten.as_str().contains("GREATEST($1,"));
    assert!(!rewritten.as_str().contains('?'));

    assert!(ALLOCATE_PERSON_ID_POSTGRES_SQL.contains("ON CONFLICT(id) DO NOTHING RETURNING id"));
    assert!(
        ALLOCATE_PERSON_ID_POSTGRES_SQL.contains("INSERT INTO person_id_sequence DEFAULT VALUES")
    );
    assert!(PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL.contains("pg_advisory_xact_lock("));
    assert_eq!(
        super::adapt_postgres_sql_uncached(PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL).as_str(),
        PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL
    );
}

#[tokio::test]
async fn choose_preferred_canonical_person_is_read_only_without_write_tx_or_outbox_signal()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = connect_test_database(&temp_dir).await?;

    let imdb_person = database
        .resolve_or_create_canonical_person(
            "测试演员甲",
            "imdb",
            "nm-choose-1",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"imdb"}"#,
        )
        .await?;
    let tmdb_person = database
        .resolve_or_create_canonical_person(
            "测试演员甲",
            "tmdb",
            "tmdb-choose-1",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await?;

    let signals = database.outbox_signals();
    let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
    let _ =
        tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex()).await;
    let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;

    database.reset_metadata_write_transaction_count();

    let catalog = signals.notified_catalog_items();
    tokio::pin!(catalog);
    catalog.as_mut().enable();
    let search = signals.notified_search_reindex();
    tokio::pin!(search);
    search.as_mut().enable();
    let collections = signals.notified_collections();
    tokio::pin!(collections);
    collections.as_mut().enable();

    let preferred = database
        .choose_preferred_canonical_person(&[imdb_person.id.clone(), tmdb_person.id.clone()])
        .await?;
    assert_eq!(preferred, tmdb_person.id);
    assert_eq!(
        database.metadata_write_transaction_count(),
        0,
        "choose_preferred_canonical_person is read-only and must not open a metadata write transaction"
    );

    let single = database
        .choose_preferred_canonical_person(std::slice::from_ref(&imdb_person.id))
        .await?;
    assert_eq!(single, imdb_person.id);
    assert_eq!(database.metadata_write_transaction_count(), 0);

    tokio::select! {
        _ = catalog => panic!("choose_preferred_canonical_person must not wake the catalog consumer"),
        _ = search => panic!("choose_preferred_canonical_person must not wake the search consumer"),
        _ = collections => panic!("choose_preferred_canonical_person must not wake the collection consumer"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    Ok(())
}
