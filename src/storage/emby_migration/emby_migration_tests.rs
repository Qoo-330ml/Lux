// Only the `EXPLAIN QUERY PLAN` assertion in this test module still reads a row by index;
// every production query decodes through a named `FromRow` struct instead.
use super::*;
use crate::storage::{Database, test_database};
use sqlx::Row;
use uuid::Uuid;

#[tokio::test]
async fn unchanged_user_binding_does_not_refresh_its_timestamp()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let binding = StoredEmbyMigrationUserBinding {
        lux_user_id: "lux-user".to_owned(),
        source_base_url: "https://emby.example.test/".to_owned(),
        secret_ref: Some("emby-migration/test.json".to_owned()),
        emby_user_id: "emby-user".to_owned(),
        emby_username: "Alice".to_owned(),
        password_pending: true,
    };
    database
        .insert_initial_user("lux-user", "migration-user", "Migration User", "hash")
        .await?;
    database
        .upsert_emby_migration_user_binding(&binding)
        .await?;
    sqlx::query(
        "UPDATE emby_migration_user_bindings
         SET updated_at = 123 WHERE lux_user_id = ?",
    )
    .bind(&binding.lux_user_id)
    .execute(database.pool())
    .await?;

    database
        .upsert_emby_migration_user_binding(&binding)
        .await?;

    let updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at FROM emby_migration_user_bindings WHERE lux_user_id = ?",
    )
    .bind(&binding.lux_user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(updated_at, 123);
    Ok(())
}

async fn insert_test_user_and_item(
    database: &Database,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let user_id = Uuid::now_v7().to_string();
    let item_id = Uuid::now_v7().to_string();
    let library_id = Uuid::now_v7().to_string();
    database
        .insert_initial_user(&user_id, "migration-admin", "Migration Admin", "hash")
        .await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
        .bind(&library_id)
        .bind("Migration Test")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(&library_id)
    .bind("Migration Item")
    .bind("migration item")
    .execute(database.pool())
    .await?;
    Ok((user_id, item_id))
}

#[tokio::test]
async fn migration_provider_index_backfills_and_resolves_only_page_candidates()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (_user_id, item_id) = insert_test_user_and_item(&database).await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"tmdb":"42"}"#)
        .bind(&item_id)
        .execute(database.pool())
        .await?;

    let indexed: (String, String, String) = sqlx::query_as(
        "SELECT media_item_id, provider, provider_id
         FROM media_item_provider_ids WHERE media_item_id = ?",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        indexed,
        (item_id.clone(), "tmdb".to_owned(), "42".to_owned())
    );

    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "Migration Item".to_owned(),
            title_pattern: "%migration%item%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
        }])
        .await?;
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, item_id);
    Ok(())
}

#[tokio::test]
async fn migration_provider_match_skips_title_fallback_query()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (_user_id, item_id) = insert_test_user_and_item(&database).await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"tmdb":"42"}"#)
        .bind(&item_id)
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "A title that cannot match".to_owned(),
            title_pattern: "%a%title%that%cannot%match%".to_owned(),
            production_year: Some(1999),
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
        }])
        .await?;

    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, item_id);
    assert_eq!(database.query_count(), 1);

    database.reset_query_count();
    let title_only = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "Migration Item".to_owned(),
            title_pattern: "%migration%item%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: Vec::new(),
        }])
        .await?;
    assert_eq!(title_only.len(), 1);
    assert_eq!(title_only[0].id, item_id);
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn migration_title_fallback_keeps_punctuation_tolerant_matching()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (_user_id, item_id) = insert_test_user_and_item(&database).await?;

    database.reset_query_count();
    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "Migration-Item".to_owned(),
            title_pattern: "%migration%item%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: Vec::new(),
        }])
        .await?;

    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, item_id);
    assert_eq!(database.query_count(), 2);
    Ok(())
}

#[tokio::test]
async fn migration_title_fallback_keeps_episode_candidates_with_exact_variant()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let library_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'SERIES')")
        .bind(&library_id)
        .bind("Migration episode test")
        .execute(database.pool())
        .await?;
    for (title, season_number, episode_number) in [
        ("Pilot Episode", 2_i64, 1_i64),
        ("Pilot-Episode", 1_i64, 1_i64),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                season_number, episode_number, identification_status
             ) VALUES (?, ?, 'EPISODE', ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .bind(season_number)
        .bind(episode_number)
        .execute(database.pool())
        .await?;
    }

    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "EPISODE".to_owned(),
            title: "Pilot Episode".to_owned(),
            title_pattern: "%pilot%episode%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: Some(1),
            episode_number: Some(1),
            provider_ids: Vec::new(),
        }])
        .await?;

    assert_eq!(identities.len(), 2);
    Ok(())
}

#[tokio::test]
async fn migration_title_lookup_prefers_exact_title_over_punctuation_variant()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let library_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'SERIES')")
        .bind(&library_id)
        .bind("Migration punctuation conflict")
        .execute(database.pool())
        .await?;
    let exact_item_id = Uuid::now_v7().to_string();
    for (index, title) in ["Pilot Episode", "Pilot-Episode"].into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                season_number, episode_number, identification_status
             ) VALUES (?, ?, 'EPISODE', ?, ?, 1, 1, 'LOCAL_CONFIRMED')",
        )
        .bind(if index == 0 {
            exact_item_id.clone()
        } else {
            Uuid::now_v7().to_string()
        })
        .bind(&library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await?;
    }

    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "EPISODE".to_owned(),
            title: "Pilot Episode".to_owned(),
            title_pattern: "%pilot%episode%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: Some(1),
            episode_number: Some(1),
            provider_ids: Vec::new(),
        }])
        .await?;

    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, exact_item_id);
    Ok(())
}

#[tokio::test]
async fn migration_title_index_is_created_for_existing_databases()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM sqlite_master
             WHERE type = 'index' AND name = 'idx_media_items_migration_title'
         )",
    )
    .fetch_one(database.pool())
    .await?;

    assert_eq!(exists, 1);
    Ok(())
}

#[tokio::test]
async fn migration_title_lookup_uses_the_title_index() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let details = sqlx::query(
        "EXPLAIN QUERY PLAN
         SELECT id FROM media_items
         WHERE item_type = 'MOVIE'
           AND sort_title = 'migration item'
           AND removed_at IS NULL
           AND (production_year IS NULL OR production_year = 2024)",
    )
    .fetch_all(database.pool())
    .await?
    .into_iter()
    .filter_map(|row| row.try_get::<String, _>(3).ok())
    .collect::<Vec<_>>();

    assert!(
        details
            .iter()
            .any(|detail| detail.contains("idx_media_items_migration_title"))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "run manually to compare indexed and fuzzy title candidate lookups"]
async fn migration_title_lookup_benchmark_records_index_effect()
-> Result<(), Box<dyn std::error::Error>> {
    const ITEM_COUNT: usize = 50_000;
    let (_temp_dir, database) = test_database().await?;
    let library_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
        .bind(&library_id)
        .bind("Migration benchmark")
        .execute(database.pool())
        .await?;
    let mut transaction = database.pool().begin().await?;
    for index in 0..ITEM_COUNT {
        let title = format!("Benchmark {index}");
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, production_year,
                identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, 2024, 'LOCAL_CONFIRMED')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&library_id)
        .bind(&title)
        .bind(title.to_lowercase())
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;

    for (title, title_pattern) in [
        ("Benchmark 25000", "%benchmark%25000%"),
        ("Benchmark-25000", "%benchmark%25000%"),
    ] {
        database.reset_query_count();
        let started = std::time::Instant::now();
        let identities = database
            .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
                item_type: "MOVIE".to_owned(),
                title: title.to_owned(),
                title_pattern: title_pattern.to_owned(),
                production_year: Some(2024),
                series_id: None,
                season_number: None,
                episode_number: None,
                provider_ids: Vec::new(),
            }])
            .await?;
        println!(
            "{{\"title\":\"{title}\",\"items\":{},\"queries\":{},\"elapsedMs\":{}}}",
            identities.len(),
            database.query_count(),
            started.elapsed().as_millis()
        );
    }
    Ok(())
}

#[tokio::test]
async fn migration_provider_lookup_with_empty_title_skips_wildcard_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    database.reset_query_count();

    let identities = database
        .list_migration_media_identity_candidates(&[MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "!!!".to_owned(),
            title_pattern: "%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: vec![("tmdb".to_owned(), "missing".to_owned())],
        }])
        .await?;

    assert!(identities.is_empty());
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn migration_user_links_are_upserted_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    let links = (0..205)
        .map(|index| StoredEmbyMigrationUserLink {
            job_id: job_id.clone(),
            emby_user_id: format!("emby-{index}"),
            emby_username: format!("User {index}"),
            lux_user_id: Some(user_id.clone()),
            status: "LINKED".to_owned(),
            error: None,
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    database
        .upsert_emby_migration_user_links_batch(&links)
        .await?;

    assert_eq!(database.query_count(), 3);
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM emby_migration_user_links WHERE job_id = ?")
            .bind(&job_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(count, 205);
    Ok(())
}

#[tokio::test]
async fn migration_user_bindings_are_upserted_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let mut bindings = Vec::with_capacity(205);
    for index in 0..205 {
        let lux_user_id = Uuid::now_v7().to_string();
        database
            .insert_user(
                &lux_user_id,
                &format!("migration-{index}"),
                &format!("Migration {index}"),
                "hash",
                false,
                true,
            )
            .await?;
        bindings.push(StoredEmbyMigrationUserBinding {
            lux_user_id,
            source_base_url: "https://emby.example.test/".to_owned(),
            secret_ref: Some("emby-migration/test.json".to_owned()),
            emby_user_id: format!("emby-{index}"),
            emby_username: format!("User {index}"),
            password_pending: index % 2 == 0,
        });
    }
    let unchanged_lux_user_id = bindings[0].lux_user_id.clone();

    database.reset_query_count();
    database
        .upsert_emby_migration_user_bindings_batch(&bindings)
        .await?;

    assert_eq!(database.query_count(), 3);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM emby_migration_user_bindings WHERE source_base_url = ?",
    )
    .bind("https://emby.example.test/")
    .fetch_one(database.pool())
    .await?;
    assert_eq!(count, 205);

    sqlx::query("UPDATE emby_migration_user_bindings SET updated_at = 123 WHERE lux_user_id = ?")
        .bind(&unchanged_lux_user_id)
        .execute(database.pool())
        .await?;
    database
        .upsert_emby_migration_user_bindings_batch(&bindings)
        .await?;
    let updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at FROM emby_migration_user_bindings WHERE lux_user_id = ?",
    )
    .bind(unchanged_lux_user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(updated_at, 123);
    Ok(())
}

#[tokio::test]
async fn migration_person_candidates_are_scoped_to_page_keys()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let provider_person = Uuid::now_v7().to_string();
    let name_person = Uuid::now_v7().to_string();
    for (id, name) in [(&provider_person, "Actor A"), (&name_person, "Actor B")] {
        sqlx::query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, 'ACTIVE', unixepoch(), unixepoch())",
        )
        .bind(id)
        .bind(name)
        .bind(name)
        .bind(name.to_lowercase().replace(' ', ""))
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO person_identities (
            person_id, provider, provider_id, match_method, confidence, evidence_json,
            created_at, updated_at
         ) VALUES (?, 'tmdb', '42', 'TEST', 100, '{}', unixepoch(), unixepoch())",
    )
    .bind(&provider_person)
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    let identities = database
        .list_migration_person_identity_candidates(&[
            MigrationPersonIdentityLookup {
                normalized_name: "actora".to_owned(),
                provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
            },
            MigrationPersonIdentityLookup {
                normalized_name: "actorb".to_owned(),
                provider_ids: Vec::new(),
            },
        ])
        .await?;

    assert!(database.query_count() <= 3);
    assert_eq!(identities.len(), 2);
    assert!(
        identities
            .iter()
            .any(|identity| identity.id == provider_person)
    );
    assert!(identities.iter().any(|identity| identity.id == name_person));
    Ok(())
}

#[tokio::test]
async fn migration_person_candidates_skip_name_lookup_when_provider_resolves()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let person_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO people (
            id, display_name, directory_name, normalized_name, status, created_at, updated_at
         ) VALUES (?, ?, ?, ?, 'ACTIVE', unixepoch(), unixepoch())",
    )
    .bind(&person_id)
    .bind("Actor A")
    .bind("Actor A")
    .bind("actora")
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO person_identities (
            person_id, provider, provider_id, match_method, confidence, evidence_json,
            created_at, updated_at
         ) VALUES (?, 'tmdb', '42', 'TEST', 100, '{}', unixepoch(), unixepoch())",
    )
    .bind(&person_id)
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    let identities = database
        .list_migration_person_identity_candidates(&[MigrationPersonIdentityLookup {
            normalized_name: "actora".to_owned(),
            provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
        }])
        .await?;

    assert_eq!(identities.len(), 1);
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn migration_provider_candidates_respect_selected_library_filter()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (_user_id, allowed_item_id) = insert_test_user_and_item(&database).await?;
    let allowed_library_id: String =
        sqlx::query_scalar("SELECT library_id FROM media_items WHERE id = ?")
            .bind(&allowed_item_id)
            .fetch_one(database.pool())
            .await?;
    let excluded_library_id = "migration-excluded-library";
    let excluded_item_id = "migration-excluded-item";
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
        .bind(excluded_library_id)
        .bind("Excluded migration library")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind(excluded_item_id)
    .bind(excluded_library_id)
    .bind("Migration Item")
    .bind("migration item")
    .execute(database.pool())
    .await?;
    for item_id in [&allowed_item_id, excluded_item_id] {
        sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
            .bind(r#"{"tmdb":"42"}"#)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }

    let identities = database
        .list_migration_media_identity_candidates_filtered(
            &[MigrationMediaIdentityLookup {
                item_type: "MOVIE".to_owned(),
                title: "Migration Item".to_owned(),
                title_pattern: "%migration%item%".to_owned(),
                production_year: None,
                series_id: None,
                season_number: None,
                episode_number: None,
                provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
            }],
            Some(std::slice::from_ref(&allowed_library_id)),
        )
        .await?;

    assert_eq!(
        identities.iter().map(|item| &item.id).collect::<Vec<_>>(),
        vec![&allowed_item_id]
    );
    Ok(())
}

#[tokio::test]
async fn imported_state_and_history_are_idempotent() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;

    database
        .upsert_imported_user_item_state(&NewImportedUserItemState {
            user_id: &user_id,
            item_id: &item_id,
            position_ticks: 120,
            is_played: true,
            is_favorite: true,
            play_count: 3,
            last_played_at: Some(200),
        })
        .await?;
    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("imported state should be stored");
    assert_eq!(state.position_ticks, 120);
    assert!(state.is_played);
    assert!(state.is_favorite);
    assert_eq!(state.play_count, 3);
    assert_eq!(state.last_played_at, Some(200));

    let event = StoredPlaybackHistoryEvent {
        id: Uuid::now_v7().to_string(),
        user_id: user_id.clone(),
        item_id: item_id.clone(),
        event_type: "PLAY_PROGRESS".to_owned(),
        position_ticks: 120,
        duration_ticks: Some(1_000),
        occurred_at: 200,
        source: "emby:test-server".to_owned(),
        source_event_key: "event-1".to_owned(),
    };
    assert!(database.insert_playback_history_event(&event).await?);
    assert!(!database.insert_playback_history_event(&event).await?);

    let event_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playback_history_events")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(event_count, 1);
    Ok(())
}

#[tokio::test]
async fn imported_state_merge_is_atomic_and_preserves_merge_semantics()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    database
        .upsert_imported_user_item_state(&NewImportedUserItemState {
            user_id: &user_id,
            item_id: &item_id,
            position_ticks: 120,
            is_played: true,
            is_favorite: false,
            play_count: 3,
            last_played_at: Some(200),
        })
        .await?;

    database.reset_query_count();
    database
        .merge_imported_user_item_state(
            &NewImportedUserItemState {
                user_id: &user_id,
                item_id: &item_id,
                position_ticks: 80,
                is_played: false,
                is_favorite: true,
                play_count: 5,
                last_played_at: Some(300),
            },
            "MERGE",
        )
        .await?;
    assert_eq!(database.query_count(), 1);

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("merged state should be stored");
    assert_eq!(state.position_ticks, 80);
    assert!(state.is_played);
    assert!(state.is_favorite);
    assert_eq!(state.play_count, 5);
    assert_eq!(state.last_played_at, Some(300));
    assert_eq!(state.version, 1);
    Ok(())
}

#[tokio::test]
async fn batch_state_overwrite_clears_last_played_at() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    database
        .upsert_imported_user_item_state(&NewImportedUserItemState {
            user_id: &user_id,
            item_id: &item_id,
            position_ticks: 120,
            is_played: true,
            is_favorite: false,
            play_count: 3,
            last_played_at: Some(200),
        })
        .await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "OVERWRITE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "OVERWRITE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[],
            states: &[EmbyMigrationUserItemStateBatch {
                user_id: user_id.clone(),
                item_id: item_id.clone(),
                position_ticks: 120,
                is_played: true,
                is_favorite: false,
                play_count: 3,
                last_played_at: None,
            }],
            import_records: &[],
            handled_items: &[],
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: "{}",
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("overwritten batch state should remain present");
    assert_eq!(state.last_played_at, None);
    assert_eq!(state.version, 1);
    Ok(())
}

#[tokio::test]
async fn batch_favorite_only_overwrite_preserves_unselected_state_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    database
        .upsert_imported_user_item_state(&NewImportedUserItemState {
            user_id: &user_id,
            item_id: &item_id,
            position_ticks: 120,
            is_played: true,
            is_favorite: false,
            play_count: 3,
            last_played_at: Some(200),
        })
        .await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "OVERWRITE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"itemStateFilters":["FAVORITE"],"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "OVERWRITE",
            state_fields: EmbyMigrationUserItemStateFields::favorite_only(),
            item_matches: &[],
            states: &[EmbyMigrationUserItemStateBatch {
                user_id: user_id.clone(),
                item_id: item_id.clone(),
                position_ticks: 0,
                is_played: false,
                is_favorite: true,
                play_count: 0,
                last_played_at: None,
            }],
            import_records: &[],
            handled_items: &[],
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: "{}",
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("favorite migration should retain the existing state");
    assert_eq!(state.position_ticks, 120);
    assert!(state.is_played);
    assert!(state.is_favorite);
    assert_eq!(state.play_count, 3);
    assert_eq!(state.last_played_at, Some(200));
    assert_eq!(state.version, 1);
    Ok(())
}

#[tokio::test]
async fn batch_migration_reports_update_null_identity_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    let person_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO people (id, display_name, directory_name, normalized_name, status, created_at, updated_at) VALUES (?, ?, ?, ?, 'ACTIVE', unixepoch(), unixepoch())")
        .bind(&person_id)
        .bind("演员甲")
        .bind("演员甲")
        .bind("演员甲")
        .execute(database.pool())
        .await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"personFavorites":true}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    let progress = || EmbyMigrationJobProgress {
        id: &job_id,
        cursor_json: "{}",
        processed_count: 1,
        total_count: 1,
        matched_count: 1,
        skipped_count: 0,
        failed_count: 0,
    };
    let initial_match = EmbyMigrationItemMatchBatch {
        emby_item_id: "emby-item".to_owned(),
        emby_item_type: "Movie".to_owned(),
        lux_item_id: None,
        match_method: "TMDB_ID".to_owned(),
        confidence: None,
        status: "MATCHED".to_owned(),
        detail_json: "{}".to_owned(),
    };
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: std::slice::from_ref(&initial_match),
            states: &[],
            import_records: &[],
            handled_items: &[],
            progress: progress(),
        })
        .await?;
    let updated_match = EmbyMigrationItemMatchBatch {
        lux_item_id: Some(item_id.clone()),
        confidence: Some(95),
        ..initial_match
    };
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[updated_match],
            states: &[],
            import_records: &[],
            handled_items: &[],
            progress: progress(),
        })
        .await?;
    let item_matches = database
        .list_emby_migration_item_matches(&job_id, 0, 10)
        .await?;
    assert_eq!(
        item_matches[0].lux_item_id.as_deref(),
        Some(item_id.as_str())
    );
    assert_eq!(item_matches[0].confidence, Some(95));

    let initial_import = EmbyMigrationImportRecordBatch {
        emby_user_id: "emby-user".to_owned(),
        emby_item_id: "emby-item".to_owned(),
        lux_user_id: user_id.clone(),
        lux_item_id: item_id.clone(),
        state_hash: "hash".to_owned(),
        status: "IMPORTED".to_owned(),
        error: None,
    };
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[],
            states: &[],
            import_records: std::slice::from_ref(&initial_import),
            handled_items: &[],
            progress: progress(),
        })
        .await?;
    let updated_import = EmbyMigrationImportRecordBatch {
        error: Some("retry".to_owned()),
        ..initial_import
    };
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[],
            states: &[],
            import_records: &[updated_import],
            handled_items: &[],
            progress: progress(),
        })
        .await?;
    let import_records = database
        .list_emby_migration_import_records(&job_id, 0, 10)
        .await?;
    assert_eq!(import_records[0].error.as_deref(), Some("retry"));

    let initial_favorite = EmbyMigrationPersonFavoriteBatch {
        emby_user_id: "emby-user".to_owned(),
        emby_person_id: "emby-person".to_owned(),
        emby_person_name: "演员甲".to_owned(),
        lux_user_id: None,
        lux_person_id: None,
        provider_ids_json: "{}".to_owned(),
        match_method: "NAME".to_owned(),
        confidence: None,
        status: "MATCHED".to_owned(),
        state_hash: "hash".to_owned(),
        detail_json: "{}".to_owned(),
        error: None,
    };
    database
        .commit_emby_migration_person_page(
            &job_id,
            std::slice::from_ref(&initial_favorite),
            &[],
            &progress(),
        )
        .await?;
    let updated_favorite = EmbyMigrationPersonFavoriteBatch {
        lux_user_id: Some(user_id.clone()),
        lux_person_id: Some(person_id.clone()),
        confidence: Some(90),
        ..initial_favorite
    };
    database
        .commit_emby_migration_person_page(&job_id, &[updated_favorite], &[], &progress())
        .await?;
    let person_favorites = database
        .list_emby_migration_person_favorites(&job_id, 0, 10)
        .await?;
    assert_eq!(person_favorites[0].lux_user_id, Some(user_id));
    assert_eq!(
        person_favorites[0].lux_person_id.as_deref(),
        Some(person_id.as_str())
    );
    assert_eq!(person_favorites[0].confidence, Some(90));
    Ok(())
}

#[tokio::test]
async fn overwrite_imported_state_clears_last_played_at() -> Result<(), Box<dyn std::error::Error>>
{
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    database
        .upsert_imported_user_item_state(&NewImportedUserItemState {
            user_id: &user_id,
            item_id: &item_id,
            position_ticks: 120,
            is_played: true,
            is_favorite: false,
            play_count: 3,
            last_played_at: Some(200),
        })
        .await?;

    database
        .merge_imported_user_item_state(
            &NewImportedUserItemState {
                user_id: &user_id,
                item_id: &item_id,
                position_ticks: 120,
                is_played: true,
                is_favorite: false,
                play_count: 3,
                last_played_at: None,
            },
            "OVERWRITE",
        )
        .await?;

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("overwritten state should remain present");
    assert_eq!(state.position_ticks, 120);
    assert!(state.is_played);
    assert_eq!(state.play_count, 3);
    assert_eq!(state.last_played_at, None);
    assert_eq!(state.version, 1);
    Ok(())
}

#[tokio::test]
async fn migration_item_page_commits_batch_and_progress_in_one_transaction()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true,"libraryAccess":true,"itemState":true,"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    database.reset_query_count();
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[EmbyMigrationItemMatchBatch {
                emby_item_id: "emby-item".to_owned(),
                emby_item_type: "Movie".to_owned(),
                lux_item_id: Some(item_id.clone()),
                match_method: "TMDB_ID".to_owned(),
                confidence: Some(100),
                status: "MATCHED".to_owned(),
                detail_json: "{}".to_owned(),
            }],
            states: &[EmbyMigrationUserItemStateBatch {
                user_id: user_id.clone(),
                item_id: item_id.clone(),
                position_ticks: 120,
                is_played: true,
                is_favorite: true,
                play_count: 2,
                last_played_at: Some(200),
            }],
            import_records: &[EmbyMigrationImportRecordBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
                lux_user_id: user_id.clone(),
                lux_item_id: item_id.clone(),
                state_hash: "hash".to_owned(),
                status: "IMPORTED".to_owned(),
                error: None,
            }],
            handled_items: &[EmbyMigrationHandledItemBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
            }],
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: r#"{"kind":"USER_STATE","userId":"emby-user","stateFilter":"PLAYED","startIndex":500}"#,
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;
    assert_eq!(database.query_count(), 5);

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("state should be committed");
    assert_eq!(state.position_ticks, 120);
    assert_eq!(state.version, 0);
    sqlx::query("CREATE TABLE migration_state_update_counts (count INTEGER NOT NULL)")
        .execute(database.pool())
        .await?;
    sqlx::query("INSERT INTO migration_state_update_counts (count) VALUES (0)")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "CREATE TRIGGER count_repeated_migration_state_updates
         AFTER UPDATE ON user_item_state
         BEGIN
             UPDATE migration_state_update_counts SET count = count + 1;
         END",
    )
    .execute(database.pool())
    .await?;
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[EmbyMigrationItemMatchBatch {
                emby_item_id: "emby-item".to_owned(),
                emby_item_type: "Movie".to_owned(),
                lux_item_id: Some(item_id.clone()),
                match_method: "TMDB_ID".to_owned(),
                confidence: Some(100),
                status: "MATCHED".to_owned(),
                detail_json: "{}".to_owned(),
            }],
            states: &[EmbyMigrationUserItemStateBatch {
                user_id: user_id.clone(),
                item_id: item_id.clone(),
                position_ticks: 120,
                is_played: true,
                is_favorite: true,
                play_count: 2,
                last_played_at: Some(200),
            }],
            import_records: &[EmbyMigrationImportRecordBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
                lux_user_id: user_id.clone(),
                lux_item_id: item_id.clone(),
                state_hash: "hash".to_owned(),
                status: "IMPORTED".to_owned(),
                error: None,
            }],
            handled_items: &[EmbyMigrationHandledItemBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
            }],
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: r#"{"kind":"USER_STATE","userId":"emby-user","stateFilter":"FAVORITE","startIndex":0}"#,
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;
    let unchanged = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("state should remain present");
    assert_eq!(unchanged.version, 0);
    let repeated_state_updates: i64 =
        sqlx::query_scalar("SELECT count FROM migration_state_update_counts")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(repeated_state_updates, 0);
    let imported_libraries = database
        .list_emby_migration_imported_library_ids(&job_id, "emby-user")
        .await?;
    assert_eq!(imported_libraries.len(), 1);
    let handled = database
        .list_emby_migration_handled_item_ids(
            &job_id,
            "emby-user",
            &["emby-item".to_owned(), "unhandled-item".to_owned()],
        )
        .await?;
    assert_eq!(handled, vec!["emby-item".to_owned()]);
    let job = database
        .find_emby_migration_job(&job_id)
        .await?
        .expect("job should be committed");
    assert_eq!(
        job.cursor_json,
        r#"{"kind":"USER_STATE","userId":"emby-user","stateFilter":"FAVORITE","startIndex":0}"#
    );
    Ok(())
}

#[tokio::test]
async fn migration_person_page_batches_favorites_and_user_state()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let person_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO people (id, display_name, directory_name, normalized_name, status, created_at, updated_at) VALUES (?, ?, ?, ?, 'ACTIVE', unixepoch(), unixepoch())")
        .bind(&person_id)
        .bind("演员甲")
        .bind("演员甲")
        .bind("演员甲")
        .execute(database.pool())
        .await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true,"libraryAccess":true,"itemState":false,"personFavorites":true}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    database.reset_query_count();
    database
        .commit_emby_migration_person_page(
            &job_id,
            &[EmbyMigrationPersonFavoriteBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_person_id: "emby-person".to_owned(),
                emby_person_name: "演员甲".to_owned(),
                lux_user_id: Some(user_id.clone()),
                lux_person_id: Some(person_id.clone()),
                provider_ids_json: "{}".to_owned(),
                match_method: "NAME".to_owned(),
                confidence: Some(90),
                status: "IMPORTED".to_owned(),
                state_hash: "hash".to_owned(),
                detail_json: "{}".to_owned(),
                error: None,
            }],
            &[EmbyMigrationPersonFavoriteStateBatch {
                user_id: user_id.clone(),
                person_id: person_id.clone(),
            }],
            &EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: "{}",
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        )
        .await?;
    assert_eq!(database.query_count(), 3);
    let favorite: i64 = sqlx::query_scalar(
        "SELECT is_favorite FROM user_person_state WHERE user_id = ? AND person_id = ?",
    )
    .bind(&user_id)
    .bind(&person_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(favorite, 1);
    Ok(())
}

#[tokio::test]
async fn migration_item_page_merges_duplicate_target_states()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    sqlx::query("CREATE TABLE migration_state_update_counts (count INTEGER NOT NULL)")
        .execute(database.pool())
        .await?;
    sqlx::query("INSERT INTO migration_state_update_counts (count) VALUES (0)")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "CREATE TRIGGER count_duplicate_target_state_updates
         AFTER UPDATE ON user_item_state
         BEGIN
             UPDATE migration_state_update_counts SET count = count + 1;
         END",
    )
    .execute(database.pool())
    .await?;

    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[],
            states: &[
                EmbyMigrationUserItemStateBatch {
                    user_id: user_id.clone(),
                    item_id: item_id.clone(),
                    position_ticks: 100,
                    is_played: false,
                    is_favorite: true,
                    play_count: 2,
                    last_played_at: Some(100),
                },
                EmbyMigrationUserItemStateBatch {
                    user_id: user_id.clone(),
                    item_id: item_id.clone(),
                    position_ticks: 200,
                    is_played: true,
                    is_favorite: false,
                    play_count: 5,
                    last_played_at: Some(200),
                },
            ],
            import_records: &[],
            handled_items: &[],
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: "{}",
                processed_count: 2,
                total_count: 2,
                matched_count: 2,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;

    let state = database
        .find_user_item_state_for_migration(&user_id, &item_id)
        .await?
        .expect("merged duplicate state should be stored");
    assert_eq!(state.position_ticks, 200);
    assert!(state.is_played);
    assert!(state.is_favorite);
    assert_eq!(state.play_count, 5);
    assert_eq!(state.last_played_at, Some(200));
    let update_count: i64 = sqlx::query_scalar("SELECT count FROM migration_state_update_counts")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(update_count, 0);
    Ok(())
}

#[tokio::test]
async fn migration_person_page_deduplicates_duplicate_target_states()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let person_id = Uuid::now_v7().to_string();
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":false,"personFavorites":true}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    let state = EmbyMigrationPersonFavoriteStateBatch {
        user_id: user_id.clone(),
        person_id: person_id.clone(),
    };
    database
        .commit_emby_migration_person_page(
            &job_id,
            &[],
            &[state.clone(), state],
            &EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: "{}",
                processed_count: 2,
                total_count: 2,
                matched_count: 2,
                skipped_count: 0,
                failed_count: 0,
            },
        )
        .await?;

    let favorite: i64 = sqlx::query_scalar(
        "SELECT is_favorite FROM user_person_state WHERE user_id = ? AND person_id = ?",
    )
    .bind(&user_id)
    .bind(&person_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(favorite, 1);
    Ok(())
}

#[test]
fn duplicate_item_states_follow_the_selected_merge_policy() {
    let states = vec![
        EmbyMigrationUserItemStateBatch {
            user_id: "user".to_owned(),
            item_id: "item".to_owned(),
            position_ticks: 100,
            is_played: false,
            is_favorite: true,
            play_count: 2,
            last_played_at: Some(100),
        },
        EmbyMigrationUserItemStateBatch {
            user_id: "user".to_owned(),
            item_id: "item".to_owned(),
            position_ticks: 200,
            is_played: true,
            is_favorite: false,
            play_count: 5,
            last_played_at: Some(200),
        },
    ];

    let merged = deduplicate_emby_migration_user_item_states(
        &states,
        "MERGE",
        EmbyMigrationUserItemStateFields::all(),
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].position_ticks, 200);
    assert!(merged[0].is_played);
    assert!(merged[0].is_favorite);
    assert_eq!(merged[0].play_count, 5);
    assert_eq!(merged[0].last_played_at, Some(200));

    let overwritten = deduplicate_emby_migration_user_item_states(
        &states,
        "OVERWRITE",
        EmbyMigrationUserItemStateFields::all(),
    );
    assert_eq!(overwritten, vec![states[1].clone()]);

    let skipped = deduplicate_emby_migration_user_item_states(
        &states,
        "SKIP",
        EmbyMigrationUserItemStateFields::all(),
    );
    assert_eq!(skipped, vec![states[0].clone()]);
}

#[test]
fn duplicate_person_favorite_states_are_kept_once() {
    let states = vec![
        EmbyMigrationPersonFavoriteStateBatch {
            user_id: "user".to_owned(),
            person_id: "person".to_owned(),
        },
        EmbyMigrationPersonFavoriteStateBatch {
            user_id: "user".to_owned(),
            person_id: "person".to_owned(),
        },
    ];

    let deduplicated = deduplicate_emby_migration_person_favorite_states(&states);
    assert_eq!(deduplicated.len(), 1);
    assert_eq!(deduplicated[0].user_id, "user");
    assert_eq!(deduplicated[0].person_id, "person");
}

#[tokio::test]
async fn migration_item_page_rolls_back_when_progress_cannot_advance()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true,"libraryAccess":false,"itemState":true,"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    let result = database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &[EmbyMigrationItemMatchBatch {
                emby_item_id: "emby-item".to_owned(),
                emby_item_type: "Movie".to_owned(),
                lux_item_id: Some(item_id.clone()),
                match_method: "TMDB_ID".to_owned(),
                confidence: Some(100),
                status: "MATCHED".to_owned(),
                detail_json: "{}".to_owned(),
            }],
            states: &[EmbyMigrationUserItemStateBatch {
                user_id: user_id.clone(),
                item_id: item_id.clone(),
                position_ticks: 120,
                is_played: true,
                is_favorite: true,
                play_count: 1,
                last_played_at: Some(200),
            }],
            import_records: &[EmbyMigrationImportRecordBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
                lux_user_id: user_id.clone(),
                lux_item_id: item_id.clone(),
                state_hash: "hash".to_owned(),
                status: "IMPORTED".to_owned(),
                error: None,
            }],
            handled_items: &[EmbyMigrationHandledItemBatch {
                emby_user_id: "emby-user".to_owned(),
                emby_item_id: "emby-item".to_owned(),
            }],
            progress: EmbyMigrationJobProgress {
                id: "missing-job",
                cursor_json: "{}",
                processed_count: 1,
                total_count: 1,
                matched_count: 1,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await;
    assert!(matches!(result, Err(StorageError::Conflict(_))));
    assert!(
        database
            .find_user_item_state_for_migration(&user_id, &item_id)
            .await?
            .is_none()
    );
    let matches = database
        .list_emby_migration_item_matches(&job_id, 0, 10)
        .await?;
    assert!(matches.is_empty());
    let records = database
        .list_emby_migration_import_records(&job_id, 0, 10)
        .await?;
    assert!(records.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "run manually to record the Emby migration page-write benchmark"]
async fn migration_page_batch_benchmark_records_operation_counts()
-> Result<(), Box<dyn std::error::Error>> {
    const PAGE_SIZE: usize = 500;

    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Benchmark Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/benchmark",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"personFavorites":false}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
        .await?;

    let item_matches = (0..PAGE_SIZE)
        .map(|index| EmbyMigrationItemMatchBatch {
            emby_item_id: format!("emby-item-{index}"),
            emby_item_type: "Movie".to_owned(),
            lux_item_id: Some(item_id.clone()),
            match_method: "TMDB_ID".to_owned(),
            confidence: Some(100),
            status: "MATCHED".to_owned(),
            detail_json: "{}".to_owned(),
        })
        .collect::<Vec<_>>();
    let import_records = (0..PAGE_SIZE)
        .map(|index| EmbyMigrationImportRecordBatch {
            emby_user_id: "emby-user".to_owned(),
            emby_item_id: format!("emby-item-{index}"),
            lux_user_id: user_id.clone(),
            lux_item_id: item_id.clone(),
            state_hash: format!("hash-{index}"),
            status: "IMPORTED".to_owned(),
            error: None,
        })
        .collect::<Vec<_>>();
    let states = vec![EmbyMigrationUserItemStateBatch {
        user_id: user_id.clone(),
        item_id: item_id.clone(),
        position_ticks: 120,
        is_played: true,
        is_favorite: true,
        play_count: 1,
        last_played_at: Some(200),
    }];
    let handled_items = (0..PAGE_SIZE)
        .map(|index| EmbyMigrationHandledItemBatch {
            emby_user_id: "emby-user".to_owned(),
            emby_item_id: format!("emby-item-{index}"),
        })
        .collect::<Vec<_>>();

    let peak_rss_before = process_peak_rss_bytes();
    database.reset_query_count();
    let started = std::time::Instant::now();
    database
        .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
            job_id: &job_id,
            merge_policy: "MERGE",
            state_fields: EmbyMigrationUserItemStateFields::all(),
            item_matches: &item_matches,
            states: &states,
            import_records: &import_records,
            handled_items: &handled_items,
            progress: EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: r#"{"kind":"USER_STATE","userId":"emby-user","stateFilter":"PLAYED","startIndex":500}"#,
                processed_count: PAGE_SIZE as i64,
                total_count: PAGE_SIZE as i64,
                matched_count: PAGE_SIZE as i64,
                skipped_count: 0,
                failed_count: 0,
            },
        })
        .await?;
    let elapsed = started.elapsed();
    let report = serde_json::json!({
        "benchmark": "emby_migration_page_batch",
        "os": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "sourceRpcCalls": 1,
        "effectiveItems": PAGE_SIZE,
        "skippedItems": 0,
        "matchedItems": PAGE_SIZE,
        "databaseStatements": database.query_count(),
        "databaseTransactions": 1,
        "elapsedMs": elapsed.as_millis(),
        "itemsPerSecond": PAGE_SIZE as f64 / elapsed.as_secs_f64().max(0.001),
        "peakRssBytes": process_peak_rss_bytes().max(peak_rss_before),
        "peakSourcePageRecords": PAGE_SIZE,
        "retryDuplicateSourceRequests": 0,
    });
    assert_eq!(database.query_count(), 17);
    println!("{report}");
    Ok(())
}

#[tokio::test]
#[ignore = "run manually to record 500/5000/50000 item migration benchmarks"]
async fn migration_page_batch_benchmark_records_scale() -> Result<(), Box<dyn std::error::Error>> {
    const PAGE_SIZE: usize = 500;

    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    for total_items in [500_usize, 5_000, 50_000] {
        let job_id = Uuid::now_v7().to_string();
        database
            .insert_emby_migration_job(&NewEmbyMigrationJob {
                id: &job_id,
                created_by_user_id: &user_id,
                source_label: "Benchmark Emby",
                source_base_url: "https://emby.example.test/",
                secret_ref: "emby-migration/benchmark-scale",
                dry_run: false,
                merge_policy: "MERGE",
                scope_json: r#"{"userProfile":false,"libraryAccess":false,"itemState":true,"personFavorites":false}"#,
                emby_user_ids_json: r#"["emby-user"]"#,
            })
            .await?;
        database
            .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
            .await?;

        database.reset_query_count();
        let started = std::time::Instant::now();
        let page_count = total_items.div_ceil(PAGE_SIZE);
        for page_index in 0..page_count {
            let page_start = page_index * PAGE_SIZE;
            let page_len = (total_items - page_start).min(PAGE_SIZE);
            let item_matches = (0..page_len)
                .map(|index| {
                    let item_index = page_start + index;
                    EmbyMigrationItemMatchBatch {
                        emby_item_id: format!("emby-item-{total_items}-{item_index}"),
                        emby_item_type: "Movie".to_owned(),
                        lux_item_id: Some(item_id.clone()),
                        match_method: "TMDB_ID".to_owned(),
                        confidence: Some(100),
                        status: "MATCHED".to_owned(),
                        detail_json: "{}".to_owned(),
                    }
                })
                .collect::<Vec<_>>();
            let import_records = item_matches
                .iter()
                .map(|item_match| EmbyMigrationImportRecordBatch {
                    emby_user_id: "emby-user".to_owned(),
                    emby_item_id: item_match.emby_item_id.clone(),
                    lux_user_id: user_id.clone(),
                    lux_item_id: item_id.clone(),
                    state_hash: item_match.emby_item_id.clone(),
                    status: "IMPORTED".to_owned(),
                    error: None,
                })
                .collect::<Vec<_>>();
            let handled_items = item_matches
                .iter()
                .map(|item_match| EmbyMigrationHandledItemBatch {
                    emby_user_id: "emby-user".to_owned(),
                    emby_item_id: item_match.emby_item_id.clone(),
                })
                .collect::<Vec<_>>();
            let states = if page_index == 0 {
                vec![EmbyMigrationUserItemStateBatch {
                    user_id: user_id.clone(),
                    item_id: item_id.clone(),
                    position_ticks: 120,
                    is_played: true,
                    is_favorite: true,
                    play_count: 1,
                    last_played_at: Some(200),
                }]
            } else {
                Vec::new()
            };
            database
                .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
                    job_id: &job_id,
                    merge_policy: "MERGE",
                    state_fields: EmbyMigrationUserItemStateFields::all(),
                    item_matches: &item_matches,
                    states: &states,
                    import_records: &import_records,
                    handled_items: &handled_items,
                    progress: EmbyMigrationJobProgress {
                        id: &job_id,
                        cursor_json: "{}",
                        processed_count: (page_start + page_len) as i64,
                        total_count: total_items as i64,
                        matched_count: (page_start + page_len) as i64,
                        skipped_count: 0,
                        failed_count: 0,
                    },
                })
                .await?;
        }
        let elapsed = started.elapsed();
        let report = serde_json::json!({
            "benchmark": "emby_migration_page_batch_scale",
            "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
            "effectiveItems": total_items,
            "databaseStatements": database.query_count(),
            "databaseTransactions": page_count,
            "elapsedMs": elapsed.as_millis(),
            "itemsPerSecond": total_items as f64 / elapsed.as_secs_f64().max(0.001),
            "peakRssBytes": process_peak_rss_bytes(),
        });
        println!("{report}");
    }
    Ok(())
}

fn process_peak_rss_bytes() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage initializes the provided rusage structure on success.
    let result = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if result != 0 {
        return 0;
    }
    // SAFETY: result == 0 proves getrusage initialized usage.
    let usage = unsafe { usage.assume_init() };
    #[cfg(target_os = "macos")]
    let multiplier = 1_u64;
    #[cfg(not(target_os = "macos"))]
    let multiplier = 1024_u64;
    u64::try_from(usage.ru_maxrss).unwrap_or_default() * multiplier
}

#[tokio::test]
async fn person_favorite_report_is_upserted_and_paginated() -> Result<(), Box<dyn std::error::Error>>
{
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: true,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true,"libraryAccess":true,"itemState":true,"personFavorites":true}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;

    database
        .upsert_emby_migration_person_favorite(&NewEmbyMigrationPersonFavorite {
            job_id: &job_id,
            emby_user_id: "emby-user",
            emby_person_id: "person-1",
            emby_person_name: "演员甲",
            lux_user_id: Some(&user_id),
            lux_person_id: None,
            provider_ids_json: r#"{"tmdb":"123"}"#,
            match_method: "TMDB_ID",
            confidence: Some(100),
            status: "MATCHED",
            state_hash: "hash-1",
            detail_json: r#"{"sourceType":"Person"}"#,
            error: None,
        })
        .await?;
    let records = database
        .list_emby_migration_person_favorites(&job_id, 0, 10)
        .await?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].emby_person_name, "演员甲");
    assert_eq!(records[0].provider_ids_json, r#"{"tmdb":"123"}"#);
    assert_eq!(records[0].status, "MATCHED");
    Ok(())
}

#[tokio::test]
async fn migration_job_progress_and_cancellation_are_persisted()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();

    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: true,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true,"libraryAccess":true,"itemState":true,"personFavorites":true}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    assert!(
        database
            .update_emby_migration_job_status(&job_id, "RUNNING", "ITEMS", None)
            .await?
    );
    assert!(
        database
            .update_emby_migration_job_history_capability(&job_id, "EVENT_HISTORY")
            .await?
    );
    assert!(
        database
            .update_emby_migration_job_progress(&EmbyMigrationJobProgress {
                id: &job_id,
                cursor_json: r#"{"page":1}"#,
                processed_count: 5,
                total_count: 10,
                matched_count: 4,
                skipped_count: 1,
                failed_count: 0,
            })
            .await?
    );
    assert!(database.request_emby_migration_cancel(&job_id).await?);
    assert!(database.emby_migration_cancel_requested(&job_id).await?);

    let job = database
        .find_emby_migration_job(&job_id)
        .await?
        .expect("migration job should be stored");
    assert_eq!(job.status, "RUNNING");
    assert_eq!(job.phase, "ITEMS");
    assert_eq!(job.history_capability, "EVENT_HISTORY");
    assert_eq!(job.emby_user_ids_json, r#"["emby-user"]"#);
    assert_eq!(job.processed_count, 5);
    assert_eq!(job.total_count, 10);
    assert_eq!(job.matched_count, 4);
    assert_eq!(job.skipped_count, 1);
    assert!(job.cancel_requested);

    database
        .upsert_emby_migration_source(&StoredEmbyMigrationSource {
            source_base_url: "https://emby.example.test/".to_owned(),
            secret_ref: "emby-migration/test.json".to_owned(),
            source_label: "emby.example.test".to_owned(),
            history_capability: "ITEM_STATE".to_owned(),
        })
        .await?;
    database
        .upsert_emby_migration_user_binding(&StoredEmbyMigrationUserBinding {
            lux_user_id: user_id.clone(),
            source_base_url: "https://emby.example.test/".to_owned(),
            secret_ref: Some("emby-migration/test.json".to_owned()),
            emby_user_id: "emby-user".to_owned(),
            emby_username: "Alice".to_owned(),
            password_pending: true,
        })
        .await?;
    let binding = database
        .find_emby_migration_user_binding_by_username("alice")
        .await?
        .expect("binding lookup should be case insensitive");
    assert_eq!(binding.emby_user_id, "emby-user");
    assert!(
        database
            .mark_emby_migration_password_ready(&user_id)
            .await?
    );
    assert!(
        database
            .find_emby_migration_user_binding_by_username("alice")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn migration_source_is_looked_up_by_base_url() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    database
        .upsert_emby_migration_source(&StoredEmbyMigrationSource {
            source_base_url: "https://emby.example.test/".to_owned(),
            secret_ref: "emby-migration/source.json".to_owned(),
            source_label: "emby.example.test".to_owned(),
            history_capability: "EVENT_HISTORY".to_owned(),
        })
        .await?;

    let source = database
        .find_emby_migration_source("https://emby.example.test/")
        .await?
        .expect("the upserted source should be found");
    assert_eq!(source.source_base_url, "https://emby.example.test/");
    assert_eq!(source.secret_ref, "emby-migration/source.json");
    assert_eq!(source.source_label, "emby.example.test");
    assert_eq!(source.history_capability, "EVENT_HISTORY");
    assert!(
        database
            .find_emby_migration_source("https://missing.example.test/")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn migration_user_links_are_listed_in_username_order()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;
    let job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/test",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{"userProfile":true}"#,
            emby_user_ids_json: r#"["emby-alice","emby-bob"]"#,
        })
        .await?;
    database
        .upsert_emby_migration_user_links_batch(&[
            StoredEmbyMigrationUserLink {
                job_id: job_id.clone(),
                emby_user_id: "emby-bob".to_owned(),
                emby_username: "Bob".to_owned(),
                lux_user_id: None,
                status: "SKIPPED".to_owned(),
                error: Some("no matching Lux user".to_owned()),
            },
            StoredEmbyMigrationUserLink {
                job_id: job_id.clone(),
                emby_user_id: "emby-alice".to_owned(),
                emby_username: "Alice".to_owned(),
                lux_user_id: Some(user_id.clone()),
                status: "LINKED".to_owned(),
                error: None,
            },
        ])
        .await?;

    let links = database
        .list_emby_migration_user_links(&job_id, 0, 10)
        .await?;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].job_id, job_id);
    assert_eq!(links[0].emby_user_id, "emby-alice");
    assert_eq!(links[0].emby_username, "Alice");
    assert_eq!(links[0].lux_user_id.as_deref(), Some(user_id.as_str()));
    assert_eq!(links[0].status, "LINKED");
    assert_eq!(links[0].error, None);
    assert_eq!(links[1].emby_user_id, "emby-bob");
    assert_eq!(links[1].emby_username, "Bob");
    assert_eq!(links[1].lux_user_id, None);
    assert_eq!(links[1].status, "SKIPPED");
    assert_eq!(links[1].error.as_deref(), Some("no matching Lux user"));

    let second_page = database
        .list_emby_migration_user_links(&job_id, 1, 10)
        .await?;
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].emby_username, "Bob");
    Ok(())
}

#[tokio::test]
async fn migration_playback_history_events_are_listed_newest_first()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, item_id) = insert_test_user_and_item(&database).await?;
    for (source_event_key, position_ticks, duration_ticks, occurred_at) in [
        ("event-old", 10_i64, None, 100_i64),
        ("event-new", 20_i64, Some(500_i64), 200_i64),
    ] {
        let event = StoredPlaybackHistoryEvent {
            id: Uuid::now_v7().to_string(),
            user_id: user_id.clone(),
            item_id: item_id.clone(),
            event_type: "PLAY_PROGRESS".to_owned(),
            position_ticks,
            duration_ticks,
            occurred_at,
            source: "emby:test-server".to_owned(),
            source_event_key: source_event_key.to_owned(),
        };
        assert!(database.insert_playback_history_event(&event).await?);
    }

    let events = database
        .list_playback_history_events(&user_id, 0, 10)
        .await?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.source_event_key.as_str())
            .collect::<Vec<_>>(),
        vec!["event-new", "event-old"]
    );
    assert_eq!(events[0].user_id, user_id);
    assert_eq!(events[0].item_id, item_id);
    assert_eq!(events[0].event_type, "PLAY_PROGRESS");
    assert_eq!(events[0].position_ticks, 20);
    assert_eq!(events[0].duration_ticks, Some(500));
    assert_eq!(events[0].occurred_at, 200);
    assert_eq!(events[0].source, "emby:test-server");
    assert_eq!(events[1].position_ticks, 10);
    assert_eq!(events[1].duration_ticks, None);
    Ok(())
}

/// A column that a `FromRow` struct expects but a result set lacks used to panic inside
/// `row.get`. It now surfaces as an ordinary `sqlx::Error::ColumnNotFound`, which the storage
/// entry points map onto `StorageError::Sqlx`.
#[tokio::test]
async fn migration_row_decoding_reports_missing_columns_as_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let row = sqlx::query("SELECT 1 AS other")
        .fetch_one(database.pool())
        .await?;
    let error = match <EmbyMigrationJobRow as sqlx::FromRow<'_, sqlx::any::AnyRow>>::from_row(&row)
    {
        Ok(_) => {
            return Err("a row without the migration job columns must not decode".into());
        }
        Err(error) => error,
    };
    assert!(matches!(
        error,
        sqlx::Error::ColumnNotFound(ref column) if column == "id"
    ));

    let error = database
        .query_as::<StoredEmbyMigrationSource>("SELECT 1 AS other")
        .fetch_one(database.pool())
        .await
        .map_err(database.sqlx_err());
    assert!(matches!(error, Err(StorageError::Sqlx { .. })));
    Ok(())
}

#[tokio::test]
async fn resume_emby_migration_job_resets_failed_and_shutdown_cancelled_jobs_only()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let (user_id, _item_id) = insert_test_user_and_item(&database).await?;

    let failed_job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &failed_job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/failed.json",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&failed_job_id, "FAILED", "ITEMS", Some("boom"))
        .await?;
    assert!(
        database
            .resume_emby_migration_job(&failed_job_id, "ITEMS")
            .await?
    );
    let resumed_failed = database
        .find_emby_migration_job(&failed_job_id)
        .await?
        .expect("resumed failed job should exist");
    assert_eq!(resumed_failed.status, "PENDING");
    assert_eq!(resumed_failed.phase, "ITEMS");
    assert_eq!(resumed_failed.error, None);
    assert!(!resumed_failed.cancel_requested);
    let failed_finished_at: Option<i64> =
        sqlx::query_scalar("SELECT finished_at FROM emby_migration_jobs WHERE id = ?")
            .bind(&failed_job_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(failed_finished_at, None);

    let shutdown_job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &shutdown_job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/shutdown.json",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(
            &shutdown_job_id,
            "CANCELLED",
            "ITEMS",
            Some("SERVER_SHUTDOWN"),
        )
        .await?;
    assert!(
        database
            .resume_emby_migration_job(&shutdown_job_id, "ITEMS")
            .await?
    );
    let resumed_shutdown = database
        .find_emby_migration_job(&shutdown_job_id)
        .await?
        .expect("resumed shutdown job should exist");
    assert_eq!(resumed_shutdown.status, "PENDING");
    assert_eq!(resumed_shutdown.error, None);
    let shutdown_finished_at: Option<i64> =
        sqlx::query_scalar("SELECT finished_at FROM emby_migration_jobs WHERE id = ?")
            .bind(&shutdown_job_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(shutdown_finished_at, None);

    let manual_cancel_job_id = Uuid::now_v7().to_string();
    database
        .insert_emby_migration_job(&NewEmbyMigrationJob {
            id: &manual_cancel_job_id,
            created_by_user_id: &user_id,
            source_label: "Test Emby",
            source_base_url: "https://emby.example.test/",
            secret_ref: "emby-migration/manual.json",
            dry_run: false,
            merge_policy: "MERGE",
            scope_json: r#"{}"#,
            emby_user_ids_json: r#"["emby-user"]"#,
        })
        .await?;
    database
        .update_emby_migration_job_status(&manual_cancel_job_id, "CANCELLED", "ITEMS", None)
        .await?;
    assert!(
        !database
            .resume_emby_migration_job(&manual_cancel_job_id, "ITEMS")
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn user_binding_reupsert_preserves_password_pending_for_same_emby_user()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    database
        .insert_initial_user("lux-user-pending", "alice", "Alice", "hash")
        .await?;
    let initial = StoredEmbyMigrationUserBinding {
        lux_user_id: "lux-user-pending".to_owned(),
        source_base_url: "https://emby.example.test/".to_owned(),
        secret_ref: Some("emby-migration/job-1.json".to_owned()),
        emby_user_id: "emby-alice".to_owned(),
        emby_username: "Alice".to_owned(),
        password_pending: true,
    };
    database
        .upsert_emby_migration_user_bindings_batch(std::slice::from_ref(&initial))
        .await?;

    let rerun_linked = StoredEmbyMigrationUserBinding {
        secret_ref: Some("emby-migration/job-2.json".to_owned()),
        password_pending: false,
        ..initial.clone()
    };
    database
        .upsert_emby_migration_user_bindings_batch(std::slice::from_ref(&rerun_linked))
        .await?;

    let stored = database
        .find_emby_migration_user_binding_by_username("alice")
        .await?
        .expect("pending binding must survive re-migration");
    assert!(stored.password_pending);
    assert_eq!(
        stored.secret_ref.as_deref(),
        Some("emby-migration/job-2.json")
    );

    database
        .upsert_emby_migration_user_binding(&rerun_linked)
        .await?;
    let stored_after_single = database
        .find_emby_migration_user_binding_by_username("alice")
        .await?
        .expect("pending binding must survive single upsert too");
    assert!(stored_after_single.password_pending);
    Ok(())
}

#[tokio::test]
async fn migration_candidates_match_case_insensitive_provider_ids_and_series_keys()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database) = test_database().await?;
    let library_id = Uuid::now_v7().to_string();
    let movie_id = Uuid::now_v7().to_string();
    let series_id = Uuid::now_v7().to_string();
    let season_id = Uuid::now_v7().to_string();
    let episode_id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'SERIES')")
        .bind(&library_id)
        .bind("Migration Mixed Case Test")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, provider_ids_json, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Film', 'film', ?, 'LOCAL_CONFIRMED')",
    )
    .bind(&movie_id)
    .bind(&library_id)
    .bind(r#"{"imdb":"TT0111161"}"#)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'SERIES', 'Show', 'show', 'LOCAL_CONFIRMED')",
    )
    .bind(&series_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, series_id, season_number,
            identification_status
         ) VALUES (?, ?, 'SEASON', 'Season 01', 'season 01', ?, 1, 'LOCAL_CONFIRMED')",
    )
    .bind(&season_id)
    .bind(&library_id)
    .bind(&series_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, series_id, season_number, episode_number,
            identification_status
         ) VALUES (?, ?, 'EPISODE', 'Pilot', 'pilot', ?, 1, 2, 'LOCAL_CONFIRMED')",
    )
    .bind(&episode_id)
    .bind(&library_id)
    .bind(&series_id)
    .execute(database.pool())
    .await?;

    let identities = database
        .list_migration_media_identity_candidates(&[
            MigrationMediaIdentityLookup {
                item_type: "MOVIE".to_owned(),
                title: "Different".to_owned(),
                title_pattern: "%different%".to_owned(),
                production_year: None,
                series_id: None,
                season_number: None,
                episode_number: None,
                provider_ids: vec![("imdb".to_owned(), "tt0111161".to_owned())],
            },
            MigrationMediaIdentityLookup {
                item_type: "SEASON".to_owned(),
                title: "第 1 季".to_owned(),
                title_pattern: "%第%1%季%".to_owned(),
                production_year: None,
                series_id: Some(series_id.clone()),
                season_number: Some(1),
                episode_number: None,
                provider_ids: Vec::new(),
            },
            MigrationMediaIdentityLookup {
                item_type: "EPISODE".to_owned(),
                title: "第 2 集".to_owned(),
                title_pattern: "%第%2%集%".to_owned(),
                production_year: None,
                series_id: Some(series_id),
                season_number: Some(1),
                episode_number: Some(2),
                provider_ids: Vec::new(),
            },
        ])
        .await?;

    let ids = identities
        .iter()
        .map(|item| item.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    assert!(ids.contains(movie_id.as_str()));
    assert!(ids.contains(season_id.as_str()));
    assert!(ids.contains(episode_id.as_str()));
    Ok(())
}
