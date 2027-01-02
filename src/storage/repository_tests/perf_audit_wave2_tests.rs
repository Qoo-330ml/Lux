use super::*;
use crate::storage::{
    CatalogRowProjection, NewWebPlaybackSession, StoredCatalogItemKindAndParent,
    StoredEmbyDirectPlaybackTicketUser, test_database,
};

#[tokio::test]
async fn strm_path_lookups_use_indexes_and_preserve_edge_cases()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, db) = test_database().await?;
    db.query(
        "INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('s2-lib', 'STRM', 'MOVIE', 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
         VALUES
            ('s2-root-1', 's2-lib', '/media', '/media', 1, 1),
            ('s2-root-2', 's2-lib', '/media2', '/media2', 1, 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status, has_available_source)
         VALUES
            ('s2-item-1', 's2-lib', 'MOVIE', 'Film One', 'film one', 'LOCAL_CONFIRMED', 1),
            ('s2-item-2', 's2-lib', 'MOVIE', 'Film Two', 'film two', 'LOCAL_CONFIRMED', 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing)
         VALUES
            ('s2-fe-1', 's2-root-1', 'Movies/Film One.strm', 'FILE', 64, 1, 'g1', 0),
            ('s2-fe-2', 's2-root-2', 'Movies/Film One.strm', 'FILE', 64, 1, 'g1', 0)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default, probe_status)
         VALUES
            ('s2-ms-1', 's2-item-1', 'STRM_URL', 's2-fe-1', 1, 'PENDING'),
            ('s2-ms-2', 's2-item-2', 'STRM_URL', 's2-fe-2', 1, 'PENDING')",
    )
    .execute(db.pool())
    .await?;

    // Exact absolute path matches root-1 without false-matching root-2 (/media2).
    let found = db
        .find_strm_source_by_absolute_path("/media/Movies/Film One.strm")
        .await?
        .expect("root-1 match");
    assert_eq!(found.source_id, "s2-ms-1");

    // Prefix non-match returns None.
    assert!(
        db.find_strm_source_by_absolute_path("/other/Movies/Film One.strm")
            .await?
            .is_none()
    );

    // Ambiguous suffix across both roots returns Conflict.
    let suffix_err = db
        .find_strm_source_by_path_suffix("/remote/prefix/Movies/Film One.strm")
        .await
        .expect_err("ambiguous suffix must conflict");
    assert!(matches!(suffix_err, StorageError::Conflict(_)));

    // Mark root-2 missing -> suffix resolves uniquely to root-1.
    db.query("UPDATE filesystem_entries SET is_missing = 1 WHERE id = 's2-fe-2'")
        .execute(db.pool())
        .await?;
    let unique = db
        .find_strm_source_by_path_suffix("/remote/prefix/Movies/Film One.strm")
        .await?
        .expect("unique suffix match");
    assert_eq!(unique.source_id, "s2-ms-1");

    // No slash returns None with 0 queries.
    db.reset_query_count();
    assert!(
        db.find_strm_source_by_path_suffix("Film One.strm")
            .await?
            .is_none()
    );
    assert_eq!(db.query_count(), 0);

    // Verify suffix lookup uses idx_filesystem_entries_active_relative_path.
    let plan: Vec<String> = db
        .query(
            "EXPLAIN QUERY PLAN
             SELECT ms.id FROM filesystem_entries fe
             JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
             WHERE fe.is_missing = 0 AND fe.entry_kind = 'FILE'
               AND fe.relative_path IN ('Movies/Film One.strm', 'Film One.strm')",
        )
        .fetch_all(db.read_pool())
        .await?
        .into_iter()
        .map(|row| sqlx::Row::get(&row, "detail"))
        .collect();
    assert!(
        plan.iter()
            .any(|d| d.contains("idx_filesystem_entries_active_relative_path")),
        "expected idx_filesystem_entries_active_relative_path in plan: {plan:?}"
    );

    // Exercise MediaProbeService::import_media_info_for_resolved_source.
    let probe_service = crate::application::probe::MediaProbeService::new(
        db.clone(),
        crate::application::probe::FfprobeRunner::new("ffprobe", std::time::Duration::from_secs(5)),
    );
    probe_service
        .import_media_info_for_resolved_source(
            &unique.source_id,
            &crate::application::probe::MediaProbeResult {
                container: Some("mkv".to_owned()),
                source_size: Some(1024),
                duration_ticks: Some(600_000_000),
                bitrate: Some(1_000_000),
                streams: Vec::new(),
            },
            &[],
        )
        .await?;
    let status: String = db
        .query_scalar("SELECT probe_status FROM media_sources WHERE id = 's2-ms-1'")
        .fetch_one(db.pool())
        .await?;
    assert_eq!(status, "READY");

    Ok(())
}

#[tokio::test]
async fn lean_recommendation_pool_and_summary_ids_projection_match_full_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, db) = test_database().await?;
    db.insert_user("rec-u", "rec-u", "Rec User", "hash", false, true)
        .await?;
    db.query("INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('rec-lib', 'Movies', 'MOVIE', 1)")
        .execute(db.pool())
        .await?;
    db.query(
        "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
         VALUES ('rec-root', 'rec-lib', '/media/rec', '/media/rec', 1, 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, rating, production_year, identification_status, added_at, has_available_source)
         VALUES
            ('rec-m1', 'rec-lib', 'MOVIE', 'Top Movie', 'top movie', 9.0, 2026, 'LOCAL_CONFIRMED', unixepoch(), 1),
            ('rec-m2', 'rec-lib', 'MOVIE', 'Other Movie', 'other movie', 7.0, 2020, 'LOCAL_CONFIRMED', 100, 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing)
         VALUES ('rec-fe-1', 'rec-root', 'top.mkv', 'FILE', 100, 1, 'g1', 0)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default, probe_status)
         VALUES ('rec-ms-1', 'rec-m1', 'LOCAL_FILE', 'rec-fe-1', 1, 'READY')",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, is_external, is_default, is_forced)
         VALUES ('rec-st-1', 'rec-ms-1', 0, 'VIDEO', 'h264', 0, 1, 0)",
    )
    .execute(db.pool())
    .await?;

    let libs = vec!["rec-lib".to_owned()];
    let full = db
        .list_recommendation_candidate_pool_with_restrictions("rec-u", &libs, 10, 5, 86_400, None)
        .await?;
    let lean = db
        .list_recommendation_candidate_pool_lean_with_restrictions(
            "rec-u", &libs, 10, 5, 86_400, None,
        )
        .await?;
    let full_ids: Vec<String> = full.iter().map(|r| r.item_id.clone()).collect();
    let lean_ids: Vec<String> = lean.iter().map(|c| c.id.clone()).collect();
    assert_eq!(lean_ids, full_ids);
    assert_eq!(lean[0].item_type, "MOVIE");
    assert_eq!(lean[0].recent_arrival_rank, Some(1));

    // S-5: list_catalog_rows_by_ids_with_projection(Summary) skips streams while Full includes them.
    let ids = vec!["rec-m1".to_owned()];
    let summary = db
        .list_catalog_rows_by_ids_with_projection(&ids, CatalogRowProjection::Summary)
        .await?;
    assert_eq!(summary.len(), 1);
    assert!(summary[0].stream_id.is_none());
    let full_rows = db
        .list_catalog_rows_by_ids_with_projection(&ids, CatalogRowProjection::Full)
        .await?;
    assert_eq!(full_rows.len(), 1);
    assert_eq!(full_rows[0].stream_id.as_deref(), Some("rec-st-1"));

    Ok(())
}

#[tokio::test]
async fn upcoming_episodes_single_query_uses_partial_index_and_excludes_same_day_timestamp()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, db) = test_database().await?;
    db.insert_user("up-u", "up-u", "Up User", "hash", false, true)
        .await?;
    db.query("INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('up-lib', 'Shows', 'SERIES', 1)")
        .execute(db.pool())
        .await?;
    db.query(
        "INSERT INTO media_items (id, library_id, item_type, title, sort_title, premiere_date, season_number, episode_number, identification_status, has_available_source)
         VALUES
            ('up-same-day-ts', 'up-lib', 'EPISODE', 'Same Day', 'same day', '2027-01-15T18:00:00Z', 1, 1, 'LOCAL_CONFIRMED', 1),
            ('up-next-day', 'up-lib', 'EPISODE', 'Next Day', 'next day', '2027-01-16', 1, 2, 'LOCAL_CONFIRMED', 1),
            ('up-later', 'up-lib', 'EPISODE', 'Later', 'later', '2027-02-01T00:00:00Z', 1, 3, 'LOCAL_CONFIRMED', 1)",
    )
    .execute(db.pool())
    .await?;

    let libs = vec!["up-lib".to_owned()];
    let types = vec!["EPISODE".to_owned()];
    let filter = CatalogFilterQuery {
        library_ids: &libs,
        user_id: "up-u",
        item_types: &types,
        excluded_item_types: &[],
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &[],
        genre_keys: &[],
        studio_keys: &[],
        is_played: Some(false),
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: None,
        sort_by: CatalogSort::SortName,
        descending: false,
        offset: 0,
        limit: 10,
        include_total: true,
    };

    db.reset_query_count();
    let (ids, total) = db
        .list_upcoming_episode_ids(&filter, "2027-01-15", 0, 10)
        .await?;
    assert_eq!(db.query_count(), 1, "upcoming episodes must run in 1 query");
    assert_eq!(total, 2);
    assert_eq!(ids, vec!["up-next-day", "up-later"]);

    let plan: Vec<String> = db
        .query(
            "EXPLAIN QUERY PLAN
             SELECT mi.id FROM media_items mi
             WHERE mi.library_id = 'up-lib'
               AND mi.item_type = 'EPISODE'
               AND mi.removed_at IS NULL
               AND mi.merged_into_item_id IS NULL
               AND mi.premiere_date IS NOT NULL
               AND mi.premiere_date <> ''
               AND mi.premiere_date >= '2027-01-16'",
        )
        .fetch_all(db.read_pool())
        .await?
        .into_iter()
        .map(|row| sqlx::Row::get(&row, "detail"))
        .collect();
    assert!(
        plan.iter()
            .any(|d| d.contains("idx_media_items_episode_premiere")),
        "expected idx_media_items_episode_premiere in plan: {plan:?}"
    );
    Ok(())
}

#[tokio::test]
async fn wave2_batch_storage_helpers_return_expected_results()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, db) = test_database().await?;

    // 1. list_users_paginated
    db.insert_user("u1", "alice", "Alice A", "hash", false, true)
        .await?;
    db.insert_user("u2", "bob", "Bobby B", "hash", false, true)
        .await?;
    db.insert_user("u3", "charlie", "Disabled Alice", "hash", false, true)
        .await?;
    db.query("UPDATE users SET is_disabled = 1 WHERE id = 'u3'")
        .execute(db.pool())
        .await?;
    let (page, total) = db.list_users_paginated(Some("ali"), 0, 10).await?;
    assert_eq!(total, 1);
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, "u1");
    let (all_page, all_total) = db.list_users_paginated(None, 1, 1).await?;
    assert_eq!(all_total, 2);
    assert_eq!(all_page.len(), 1);
    assert_eq!(all_page[0].id, "u2");

    // 2. list_plugin_granted_host_api_by_ids
    db.install_plugin("plugin.one").await?;
    db.install_plugin("plugin.two").await?;
    db.set_plugin_enabled_with_grants(
        "plugin.one",
        true,
        Some(&["users.read".to_owned(), "catalog.read".to_owned()]),
    )
    .await?;
    let grants = db
        .list_plugin_granted_host_api_by_ids(&["plugin.one".to_owned(), "plugin.two".to_owned()])
        .await?;
    assert_eq!(
        grants.get("plugin.one"),
        Some(&vec!["users.read".to_owned(), "catalog.read".to_owned()])
    );
    assert_eq!(grants.get("plugin.two"), Some(&Vec::new()));

    // 3. find_emby_direct_playback_ticket_with_user & touch_web_playback_session_with_play_session_id
    db.insert_emby_direct_playback_ticket(NewEmbyDirectPlaybackTicket {
        user_id: "u1",
        play_session_id: "ps-direct-1",
        authorization_device_id: Some("dev-1"),
        authorization_client_name: Some("Infuse"),
        expires_at: 2_000_000_000,
        created_at: 1_700_000_000,
    })
    .await?;
    let ticket_with_user = db
        .find_emby_direct_playback_ticket_with_user("u1", "ps-direct-1")
        .await?
        .expect("ticket with user");
    assert_eq!(ticket_with_user.ticket.play_session_id, "ps-direct-1");
    assert_eq!(
        ticket_with_user.user,
        Some(StoredEmbyDirectPlaybackTicketUser {
            is_disabled: false,
            deleted_at: None,
            is_admin: false,
            can_remote_access: false,
        })
    );

    db.query(
        "INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('w2-lib', 'TV', 'SERIES', 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
         VALUES ('w2-root', 'w2-lib', '/media/w2', '/media/w2', 1, 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_items (id, library_id, item_type, parent_id, series_id, title, sort_title, identity_key, identification_status, has_available_source)
         VALUES
            ('w2-series', 'w2-lib', 'SERIES', NULL, NULL, 'Show', 'show', 'series:w2', 'LOCAL_CONFIRMED', 0),
            ('w2-season', 'w2-lib', 'SEASON', 'w2-series', 'w2-series', 'Season 1', 'season 1', 'series:w2:season:1', 'LOCAL_CONFIRMED', 0),
            ('w2-ep', 'w2-lib', 'EPISODE', 'w2-season', 'w2-series', 'Ep 1', 'ep 1', 'episode:w2-root:Show/S01E01.mkv', 'LOCAL_CONFIRMED', 1)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, device, inode, last_seen_generation, is_missing)
         VALUES ('w2-fe', 'w2-root', 'Show/S01E01.mkv', 'FILE', 1000, 123, 7, 999, 'g1', 0)",
    )
    .execute(db.pool())
    .await?;
    db.query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default, probe_status)
         VALUES ('w2-ms', 'w2-ep', 'LOCAL_FILE', 'w2-fe', 1, 'READY')",
    )
    .execute(db.pool())
    .await?;

    db.insert_web_playback_session(NewWebPlaybackSession {
        id: "wps-1",
        user_id: "u1",
        item_id: "w2-ep",
        media_source_id: Some("w2-ms"),
        play_session_id: "play-sess-42",
        tier: 0,
        plan: "DIRECT",
        temp_dir: None,
        is_admin: false,
        expires_at: 2_000_000_000,
        now: 1_700_000_000,
    })
    .await?;
    let touched = db
        .touch_web_playback_session_with_play_session_id(
            "wps-1",
            "u1",
            2_000_000_120,
            1_700_000_010,
        )
        .await?;
    assert_eq!(touched.as_deref(), Some("play-sess-42"));
    assert!(
        db.touch_web_playback_session_with_play_session_id(
            "wps-missing",
            "u1",
            2_000_000_120,
            1_700_000_010
        )
        .await?
        .is_none()
    );

    // 4. find_catalog_item_kind_and_parent
    let season_kind = db
        .find_catalog_item_kind_and_parent("w2-season")
        .await?
        .expect("visible season");
    assert_eq!(
        season_kind,
        StoredCatalogItemKindAndParent {
            id: "w2-season".to_owned(),
            item_type: "SEASON".to_owned(),
            parent_id: Some("w2-series".to_owned()),
        }
    );

    // 5. find_moved_entries_by_inodes_batch
    let moved = db
        .find_moved_entries_by_inodes_batch(
            "w2-lib",
            &[
                (
                    "w2-root".to_owned(),
                    7,
                    999,
                    "Show/S01E01-renamed.mkv".to_owned(),
                ),
                ("w2-root".to_owned(), 7, 999, "Show/S01E01.mkv".to_owned()),
            ],
        )
        .await?;
    assert!(moved.contains(&("w2-root".to_owned(), "Show/S01E01-renamed.mkv".to_owned())));
    assert!(!moved.contains(&("w2-root".to_owned(), "Show/S01E01.mkv".to_owned())));

    // 6. find_legacy_episode_identities_batch
    let legacy = db
        .find_legacy_episode_identities_batch(&[
            "episode:w2-root:Show/S01E01.mkv".to_owned(),
            "episode:w2-root:missing.mkv".to_owned(),
        ])
        .await?;
    assert!(legacy.contains("episode:w2-root:Show/S01E01.mkv"));
    assert!(!legacy.contains("episode:w2-root:missing.mkv"));

    // 7. list_items_by_source_locators_batch
    let locators = db
        .list_items_by_source_locators_batch(&[
            ("/media/w2".to_owned(), "Show/S01E01.mkv".to_owned()),
            ("/media/w2".to_owned(), "Show/missing.mkv".to_owned()),
        ])
        .await?;
    assert_eq!(locators.len(), 1);
    assert_eq!(
        locators
            .get(&("/media/w2".to_owned(), "Show/S01E01.mkv".to_owned()))
            .map(|loc| loc.title.as_str()),
        Some("Ep 1")
    );

    // 8. clear_person_credits_batch
    db.replace_person_credits(
        "w2-ep",
        &[NewPersonCredit {
            person_id: "p-w2".to_owned(),
            lux_person_id: None,
            person_type: "Actor".to_owned(),
            person_name: "Batch Actor".to_owned(),
            provider: "tmdb".to_owned(),
            role: "Lead".to_owned(),
            sort_order: 0,
            biography: None,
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
        }],
    )
    .await?;
    let cleared = db
        .clear_person_credits_batch(&["w2-ep".to_owned(), "w2-series".to_owned()])
        .await?;
    assert_eq!(cleared, 1);

    Ok(())
}
