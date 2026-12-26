use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;

use super::{
    ActorCredit, DeferredNfoActorCredits, LOCAL_NFO_PERSON_ASSET_BATCH_CONCURRENCY,
    LocalActorRelationPageCache, LocalNfoPersonAssetConcurrencyProbe,
    MAX_LOCAL_LEGACY_RELATION_DIRECTORY_ENTRIES, PENDING_PERSON_INDEX, PENDING_PERSON_MANIFEST,
    PERSON_MANIFEST, PERSON_MANIFEST_SCHEMA_VERSION, PERSON_NFO, PeopleError, PeopleService,
    PersonIdentity, PersonIndexRebuildCoordinator, PersonManifest, PersonManifestWriteOptions,
    PersonMetadata, PersonMetadataUpdate, relation_snapshot_checksum, write_atomically_if_changed,
};
use crate::application::metadata_paths::{
    canonical_person_directory, library_item_directory, lux_person_directory, metadata_root,
    people_directory, people_index_path, people_index_path_for_provider,
};
use crate::{
    application::libraries::LibraryService, config::Config, library::LibraryKind, storage::Database,
};
use sha2::{Digest, Sha256};

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

async fn assert_relation_checksum_matches_file(
    database: &Database,
    config_dir: &Path,
    item_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let relation_bytes =
        tokio::fs::read(library_item_directory(config_dir, item_id)?.join("people.json")).await?;
    let expected_checksum = Sha256::digest(&relation_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let stored_checksum: Option<String> = sqlx::query_scalar(
        "SELECT relation_checksum FROM person_index_item_state WHERE item_id = ?",
    )
    .bind(item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        stored_checksum.as_deref(),
        Some(expected_checksum.as_str()),
        "the index state must checksum the exact bytes written to people.json for {item_id}"
    );
    Ok(())
}

#[tokio::test]
async fn person_index_rebuild_requests_coalesce_while_a_run_is_active() {
    let coordinator = PersonIndexRebuildCoordinator::default();

    assert!(coordinator.begin().await);
    assert!(!coordinator.begin().await);
    assert!(coordinator.finish().await);
    assert!(!coordinator.finish().await);
    assert!(coordinator.begin().await);
}

#[tokio::test]
async fn atomic_person_asset_write_skips_identical_content_and_replaces_changes()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("profile.bin");
    assert!(write_atomically_if_changed(&path, b"first").await?);
    let first_inode = tokio::fs::metadata(&path).await?.ino();
    assert!(!write_atomically_if_changed(&path, b"first").await?);
    assert_eq!(tokio::fs::metadata(&path).await?.ino(), first_inode);
    assert_eq!(tokio::fs::metadata(&path).await?.mode() & 0o777, 0o600);

    assert!(write_atomically_if_changed(&path, b"second").await?);
    assert_eq!(tokio::fs::read(&path).await?, b"second");
    Ok(())
}

#[tokio::test]
async fn atomic_person_asset_write_rejects_symlink_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let target = directory.path().join("target.bin");
    let symlink = directory.path().join("profile.bin");
    let non_file = directory.path().join("profile-directory");
    tokio::fs::write(&target, b"target").await?;
    tokio::fs::symlink(&target, &symlink).await?;
    tokio::fs::create_dir(&non_file).await?;

    let error = write_atomically_if_changed(&symlink, b"replacement")
        .await
        .expect_err("symlink targets must remain rejected");
    assert!(matches!(error, PeopleError::Symlink(_)));
    let error = write_atomically_if_changed(&non_file, b"replacement")
        .await
        .expect_err("non-file targets must remain rejected");
    assert!(matches!(error, PeopleError::Serialization(_)));
    assert_eq!(tokio::fs::read(target).await?, b"target");
    Ok(())
}

#[tokio::test]
async fn local_actor_relation_page_cache_lists_legacy_items_once()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let legacy_items = directory.path().join("people/items");
    tokio::fs::create_dir_all(&legacy_items).await?;
    tokio::fs::write(legacy_items.join("episode-1.json"), b"[]").await?;
    tokio::fs::write(legacy_items.join("episode-2.json"), b"[]").await?;

    let service = PeopleService::new(directory.path().to_owned());
    let cache = LocalActorRelationPageCache::new(
        ["episode-1", "episode-2", "episode-3"]
            .into_iter()
            .map(str::to_owned),
    );
    let (first, second, missing) = tokio::join!(
        service.item_actor_relation_exists_with_page_cache("episode-1", &cache),
        service.item_actor_relation_exists_with_page_cache("episode-2", &cache),
        service.item_actor_relation_exists_with_page_cache("episode-3", &cache),
    );
    let (first_exists, first_loaded) = first?;
    let (second_exists, second_loaded) = second?;
    let (missing_exists, missing_loaded) = missing?;

    assert!(first_exists);
    assert!(second_exists);
    assert!(!missing_exists);
    assert_eq!(
        [first_loaded, second_loaded, missing_loaded]
            .into_iter()
            .filter(|loaded| *loaded)
            .count(),
        1,
        "a page should enumerate its legacy relation directory only once"
    );
    Ok(())
}

#[tokio::test]
async fn local_actor_relation_page_cache_falls_back_when_legacy_directory_cannot_be_read()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let legacy_people = directory.path().join("people");
    tokio::fs::create_dir_all(&legacy_people).await?;
    tokio::fs::write(legacy_people.join("items"), b"not a directory").await?;

    let service = PeopleService::new(directory.path().to_owned());
    let cache = LocalActorRelationPageCache::new(["episode-1".to_owned()]);
    let result = service
        .item_actor_relation_exists_with_page_cache("episode-1", &cache)
        .await;

    assert!(matches!(result, Err(PeopleError::Io { .. })));
    Ok(())
}

#[tokio::test]
async fn local_actor_relation_page_cache_falls_back_after_legacy_entry_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let legacy_items = directory.path().join("people/items");
    tokio::fs::create_dir_all(&legacy_items).await?;
    let entries_path = legacy_items.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for index in 0..=MAX_LOCAL_LEGACY_RELATION_DIRECTORY_ENTRIES {
            std::fs::write(entries_path.join(format!("unrelated-{index}.json")), b"[]")?;
        }
        Ok(())
    })
    .await??;

    let service = PeopleService::new(directory.path().to_owned());
    let relevant_item_ids = HashSet::from(["episode-target".to_owned()]);
    let snapshot = service
        .read_legacy_item_relation_ids(&relevant_item_ids)
        .await?;
    assert!(
        !snapshot.complete,
        "the directory scan must stop at its cap"
    );
    assert!(!snapshot.item_ids.contains("episode-target"));

    tokio::fs::write(legacy_items.join("episode-target.json"), b"[]").await?;
    let cache = LocalActorRelationPageCache::new(["episode-target".to_owned()]);
    assert!(
        cache.legacy_item_ids.set(Ok(snapshot)).is_ok(),
        "the fixture snapshot should initialize the page cache"
    );
    let (exists, _) = service
        .item_actor_relation_exists_with_page_cache("episode-target", &cache)
        .await?;

    assert!(
        exists,
        "an incomplete snapshot must fall back to the legacy path"
    );
    Ok(())
}

#[tokio::test]
async fn person_asset_locks_are_sharded_by_person() {
    let service = PeopleService::new(
        tempfile::tempdir()
            .expect("temporary directory")
            .path()
            .to_owned(),
    );
    let first = service.person_asset_lock_for("lux-000001").await;
    let second = service.person_asset_lock_for("lux-000002").await;
    assert!(!Arc::ptr_eq(&first, &second));
    let _first_guard = first.lock().await;
    assert!(second.try_lock().is_ok());
}

#[tokio::test]
async fn keyed_locks_reclaim_dropped_entries_instead_of_growing_unboundedly() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let service = PeopleService::new(temp_dir.path().to_owned());

    let active = service
        .relation_lock_for(Path::new("active-item/people.json"))
        .await;
    let same_active = service
        .relation_lock_for(Path::new("active-item/people.json"))
        .await;
    assert!(
        Arc::ptr_eq(&active, &same_active),
        "concurrent callers for the same key must share one lock"
    );

    let active_asset = service.person_asset_lock_for("lux-active").await;
    for index in 0..320 {
        let path = std::path::PathBuf::from(format!("ephemeral-{index}/people.json"));
        let _lock = service.relation_lock_for(&path).await;
        let _asset_lock = service
            .person_asset_lock_for(&format!("lux-ephemeral-{index}"))
            .await;
    }

    assert!(
        service.relation_locks_len().await < 100,
        "dropped relation locks must be pruned instead of leaking forever"
    );
    assert!(
        service.person_asset_locks_len().await < 100,
        "dropped person asset locks must be pruned instead of leaking forever"
    );
    let still_active = service
        .relation_lock_for(Path::new("active-item/people.json"))
        .await;
    assert!(
        Arc::ptr_eq(&active, &still_active),
        "pruning must keep locks that still have live holders"
    );
    let still_active_asset = service.person_asset_lock_for("lux-active").await;
    assert!(
        Arc::ptr_eq(&active_asset, &still_active_asset),
        "pruning must keep active person asset locks"
    );

    // Verify manifest_dir_index drops expired entries cleanly.
    {
        let mut entries = std::collections::HashMap::new();
        entries.insert(
            "lux-000001".to_owned(),
            temp_dir.path().join("expired-manifest.json"),
        );
        *service.manifest_dir_index.lock().await = Some(super::CachedManifestDirIndex {
            entries,
            refreshed_at: std::time::Instant::now()
                .checked_sub(super::MANIFEST_DIR_INDEX_TTL + std::time::Duration::from_secs(1))
                .expect("expired timestamp"),
        });
    }
    let (populated, found) = service
        .cached_person_manifest_path("lux-000001")
        .await
        .expect("manifest cache lookup");
    assert!(!populated);
    assert!(found.is_none());
    assert!(service.manifest_dir_index.lock().await.is_none());
}

#[tokio::test]
async fn restarting_people_recovery_skips_unchanged_manifests()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let actor = ActorCredit {
        id: "57975".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let identities = super::actor_identities(&actor, "tmdb");
    let person_id = service
        .resolve_person_key(&actor, &identities, None)
        .await?
        .ok_or("missing canonical person")?;
    service
        .persist_person_assets(&actor, "tmdb", "57975", Some(&person_id), &identities)
        .await;

    service.rebuild_person_credit_index().await?;
    sqlx::query("UPDATE people SET updated_at = 1 WHERE id = ?")
        .bind(&person_id)
        .execute(database.pool())
        .await?;

    service.rebuild_person_credit_index().await?;
    let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM people WHERE id = ?")
        .bind(&person_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(updated_at, 1);

    assert!(
        !database
            .person_manifest_restore_needed(PERSON_MANIFEST_SCHEMA_VERSION as i64)
            .await?
    );
    service
        .persist_person_assets(&actor, "tmdb", "57975", Some(&person_id), &identities)
        .await;
    assert!(
        !database
            .person_manifest_restore_needed(PERSON_MANIFEST_SCHEMA_VERSION as i64)
            .await?
    );

    service
        .set_person_field_locks(&person_id, &["name".to_owned()], "{}")
        .await?;
    sqlx::query("UPDATE people SET updated_at = 1 WHERE id = ?")
        .bind(&person_id)
        .execute(database.pool())
        .await?;
    service.rebuild_person_credit_index().await?;
    let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM people WHERE id = ?")
        .bind(&person_id)
        .fetch_one(database.pool())
        .await?;
    assert!(updated_at > 1);
    Ok(())
}

#[tokio::test]
async fn restoring_unchanged_person_manifests_batches_checksum_queries()
-> Result<(), Box<dyn std::error::Error>> {
    const MANIFEST_COUNT: usize = 205;

    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());

    for index in 0..MANIFEST_COUNT {
        let person_id = format!("lux-{index:06}");
        let display_name = format!("Person {index}");
        let person_dir = lux_person_directory(&config.config_dir, &display_name, &person_id)?;
        tokio::fs::create_dir_all(&person_dir).await?;
        let mut manifest = PersonManifest {
            schema_version: PERSON_MANIFEST_SCHEMA_VERSION,
            lux_person_id: person_id.clone(),
            display_name,
            ..PersonManifest::default()
        };
        let unsigned_bytes = serde_json::to_vec(&manifest)?;
        manifest.checksum = Sha256::digest(unsigned_bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        tokio::fs::write(
            person_dir.join(PERSON_MANIFEST),
            serde_json::to_vec(&manifest)?,
        )
        .await?;
        sqlx::query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name,
                status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, 'ACTIVE', 1, 1)",
        )
        .bind(&person_id)
        .bind(&manifest.display_name)
        .bind(&manifest.display_name)
        .bind(manifest.display_name.to_lowercase())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO person_manifest_index_state (
                person_id, manifest_checksum, manifest_schema_version, updated_at
             ) VALUES (?, ?, ?, 1)",
        )
        .bind(person_id)
        .bind(&manifest.checksum)
        .bind(i64::from(PERSON_MANIFEST_SCHEMA_VERSION))
        .execute(database.pool())
        .await?;
    }

    database.reset_query_count();
    let report = service.restore_person_manifests(&database).await?;

    assert_eq!(report.restored, 0);
    assert!(!report.failed);
    assert_eq!(database.query_count(), 3);
    Ok(())
}

#[tokio::test]
async fn nfo_actor_without_identity_keeps_the_existing_profile_after_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind("item-1")
    .bind(library.id.to_string())
    .bind("测试电影")
    .bind("测试电影")
    .execute(database.pool())
    .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let identified_actor = ActorCredit {
        id: "57975".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: Some("角色甲".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let identities = super::actor_identities(&identified_actor, "tmdb");
    let person_id = service
        .resolve_person_key(&identified_actor, &identities, None)
        .await?
        .ok_or("missing canonical person")?;
    let person_dir = lux_person_directory(&config.config_dir, "华晨宇", &person_id)?;
    tokio::fs::create_dir_all(&person_dir).await?;
    tokio::fs::write(person_dir.join("folder.png"), PNG_1X1).await?;

    service
        .persist_item_actors("item-1", "tmdb", &[identified_actor])
        .await?;
    assert_eq!(
        service.list_item_actors("item-1").await?[0]
            .image_url
            .as_deref(),
        Some("/api/v1/people/57975/image")
    );

    let nfo_actor_without_identity = ActorCredit {
        id: String::new(),
        provider: None,
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: Some("角色甲".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    };
    service
        .persist_nfo_item_actors("item-1", "tmdb", &[nfo_actor_without_identity], &[1, 2, 3])
        .await?;

    let restarted = PeopleService::new(config.config_dir.clone()).with_database(database);
    assert_eq!(
        restarted.list_item_actors("item-1").await?[0]
            .image_url
            .as_deref(),
        Some("/api/v1/people/57975/image")
    );
    Ok(())
}

#[tokio::test]
async fn legacy_person_migration_stays_completed_when_manifest_restore_requeues()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let legacy_dir = people_directory(&config.config_dir, "旧人物", "tmdb", "57975")?;
    tokio::fs::create_dir_all(&legacy_dir).await?;
    tokio::fs::write(
        legacy_dir.join(PERSON_NFO),
        r#"<?xml version="1.0"?><person><name>旧人物</name><uniqueid type="tmdb">57975</uniqueid></person>"#
            .as_bytes(),
    )
    .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());

    service.rebuild_person_credit_index().await?;
    let migration_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM legacy_person_migration_state WHERE id = 1")
            .fetch_optional(database.pool())
            .await?;
    assert_eq!(migration_status.as_deref(), Some("COMPLETED"));

    let later_legacy_dir = people_directory(&config.config_dir, "后来人物", "tmdb", "57976")?;
    tokio::fs::create_dir_all(&later_legacy_dir).await?;
    tokio::fs::write(
        later_legacy_dir.join(PERSON_NFO),
        r#"<?xml version="1.0"?><person><name>后来人物</name><uniqueid type="tmdb">57976</uniqueid></person>"#
            .as_bytes(),
    )
    .await?;
    database
        .mark_person_manifest_restore_pending(PERSON_MANIFEST_SCHEMA_VERSION as i64)
        .await?;
    service.rebuild_person_credit_index().await?;

    let migration_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM legacy_person_migration_state WHERE id = 1")
            .fetch_optional(database.pool())
            .await?;
    assert_eq!(migration_status.as_deref(), Some("COMPLETED"));
    assert!(
        database
            .find_canonical_person_by_identity("tmdb", "57976")
            .await?
            .is_none()
    );
    Ok(())
}

#[test]
fn birthday_matching_accepts_format_variants_but_rejects_full_date_conflicts() {
    assert!(super::birthdays_compatible(
        Some("1990-01-02"),
        Some("1990年1月2日")
    ));
    assert!(!super::birthdays_compatible(
        Some("1990-01-02"),
        Some("1991-01-02")
    ));
    assert!(super::birthdays_compatible(
        Some("1990-01"),
        Some("1990-01-02")
    ));
}

#[test]
fn relation_matching_rejects_a_replaced_file_at_the_same_path() {
    let relation = super::StoredPeopleRelation {
        schema_version: 4,
        generation: 1,
        source_fingerprint: None,
        item_id: Some("old-item".to_owned()),
        source_key: Some("old-source".to_owned()),
        source_root: Some("/library".to_owned()),
        source_relative_path: Some("movie.mkv".to_owned()),
        media_fingerprint: Some(super::encode_fingerprint(b"old-fingerprint")),
        media_size: Some(100),
        media_modified_at: Some(10),
        media_title: Some("Old Movie".to_owned()),
        media_production_year: Some(2020),
        actors: Vec::new(),
        ..super::StoredPeopleRelation::default()
    };
    let current = crate::storage::StoredItemSourceLocator {
        root_path: "/library".to_owned(),
        relative_path: "movie.mkv".to_owned(),
        fingerprint: Some(b"new-fingerprint".to_vec()),
        size: 100,
        modified_at: 10,
        device: None,
        inode: None,
        title: "Old Movie".to_owned(),
        production_year: Some(2020),
    };

    assert!(!super::relation_source_snapshot_matches(
        &relation, &current
    ));
    assert!(!super::relation_media_snapshot_matches(&relation, &current));
    let moved = crate::storage::StoredItemSourceLocator {
        root_path: "/new-library".to_owned(),
        relative_path: "renamed.mkv".to_owned(),
        fingerprint: Some(b"old-fingerprint".to_vec()),
        ..current
    };
    assert!(!super::relation_source_snapshot_matches(&relation, &moved));
    assert!(super::relation_media_snapshot_matches(&relation, &moved));
}

#[test]
fn relation_matching_accepts_legacy_v1_relation_after_v2_upgrade_and_device_drift() {
    let relative_path = "抓娃娃 (2024)/抓娃娃 (2024) - 2160p H.265 DDP5.1.strm";
    let legacy_fp_dev_56 = crate::application::scanner::compute_file_fingerprint(
        relative_path,
        182,
        1_785_114_731_307_599_639,
        Some(56),
        Some(107_192),
    );
    let current_fp_v2_dev_57 = crate::application::scanner::compute_scan_fingerprint_v2(
        relative_path,
        182,
        1_785_114_731_307_599_639,
        Some(57),
        Some(107_192),
    );
    let relation = super::StoredPeopleRelation {
        schema_version: 4,
        generation: 6,
        source_fingerprint: None,
        item_id: Some("item-zhua".to_owned()),
        source_key: None,
        source_root: Some("/media/strm/video/movie/华语电影".to_owned()),
        source_relative_path: Some(relative_path.to_owned()),
        media_fingerprint: Some(super::encode_fingerprint(&legacy_fp_dev_56)),
        media_size: Some(182),
        media_modified_at: Some(1_785_114_731_307_599_639),
        media_title: Some("抓娃娃".to_owned()),
        media_production_year: Some(2024),
        actors: Vec::new(),
        ..super::StoredPeopleRelation::default()
    };
    let current = crate::storage::StoredItemSourceLocator {
        root_path: "/media/strm/video/movie/华语电影".to_owned(),
        relative_path: relative_path.to_owned(),
        fingerprint: Some(current_fp_v2_dev_57),
        size: 182,
        modified_at: 1_785_114_731_307_599_639,
        device: Some(57),
        inode: Some(107_192),
        title: "抓娃娃".to_owned(),
        production_year: Some(2024),
    };

    assert!(super::relation_source_snapshot_matches(&relation, &current));
    assert!(super::relation_media_snapshot_matches(&relation, &current));

    let modified = crate::storage::StoredItemSourceLocator {
        root_path: current.root_path.clone(),
        relative_path: current.relative_path.clone(),
        fingerprint: current.fingerprint.clone(),
        size: current.size,
        modified_at: 1_785_114_731_307_599_640,
        device: current.device,
        inode: current.inode,
        title: current.title.clone(),
        production_year: current.production_year,
    };
    assert!(!super::relation_source_snapshot_matches(
        &relation, &modified
    ));
    let resized = crate::storage::StoredItemSourceLocator {
        size: 183,
        ..current
    };
    assert!(!super::relation_source_snapshot_matches(
        &relation, &resized
    ));
}

#[tokio::test]
async fn database_backed_people_reuse_lux_id_when_provider_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let first = ActorCredit {
        id: "57975".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let first_identities = super::actor_identities(&first, "tmdb");
    let first_person = service
        .resolve_person_key(&first, &first_identities, None)
        .await?
        .ok_or("first person was not created")?;
    assert_eq!(first_person, "lux-000001");
    let _first_assets = service
        .persist_person_assets(
            &first,
            "tmdb",
            "57975",
            Some(&first_person),
            &first_identities,
        )
        .await;
    let person_dir = lux_person_directory(&config.config_dir, "华晨宇", &first_person)?;
    assert!(person_dir.join("person.json").exists());
    let first_manifest: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(person_dir.join("person.json")).await?)?;
    assert_eq!(first_manifest["generation"], 1);

    let previous_relation = super::StoredPeopleRelation {
        schema_version: 2,
        generation: 1,
        source_fingerprint: None,
        item_id: None,
        source_key: None,
        source_root: None,
        source_relative_path: None,
        media_fingerprint: None,
        media_size: None,
        media_modified_at: None,
        media_title: None,
        media_production_year: None,
        actors: vec![super::StoredActor {
            id: Some("57975".to_owned()),
            name: "华晨宇".to_owned(),
            provider: "tmdb".to_owned(),
            person_key: Some(first_person.clone()),
            lux_person_id: Some(first_person.clone()),
            identities: first_identities.clone(),
            character: None,
            order: Some(0),
            image_file: None,
            pending_assets: Vec::new(),
            person: None,
        }],
        ..super::StoredPeopleRelation::default()
    };
    let bridge_actor = ActorCredit {
        id: "1313123".to_owned(),
        provider: Some("douban".to_owned()),
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let bridge_identities = super::actor_identities(&bridge_actor, "douban");
    let bridge_candidates =
        super::same_media_bridge_candidates(Some(&previous_relation), &bridge_actor);
    let bridge_key = bridge_candidates
        .first()
        .and_then(|candidate| candidate.person_key.as_deref())
        .ok_or("same-media bridge was not selected")?;
    let bridged_person = service
        .resolve_person_key(&bridge_actor, &bridge_identities, Some(bridge_key))
        .await?
        .ok_or("same-media bridge did not resolve")?;
    assert_eq!(bridged_person, first_person);

    let second = ActorCredit {
        id: "1313123".to_owned(),
        provider: Some("douban".to_owned()),
        identities: vec![PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "57975".to_owned(),
        }],
        name: "华晨宇".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let second_identities = super::actor_identities(&second, "douban");
    let second_person = service
        .resolve_person_key(&second, &second_identities, None)
        .await?
        .ok_or("second person was not resolved")?;
    assert_eq!(second_person, first_person);
    service
        .persist_person_assets(
            &second,
            "douban",
            "1313123",
            Some(&second_person),
            &second_identities,
        )
        .await;
    let manifest: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(person_dir.join("person.json")).await?)?;
    assert_eq!(manifest["luxPersonId"], "lux-000001");
    assert_eq!(manifest["identities"].as_array().map(Vec::len), Some(2));
    assert_eq!(manifest["generation"], 2);
    let nfo = tokio::fs::read_to_string(person_dir.join("person.nfo")).await?;
    assert!(nfo.contains("type=\"tmdb\">57975"));
    assert!(nfo.contains("type=\"douban\">1313123"));

    sqlx::query("DELETE FROM person_identities")
        .execute(database.pool())
        .await?;
    sqlx::query("DELETE FROM people")
        .execute(database.pool())
        .await?;
    assert_eq!(
        service.restore_person_manifests(&database).await?.restored,
        1,
        "manifest should restore one canonical person"
    );
    let restored = database
        .find_canonical_person_by_identity("douban", "1313123")
        .await?
        .ok_or("restored provider identity was not indexed")?;
    assert_eq!(restored.id, "lux-000001");
    Ok(())
}

#[tokio::test]
async fn lux_person_first_write_migrates_existing_legacy_assets()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database);
    let actor = ActorCredit {
        id: "57975".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "华晨宇".to_owned(),
        character: None,
        order: None,
        profile_url: None,
        person: None,
    };
    let identities = super::actor_identities(&actor, "tmdb");
    let lux_person_id = service
        .resolve_person_key(&actor, &identities, None)
        .await?
        .ok_or("missing Lux person")?;
    let legacy_dir = people_directory(&config.config_dir, "华晨宇", "tmdb", "57975")?;
    tokio::fs::create_dir_all(&legacy_dir).await?;
    tokio::fs::write(
        legacy_dir.join("person.nfo"),
        r#"<?xml version="1.0"?><person><name>旧姓名</name><biography>旧简介</biography></person>"#
            .as_bytes(),
    )
    .await?;
    tokio::fs::write(legacy_dir.join("folder.png"), PNG_1X1).await?;

    service
        .persist_person_assets(&actor, "tmdb", "57975", Some(&lux_person_id), &identities)
        .await;

    let target_dir = lux_person_directory(&config.config_dir, "华晨宇", &lux_person_id)?;
    let nfo = tokio::fs::read_to_string(target_dir.join("person.nfo")).await?;
    assert!(nfo.contains("旧简介"));
    assert_eq!(
        tokio::fs::read(target_dir.join("folder.png")).await?,
        PNG_1X1
    );
    assert!(legacy_dir.join("person.nfo").exists());
    assert!(legacy_dir.join("folder.png").exists());
    Ok(())
}

#[tokio::test]
async fn rebuilding_people_migrates_legacy_nfo_without_a_manifest()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let legacy_dir = people_directory(&config.config_dir, "旧人物", "tmdb", "57975")?;
    tokio::fs::create_dir_all(&legacy_dir).await?;
    tokio::fs::write(
        legacy_dir.join("person.nfo"),
        r#"<?xml version="1.0"?><person><name>旧人物</name><uniqueid type="tmdb">57975</uniqueid></person>"#
            .as_bytes(),
    )
    .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    assert_eq!(
        service.restore_legacy_person_directories(&database).await?,
        1
    );
    assert_eq!(
        service.restore_legacy_person_directories(&database).await?,
        0
    );
    let person = database
        .find_canonical_person_by_identity("tmdb", "57975")
        .await?
        .ok_or("legacy provider identity was not restored")?;
    assert_eq!(person.id, "lux-000001");
    let next = database
        .resolve_or_create_canonical_person(
            "新人物",
            "tmdb",
            "57976",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"test"}"#,
        )
        .await?;
    assert_eq!(next.id, "lux-000002");
    let target = lux_person_directory(&config.config_dir, "旧人物", &person.id)?;
    assert!(target.join(super::PERSON_MANIFEST).exists());
    assert!(target.join(super::PERSON_NFO).exists());
    Ok(())
}

#[tokio::test]
async fn unique_name_and_compatible_birthday_bridge_without_media_role_data()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    for item_id in ["item-global-first", "item-global-second"] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await?;
    }
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    service
        .persist_item_actors(
            "item-global-first",
            "tmdb",
            &[ActorCredit {
                id: "57975".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: "同名演员".to_owned(),
                character: None,
                order: None,
                profile_url: None,
                person: Some(super::PersonMetadata {
                    birthday: Some("1970-01-02".to_owned()),
                    ..Default::default()
                }),
            }],
        )
        .await?;
    service
        .persist_item_actors(
            "item-global-second",
            "douban",
            &[ActorCredit {
                id: "1313123".to_owned(),
                provider: Some("douban".to_owned()),
                identities: Vec::new(),
                name: "同名演员".to_owned(),
                character: None,
                order: None,
                profile_url: None,
                person: Some(super::PersonMetadata {
                    birthday: Some("1970年1月2日".to_owned()),
                    ..Default::default()
                }),
            }],
        )
        .await?;

    let first = database
        .find_canonical_person_by_identity("tmdb", "57975")
        .await?
        .ok_or("missing first provider identity")?;
    let person = database
        .find_canonical_person_by_identity("douban", "1313123")
        .await?
        .ok_or("missing bridged provider identity")?;
    assert_eq!(person.id, first.id);
    Ok(())
}

fn credited_actor(
    id: &str,
    name: &str,
    character: Option<&str>,
    order: Option<i32>,
    extra_identities: &[(&str, &str)],
) -> ActorCredit {
    ActorCredit {
        id: id.to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: extra_identities
            .iter()
            .map(|(provider, id)| PersonIdentity {
                provider: (*provider).to_owned(),
                id: (*id).to_owned(),
            })
            .collect(),
        name: name.to_owned(),
        character: character.map(str::to_owned),
        order,
        profile_url: None,
        person: None,
    }
}

async fn insert_test_movie(
    database: &Database,
    library_id: &str,
    item_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind(item_id)
    .bind(library_id)
    .bind(item_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;
    Ok(())
}

/// M2: one page of actors must commit once, not once per actor.
///
/// The metric is the commit count (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` §2):
/// `persist_item_actors` replaces the credits in its own transaction, so a page of N actors
/// costs one actor transaction plus that one, whatever N is.
#[tokio::test]
async fn persist_item_actors_keeps_one_actor_transaction_per_page()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    insert_test_movie(&database, &library.id.to_string(), "item-one-actor").await?;
    insert_test_movie(&database, &library.id.to_string(), "item-full-cast").await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());

    database.reset_metadata_write_transaction_count();
    service
        .persist_item_actors(
            "item-one-actor",
            "tmdb",
            &[credited_actor("1", "单独演员", Some("角色"), Some(0), &[])],
        )
        .await?;
    let single_actor_commits = database.metadata_write_transaction_count();
    assert_eq!(
        single_actor_commits, 2,
        "an actor page commits once and the credit replacement commits once"
    );

    let cast = (0..12)
        .map(|index| {
            credited_actor(
                &(100 + index).to_string(),
                &format!("批量演员{index}"),
                Some("角色"),
                Some(index),
                &[],
            )
        })
        .collect::<Vec<_>>();
    database.reset_metadata_write_transaction_count();
    let stored = service
        .persist_item_actors("item-full-cast", "tmdb", &cast)
        .await?;
    assert_eq!(stored, cast.len());
    assert_eq!(
        database.metadata_write_transaction_count(),
        single_actor_commits,
        "the actor page write count must not grow with the number of actors"
    );

    // Re-scraping the same cast resolves every identity from the preload, so the page does not
    // open a transaction at all: only the credit replacement commits.
    database.reset_metadata_write_transaction_count();
    service
        .persist_item_actors("item-full-cast", "tmdb", &cast)
        .await?;
    assert_eq!(database.metadata_write_transaction_count(), 1);
    Ok(())
}

/// M2: batching the page must not change any stored actor field.
#[tokio::test]
async fn persist_item_actors_stores_every_cast_field_unchanged()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    insert_test_movie(&database, &library.id.to_string(), "item-cast-fields").await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let known = database
        .resolve_or_create_canonical_person(
            "演员甲",
            "tmdb",
            "1",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"provider-id"}"#,
        )
        .await?;

    service
        .persist_item_actors(
            "item-cast-fields",
            "tmdb",
            &[
                credited_actor("1", "演员甲", Some("角色甲"), Some(0), &[("douban", "11")]),
                credited_actor("2", "演员乙", Some("角色乙"), Some(1), &[]),
                ActorCredit {
                    id: String::new(),
                    provider: None,
                    identities: Vec::new(),
                    name: "演员丙".to_owned(),
                    character: None,
                    order: None,
                    profile_url: None,
                    person: None,
                },
            ],
        )
        .await?;

    let second = database
        .find_canonical_person_by_identity("tmdb", "2")
        .await?
        .ok_or("missing canonical person for the second actor")?;
    let relation = super::read_relation(
        &library_item_directory(&config.config_dir, "item-cast-fields")?.join("people.json"),
    )
    .await?
    .ok_or("missing people relation")?;
    assert_eq!(
        relation.actors,
        vec![
            super::StoredActor {
                id: Some("11".to_owned()),
                name: "演员甲".to_owned(),
                provider: "douban".to_owned(),
                person_key: Some(known.id.clone()),
                lux_person_id: Some(known.id.clone()),
                identities: vec![
                    PersonIdentity {
                        provider: "douban".to_owned(),
                        id: "11".to_owned(),
                    },
                    PersonIdentity {
                        provider: "tmdb".to_owned(),
                        id: "1".to_owned(),
                    },
                ],
                character: Some("角色甲".to_owned()),
                order: Some(0),
                image_file: None,
                // No profile URL was supplied, so the actor still owes a profile image.
                pending_assets: vec![super::PENDING_PROFILE_IMAGE.to_owned()],
                person: None,
            },
            super::StoredActor {
                id: Some("2".to_owned()),
                name: "演员乙".to_owned(),
                provider: "tmdb".to_owned(),
                person_key: Some(second.id.clone()),
                lux_person_id: Some(second.id.clone()),
                identities: vec![PersonIdentity {
                    provider: "tmdb".to_owned(),
                    id: "2".to_owned(),
                }],
                character: Some("角色乙".to_owned()),
                order: Some(1),
                image_file: None,
                pending_assets: vec![super::PENDING_PROFILE_IMAGE.to_owned()],
                person: None,
            },
            super::StoredActor {
                id: None,
                name: "演员丙".to_owned(),
                provider: String::new(),
                person_key: None,
                lux_person_id: None,
                identities: Vec::new(),
                character: None,
                order: None,
                image_file: None,
                pending_assets: Vec::new(),
                person: None,
            },
        ]
    );
    // The identity that was not attached yet goes through the batched attach.
    let bridged = database
        .find_canonical_person_by_identity("douban", "11")
        .await?
        .ok_or("missing attached identity")?;
    assert_eq!(bridged.id, known.id);
    Ok(())
}

/// A failed write inside the page batch may only undo its own statements.
#[tokio::test]
async fn canonical_person_batch_rolls_back_only_the_failed_write()
-> Result<(), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let owner = database
        .resolve_or_create_canonical_person(
            "演员甲",
            "tmdb",
            "1",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"provider-id"}"#,
        )
        .await?;
    let other = database
        .resolve_or_create_canonical_person(
            "演员乙",
            "tmdb",
            "2",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"provider-id"}"#,
        )
        .await?;

    let mut batch = database.begin_canonical_person_batch().await?;
    let created = batch
        .resolve_or_create(
            "演员丙",
            "tmdb",
            "3",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"provider-id"}"#,
        )
        .await?;
    // `tmdb:1` already belongs to `owner`, so the attach has to fail; the identity it inserts
    // before noticing (`tmdb:4`) must be rolled back with it.
    let error = batch
        .attach_identities(
            &other.id,
            &[
                ("tmdb".to_owned(), "1".to_owned()),
                ("tmdb".to_owned(), "4".to_owned()),
            ],
            "SAME_SOURCE_ID_SET",
            Some(0.99),
            r#"{"method":"same-source-id-set"}"#,
        )
        .await
        .expect_err("attaching an identity owned by another person must fail");
    assert!(matches!(error, crate::storage::StorageError::Conflict(_)));
    batch.commit().await?;

    assert!(
        database
            .find_canonical_person_by_identity("tmdb", "3")
            .await?
            .is_some_and(|person| person.id == created.id),
        "the actor resolved before the failure must survive the page commit"
    );
    assert!(
        database
            .find_canonical_person_by_identity("tmdb", "4")
            .await?
            .is_none(),
        "the failed attach must not leave an identity behind"
    );
    assert_eq!(
        database
            .find_canonical_person_by_identity("tmdb", "1")
            .await?
            .map(|person| person.id),
        Some(owner.id)
    );
    Ok(())
}

#[tokio::test]
async fn identity_move_updates_person_manifest_and_keeps_event_history()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let actor = ActorCredit {
        id: "57975".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "目标人物".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let identities = super::actor_identities(&actor, "tmdb");
    let person_dir = lux_person_directory(config.path(), "目标人物", "lux-000001")?;
    service
        .persist_person_assets(&actor, "tmdb", "57975", Some("lux-000001"), &identities)
        .await;
    let event = super::PersonManifestIdentityEvent {
        event_id: "event-1".to_owned(),
        event_type: "MANUAL_SPLIT".to_owned(),
        provider: "tmdb".to_owned(),
        provider_id: "57975".to_owned(),
        from_person_id: Some("lux-000001".to_owned()),
        to_person_id: Some("lux-000002".to_owned()),
        evidence_json: r#"{"reason":"test"}"#.to_owned(),
        created_at: 1,
    };
    service
        .update_person_manifest_identity(
            "lux-000001",
            Some("目标人物"),
            None,
            Some(("tmdb", "57975")),
            &event,
        )
        .await?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(person_dir.join("person.json")).await?)?;
    assert_eq!(manifest["identities"].as_array().map(Vec::len), Some(0));
    assert!(manifest["identityEvents"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event["eventType"] == "MANUAL_SPLIT")
    }));
    assert_eq!(manifest["generation"], 2);
    Ok(())
}

#[tokio::test]
async fn profile_image_rejects_symlinked_files() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let config = tempfile::tempdir()?;
    let profiles = config.path().join("people/profiles");
    tokio::fs::create_dir_all(&profiles).await?;
    let outside = config.path().join("outside.png");
    tokio::fs::write(&outside, b"not an image").await?;
    symlink(&outside, profiles.join("9.png"))?;

    let error = PeopleService::new(config.path().to_owned())
        .profile_image("9")
        .await
        .expect_err("symlinked profile must be rejected");
    assert!(matches!(error, PeopleError::Symlink(_)));
    Ok(())
}

#[tokio::test]
async fn persist_writes_the_unified_person_layout() -> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let person_dir = people_directory(config.path(), "演员甲", "TMDb", "9")?;
    tokio::fs::create_dir_all(&person_dir).await?;
    tokio::fs::write(person_dir.join("folder.png"), b"image").await?;

    let service = PeopleService::new(config.path().to_owned());
    let count = service
        .persist_item_actors(
            "item-1",
            "TMDb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: Some("角色甲".to_owned()),
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;
    assert_eq!(count, 1);
    assert!(person_dir.join("person.nfo").exists());

    let relation = library_item_directory(config.path(), "item-1")?.join("people.json");
    let relation: serde_json::Value = serde_json::from_slice(&tokio::fs::read(relation).await?)?;
    assert_eq!(
        relation["schemaVersion"],
        super::PEOPLE_RELATION_SCHEMA_VERSION
    );
    assert_eq!(relation["actors"][0]["provider"], "tmdb");
    assert_eq!(relation["actors"][0]["imageFile"], "folder.png");

    let index: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(people_index_path_for_provider(config.path(), "tmdb", "9")?).await?,
    )?;
    assert_eq!(index["imagePath"], "people/演/演员甲-tmdb-9/folder.png");
    assert_eq!(
        service.profile_image("9").await?.map(|image| image.path),
        Some(person_dir.join("folder.png"))
    );
    Ok(())
}

#[tokio::test]
async fn persist_writes_available_person_biography_fields() -> Result<(), Box<dyn std::error::Error>>
{
    let config = tempfile::tempdir()?;
    let person_dir = people_directory(config.path(), "演员甲", "tmdb", "9")?;
    tokio::fs::create_dir_all(&person_dir).await?;

    PeopleService::new(config.path().to_owned())
        .persist_item_actors(
            "item-biography",
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: Some("角色甲".to_owned()),
                order: Some(0),
                profile_url: None,
                person: Some(super::PersonMetadata {
                    biography: Some("演员甲的生平介绍".to_owned()),
                    birthday: Some("1970-01-01".to_owned()),
                    deathday: None,
                    known_for_department: Some("Acting".to_owned()),
                    place_of_birth: Some("测试城市".to_owned()),
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                }),
            }],
        )
        .await?;

    let nfo = tokio::fs::read_to_string(person_dir.join("person.nfo")).await?;
    assert!(nfo.contains("<biography>演员甲的生平介绍</biography>"));
    assert!(nfo.contains("<birthday>1970-01-01</birthday>"));
    assert!(nfo.contains("<knownfor>Acting</knownfor>"));
    assert!(nfo.contains("<placeofbirth>测试城市</placeofbirth>"));
    Ok(())
}

#[tokio::test]
async fn local_person_metadata_nfo_uses_local_identity_type()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let actor = super::StoredActor {
        id: Some("local-test".to_owned()),
        name: "本地演员".to_owned(),
        provider: String::new(),
        person_key: None,
        lux_person_id: None,
        identities: Vec::new(),
        character: None,
        order: Some(0),
        image_file: None,
        pending_assets: Vec::new(),
        person: Some(super::PersonMetadata {
            biography: Some("本地演员简介".to_owned()),
            birthday: None,
            deathday: None,
            known_for_department: None,
            place_of_birth: None,
            provider_ids: BTreeMap::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            production_locations: Vec::new(),
            premiere_date: None,
            production_year: None,
            taglines: Vec::new(),
        }),
    };

    service.write_person_nfo_for_actor(&actor).await?;

    let nfo_path =
        people_directory(config.path(), "本地演员", "local", "local-test")?.join(super::PERSON_NFO);
    let nfo = tokio::fs::read_to_string(nfo_path).await?;
    assert!(nfo.contains("<uniqueid type=\"local\">local-test</uniqueid>"));
    assert!(nfo.contains("<biography>本地演员简介</biography>"));
    Ok(())
}

#[tokio::test]
async fn provider_scoped_people_images_do_not_collide_on_numeric_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let tmdb_dir = people_directory(config.path(), "甲演员", "tmdb", "9")?;
    let imdb_dir = people_directory(config.path(), "乙演员", "imdb", "9")?;
    tokio::fs::create_dir_all(&tmdb_dir).await?;
    tokio::fs::create_dir_all(&imdb_dir).await?;
    tokio::fs::write(tmdb_dir.join("folder.png"), b"tmdb-image").await?;
    tokio::fs::write(imdb_dir.join("folder.png"), b"imdb-image").await?;

    let service = PeopleService::new(config.path().to_owned());
    for (item_id, provider, name) in [
        ("item-tmdb", "tmdb", "甲演员"),
        ("item-imdb", "imdb", "乙演员"),
    ] {
        service
            .persist_item_actors(
                item_id,
                provider,
                &[ActorCredit {
                    id: "9".to_owned(),
                    provider: None,
                    identities: Vec::new(),
                    name: name.to_owned(),
                    character: None,
                    order: Some(0),
                    profile_url: None,
                    person: None,
                }],
            )
            .await?;
    }

    let tmdb = service
        .profile_image_for_provider(Some("tmdb"), "9")
        .await?
        .ok_or("missing tmdb image")?;
    let imdb = service
        .profile_image_for_provider(Some("imdb"), "9")
        .await?
        .ok_or("missing imdb image")?;
    assert_eq!(tmdb.path, tmdb_dir.join("folder.png"));
    assert_eq!(imdb.path, imdb_dir.join("folder.png"));
    assert_ne!(tmdb.path, imdb.path);
    Ok(())
}

#[tokio::test]
async fn list_reads_the_legacy_relationship_layout() -> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let legacy_items = config.path().join("people/items");
    tokio::fs::create_dir_all(&legacy_items).await?;
    tokio::fs::write(
        legacy_items.join("item-1.json"),
        r#"[{"id":"9","name":"旧演员","character":"旧角色","order":0,"imageFile":null}]"#
            .as_bytes(),
    )
    .await?;

    let actors = PeopleService::new(config.path().to_owned())
        .list_item_actors("item-1")
        .await?;
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].name, "旧演员");
    assert_eq!(actors[0].character.as_deref(), Some("旧角色"));
    Ok(())
}

#[tokio::test]
async fn persist_rejects_a_symlinked_metadata_parent() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let config = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    symlink(outside.path(), config.path().join("metadata"))?;
    let error = PeopleService::new(config.path().to_owned())
        .persist_item_actors(
            "item-1",
            "TMDb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: None,
                order: None,
                profile_url: None,
                person: None,
            }],
        )
        .await
        .expect_err("symlinked metadata parent must be rejected");
    assert!(matches!(error, PeopleError::Symlink(_)));
    Ok(())
}

#[tokio::test]
async fn local_actor_without_provider_id_is_kept_without_person_assets()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let count = service
        .persist_item_actors(
            "item-local",
            "local",
            &[ActorCredit {
                id: String::new(),
                provider: None,
                identities: Vec::new(),
                name: "本地演员".to_owned(),
                character: Some("本地角色".to_owned()),
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;

    assert_eq!(count, 1);
    let relation = library_item_directory(config.path(), "item-local")?.join("people.json");
    let relation: serde_json::Value = serde_json::from_slice(&tokio::fs::read(relation).await?)?;
    assert_eq!(relation["actors"][0]["name"], "本地演员");
    assert!(relation["actors"][0]["id"].is_null());
    assert!(!config.path().join("metadata/people").exists());

    let actors = service.list_item_actors("item-local").await?;
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].name, "本地演员");
    assert!(actors[0].image_url.is_none());
    Ok(())
}

#[tokio::test]
async fn legacy_shared_profile_asset_is_materialized_in_person_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let shared_relative = "people/assets/legacy-hash.png";
    let shared_path = config.path().join("metadata").join(shared_relative);
    tokio::fs::create_dir_all(shared_path.parent().ok_or("missing shared parent")?).await?;
    tokio::fs::write(&shared_path, b"same-image").await?;
    let person_key = super::person_key_for_identities(&[PersonIdentity {
        provider: "tmdb".to_owned(),
        id: "9".to_owned(),
    }])
    .ok_or("missing person key")?;
    let index_path = people_index_path_for_provider(config.path(), "tmdb", "9")?;
    tokio::fs::create_dir_all(index_path.parent().ok_or("missing index parent")?).await?;
    tokio::fs::write(
        &index_path,
        serde_json::to_vec(&serde_json::json!({
            "imagePath": shared_relative,
            "personKey": person_key,
        }))?,
    )
    .await?;

    service
        .persist_item_actors(
            "item-shared-profile",
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;

    let relation_path =
        library_item_directory(config.path(), "item-shared-profile")?.join("people.json");
    let relation: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
    assert_eq!(relation["actors"][0]["imageFile"], "folder.png");

    let person_dir = canonical_person_directory(config.path(), &person_key)?;
    let person_image = person_dir.join("folder.png");
    assert_eq!(tokio::fs::read(&person_image).await?, b"same-image");
    assert_eq!(
        tokio::fs::metadata(&person_image).await?.ino(),
        tokio::fs::metadata(shared_path).await?.ino()
    );
    Ok(())
}

#[tokio::test]
async fn uploaded_profile_image_is_written_in_person_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    service
        .update_person_image("9", "演员甲", Some("tmdb"), Some("image/png"), PNG_1X1)
        .await?;

    let person_key = super::person_key_for_identities(&[PersonIdentity {
        provider: "tmdb".to_owned(),
        id: "9".to_owned(),
    }])
    .ok_or("missing person key")?;
    let person_dir = canonical_person_directory(config.path(), &person_key)?;
    let person_image = person_dir.join("folder.png");
    assert_eq!(tokio::fs::read(&person_image).await?, PNG_1X1);
    assert!(!config.path().join("metadata/people/assets").exists());
    let index_path = people_index_path_for_provider(config.path(), "tmdb", "9")?;
    let index: serde_json::Value = serde_json::from_slice(&tokio::fs::read(index_path).await?)?;
    assert!(
        index["imagePath"]
            .as_str()
            .is_some_and(|path| path.ends_with("/folder.png"))
    );

    let image_inode = tokio::fs::metadata(&person_image).await?.ino();
    let index_path = people_index_path_for_provider(config.path(), "tmdb", "9")?;
    let index_inode = tokio::fs::metadata(&index_path).await?.ino();
    let legacy_index_path =
        crate::application::metadata_paths::people_index_path(config.path(), "9")?;
    let legacy_index_inode = tokio::fs::metadata(&legacy_index_path).await?.ino();

    service
        .update_person_image("9", "演员甲", Some("tmdb"), Some("image/png"), PNG_1X1)
        .await?;

    assert_eq!(tokio::fs::metadata(&person_image).await?.ino(), image_inode);
    assert_eq!(tokio::fs::metadata(&index_path).await?.ino(), index_inode);
    assert_eq!(
        tokio::fs::metadata(&legacy_index_path).await?.ino(),
        legacy_index_inode
    );
    Ok(())
}

#[tokio::test]
async fn person_nfo_supplements_missing_fields_without_replacing_existing_values()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let identities = vec![
        PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "9".to_owned(),
        },
        PersonIdentity {
            provider: "douban".to_owned(),
            id: "db-9".to_owned(),
        },
    ];
    service
        .persist_item_actors(
            "item-nfo-first",
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: identities.clone(),
                name: "演员甲".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: Some(super::PersonMetadata {
                    biography: Some("TMDb biography".to_owned()),
                    birthday: None,
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                }),
            }],
        )
        .await?;
    service
        .persist_item_actors(
            "item-nfo-second",
            "douban",
            &[ActorCredit {
                id: "db-9".to_owned(),
                provider: Some("douban".to_owned()),
                identities,
                name: "演员甲".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: Some(super::PersonMetadata {
                    biography: Some("Douban biography".to_owned()),
                    birthday: Some("1970-01-01".to_owned()),
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                }),
            }],
        )
        .await?;

    let person_key = super::person_key_for_identities(&[
        PersonIdentity {
            provider: "douban".to_owned(),
            id: "db-9".to_owned(),
        },
        PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "9".to_owned(),
        },
    ])
    .ok_or("missing person key")?;
    let nfo_path = canonical_person_directory(config.path(), &person_key)?.join("person.nfo");
    let nfo = tokio::fs::read_to_string(nfo_path).await?;
    assert!(nfo.contains("<biography>TMDb biography</biography>"));
    assert!(!nfo.contains("Douban biography"));
    assert!(nfo.contains("<birthday>1970-01-01</birthday>"));
    Ok(())
}

#[test]
fn person_nfo_appends_mdc_fields_without_duplicates_and_escapes_values() {
    let existing = "<?xml version=\"1.0\"?><person><name>旧姓名</name><genre>已有类型</genre><uniqueid type=\"tmdb\">9</uniqueid><custom>保留</custom></person>".as_bytes();
    let mut provider_ids = BTreeMap::new();
    provider_ids.insert("Tmdb".to_owned(), "9".to_owned());
    provider_ids.insert("Imdb".to_owned(), "nm<&>".to_owned());
    let metadata = super::PersonMetadata {
        biography: None,
        birthday: None,
        deathday: None,
        known_for_department: None,
        place_of_birth: None,
        provider_ids,
        genres: vec![
            "已有类型".to_owned(),
            "新 & 类型".to_owned(),
            "新 & 类型".to_owned(),
        ],
        tags: vec!["MDC".to_owned(), "MDC".to_owned()],
        production_locations: vec!["日本".to_owned()],
        premiere_date: Some("2000-01-02".to_owned()),
        production_year: Some(2000),
        taglines: vec!["A <tagline>".to_owned()],
    };

    let nfo = String::from_utf8(
        super::merge_person_nfo_bytes(existing, "新姓名", "tmdb", "9", Some(&metadata))
            .expect("valid person nfo"),
    )
    .expect("utf-8 nfo");

    assert!(nfo.contains("<name>旧姓名</name>"));
    assert!(nfo.contains("<custom>保留</custom>"));
    assert_eq!(
        nfo.matches("<uniqueid type=\"tmdb\">9</uniqueid>").count(),
        1
    );
    assert!(nfo.contains("<uniqueid type=\"imdb\">nm&lt;&amp;&gt;</uniqueid>"));
    assert_eq!(nfo.matches("<genre>已有类型</genre>").count(), 1);
    assert!(nfo.contains("<genre>新 &amp; 类型</genre>"));
    assert_eq!(nfo.matches("<tag>MDC</tag>").count(), 1);
    assert!(nfo.contains("<country>日本</country>"));
    assert!(nfo.contains("<premiered>2000-01-02</premiered>"));
    assert!(nfo.contains("<year>2000</year>"));
    assert!(nfo.contains("<tagline>A &lt;tagline&gt;</tagline>"));
}

#[test]
fn person_nfo_replacement_updates_known_fields_and_preserves_unknown_xml() {
    let existing = "<?xml version=\"1.0\"?><person><name>旧姓名</name><biography>旧简介</biography><genre>旧类型</genre><uniqueid type=\"imdb\">old-id</uniqueid><custom>保留</custom></person>".as_bytes();
    let metadata = super::PersonMetadata {
        biography: Some("新简介".to_owned()),
        birthday: None,
        deathday: None,
        known_for_department: None,
        place_of_birth: None,
        provider_ids: BTreeMap::new(),
        genres: vec!["新类型".to_owned()],
        tags: Vec::new(),
        production_locations: Vec::new(),
        premiere_date: None,
        production_year: None,
        taglines: Vec::new(),
    };

    let nfo = String::from_utf8(
        super::replace_person_nfo_bytes(existing, "新姓名", "local", "local-id", Some(&metadata))
            .expect("valid person nfo"),
    )
    .expect("utf-8 nfo");

    assert!(nfo.contains("<name>新姓名</name>"));
    assert!(!nfo.contains("旧姓名"));
    assert!(nfo.contains("<biography>新简介</biography>"));
    assert!(!nfo.contains("旧简介"));
    assert!(nfo.contains("<genre>新类型</genre>"));
    assert!(!nfo.contains("旧类型"));
    assert!(nfo.contains("<uniqueid type=\"local\">local-id</uniqueid>"));
    assert!(!nfo.contains("old-id"));
    assert!(nfo.contains("<custom>保留</custom>"));
}

#[tokio::test]
async fn uploaded_profile_index_wins_over_an_older_folder_variant()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let legacy_dir = people_directory(config.path(), "演员甲", "tmdb", "9")?;
    tokio::fs::create_dir_all(&legacy_dir).await?;
    tokio::fs::write(legacy_dir.join("folder.jpg"), b"old-image").await?;
    let service = PeopleService::new(config.path().to_owned());
    service
        .update_person_image("9", "演员甲", Some("tmdb"), Some("image/png"), PNG_1X1)
        .await?;
    service
        .persist_item_actors(
            "item-uploaded-profile",
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;

    let relation_path =
        library_item_directory(config.path(), "item-uploaded-profile")?.join("people.json");
    let relation: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
    assert_eq!(relation["actors"][0]["imageFile"], "folder.png");
    assert_eq!(
        tokio::fs::read(legacy_dir.join("folder.png")).await?,
        PNG_1X1
    );
    Ok(())
}

#[tokio::test]
async fn multiple_provider_identities_share_one_person_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let identities = vec![
        PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "124".to_owned(),
        },
        PersonIdentity {
            provider: "imdb".to_owned(),
            id: "nm123".to_owned(),
        },
    ];
    service
        .persist_item_actors(
            "item-multi-provider",
            "tmdb",
            &[ActorCredit {
                id: "124".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities,
                name: "演员甲".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;

    let relation_path =
        library_item_directory(config.path(), "item-multi-provider")?.join("people.json");
    let relation: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
    let person_key = relation["actors"][0]["personKey"]
        .as_str()
        .ok_or("missing canonical person key")?;
    let person_dir = canonical_person_directory(config.path(), person_key)?;
    assert!(person_dir.join("person.nfo").exists());
    assert!(!config.path().join("metadata/people/演").exists());
    Ok(())
}

#[tokio::test]
async fn nfo_relation_tracks_source_revision_and_reuses_it()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let first = [1_u8, 2, 3];
    let second = [4_u8, 5, 6];
    let actors = [ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    }];

    service
        .persist_nfo_item_actors("item-1", "tmdb", &actors, &first)
        .await?;
    let relation_path = library_item_directory(config.path(), "item-1")?.join("people.json");
    let relation: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
    assert_eq!(relation["actors"][0]["pendingAssets"][0], "profileImage");
    assert_eq!(relation["generation"], 1);
    assert!(
        service
            .item_actor_relation_is_current("item-1", &first)
            .await?
    );
    assert!(
        !service
            .item_actor_relation_is_current("item-1", &second)
            .await?
    );
    service
        .persist_nfo_item_actors("item-1", "tmdb", &actors, &second)
        .await?;
    let relation: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(library_item_directory(config.path(), "item-1")?.join("people.json"))
            .await?,
    )?;
    assert_eq!(relation["generation"], 2);
    Ok(())
}

#[tokio::test]
async fn nfo_relation_current_requires_matching_persisted_credit_revision()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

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
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind("item-1")
    .bind(library.id.to_string())
    .bind("测试电影")
    .bind("测试电影")
    .execute(database.pool())
    .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let source_fingerprint = [1_u8; 32];
    let actors = [ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    }];

    service
        .persist_nfo_item_actors("item-1", "tmdb", &actors, &source_fingerprint)
        .await?;
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-1").await?;

    let enriched_actor = ActorCredit {
        id: "9".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: Some(PersonMetadata {
            biography: Some("在线补全的人物简介".to_owned()),
            ..PersonMetadata::default()
        }),
    };
    service
        .update_item_actor_metadata("item-1", "tmdb", &[enriched_actor])
        .await?;
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-1").await?;

    service
        .update_person_metadata(
            &[library.id.to_string()],
            "9",
            PersonMetadataUpdate {
                name: "演员甲".to_owned(),
                biography: Some("人物资料更新后的简介".to_owned()),
                ..PersonMetadataUpdate::default()
            },
        )
        .await?;
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-1").await?;

    assert!(
        service
            .item_actor_relation_is_current("item-1", &source_fingerprint)
            .await?
    );
    assert!(service.nfo_relation_snapshot_is_current("item-1").await?);

    sqlx::query("UPDATE person_index_item_state SET relation_checksum = NULL WHERE item_id = ?")
        .bind("item-1")
        .execute(database.pool())
        .await?;
    assert!(
        !service
            .item_actor_relation_is_current("item-1", &source_fingerprint)
            .await?,
        "legacy checksum-free index state must be rebuilt"
    );
    assert!(!service.nfo_relation_snapshot_is_current("item-1").await?);
    service
        .persist_nfo_item_actors("item-1", "tmdb", &actors, &source_fingerprint)
        .await?;
    assert!(service.nfo_relation_snapshot_is_current("item-1").await?);

    let relation_path = library_item_directory(&config.config_dir, "item-1")?.join("people.json");
    let relation_bytes = tokio::fs::read(&relation_path).await?;
    let changed_bytes = [relation_bytes.as_slice(), b"\n"].concat();
    tokio::fs::write(&relation_path, changed_bytes).await?;
    assert!(
        !service
            .item_actor_relation_is_current("item-1", &source_fingerprint)
            .await?,
        "changed relation bytes must be stale even when the source fingerprint is unchanged"
    );
    assert!(
        !service.nfo_relation_snapshot_is_current("item-1").await?,
        "NFO relation reuse must compare the persisted relation checksum"
    );
    tokio::fs::write(&relation_path, &relation_bytes).await?;
    assert!(service.nfo_relation_snapshot_is_current("item-1").await?);

    database.clear_person_credits("item-1").await?;

    assert!(
        !service
            .item_actor_relation_is_current("item-1", &source_fingerprint)
            .await?,
        "relation file alone must not hide a missing credit-index revision"
    );

    service
        .persist_nfo_item_actors("item-1", "tmdb", &actors, &source_fingerprint)
        .await?;
    assert!(
        service
            .item_actor_relation_is_current("item-1", &source_fingerprint)
            .await?
    );
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn relation_rebuild_does_not_skip_changed_bytes_with_same_source_fingerprint()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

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
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind("item-rebuild")
    .bind(library.id.to_string())
    .bind("测试电影")
    .bind("测试电影")
    .execute(database.pool())
    .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let source_fingerprint = [1_u8, 2, 3];
    let actors = [ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: Some("角色甲".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    }];
    service
        .persist_nfo_item_actors("item-rebuild", "tmdb", &actors, &source_fingerprint)
        .await?;
    service.rebuild_person_credit_index().await?;

    let relation_path =
        library_item_directory(&config.config_dir, "item-rebuild")?.join("people.json");
    let relation_bytes = tokio::fs::read(&relation_path).await?;
    let mut relation: serde_json::Value = serde_json::from_slice(&relation_bytes)?;
    relation["actors"][0]["name"] = serde_json::Value::String("演员乙".to_owned());
    tokio::fs::write(&relation_path, serde_json::to_vec_pretty(&relation)?).await?;

    sqlx::query("UPDATE person_index_item_state SET updated_at = 1 WHERE item_id = ?")
        .bind("item-rebuild")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "UPDATE person_index_rebuild_jobs
         SET status = 'QUEUED', cursor_id = NULL, processed_count = 1,
             total_count = 1, cancel_requested = 0, run_token = NULL
         WHERE library_id = ?",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    assert_eq!(service.rebuild_person_credit_index().await?, 1);
    let updated_at: i64 =
        sqlx::query_scalar("SELECT updated_at FROM person_index_item_state WHERE item_id = ?")
            .bind("item-rebuild")
            .fetch_one(database.pool())
            .await?;
    assert!(
        updated_at > 1,
        "changed snapshot bytes must trigger rebuilding"
    );
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-rebuild").await?;
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn local_nfo_page_coalesces_duplicate_person_asset_persistence()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let deferred = DeferredNfoActorCredits::default();
    let actor = ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: Some("角色甲".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    };

    assert_eq!(
        service
            .persist_nfo_item_actors_deferred(
                "item-a",
                "tmdb",
                std::slice::from_ref(&actor),
                &[1, 2, 3],
                &deferred,
            )
            .await?
            .stored_count,
        1
    );

    let first_relation: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(library_item_directory(config.path(), "item-a")?.join("people.json"))
            .await?,
    )?;
    let person_key = first_relation["actors"][0]["personKey"]
        .as_str()
        .ok_or("missing resolved person key")?;
    let person_nfo = canonical_person_directory(config.path(), person_key)?.join("person.nfo");
    let first_inode = tokio::fs::metadata(&person_nfo).await?.ino();

    assert_eq!(
        service
            .persist_nfo_item_actors_deferred(
                "item-b",
                "tmdb",
                std::slice::from_ref(&actor),
                &[4, 5, 6],
                &deferred,
            )
            .await?
            .stored_count,
        1
    );
    assert_eq!(
        tokio::fs::metadata(&person_nfo).await?.ino(),
        first_inode,
        "the same page should persist duplicate person assets only once"
    );

    for item_id in ["item-a", "item-b"] {
        let relation_path = library_item_directory(config.path(), item_id)?.join("people.json");
        let relation: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
        assert_eq!(relation["actors"].as_array().map(Vec::len), Some(1));
    }

    let changed_actor = ActorCredit {
        person: Some(PersonMetadata {
            biography: Some("新增人物简介".to_owned()),
            ..PersonMetadata::default()
        }),
        ..actor.clone()
    };
    service
        .persist_nfo_item_actors_deferred("item-c", "tmdb", &[changed_actor], &[7, 8, 9], &deferred)
        .await?;
    let updated_metadata = tokio::fs::metadata(&person_nfo).await?;
    assert_ne!(updated_metadata.ino(), first_inode);
    assert!(
        tokio::fs::read_to_string(&person_nfo)
            .await?
            .contains("<biography>新增人物简介</biography>")
    );

    Ok(())
}

#[tokio::test]
async fn local_nfo_page_name_and_identity_changes_do_not_reuse_cached_person_assets()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let canonical_person = database
        .resolve_or_create_canonical_person(
            "演员甲",
            "aaa",
            "10",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"method":"test"}"#,
        )
        .await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let deferred = DeferredNfoActorCredits::default();
    let actor = ActorCredit {
        id: "10".to_owned(),
        provider: Some("aaa".to_owned()),
        identities: vec![PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "9".to_owned(),
        }],
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };

    service
        .persist_nfo_item_actors_deferred(
            "item-identity-first",
            "tmdb",
            std::slice::from_ref(&actor),
            &[1],
            &deferred,
        )
        .await?;
    let renamed_actor = ActorCredit {
        name: "演员甲更名".to_owned(),
        ..actor.clone()
    };
    service
        .persist_nfo_item_actors_deferred(
            "item-name-changed",
            "tmdb",
            std::slice::from_ref(&renamed_actor),
            &[2],
            &deferred,
        )
        .await?;
    let renamed_person_dir = lux_person_directory(
        &config.config_dir,
        &renamed_actor.name,
        &canonical_person.id,
    )?;
    let person_nfo = renamed_person_dir.join(PERSON_NFO);
    assert!(
        tokio::fs::read_to_string(&person_nfo)
            .await?
            .contains("<name>演员甲更名</name>"),
        "a changed person name must persist assets in the renamed person directory"
    );
    let first_nfo_inode = tokio::fs::metadata(&person_nfo).await?.ino();

    let actor_with_new_identity = ActorCredit {
        identities: vec![
            PersonIdentity {
                provider: "tmdb".to_owned(),
                id: "9".to_owned(),
            },
            PersonIdentity {
                provider: "zeta".to_owned(),
                id: "99".to_owned(),
            },
        ],
        ..renamed_actor
    };
    service
        .persist_nfo_item_actors_deferred(
            "item-identity-second",
            "tmdb",
            &[actor_with_new_identity],
            &[2],
            &deferred,
        )
        .await?;

    let relation: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(
            library_item_directory(&config.config_dir, "item-identity-second")?.join("people.json"),
        )
        .await?,
    )?;
    assert_eq!(
        relation["actors"][0]["personKey"], canonical_person.id,
        "the additional identity must resolve to the same canonical person"
    );
    assert_ne!(
        tokio::fs::metadata(&person_nfo).await?.ino(),
        first_nfo_inode
    );
    assert!(
        tokio::fs::read_to_string(person_nfo)
            .await?
            .contains("<uniqueid type=\"zeta\">99</uniqueid>"),
        "a changed identity set must not reuse the prior page asset result"
    );
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn local_nfo_person_asset_batch_isolates_failures_between_people()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let deferred = DeferredNfoActorCredits::default();
    let profiles = config.path().join("people/profiles");
    tokio::fs::create_dir_all(&profiles).await?;
    tokio::fs::write(profiles.join("9.png"), PNG_1X1).await?;
    tokio::fs::write(profiles.join("11.png"), PNG_1X1).await?;

    let indexed_profile = Path::new("people/assets/provider-seed.png");
    let indexed_profile_path = metadata_root(config.path()).join(indexed_profile);
    tokio::fs::create_dir_all(
        indexed_profile_path
            .parent()
            .ok_or("indexed profile path has no parent")?,
    )
    .await?;
    tokio::fs::write(&indexed_profile_path, PNG_1X1).await?;
    let readable_provider_index = people_index_path_for_provider(config.path(), "aaa", "10")?;
    tokio::fs::create_dir_all(
        readable_provider_index
            .parent()
            .ok_or("readable provider index path has no parent")?,
    )
    .await?;
    tokio::fs::write(
        &readable_provider_index,
        serde_json::to_vec(&serde_json::json!({
            "imagePath": indexed_profile.to_string_lossy(),
        }))?,
    )
    .await?;
    let broken_index = people_index_path_for_provider(config.path(), "tmdb", "10")?;
    tokio::fs::create_dir_all(
        broken_index
            .parent()
            .ok_or("provider index path has no parent")?,
    )
    .await?;
    let index_target = config.path().join("index-target.json");
    tokio::fs::write(&index_target, b"{}").await?;
    tokio::fs::symlink(index_target, &broken_index).await?;

    let actors =
        [("9", "演员甲"), ("10", "演员乙"), ("11", "演员丙")].map(|(id, name)| ActorCredit {
            id: id.to_owned(),
            provider: None,
            identities: if id == "10" {
                vec![
                    PersonIdentity {
                        provider: "aaa".to_owned(),
                        id: id.to_owned(),
                    },
                    PersonIdentity {
                        provider: "tmdb".to_owned(),
                        id: id.to_owned(),
                    },
                ]
            } else {
                Vec::new()
            },
            name: name.to_owned(),
            character: None,
            order: None,
            profile_url: None,
            person: None,
        });

    let report = service
        .persist_nfo_item_actors_deferred("item-assets", "tmdb", &actors, &[1, 2, 3], &deferred)
        .await?;
    assert_eq!(report.stored_count, 3);
    assert!(report.pending_assets.iter().any(|item_id| item_id == "10"));

    let relation_path = library_item_directory(config.path(), "item-assets")?.join("people.json");
    let relation: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(relation_path).await?)?;
    let stored_actors = relation["actors"].as_array().ok_or("missing actors")?;
    assert_eq!(stored_actors.len(), 3);
    for name in ["演员甲", "演员丙"] {
        let actor = stored_actors
            .iter()
            .find(|actor| actor["name"] == name)
            .ok_or("missing successfully persisted actor")?;
        let person_key = actor["personKey"].as_str().ok_or("missing person key")?;
        assert!(
            canonical_person_directory(config.path(), person_key)?
                .join("person.nfo")
                .exists()
        );
    }
    let failed_actor = stored_actors
        .iter()
        .find(|actor| actor["name"] == "演员乙")
        .ok_or("missing isolated failed actor")?;
    assert!(
        failed_actor["pendingAssets"]
            .as_array()
            .is_some_and(|pending| pending.iter().any(|asset| asset == PENDING_PERSON_INDEX))
    );
    Ok(())
}

#[tokio::test]
async fn local_nfo_person_assets_keep_page_concurrency_at_four()
-> Result<(), Box<dyn std::error::Error>> {
    const PERSON_COUNT: usize = 8;
    const EXPECTED_CONCURRENCY: usize = LOCAL_NFO_PERSON_ASSET_BATCH_CONCURRENCY;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let mut deferred = DeferredNfoActorCredits::default();
    let (started, mut started_receiver) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    deferred.person_asset_test_probe = Some(LocalNfoPersonAssetConcurrencyProbe {
        started,
        release: Arc::clone(&release),
        active: Arc::clone(&active),
        max_active: Arc::clone(&max_active),
    });

    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..PERSON_COUNT {
        let service = service.clone();
        let deferred = deferred.clone();
        let item_id = format!("item-concurrency-{index}");
        let actor = ActorCredit {
            id: (index + 1).to_string(),
            provider: None,
            identities: Vec::new(),
            name: format!("演员{index}"),
            character: None,
            order: None,
            profile_url: None,
            person: None,
        };
        tasks.spawn(async move {
            service
                .persist_nfo_item_actors_deferred(
                    &item_id,
                    "tmdb",
                    &[actor],
                    &[index as u8],
                    &deferred,
                )
                .await
        });
    }

    for _ in 0..EXPECTED_CONCURRENCY {
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), started_receiver.recv(),)
                .await?,
            Some(()),
            "expected each available page permit to admit one person asset task"
        );
    }
    assert_eq!(active.load(Ordering::SeqCst), EXPECTED_CONCURRENCY);
    assert!(
        deferred.person_asset_permits.try_acquire().is_err(),
        "all page permits should remain held while the admitted tasks are blocked"
    );

    release.add_permits(PERSON_COUNT);
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result??.stored_count, 1);
    }
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(max_active.load(Ordering::SeqCst), EXPECTED_CONCURRENCY);
    Ok(())
}

#[tokio::test]
async fn local_nfo_person_nfo_and_provider_index_skip_unchanged_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let actor = ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: None,
        profile_url: None,
        person: None,
    };

    service
        .persist_nfo_item_actors("item-first", "tmdb", std::slice::from_ref(&actor), &[1])
        .await?;
    let first_relation: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(library_item_directory(config.path(), "item-first")?.join("people.json"))
            .await?,
    )?;
    let person_key = first_relation["actors"][0]["personKey"]
        .as_str()
        .ok_or("missing resolved person key")?;
    let person_dir = canonical_person_directory(config.path(), person_key)?;
    let person_nfo = person_dir.join("person.nfo");
    let first_nfo_inode = tokio::fs::metadata(&person_nfo).await?.ino();
    tokio::fs::write(person_dir.join("folder.png"), PNG_1X1).await?;

    service
        .persist_nfo_item_actors("item-second", "tmdb", std::slice::from_ref(&actor), &[2])
        .await?;
    assert_eq!(
        tokio::fs::metadata(&person_nfo).await?.ino(),
        first_nfo_inode,
        "an unchanged person NFO must not be atomically replaced"
    );

    let provider_index = people_index_path_for_provider(config.path(), "tmdb", "9")?;
    let first_index_inode = tokio::fs::metadata(&provider_index).await?.ino();
    service
        .persist_nfo_item_actors("item-third", "tmdb", &[actor], &[3])
        .await?;
    assert_eq!(
        tokio::fs::metadata(provider_index).await?.ino(),
        first_index_inode,
        "an unchanged provider index must not be atomically replaced"
    );
    Ok(())
}

#[tokio::test]
async fn local_nfo_lux_person_canonical_index_skips_unchanged_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let person_key = "lux-000001";
    let person_dir = lux_person_directory(config.path(), "演员甲", person_key)?;
    tokio::fs::create_dir_all(&person_dir).await?;
    tokio::fs::write(person_dir.join("folder.png"), PNG_1X1).await?;

    let actor = ActorCredit {
        id: "9".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: None,
        profile_url: None,
        person: None,
    };
    let identities = [PersonIdentity {
        provider: "tmdb".to_owned(),
        id: "9".to_owned(),
    }];
    let index_path = people_index_path(config.path(), person_key)?;

    service
        .persist_person_assets(&actor, "tmdb", "9", Some(person_key), &identities)
        .await;
    let first_index_inode = tokio::fs::metadata(&index_path).await?.ino();
    service
        .persist_person_assets(&actor, "tmdb", "9", Some(person_key), &identities)
        .await;
    assert_eq!(
        tokio::fs::metadata(&index_path).await?.ino(),
        first_index_inode,
        "an unchanged canonical person index must not be atomically replaced"
    );

    let nfo_path = person_dir.join(PERSON_NFO);
    let first_nfo_inode = tokio::fs::metadata(&nfo_path).await?.ino();
    let updated_actor = ActorCredit {
        person: Some(PersonMetadata {
            biography: Some("新增人物简介".to_owned()),
            ..PersonMetadata::default()
        }),
        ..actor
    };
    service
        .persist_person_assets(&updated_actor, "tmdb", "9", Some(person_key), &identities)
        .await;
    assert_ne!(tokio::fs::metadata(&nfo_path).await?.ino(), first_nfo_inode);
    assert!(
        tokio::fs::read_to_string(nfo_path)
            .await?
            .contains("<biography>新增人物简介</biography>")
    );
    assert_eq!(
        tokio::fs::metadata(index_path).await?.ino(),
        first_index_inode,
        "metadata-only changes must leave unchanged canonical index bytes in place"
    );
    Ok(())
}

#[tokio::test]
async fn deferred_nfo_actor_credits_become_current_after_batch_flush()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    for item_id in ["item-a", "item-b"] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await?;
    }
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let actors = [ActorCredit {
        id: "9".to_owned(),
        provider: None,
        identities: Vec::new(),
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    }];
    let fingerprint_a = [1_u8, 2, 3];
    let fingerprint_b = [4_u8, 5, 6];
    let deferred_credits = DeferredNfoActorCredits::default();
    service
        .persist_nfo_item_actors_deferred(
            "item-a",
            "tmdb",
            &actors,
            &fingerprint_a,
            &deferred_credits,
        )
        .await?;
    service
        .persist_nfo_item_actors_deferred(
            "item-b",
            "tmdb",
            &actors,
            &fingerprint_b,
            &deferred_credits,
        )
        .await?;

    assert!(
        !service
            .item_actor_relation_is_current("item-a", &fingerprint_a)
            .await?
    );
    assert!(
        library_item_directory(config.config_dir.as_path(), "item-a")?
            .join("people.json")
            .exists()
    );

    assert!(
        service
            .flush_deferred_nfo_actor_credits(&deferred_credits)
            .await
            .is_empty()
    );

    assert!(
        service
            .item_actor_relation_is_current("item-a", &fingerprint_a)
            .await?
    );
    assert!(
        service
            .item_actor_relation_is_current("item-b", &fingerprint_b)
            .await?
    );
    for item_id in ["item-a", "item-b"] {
        assert_relation_checksum_matches_file(&database, &config.config_dir, item_id).await?;
    }
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn deferred_relation_credit_failure_preserves_snapshot_for_retry()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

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
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('item-retry', ?, 'MOVIE', 'Retry', 'Retry', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let actors = [ActorCredit {
        id: "actor-9".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: vec![PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "actor-9".to_owned(),
        }],
        name: "演员甲".to_owned(),
        character: Some("角色甲".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    }];
    let source_fingerprint = [7_u8, 8, 9];
    let deferred_credits = DeferredNfoActorCredits::default();
    service
        .persist_nfo_item_actors_deferred(
            "item-retry",
            "tmdb",
            &actors,
            &source_fingerprint,
            &deferred_credits,
        )
        .await?;

    sqlx::query(
        "CREATE TRIGGER reject_relation_credit_state
         BEFORE INSERT ON person_index_item_state
         WHEN NEW.item_id = 'item-retry'
         BEGIN SELECT RAISE(ABORT, 'injected relation state failure'); END",
    )
    .execute(database.pool())
    .await?;
    let failures = service
        .flush_deferred_nfo_actor_credits(&deferred_credits)
        .await;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].item_ids, ["item-retry"]);
    let failed_credit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id = 'item-retry'",
    )
    .fetch_one(database.pool())
    .await?;
    let failed_state_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_index_item_state WHERE item_id = 'item-retry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        failed_credit_count, 0,
        "the failed DB chunk must roll back credits"
    );
    assert_eq!(
        failed_state_count, 0,
        "the failed DB chunk must roll back relation revision state"
    );

    let relation_path =
        library_item_directory(&config.config_dir, "item-retry")?.join("people.json");
    assert!(
        relation_path.exists(),
        "the relation snapshot survives DB failure"
    );
    assert!(
        !service
            .item_actor_relation_is_current("item-retry", &source_fingerprint)
            .await?,
        "the checksum mismatch must make the partially persisted revision stale"
    );

    sqlx::query("DROP TRIGGER reject_relation_credit_state")
        .execute(database.pool())
        .await?;
    assert!(
        service
            .flush_deferred_nfo_actor_credits(&deferred_credits)
            .await
            .is_empty(),
        "the same deferred snapshot should be retryable after the storage fault clears"
    );
    assert!(
        service
            .flush_deferred_nfo_actor_credits(&deferred_credits)
            .await
            .is_empty(),
        "a repeated flush after success should be an idempotent no-op"
    );
    assert!(
        service
            .item_actor_relation_is_current("item-retry", &source_fingerprint)
            .await?
    );
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-retry").await?;

    service
        .persist_nfo_item_actors_deferred(
            "item-retry",
            "tmdb",
            &actors,
            &source_fingerprint,
            &deferred_credits,
        )
        .await?;
    assert!(
        service
            .flush_deferred_nfo_actor_credits(&deferred_credits)
            .await
            .is_empty(),
        "replaying the same relation update should remain idempotent"
    );
    let credit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id = 'item-retry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(credit_count, 1);
    assert_relation_checksum_matches_file(&database, &config.config_dir, "item-retry").await?;

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn deferred_relation_credit_failure_recovers_from_snapshot_after_restart()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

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
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('item-restart-recovery', ?, 'MOVIE', 'Restart', 'Restart', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let actors = [ActorCredit {
        id: "actor-restart".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: vec![PersonIdentity {
            provider: "tmdb".to_owned(),
            id: "actor-restart".to_owned(),
        }],
        name: "演员乙".to_owned(),
        character: Some("角色乙".to_owned()),
        order: Some(0),
        profile_url: None,
        person: None,
    }];
    let source_fingerprint = [17_u8; 32];
    let deferred_credits = DeferredNfoActorCredits::default();
    service
        .persist_nfo_item_actors_deferred(
            "item-restart-recovery",
            "tmdb",
            &actors,
            &source_fingerprint,
            &deferred_credits,
        )
        .await?;

    sqlx::query(
        "CREATE TRIGGER reject_restart_relation_credit_state
         BEFORE INSERT ON person_index_item_state
         WHEN NEW.item_id = 'item-restart-recovery'
         BEGIN SELECT RAISE(ABORT, 'injected relation state failure'); END",
    )
    .execute(database.pool())
    .await?;
    let failures = service
        .flush_deferred_nfo_actor_credits(&deferred_credits)
        .await;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].item_ids, ["item-restart-recovery"]);

    let relation_path =
        library_item_directory(&config.config_dir, "item-restart-recovery")?.join("people.json");
    let relation_bytes = tokio::fs::read(&relation_path).await?;
    let relation_checksum = relation_snapshot_checksum(&relation_bytes);
    assert!(
        !service
            .nfo_relation_snapshot_is_current("item-restart-recovery")
            .await?,
        "the durable relation snapshot must remain stale until its credit/index transaction commits"
    );

    // Lose the page-local retry queue and all service state as a process restart would.
    drop(deferred_credits);
    drop(service);
    database.close().await;

    let restarted_database = Database::connect(&config).await?;
    sqlx::query("DROP TRIGGER reject_restart_relation_credit_state")
        .execute(restarted_database.pool())
        .await?;
    let restarted_relation_bytes = tokio::fs::read(&relation_path).await?;
    assert_eq!(
        relation_snapshot_checksum(&restarted_relation_bytes),
        relation_checksum,
        "the recovery snapshot must survive the service and database restart"
    );
    let restarted_service =
        PeopleService::new(config.config_dir.clone()).with_database(restarted_database.clone());
    assert!(
        !restarted_service
            .nfo_relation_snapshot_is_current("item-restart-recovery")
            .await?,
        "a new service instance must detect the persisted snapshot/index mismatch"
    );

    assert_eq!(restarted_service.rebuild_person_credit_index().await?, 1);
    assert!(
        restarted_service
            .nfo_relation_snapshot_is_current("item-restart-recovery")
            .await?,
        "the existing person index rebuild must reconcile the durable snapshot"
    );
    let stored_checksum: String = sqlx::query_scalar(
        "SELECT relation_checksum FROM person_index_item_state
         WHERE item_id = 'item-restart-recovery'",
    )
    .fetch_one(restarted_database.pool())
    .await?;
    assert_eq!(stored_checksum, relation_checksum);
    let credit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id = 'item-restart-recovery'",
    )
    .fetch_one(restarted_database.pool())
    .await?;
    assert_eq!(credit_count, 1);

    restarted_database.close().await;
    Ok(())
}

#[tokio::test]
async fn deferred_nfo_person_manifests_share_one_restore_pending_write()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{config::Config, storage::Database};

    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());
    let deferred_credits = DeferredNfoActorCredits::default();
    let identities_a = [PersonIdentity {
        provider: "tmdb".to_owned(),
        id: "person-a".to_owned(),
    }];
    let identities_b = [PersonIdentity {
        provider: "tmdb".to_owned(),
        id: "person-b".to_owned(),
    }];
    let person_dir_a = lux_person_directory(&config.config_dir, "演员甲", "lux-000001")?;
    let person_dir_b = lux_person_directory(&config.config_dir, "演员乙", "lux-000002")?;
    let actor_a = ActorCredit {
        id: "person-a".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: identities_a.to_vec(),
        name: "演员甲".to_owned(),
        character: None,
        order: Some(0),
        profile_url: None,
        person: None,
    };
    let actor_b = ActorCredit {
        id: "person-b".to_owned(),
        provider: Some("tmdb".to_owned()),
        identities: identities_b.to_vec(),
        name: "演员乙".to_owned(),
        character: None,
        order: Some(1),
        profile_url: None,
        person: None,
    };

    database.reset_query_count();
    let (result_a, result_b) = tokio::join!(
        service.persist_person_assets_with_deferred_manifest(
            &actor_a,
            "tmdb",
            "person-a",
            Some("lux-000001"),
            &identities_a,
            Some(&deferred_credits),
        ),
        service.persist_person_assets_with_deferred_manifest(
            &actor_b,
            "tmdb",
            "person-b",
            Some("lux-000002"),
            &identities_b,
            Some(&deferred_credits),
        )
    );
    assert!(
        !result_a
            .pending_assets
            .iter()
            .any(|asset| asset == PENDING_PERSON_MANIFEST)
    );
    assert!(
        !result_b
            .pending_assets
            .iter()
            .any(|asset| asset == PENDING_PERSON_MANIFEST)
    );

    assert_eq!(database.query_count(), 1);
    assert!(person_dir_a.join(PERSON_MANIFEST).is_file());
    assert!(person_dir_b.join(PERSON_MANIFEST).is_file());
    let manifest_a: PersonManifest =
        serde_json::from_slice(&tokio::fs::read(person_dir_a.join(PERSON_MANIFEST)).await?)?;
    let manifest_b: PersonManifest =
        serde_json::from_slice(&tokio::fs::read(person_dir_b.join(PERSON_MANIFEST)).await?)?;
    assert_eq!(manifest_a.identities, identities_a);
    assert_eq!(manifest_b.identities, identities_b);
    assert!(!manifest_a.checksum.is_empty());
    assert!(!manifest_b.checksum.is_empty());

    database.reset_query_count();
    service
        .persist_person_manifest(
            &person_dir_a,
            "lux-000001",
            "演员甲",
            "tmdb",
            &identities_a,
            PersonManifestWriteOptions {
                metadata: None,
                deferred_restore_pending: Some(&DeferredNfoActorCredits::default()),
            },
        )
        .await?;
    assert_eq!(
        database.query_count(),
        0,
        "unchanged manifest checksums must not mark restore pending"
    );

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn nfo_relation_keeps_actor_when_person_assets_fail() -> Result<(), Box<dyn std::error::Error>>
{
    let config = tempfile::tempdir()?;
    let person_dir = people_directory(config.path(), "演员甲", "tmdb", "9")?;
    tokio::fs::create_dir_all(person_dir.parent().ok_or("missing person parent")?).await?;
    tokio::fs::write(&person_dir, b"directory replacement").await?;

    let service = PeopleService::new(config.path().to_owned());
    let report = service
        .persist_nfo_item_actors(
            "item-1",
            "tmdb",
            &[ActorCredit {
                id: "9".to_owned(),
                provider: None,
                identities: Vec::new(),
                name: "演员甲".to_owned(),
                character: Some("角色甲".to_owned()),
                order: Some(0),
                profile_url: None,
                person: None,
            }],
            &[1, 2, 3],
        )
        .await?;
    assert_eq!(report.stored_count, 1);
    assert!(!report.pending_assets.is_empty());

    let actors = service.list_item_actors("item-1").await?;
    assert_eq!(actors.len(), 1);
    assert_eq!(actors[0].name, "演员甲");
    assert_eq!(actors[0].character.as_deref(), Some("角色甲"));
    Ok(())
}

#[tokio::test]
async fn person_field_locks_are_versioned_and_recoverable() -> Result<(), Box<dyn std::error::Error>>
{
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let person_dir = lux_person_directory(config.path(), "演员甲", "lux-000001")?;
    tokio::fs::create_dir_all(&person_dir).await?;
    let manifest = PersonManifest {
        schema_version: PERSON_MANIFEST_SCHEMA_VERSION,
        generation: 1,
        lux_person_id: "lux-000001".to_owned(),
        display_name: "演员甲".to_owned(),
        aliases: BTreeSet::new(),
        identities: Vec::new(),
        merged_into_person_id: None,
        person: Some(PersonMetadata {
            biography: Some("本地简介".to_owned()),
            ..PersonMetadata::default()
        }),
        field_sources: BTreeMap::new(),
        locked_fields: BTreeSet::new(),
        identity_events: Vec::new(),
        metadata_events: Vec::new(),
        checksum: String::new(),
    };
    let mut manifest_bytes = serde_json::to_vec(&manifest)?;
    let mut signed = manifest.clone();
    signed.checksum = Sha256::digest(&manifest_bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    manifest_bytes = serde_json::to_vec(&signed)?;
    tokio::fs::write(person_dir.join(PERSON_MANIFEST), manifest_bytes).await?;
    let fields = service
        .set_person_field_locks(
            "lux-000001",
            &["biography".to_owned(), "name".to_owned()],
            r#"{"source":"test"}"#,
        )
        .await?;
    assert_eq!(fields, vec!["biography".to_owned(), "name".to_owned()]);
    let saved: PersonManifest =
        serde_json::from_slice(&tokio::fs::read(person_dir.join(PERSON_MANIFEST)).await?)?;
    assert_eq!(saved.generation, 2);
    assert_eq!(saved.locked_fields, fields.into_iter().collect());
    assert_eq!(
        saved.person.and_then(|person| person.biography),
        Some("本地简介".to_owned())
    );
    assert_eq!(saved.metadata_events.len(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn find_existing_person_manifest_path_avoids_full_directory_walk_on_direct_and_indexed_hits()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    struct PermissionResetGuard(std::path::PathBuf);
    impl Drop for PermissionResetGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let person_dir = lux_person_directory(config.path(), "沈腾", "lux-002286")?;
    tokio::fs::create_dir_all(&person_dir).await?;
    let manifest_path = person_dir.join(PERSON_MANIFEST);
    let manifest = PersonManifest {
        schema_version: PERSON_MANIFEST_SCHEMA_VERSION,
        generation: 1,
        lux_person_id: "lux-002286".to_owned(),
        display_name: "沈腾".to_owned(),
        ..PersonManifest::default()
    };
    tokio::fs::write(&manifest_path, serde_json::to_vec(&manifest)?).await?;

    let index_path = people_index_path(config.path(), "lux-002286")?;
    if let Some(parent) = index_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let index = super::StoredPersonIndex {
        image_path: "people/person/沈/沈腾-lux-002286/folder.jpg".to_owned(),
        person_key: Some("lux-002286".to_owned()),
    };
    tokio::fs::write(&index_path, serde_json::to_vec(&index)?).await?;

    let blocked_bucket = metadata_root(config.path())
        .join("people")
        .join("person")
        .join("X");
    tokio::fs::create_dir_all(&blocked_bucket).await?;
    std::fs::set_permissions(&blocked_bucket, std::fs::Permissions::from_mode(0o000))?;
    let guard = PermissionResetGuard(blocked_bucket.clone());

    let direct = service
        .find_existing_person_manifest_path("lux-002286", "沈腾")
        .await?;
    assert_eq!(direct.as_deref(), Some(manifest_path.as_path()));

    let via_index = service
        .find_existing_person_manifest_path("lux-002286", "Changed Name")
        .await?;
    assert_eq!(via_index.as_deref(), Some(manifest_path.as_path()));

    drop(guard);
    tokio::fs::remove_dir(&blocked_bucket).await?;

    assert_eq!(
        service
            .find_existing_person_manifest_path("lux-999999", "Missing")
            .await?,
        None
    );

    tokio::fs::create_dir_all(&blocked_bucket).await?;
    std::fs::set_permissions(&blocked_bucket, std::fs::Permissions::from_mode(0o000))?;
    let _guard2 = PermissionResetGuard(blocked_bucket);

    assert_eq!(
        service
            .find_existing_person_manifest_path("lux-888888", "Missing Two")
            .await?,
        None
    );

    service
        .set_person_field_locks("lux-777777", &["name".to_owned()], "{}")
        .await?;
    let created =
        lux_person_directory(config.path(), "lux-777777", "lux-777777")?.join(PERSON_MANIFEST);
    assert_eq!(
        service
            .find_existing_person_manifest_path("lux-777777", "Different Name")
            .await?
            .as_deref(),
        Some(created.as_path())
    );
    Ok(())
}

#[tokio::test]
async fn find_existing_person_manifest_path_finds_legacy_custom_dir_without_lux_suffix()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    let custom_dir = metadata_root(config.path())
        .join("people")
        .join("person")
        .join("Z")
        .join("custom-legacy-dir");
    tokio::fs::create_dir_all(&custom_dir).await?;
    let manifest_path = custom_dir.join(PERSON_MANIFEST);
    let manifest = PersonManifest {
        schema_version: PERSON_MANIFEST_SCHEMA_VERSION,
        generation: 1,
        lux_person_id: "lux-555555".to_owned(),
        display_name: "Legacy Actor".to_owned(),
        ..PersonManifest::default()
    };
    tokio::fs::write(&manifest_path, serde_json::to_vec(&manifest)?).await?;

    let found = service
        .find_existing_person_manifest_path("lux-555555", "Custom Name")
        .await?;
    assert_eq!(found.as_deref(), Some(manifest_path.as_path()));
    Ok(())
}

#[tokio::test]
async fn list_item_actors_batches_fs_lookups_and_uses_avatar_cache()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let writer = PeopleService::new(config.path().to_owned());
    let mut credits = Vec::with_capacity(50);
    for index in 0..50 {
        let person_id = (1000 + index).to_string();
        let name = format!("Actor {index:02}");
        if index % 2 == 0 {
            let person_dir = people_directory(config.path(), &name, "tmdb", &person_id)?;
            tokio::fs::create_dir_all(&person_dir).await?;
            tokio::fs::write(person_dir.join("folder.png"), PNG_1X1).await?;
        }
        credits.push(ActorCredit {
            id: person_id,
            provider: Some("tmdb".to_owned()),
            identities: Vec::new(),
            name,
            character: Some(format!("Role {index}")),
            order: Some(index),
            profile_url: None,
            person: None,
        });
    }
    writer
        .persist_item_actors("item-50", "tmdb", &credits)
        .await?;

    let reader = PeopleService::new(config.path().to_owned());
    assert_eq!(reader.profile_image_blocking_batches(), 0);

    let first = reader.list_item_actors("item-50").await?;
    assert_eq!(first.len(), 50);
    assert_eq!(
        reader.profile_image_blocking_batches(),
        1,
        "all 50 uncached actors must resolve in a single spawn_blocking batch"
    );
    assert_eq!(reader.profile_image_cache_len(), 50);
    for (index, actor) in first.iter().enumerate() {
        let expected_id = (1000 + index).to_string();
        if index % 2 == 0 {
            assert_eq!(
                actor.image_url.as_deref(),
                Some(format!("/api/v1/people/{expected_id}/image").as_str())
            );
        } else {
            assert_eq!(actor.image_url, None);
        }
    }

    let second = reader.list_item_actors("item-50").await?;
    assert_eq!(second, first);
    assert_eq!(
        reader.profile_image_blocking_batches(),
        1,
        "repeat list_item_actors must hit the avatar cache without blocking FS calls"
    );
    Ok(())
}

#[tokio::test]
async fn profile_image_cache_invalidates_on_update_person_image_and_persist()
-> Result<(), Box<dyn std::error::Error>> {
    let config = tempfile::tempdir()?;
    let service = PeopleService::new(config.path().to_owned());
    service
        .persist_item_actors(
            "item-cache",
            "tmdb",
            &[
                ActorCredit {
                    id: "42".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Actor 42".to_owned(),
                    character: None,
                    order: Some(0),
                    profile_url: None,
                    person: None,
                },
                ActorCredit {
                    id: "43".to_owned(),
                    provider: Some("tmdb".to_owned()),
                    identities: Vec::new(),
                    name: "Actor 43".to_owned(),
                    character: None,
                    order: Some(1),
                    profile_url: None,
                    person: None,
                },
            ],
        )
        .await?;

    // Warm negative cache entries for both actors.
    let initial = service.list_item_actors("item-cache").await?;
    assert_eq!(initial[0].image_url, None);
    assert_eq!(initial[1].image_url, None);
    let batches_after_initial = service.profile_image_blocking_batches();
    assert_eq!(
        service.list_item_actors("item-cache").await?[0].image_url,
        None
    );
    assert_eq!(
        service.profile_image_blocking_batches(),
        batches_after_initial
    );

    // Upload a PNG avatar for actor 42: negative cache must be invalidated immediately.
    service
        .update_person_image("42", "Actor 42", Some("tmdb"), Some("image/png"), PNG_1X1)
        .await?;
    let after_upload = service.list_item_actors("item-cache").await?;
    assert_eq!(
        after_upload[0].image_url.as_deref(),
        Some("/api/v1/people/42/image")
    );
    let png = service
        .profile_image_for_provider(Some("tmdb"), "42")
        .await?
        .ok_or("expected uploaded PNG avatar")?;
    assert_eq!(png.content_type, "image/png");
    assert_eq!(png.content_length, PNG_1X1.len() as u64);

    // Replace with a JPEG avatar: positive cache entry must be invalidated immediately.
    let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0];
    jpeg.extend_from_slice(&[0u8; 64]);
    service
        .update_person_image("42", "Actor 42", Some("tmdb"), Some("image/jpeg"), &jpeg)
        .await?;
    let updated = service
        .profile_image_for_provider(Some("tmdb"), "42")
        .await?
        .ok_or("expected updated JPEG avatar")?;
    assert_eq!(updated.content_type, "image/jpeg");
    assert_eq!(updated.content_length, jpeg.len() as u64);

    // Persist an avatar discovered for actor 43: negative cache must also invalidate.
    let actor_43_dir = people_directory(config.path(), "Actor 43", "tmdb", "43")?;
    tokio::fs::create_dir_all(&actor_43_dir).await?;
    tokio::fs::write(actor_43_dir.join("folder.png"), PNG_1X1).await?;
    service
        .persist_item_actors(
            "item-cache-2",
            "tmdb",
            &[ActorCredit {
                id: "43".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: "Actor 43".to_owned(),
                character: None,
                order: Some(0),
                profile_url: None,
                person: None,
            }],
        )
        .await?;
    let after_persist = service.list_item_actors("item-cache").await?;
    assert_eq!(
        after_persist[1].image_url.as_deref(),
        Some("/api/v1/people/43/image")
    );
    Ok(())
}

#[tokio::test]
async fn profile_image_cache_enforces_lru_capacity_ttl_and_never_caches_errors()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let config = tempfile::tempdir()?;
    let bounded = PeopleService::new(config.path().to_owned())
        .with_profile_image_cache_config(2, Duration::from_secs(60));

    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "1")
            .await?
            .is_none()
    );
    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "2")
            .await?
            .is_none()
    );
    assert_eq!(bounded.profile_image_blocking_batches(), 2);
    assert_eq!(bounded.profile_image_cache_len(), 2);

    // Touch "1" so "2" becomes the least recently used entry, then insert "3".
    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "1")
            .await?
            .is_none()
    );
    assert_eq!(bounded.profile_image_blocking_batches(), 2);
    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "3")
            .await?
            .is_none()
    );
    assert_eq!(bounded.profile_image_blocking_batches(), 3);
    assert_eq!(bounded.profile_image_cache_len(), 2);

    // "1" is still cached, whereas evicted "2" must miss and trigger a blocking lookup.
    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "1")
            .await?
            .is_none()
    );
    assert_eq!(bounded.profile_image_blocking_batches(), 3);
    assert!(
        bounded
            .profile_image_for_provider(Some("tmdb"), "2")
            .await?
            .is_none()
    );
    assert_eq!(bounded.profile_image_blocking_batches(), 4);

    // Short TTL expires cached entries cleanly.
    let expiring = PeopleService::new(config.path().to_owned())
        .with_profile_image_cache_config(16, Duration::from_millis(25));
    assert!(expiring.profile_image("1").await?.is_none());
    assert_eq!(expiring.profile_image_blocking_batches(), 1);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(expiring.profile_image("1").await?.is_none());
    assert_eq!(expiring.profile_image_blocking_batches(), 2);

    // Symlink errors must never be cached.
    let profiles = config.path().join("people/profiles");
    tokio::fs::create_dir_all(&profiles).await?;
    let outside = config.path().join("outside.png");
    tokio::fs::write(&outside, PNG_1X1).await?;
    symlink(&outside, profiles.join("99.png"))?;
    let error_service = PeopleService::new(config.path().to_owned());
    let err = error_service
        .profile_image("99")
        .await
        .expect_err("symlink must be rejected");
    assert!(matches!(err, PeopleError::Symlink(_)));
    assert_eq!(error_service.profile_image_cache_len(), 0);
    tokio::fs::remove_file(profiles.join("99.png")).await?;
    tokio::fs::write(profiles.join("99.png"), PNG_1X1).await?;
    assert!(error_service.profile_image("99").await?.is_some());
    Ok(())
}
