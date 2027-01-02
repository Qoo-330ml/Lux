use super::*;

#[cfg(test)]
mod tests {
    use crate::{
        application::{
            plugin_protocol::{
                EMBY_MIGRATION_CAPABILITY, PLUGIN_CATEGORY_MIGRATION, PLUGIN_TYPE_DATA_MIGRATION,
            },
            plugin_runtime::PluginRuntimeError,
            plugins::{EMBY_MIGRATION_PLUGIN_ID, PluginService},
        },
        config::Config,
    };

    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn dropping_migration_page_prefetch_aborts_source_read() {
        let completed = Arc::new(AtomicBool::new(false));
        let task_completed = Arc::clone(&completed);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            task_completed.store(true, Ordering::SeqCst);
            Err::<RecoveredMigrationPage, _>(EmbyMigrationServiceError::InvalidState)
        });
        let prefetch = MigrationPagePrefetch::new(handle);
        drop(prefetch);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!completed.load(Ordering::SeqCst));
    }

    #[test]
    fn selected_user_ids_are_required_and_deduplicated() {
        assert_eq!(
            normalize_selected_user_ids(&[
                " user-1 ".to_owned(),
                "user-1".to_owned(),
                "user-2".to_owned(),
            ])
            .expect("valid selected user IDs"),
            vec!["user-1", "user-2"]
        );
        assert!(matches!(
            normalize_selected_user_ids(&[]),
            Err(MigrationInputError::NoSelectedUsers)
        ));
    }

    #[test]
    fn selected_user_ids_reject_empty_or_unsafe_identifiers() {
        assert!(matches!(
            normalize_selected_user_ids(&["  ".to_owned()]),
            Err(MigrationInputError::InvalidIdentifier)
        ));
        assert!(matches!(
            normalize_selected_user_ids(&["user/1".to_owned()]),
            Err(MigrationInputError::InvalidIdentifier)
        ));
    }

    #[test]
    fn create_request_requires_user_ids() {
        assert!(serde_json::from_str::<CreateMigrationRequest>(r#"{"dryRun":false}"#).is_err());
    }

    #[test]
    fn create_request_defaults_scope_for_legacy_clients() {
        let request: CreateMigrationRequest =
            serde_json::from_str(r#"{"dryRun":false,"embyUserIds":["user-1"]}"#)
                .expect("legacy migration request should remain valid");
        assert_eq!(request.scope, MigrationScope::default());
    }

    fn test_migration_user(id: &str, name: &str) -> MigrationUser {
        MigrationUser {
            id: id.to_owned(),
            name: name.to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: true,
            enabled_folders: Vec::new(),
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        }
    }

    #[test]
    fn legacy_source_user_pages_are_searched_and_sliced_locally() {
        let page = MigrationUserPage {
            items: vec![
                test_migration_user("1", "Alice"),
                test_migration_user("2", "Bob"),
            ],
            history_capability: HistoryCapability::ItemState,
            library_folders: None,
            start_index: None,
            total_record_count: None,
            next_start_index: None,
        };

        let projected = project_source_user_page(page, 0, 1, Some("ali"));
        assert_eq!(projected.total, 1);
        assert_eq!(projected.users[0].name, "Alice");
    }

    #[test]
    fn paged_source_user_metadata_is_kept_without_reslicing() {
        let page = MigrationUserPage {
            items: vec![test_migration_user("101", "User 101")],
            history_capability: HistoryCapability::ItemState,
            library_folders: None,
            start_index: Some(100),
            total_record_count: Some(250),
            next_start_index: Some(101),
        };

        let projected = project_source_user_page(page, 100, 100, None);
        assert_eq!(projected.total, 250);
        assert_eq!(projected.users[0].id, "101");
    }

    #[test]
    fn new_scope_requires_an_explicit_category_and_target_libraries_for_media_data() {
        let no_categories = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: false,
            item_state_filters: None,
            person_favorites: false,
            target_library_ids: Some(Vec::new()),
        };
        assert!(matches!(
            normalize_migration_scope(no_categories),
            Err(MigrationInputError::NoSelectedMigrationScope)
        ));

        let no_target_libraries = MigrationScope {
            item_state: true,
            ..MigrationScope {
                user_profile: false,
                library_access: false,
                item_state: false,
                item_state_filters: None,
                person_favorites: false,
                target_library_ids: Some(Vec::new()),
            }
        };
        assert!(matches!(
            normalize_migration_scope(no_target_libraries),
            Err(MigrationInputError::NoSelectedTargetLibraries)
        ));

        let legacy_scope = MigrationScope {
            item_state: true,
            ..MigrationScope::default()
        };
        assert_eq!(
            normalize_migration_scope(legacy_scope)
                .expect("legacy scope without a target whitelist stays valid")
                .target_library_ids,
            None
        );

        let profile_only_scope = MigrationScope {
            user_profile: true,
            library_access: false,
            item_state: false,
            item_state_filters: None,
            person_favorites: false,
            target_library_ids: Some(vec!["ignored-library".to_owned()]),
        };
        let normalized = normalize_migration_scope(profile_only_scope)
            .expect("profile-only scope should not need target libraries");
        assert_eq!(normalized.target_library_ids, None);
    }

    #[test]
    fn new_scope_rejects_an_enabled_media_state_scope_without_selected_fields() {
        let scope = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: true,
            item_state_filters: Some(Vec::new()),
            person_favorites: false,
            target_library_ids: Some(vec!["library-1".to_owned()]),
        };

        assert!(matches!(
            normalize_migration_scope(scope),
            Err(MigrationInputError::NoSelectedItemStateFilters)
        ));
    }

    #[test]
    fn selected_item_state_filters_only_enable_their_storage_columns() {
        let favorite_scope = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: true,
            item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
            person_favorites: false,
            target_library_ids: Some(vec!["library-1".to_owned()]),
        };

        assert_eq!(
            state_fields_for_migration(&favorite_scope),
            EmbyMigrationUserItemStateFields {
                position_ticks: false,
                is_played: false,
                is_favorite: true,
                play_count: false,
                last_played_at: false,
            }
        );
        assert_eq!(
            state_fields_for_migration(&MigrationScope::default()),
            EmbyMigrationUserItemStateFields::all()
        );
    }

    #[test]
    fn migration_user_fields_follow_selected_scope() {
        let profile_only = MigrationScope {
            user_profile: true,
            library_access: false,
            item_state: false,
            item_state_filters: None,
            person_favorites: false,
            target_library_ids: None,
        };
        assert_eq!(
            user_fields_for_migration(&profile_only),
            vec![
                "id",
                "name",
                "hasPassword",
                "isDisabled",
                "enableRemoteAccess",
                "enableContentDownloading"
            ]
        );

        let media_only = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: true,
            item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
            person_favorites: false,
            target_library_ids: Some(vec!["library-1".to_owned()]),
        };
        assert_eq!(
            user_fields_for_migration(&media_only),
            vec![
                "id",
                "name",
                "enableAllFolders",
                "enabledFolders",
                "libraryFolders"
            ]
        );
    }

    #[test]
    fn media_identity_page_cache_is_bounded_and_reuses_equivalent_keys() {
        let mut cache = MigrationMediaIdentityCache::new(2, 2);
        let sample_lookup = MigrationMediaIdentityLookup {
            item_type: "MOVIE".to_owned(),
            title: "Film".to_owned(),
            title_pattern: "%film%".to_owned(),
            production_year: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            provider_ids: vec![("tmdb".to_owned(), "1".to_owned())],
        };
        let first_key = MigrationMediaItemCacheKey {
            lookup: sample_lookup.clone(),
            target_library_ids: None,
        };

        cache.insert_item(first_key.clone(), Vec::new());
        assert!(cache.get_item(&first_key).is_some());

        for target_library_id in ["library-1", "library-2", "library-3"] {
            cache.insert_item(
                MigrationMediaItemCacheKey {
                    lookup: sample_lookup.clone(),
                    target_library_ids: Some(vec![target_library_id.to_owned()]),
                },
                Vec::new(),
            );
        }

        assert!(cache.len() <= 2);

        let mut identity_limited_cache = MigrationMediaIdentityCache::new(4, 1);
        identity_limited_cache.insert_item(
            MigrationMediaItemCacheKey {
                lookup: sample_lookup.clone(),
                target_library_ids: None,
            },
            vec![StoredMigrationMediaIdentity {
                id: "identity-1".to_owned(),
                library_id: "library-1".to_owned(),
                item_type: "MOVIE".to_owned(),
                title: "Film".to_owned(),
                production_year: None,
                provider_ids_json: None,
                series_id: None,
                season_number: None,
                episode_number: None,
            }],
        );
        identity_limited_cache.insert_item(
            MigrationMediaItemCacheKey {
                lookup: sample_lookup,
                target_library_ids: Some(vec!["library-2".to_owned()]),
            },
            vec![StoredMigrationMediaIdentity {
                id: "identity-2".to_owned(),
                library_id: "library-2".to_owned(),
                item_type: "MOVIE".to_owned(),
                title: "Film 2".to_owned(),
                production_year: None,
                provider_ids_json: None,
                series_id: None,
                season_number: None,
                episode_number: None,
            }],
        );
        assert!(identity_limited_cache.len() <= 1);
    }

    #[test]
    fn person_identity_page_cache_is_bounded_and_reuses_equivalent_keys() {
        let mut cache = MigrationPersonIdentityCache::new(2, 2);
        let first_key = MigrationPersonIdentityCacheKey {
            lookups: vec![MigrationPersonIdentityLookup {
                normalized_name: "actor".to_owned(),
                provider_ids: vec![("tmdb".to_owned(), "42".to_owned())],
            }],
        };
        let first_index = MigrationPersonIdentityIndex::new(vec![]);

        cache.insert(first_key.clone(), first_index);
        assert!(cache.get(&first_key).is_some());

        for name in ["actor-a", "actor-b", "actor-c"] {
            cache.insert(
                MigrationPersonIdentityCacheKey {
                    lookups: vec![MigrationPersonIdentityLookup {
                        normalized_name: name.to_owned(),
                        provider_ids: Vec::new(),
                    }],
                },
                MigrationPersonIdentityIndex::new(Vec::new()),
            );
        }

        assert!(cache.len() <= 2);

        let mut identity_limited_cache = MigrationPersonIdentityCache::new(4, 1);
        identity_limited_cache.insert(
            MigrationPersonIdentityCacheKey {
                lookups: Vec::new(),
            },
            MigrationPersonIdentityIndex::new(vec![StoredMigrationPersonIdentity {
                id: "person-1".to_owned(),
                display_name: "Actor".to_owned(),
                provider: Some("tmdb".to_owned()),
                provider_id: Some("42".to_owned()),
            }]),
        );
        identity_limited_cache.insert(
            MigrationPersonIdentityCacheKey {
                lookups: vec![MigrationPersonIdentityLookup {
                    normalized_name: "actor-2".to_owned(),
                    provider_ids: Vec::new(),
                }],
            },
            MigrationPersonIdentityIndex::new(vec![StoredMigrationPersonIdentity {
                id: "person-2".to_owned(),
                display_name: "Actor 2".to_owned(),
                provider: None,
                provider_id: None,
            }]),
        );
        assert!(identity_limited_cache.len() <= 1);
    }

    #[test]
    fn favorite_only_state_hash_ignores_unselected_playback_values() {
        let fields = EmbyMigrationUserItemStateFields {
            position_ticks: false,
            is_played: false,
            is_favorite: true,
            play_count: false,
            last_played_at: false,
        };
        let first = StoredItemState {
            position_ticks: 12,
            is_played: true,
            is_favorite: true,
            play_count: 4,
            last_played_at: Some(100),
        };
        let second = StoredItemState {
            position_ticks: 99,
            is_played: false,
            is_favorite: true,
            play_count: 0,
            last_played_at: None,
        };

        assert_eq!(
            hex_selected_item_state(&first, fields).expect("first hash"),
            hex_selected_item_state(&second, fields).expect("second hash"),
        );
    }

    #[test]
    fn target_library_whitelist_restricts_state_and_acl_updates() {
        let target_libraries = HashSet::from(["library-allowed".to_owned()]);

        assert!(target_library_is_selected(
            Some(&target_libraries),
            Some("library-allowed")
        ));
        assert!(!target_library_is_selected(
            Some(&target_libraries),
            Some("library-excluded")
        ));
        assert!(!target_library_is_selected(Some(&target_libraries), None));
        assert!(target_library_is_selected(None, Some("library-legacy")));

        assert_eq!(
            restrict_library_access_plan(
                LibraryAccessPlan::Exact(HashSet::from([
                    "library-allowed".to_owned(),
                    "library-excluded".to_owned(),
                ])),
                Some(&target_libraries),
            ),
            LibraryAccessPlan::Exact(HashSet::from(["library-allowed".to_owned()])),
        );
    }

    #[test]
    fn source_library_filter_contains_only_selected_mapped_folders() {
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: false,
            enabled_folders: vec!["source-a".to_owned(), "source-b".to_owned()],
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        };
        let source_folders = vec![
            MigrationLibraryFolder {
                id: "source-a".to_owned(),
                guid: None,
                name: "Movies".to_owned(),
                locations: vec!["/media/movies".to_owned()],
            },
            MigrationLibraryFolder {
                id: "source-b".to_owned(),
                guid: None,
                name: "TV".to_owned(),
                locations: vec!["/media/tv".to_owned()],
            },
            MigrationLibraryFolder {
                id: "source-c".to_owned(),
                guid: None,
                name: "Other".to_owned(),
                locations: vec!["/media/other".to_owned()],
            },
        ];
        let lux_libraries = vec![
            MigrationLuxLibraryIdentity {
                id: "lux-movies".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/movies".to_owned()],
            },
            MigrationLuxLibraryIdentity {
                id: "lux-tv".to_owned(),
                name: "TV".to_owned(),
                root_paths: vec!["/media/tv".to_owned()],
            },
        ];

        let source_ids = source_library_ids_for_user(
            &user,
            Some(&source_folders),
            &lux_libraries,
            &HashSet::from(["lux-tv".to_owned()]),
        )
        .expect("source folder mapping should be available");
        assert_eq!(source_ids, vec!["source-b"]);

        let all_enabled_library_ids = HashSet::from(["lux-movies".to_owned(), "lux-tv".to_owned()]);
        let source_ids = source_library_ids_for_user(
            &user,
            Some(&source_folders),
            &lux_libraries,
            &all_enabled_library_ids,
        )
        .expect("legacy source folder mapping should be available");
        assert_eq!(source_ids, vec!["source-a", "source-b"]);
    }

    #[test]
    fn precomputed_source_folder_mapping_reuses_resolved_lux_ids() {
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: false,
            enabled_folders: vec!["source-a".to_owned(), "source-b".to_owned()],
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        };
        let source_folders = vec![
            MigrationLibraryFolder {
                id: "source-a".to_owned(),
                guid: None,
                name: "Movies".to_owned(),
                locations: vec!["/media/movies".to_owned()],
            },
            MigrationLibraryFolder {
                id: "source-b".to_owned(),
                guid: None,
                name: "TV".to_owned(),
                locations: vec!["/media/tv".to_owned()],
            },
        ];
        let lux_libraries = vec![
            MigrationLuxLibraryIdentity {
                id: "lux-movies".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/movies".to_owned()],
            },
            MigrationLuxLibraryIdentity {
                id: "lux-tv".to_owned(),
                name: "TV".to_owned(),
                root_paths: vec!["/media/tv".to_owned()],
            },
        ];
        let mappings = precompute_source_library_mappings(&source_folders, &lux_libraries);

        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].lux_library_id(), Some("lux-movies"));
        assert_eq!(mappings[1].lux_library_id(), Some("lux-tv"));
        assert_eq!(
            map_enabled_library_ids_checked_with_mappings(&user, &mappings),
            Some(HashSet::from([
                "lux-movies".to_owned(),
                "lux-tv".to_owned(),
            ]))
        );
        assert_eq!(
            source_library_ids_for_user_with_mappings(
                &user,
                &mappings,
                &HashSet::from(["lux-tv".to_owned()]),
            ),
            vec!["source-b"]
        );
    }

    #[test]
    fn empty_filtered_source_scope_skips_state_reads() {
        assert!(!source_filter_has_candidates(true, Some(&[])));
        assert!(source_filter_has_candidates(true, None));
        assert!(source_filter_has_candidates(false, Some(&[])));
    }

    #[test]
    fn rate_limited_page_disables_the_next_read_ahead() {
        assert!(!should_prefetch_source_page(1));
        assert!(should_prefetch_source_page(0));
    }

    #[test]
    fn person_favorites_only_scope_disables_source_library_filtering() {
        let scope = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: false,
            item_state_filters: None,
            person_favorites: true,
            target_library_ids: None,
        };
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: false,
            enabled_folders: vec!["source-movies".to_owned()],
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        };

        assert!(!migration_source_filtering_enabled(
            true,
            &scope,
            None,
            &[user]
        ));
    }

    #[test]
    fn all_folder_users_fall_back_to_target_filter_when_source_mapping_is_incomplete() {
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: true,
            enabled_folders: Vec::new(),
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        };
        let mappings = vec![
            MigrationSourceLibraryMapping {
                source_id: "source-movies".to_owned(),
                source_guid: None,
                resolution: SourceLibraryMatch::Matched("lux-movies".to_owned()),
            },
            MigrationSourceLibraryMapping {
                source_id: "source-unknown".to_owned(),
                source_guid: None,
                resolution: SourceLibraryMatch::Unmatched,
            },
        ];

        assert_eq!(
            source_library_filter_for_user(
                &user,
                &mappings,
                &HashSet::from(["lux-movies".to_owned()]),
            ),
            None,
        );
    }

    #[tokio::test]
    async fn execution_gate_admits_a_job_once_until_it_is_released() {
        let gate = MigrationExecutionGate::default();

        assert!(gate.claim("job-1").await);
        assert!(!gate.claim("job-1").await);
        gate.release("job-1").await;
        assert!(gate.claim("job-1").await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawned_migration_marks_unexpected_errors_as_failed()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        write_fake_emby_migration_plugin(&config_dir)?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let user_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&user_id, "alice", "Alice", "hash")
            .await?;

        let plugins = PluginService::new(database.clone(), config_dir.clone());
        plugins.install(EMBY_MIGRATION_PLUGIN_ID).await?;
        plugins
            .update_dynamic_config(
                EMBY_MIGRATION_PLUGIN_ID,
                serde_json::Map::from_iter([
                    ("baseUrl".to_owned(), json!("http://emby.local:8096")),
                    ("apiKey".to_owned(), json!("fixture")),
                    ("allowPrivateNetwork".to_owned(), json!(true)),
                ]),
            )
            .await?;
        let service = Arc::new(EmbyMigrationService::new(
            database.clone(),
            plugins,
            config_dir.clone(),
        ));
        let job = service
            .create_job(
                &user_id,
                CreateMigrationRequest {
                    dry_run: false,
                    merge_policy: MigrationMergePolicy::Merge,
                    emby_user_ids: vec!["emby-user".to_owned()],
                    scope: MigrationScope::default(),
                },
            )
            .await?;
        let stored_job = database
            .find_emby_migration_job(&job.id)
            .await?
            .expect("created migration job should be stored");
        database
            .update_emby_migration_job_status(&job.id, "RUNNING", "ITEMS", None)
            .await?;
        tokio::fs::remove_file(
            config_dir
                .join("plugin-secrets")
                .join(stored_job.secret_ref),
        )
        .await?;

        service.clone().spawn(job.id.clone());
        let mut failed_job = None;
        for _ in 0..100 {
            let current = database
                .find_emby_migration_job(&job.id)
                .await?
                .expect("migration job should remain stored");
            if current.status == "FAILED" {
                failed_job = Some(current);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let failed_job = failed_job.ok_or("migration job did not reach FAILED")?;

        assert_eq!(failed_job.phase, "ITEMS");
        assert!(failed_job.error.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn target_library_whitelist_skips_excluded_media_without_state_import_or_acl_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        write_fake_emby_migration_plugin(&config_dir)?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let user_id = Uuid::now_v7().to_string();
        let allowed_library_id = "allowed-library";
        let excluded_library_id = "excluded-library";
        let excluded_item_id = "excluded-item";
        database
            .insert_initial_user(&user_id, "alice", "Alice", "hash")
            .await?;
        for (library_id, name) in [
            (allowed_library_id, "Allowed library"),
            (excluded_library_id, "Excluded library"),
        ] {
            sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
                .bind(library_id)
                .bind(name)
                .execute(database.pool())
                .await?;
        }
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 provider_ids_json, identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, 2024, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(excluded_item_id)
        .bind(excluded_library_id)
        .bind("Excluded film")
        .bind("excluded film")
        .bind(r#"{"tmdb":"42"}"#)
        .execute(database.pool())
        .await?;

        let plugins = PluginService::new(database.clone(), config_dir.clone());
        plugins.install(EMBY_MIGRATION_PLUGIN_ID).await?;
        plugins
            .update_dynamic_config(
                EMBY_MIGRATION_PLUGIN_ID,
                serde_json::Map::from_iter([
                    ("baseUrl".to_owned(), json!("http://emby.local:8096")),
                    ("apiKey".to_owned(), json!("test-api-key")),
                    ("allowPrivateNetwork".to_owned(), json!(true)),
                ]),
            )
            .await?;
        let service = EmbyMigrationService::new(database.clone(), plugins, config_dir);
        let job = service
            .create_job(
                &user_id,
                CreateMigrationRequest {
                    dry_run: false,
                    merge_policy: MigrationMergePolicy::Merge,
                    emby_user_ids: vec!["emby-user".to_owned()],
                    scope: MigrationScope {
                        user_profile: false,
                        library_access: true,
                        item_state: true,
                        item_state_filters: None,
                        person_favorites: false,
                        target_library_ids: Some(vec![allowed_library_id.to_owned()]),
                    },
                },
            )
            .await?;

        service.run(&job.id).await?;

        let matches = service.list_item_matches(&job.id, 0, 10).await?;
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].status, "SKIPPED");
        assert_eq!(matches[0].match_method, "TMDB_ID");
        assert_eq!(
            matches[0].detail["migrationSkipReason"],
            "TARGET_LIBRARY_EXCLUDED"
        );
        assert!(
            service
                .list_import_records(&job.id, 0, 10)
                .await?
                .is_empty()
        );
        assert!(
            database
                .find_user_item_state_for_migration(&user_id, excluded_item_id)
                .await?
                .is_none()
        );
        let excluded_acl_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_library_access
             WHERE user_id = ? AND library_id = ?",
        )
        .bind(&user_id)
        .bind(excluded_library_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(excluded_acl_rows, 0);
        let allowed_acl_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_library_access
             WHERE user_id = ? AND library_id = ? AND can_view = 1",
        )
        .bind(&user_id)
        .bind(allowed_library_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(allowed_acl_rows, 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn item_state_pages_use_bounded_read_ahead_and_preserve_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        write_paged_emby_migration_plugin(&config_dir)?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let lux_user_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&lux_user_id, "alice", "Alice", "hash")
            .await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind("movies-library")
            .bind("Movies")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, production_year,
                 provider_ids_json, identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind("lux-movie")
        .bind("movies-library")
        .bind("Selected film")
        .bind("selected film")
        .bind(2024_i64)
        .bind(r#"{"tmdb":"42"}"#)
        .execute(database.pool())
        .await?;

        let plugins = PluginService::new(database.clone(), config_dir.clone());
        plugins.install(EMBY_MIGRATION_PLUGIN_ID).await?;
        plugins
            .update_dynamic_config(
                EMBY_MIGRATION_PLUGIN_ID,
                serde_json::Map::from_iter([
                    ("baseUrl".to_owned(), json!("http://emby.local:8096")),
                    ("apiKey".to_owned(), json!("test-api-key")),
                    ("allowPrivateNetwork".to_owned(), json!(true)),
                ]),
            )
            .await?;
        let service = EmbyMigrationService::new(database.clone(), plugins, config_dir.clone());
        let job = service
            .create_job(
                &lux_user_id,
                CreateMigrationRequest {
                    dry_run: false,
                    merge_policy: MigrationMergePolicy::Merge,
                    emby_user_ids: vec!["emby-user".to_owned()],
                    scope: MigrationScope {
                        user_profile: false,
                        library_access: false,
                        item_state: true,
                        item_state_filters: Some(vec![MigrationUserStateFilter::Played]),
                        person_favorites: false,
                        target_library_ids: Some(vec!["movies-library".to_owned()]),
                    },
                },
            )
            .await?;

        service.run(&job.id).await?;
        let matches = service.list_item_matches(&job.id, 0, 10).await?;
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].status, "MATCHED");
        let calls = tokio::fs::read_to_string(
            config_dir
                .join("plugins")
                .join(EMBY_MIGRATION_PLUGIN_ID)
                .join("migration-calls.jsonl"),
        )
        .await?;
        let state_calls = calls
            .lines()
            .filter(|line| line.contains("migration.user_state"))
            .collect::<Vec<_>>();
        assert_eq!(state_calls.len(), 2);
        assert!(state_calls[0].contains("\"startIndex\":0"));
        assert!(state_calls[1].contains("\"startIndex\":500"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn favorite_only_migration_forwards_only_selected_source_filter()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        write_filter_observing_emby_migration_plugin(&config_dir)?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let lux_user_id = Uuid::now_v7().to_string();
        let library_id = "movies-library";
        database
            .insert_initial_user(&lux_user_id, "alice", "Alice", "hash")
            .await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(library_id)
            .bind("Movies")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, ?, ?, ?, 1, 1)",
        )
        .bind("movies-root")
        .bind(library_id)
        .bind("/media/movies")
        .bind("/media/movies")
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, provider_ids_json,
                identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind("lux-movie")
        .bind(library_id)
        .bind("Favourite film")
        .bind("favourite film")
        .bind(r#"{"tmdb":"42"}"#)
        .execute(database.pool())
        .await?;

        let plugins = PluginService::new(database.clone(), config_dir.clone());
        plugins.install(EMBY_MIGRATION_PLUGIN_ID).await?;
        plugins
            .update_dynamic_config(
                EMBY_MIGRATION_PLUGIN_ID,
                serde_json::Map::from_iter([
                    ("baseUrl".to_owned(), json!("http://emby.local:8096")),
                    ("apiKey".to_owned(), json!("test-api-key")),
                    ("allowPrivateNetwork".to_owned(), json!(true)),
                ]),
            )
            .await?;
        let service = EmbyMigrationService::new(database.clone(), plugins, config_dir.clone());
        let job = service
            .create_job(
                &lux_user_id,
                CreateMigrationRequest {
                    dry_run: false,
                    merge_policy: MigrationMergePolicy::Merge,
                    emby_user_ids: vec!["emby-user".to_owned()],
                    scope: MigrationScope {
                        user_profile: false,
                        library_access: false,
                        item_state: true,
                        item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
                        person_favorites: true,
                        // Omit the target whitelist to exercise the legacy
                        // compatibility path: a restricted user should
                        // still push its safely mapped source library.
                        target_library_ids: None,
                    },
                },
            )
            .await?;

        service.run(&job.id).await?;
        let calls = tokio::fs::read_to_string(
            config_dir
                .join("plugins")
                .join(EMBY_MIGRATION_PLUGIN_ID)
                .join("migration-calls.jsonl"),
        )
        .await?;
        let state_calls = calls
            .lines()
            .filter(|line| line.contains("migration.user_state"))
            .collect::<Vec<_>>();
        let user_calls = calls
            .lines()
            .filter(|line| line.contains("migration.list_users"))
            .collect::<Vec<_>>();
        assert_eq!(user_calls.len(), 1);
        assert!(user_calls[0].contains("\"userIds\":[\"emby-user\"]"));
        assert!(user_calls[0].contains(
            "\"userFields\":[\"id\",\"name\",\"enableAllFolders\",\"enabledFolders\",\"libraryFolders\"]"
        ));
        assert_eq!(state_calls.len(), 1);
        assert!(state_calls[0].contains("\"stateFilter\":\"FAVORITE\""));
        assert!(state_calls[0].contains("\"stateFields\":[\"isFavorite\"]"));
        assert!(state_calls[0].contains("\"sourceLibraryIds\":[\"source-movies\"]"));
        let person_calls = calls
            .lines()
            .filter(|line| line.contains("migration.person_favorites"))
            .collect::<Vec<_>>();
        assert_eq!(person_calls.len(), 1);
        assert!(!person_calls[0].contains("sourceLibraryIds"));
        assert!(!calls.contains("\"stateFilter\":\"PLAYED\""));
        assert!(!calls.contains("\"stateFilter\":\"RESUMABLE\""));
        Ok(())
    }

    #[cfg(unix)]
    fn write_fake_emby_migration_plugin(
        config_dir: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let plugin_root = config_dir.join(format!("plugins/{EMBY_MIGRATION_PLUGIN_ID}"));
        let binary_dir = plugin_root.join("binaries");
        fs::create_dir_all(&binary_dir)?;
        let entrypoint = binary_dir.join("plugin");
        fs::write(
            &entrypoint,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    migration.test)
      result='{"serverName":"Fixture Emby","historyCapability":"ITEM_STATE"}'
      ;;
    migration.list_users)
      result='{"items":[{"id":"emby-user","name":"Alice","hasPassword":false,"isDisabled":false,"isAdministrator":false,"enableAllFolders":true,"enabledFolders":[],"enableRemoteAccess":false,"enableContentDownloading":false,"primaryImageTag":null}],"historyCapability":"ITEM_STATE"}'
      ;;
    migration.user_state)
      result='{"items":[{"id":"emby-item","name":"Excluded film","itemType":"Movie","productionYear":2024,"providerIds":{"tmdb":"42"},"parentId":null,"seriesId":null,"seasonId":null,"indexNumber":null,"parentIndexNumber":null,"userData":{"playbackPositionTicks":1,"played":true,"isFavorite":false,"playCount":1,"lastPlayedDate":null}}],"startIndex":0,"totalRecordCount":1,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
    *)
      result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
  esac
  printf '{"id":"%s","result":%s}\n' "$id" "$result"
done
"#,
        )?;
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))?;
        fs::write(
            plugin_root.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": EMBY_MIGRATION_PLUGIN_ID,
                "name": "Fixture Emby migration",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": PLUGIN_TYPE_DATA_MIGRATION,
                "category": PLUGIN_CATEGORY_MIGRATION,
                "capabilities": [EMBY_MIGRATION_CAPABILITY],
                "configFields": [
                    {"key": "baseUrl", "label": "Emby URL", "type": "text", "required": true},
                    {"key": "apiKey", "label": "Emby API key", "type": "password", "required": true, "sensitive": true},
                    {"key": "allowPrivateNetwork", "label": "Private network", "type": "toggle", "defaultValue": false}
                ],
                "permissions": {"network": ["example.invalid"], "filesystem": []},
                "files": []
            }))?,
        )?;
        Ok(())
    }

    #[cfg(unix)]
    fn write_paged_emby_migration_plugin(
        config_dir: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};

        write_fake_emby_migration_plugin(config_dir)?;
        let entrypoint = config_dir.join(format!(
            "plugins/{EMBY_MIGRATION_PLUGIN_ID}/binaries/plugin"
        ));
        fs::write(
            &entrypoint,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  start_index=$(printf '%s' "$line" | sed -n 's/.*"startIndex":\([0-9]*\).*/\1/p')
  printf '%s\n' "$line" >> migration-calls.jsonl
  case "$method" in
    migration.test)
      result='{"serverName":"Paged Fixture Emby","historyCapability":"ITEM_STATE","supportsFilteredReads":true}'
      ;;
    migration.list_users)
      result='{"items":[{"id":"emby-user","name":"Alice","hasPassword":false,"isDisabled":false,"isAdministrator":false,"enableAllFolders":true,"enabledFolders":[],"enableRemoteAccess":false,"enableContentDownloading":false,"primaryImageTag":null}],"historyCapability":"ITEM_STATE"}'
      ;;
    migration.user_state)
      if [ "$start_index" = "0" ]; then
          result='{"items":[{"id":"emby-item","name":"Selected film","itemType":"Movie","productionYear":2024,"providerIds":{"tmdb":"42"},"parentId":null,"seriesId":null,"seasonId":null,"indexNumber":null,"parentIndexNumber":null,"userData":{"playbackPositionTicks":1,"played":true,"isFavorite":false,"playCount":1,"lastPlayedDate":null}}],"startIndex":0,"totalRecordCount":1000,"nextStartIndex":500,"historyCapability":"ITEM_STATE"}'
      else
          result='{"items":[],"startIndex":500,"totalRecordCount":1000,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      fi
      ;;
    *)
      result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
  esac
  printf '{"id":"%s","result":%s}\n' "$id" "$result"
done
"#,
        )?;
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[cfg(unix)]
    fn write_filter_observing_emby_migration_plugin(
        config_dir: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let plugin_root = config_dir.join(format!("plugins/{EMBY_MIGRATION_PLUGIN_ID}"));
        let binary_dir = plugin_root.join("binaries");
        fs::create_dir_all(&binary_dir)?;
        let entrypoint = binary_dir.join("plugin");
        fs::write(
            &entrypoint,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  printf '%s\n' "$line" >> migration-calls.jsonl
  case "$method" in
    plugin.hello)
      result='{"protocolVersion":1,"pluginId":"org.lux.emby-migration","capabilities":["migration.emby"]}'
      ;;
    migration.test)
      result='{"serverName":"Fixture Emby","historyCapability":"ITEM_STATE","supportsFilteredReads":true}'
      ;;
    migration.list_users)
      result='{"items":[{"id":"emby-user","name":"Alice","hasPassword":false,"isDisabled":false,"isAdministrator":false,"enableAllFolders":false,"enabledFolders":["source-movies"],"enableRemoteAccess":false,"enableContentDownloading":false,"primaryImageTag":null}],"historyCapability":"ITEM_STATE","libraryFolders":[{"id":"source-movies","name":"Movies","locations":["/media/movies"]}]}'
      ;;
    migration.user_state)
      case "$line" in
        *'"stateFilter":"FAVORITE"'*)
          result='{"items":[{"id":"emby-item","name":"Favourite film","itemType":"Movie","productionYear":null,"providerIds":{"tmdb":"42"},"parentId":null,"seriesId":null,"seasonId":null,"indexNumber":null,"parentIndexNumber":null,"userData":{"isFavorite":true}}],"startIndex":0,"totalRecordCount":1,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
          ;;
        *)
          result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
          ;;
      esac
      ;;
    migration.person_favorites)
      result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
    *)
      result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
  esac
  printf '{"id":"%s","result":%s}\n' "$id" "$result"
done
"#,
        )?;
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))?;
        fs::write(
            plugin_root.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": EMBY_MIGRATION_PLUGIN_ID,
                "name": "Fixture Emby migration with filtering",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": PLUGIN_TYPE_DATA_MIGRATION,
                "category": PLUGIN_CATEGORY_MIGRATION,
                "capabilities": [EMBY_MIGRATION_CAPABILITY],
                "configFields": [
                    {"key": "baseUrl", "label": "Emby URL", "type": "text", "required": true},
                    {"key": "apiKey", "label": "Emby API key", "type": "password", "required": true, "sensitive": true},
                    {"key": "allowPrivateNetwork", "label": "Private network", "type": "toggle", "defaultValue": false}
                ],
                "permissions": {"network": ["example.invalid"], "filesystem": []},
                "files": []
            }))?,
        )?;
        Ok(())
    }

    #[test]
    fn migration_cursor_advances_to_next_page_without_replaying_successful_page() {
        let users = vec!["user-1".to_owned(), "user-2".to_owned()];
        let scope = MigrationScope::default();
        let cursor = next_migration_cursor(
            &users,
            0,
            MigrationPageKind::UserState(MigrationUserStateFilter::Played),
            Some(MigrationUserStateFilter::Played),
            Some(500),
            &scope,
        )
        .expect("next page cursor");
        assert_eq!(cursor.user_id.as_deref(), Some("user-1"));
        assert_eq!(cursor.kind.as_deref(), Some("USER_STATE"));
        assert_eq!(cursor.state_filter, Some(MigrationUserStateFilter::Played));
        assert_eq!(cursor.start_index, 500);
    }

    #[test]
    fn migration_cursor_moves_from_last_state_page_to_person_favorites() {
        let users = vec!["user-1".to_owned()];
        let scope = MigrationScope::default();
        let cursor = next_migration_cursor(
            &users,
            0,
            MigrationPageKind::UserState(MigrationUserStateFilter::Resumable),
            Some(MigrationUserStateFilter::Resumable),
            None,
            &scope,
        )
        .expect("person favorites cursor");
        assert!(cursor.is_person_favorites());
        assert_eq!(cursor.start_index, 0);
    }

    #[test]
    fn migration_cursor_skips_unselected_item_state_filters() {
        let users = vec!["user-1".to_owned()];
        let scope = MigrationScope {
            user_profile: false,
            library_access: false,
            item_state: true,
            item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
            person_favorites: false,
            target_library_ids: Some(vec!["library-1".to_owned()]),
        };

        assert_eq!(
            next_migration_cursor(
                &users,
                0,
                MigrationPageKind::UserState(MigrationUserStateFilter::Favorite),
                Some(MigrationUserStateFilter::Favorite),
                None,
                &scope,
            ),
            None
        );
    }

    #[test]
    fn invalid_or_empty_migration_cursor_starts_from_beginning() {
        assert_eq!(MigrationResumeCursor::parse("{}"), None);
        assert_eq!(MigrationResumeCursor::parse("not-json"), None);
        let cursor = MigrationResumeCursor::parse(
            r#"{"kind":"USER_STATE","userId":"user-1","stateFilter":"PLAYED","startIndex":500}"#,
        )
        .expect("valid cursor");
        assert!(cursor.is_state(MigrationUserStateFilter::Played));
    }

    #[test]
    fn fresh_users_skip_durable_handled_item_lookup() {
        assert!(!should_lookup_handled_items(None, 0, None, 0));
        assert!(should_lookup_handled_items(None, 3, None, 0));

        let cursor = MigrationResumeCursor {
            kind: Some("USER_STATE".to_owned()),
            user_id: Some("user-1".to_owned()),
            state_filter: Some(MigrationUserStateFilter::Played),
            start_index: 500,
        };
        assert!(should_lookup_handled_items(Some(&cursor), 0, Some(0), 0));
        assert!(!should_lookup_handled_items(Some(&cursor), 0, Some(0), 1));
        assert!(should_lookup_handled_items(Some(&cursor), 0, None, 0));
    }

    #[test]
    fn migration_user_selection_excludes_unselected_users() {
        let users = vec![
            migration_test_user("user-1", "Alice"),
            migration_test_user("user-2", "Bob"),
        ];

        let selected = select_migration_users(users, r#"["user-2"]"#)
            .expect("selected user should be present");

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "user-2");
    }

    fn migration_test_user(id: &str, name: &str) -> MigrationUser {
        MigrationUser {
            id: id.to_owned(),
            name: name.to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: true,
            enabled_folders: Vec::new(),
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        }
    }

    fn migration_test_item(id: &str, name: &str) -> MigrationItem {
        MigrationItem {
            id: id.to_owned(),
            name: name.to_owned(),
            item_type: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: Some(MigrationUserData {
                playback_position_ticks: 1,
                played: true,
                is_favorite: false,
                play_count: 1,
                last_played_date: None,
            }),
        }
    }

    #[test]
    fn plugin_invalid_response_is_recoverable_when_returned_by_rpc() {
        assert!(is_invalid_migration_response(
            &PluginServiceError::InvalidResponse
        ));
        assert!(is_invalid_migration_response(&PluginServiceError::Runtime(
            PluginRuntimeError::Plugin {
                code: "PLUGIN_INVALID_RESPONSE".to_owned(),
                message: "invalid item".to_owned(),
            }
        )));
        assert!(!is_invalid_migration_response(
            &PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                code: "PLUGIN_AUTH_FAILED".to_owned(),
                message: "authentication failed".to_owned(),
            })
        ));
    }

    #[tokio::test]
    async fn rate_limited_source_calls_retry_with_a_bounded_attempt_count() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = Arc::clone(&attempts);
        let result = retry_rate_limited_source_call(|| {
            let attempt = operation_attempts.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if attempt < 3 {
                    Err(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                        code: "PLUGIN_RATE_LIMITED".to_owned(),
                        message: "retry".to_owned(),
                    }))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await
        .expect("a transient source limit should recover");

        assert_eq!(result.value, 3);
        assert_eq!(result.attempts, 3);
        assert_eq!(result.rate_limited_responses, 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn rate_limited_source_calls_stop_after_the_retry_budget() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let operation_attempts = Arc::clone(&attempts);
        let result = retry_rate_limited_source_call(|| {
            operation_attempts.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(PluginServiceError::Runtime(PluginRuntimeError::Plugin {
                    code: "PLUGIN_RATE_LIMITED".to_owned(),
                    message: "retry".to_owned(),
                }))
            }
        })
        .await
        .expect_err("a permanently rate-limited source must stop");

        assert_eq!(
            result.attempts,
            u64::from(MAX_SOURCE_RATE_LIMIT_RETRIES) + 1
        );
        assert_eq!(
            result.rate_limited_responses,
            u64::from(MAX_SOURCE_RATE_LIMIT_RETRIES) + 1
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            usize::try_from(MAX_SOURCE_RATE_LIMIT_RETRIES + 1).expect("small retry budget")
        );
    }

    #[test]
    fn invalid_migration_item_report_has_stable_source_metadata() {
        let invalid = InvalidMigrationItem {
            user_id: "emby-user".to_owned(),
            start_index: 27365,
            range_limit: 1,
            kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
        };

        assert_eq!(
            invalid_item_report_id(&invalid),
            "invalid:USER_STATE_PLAYED:emby-user:27365"
        );
        let detail: serde_json::Value =
            serde_json::from_str(&invalid_item_report_detail(&invalid)).expect("valid JSON");
        assert_eq!(detail["reason"], "PLUGIN_INVALID_RESPONSE");
        assert_eq!(detail["sourceStartIndex"], 27365);
        assert_eq!(detail["pageKind"], "USER_STATE_PLAYED");
    }

    #[test]
    fn recovery_budget_reports_unresolved_ranges_instead_of_single_items() {
        let invalid = InvalidMigrationItem {
            user_id: "emby-user".to_owned(),
            start_index: 64,
            range_limit: 32,
            kind: MigrationPageKind::UserState(MigrationUserStateFilter::Favorite),
        };
        let detail: serde_json::Value =
            serde_json::from_str(&invalid_item_report_detail(&invalid)).expect("valid JSON");
        assert_eq!(detail["reason"], "PLUGIN_INVALID_RESPONSE_RECOVERY_BUDGET");
        assert_eq!(detail["sourceRangeLimit"], 32);
    }

    #[test]
    fn duplicate_state_filter_results_are_claimed_once() {
        let item = MigrationItem {
            id: "emby-1".to_owned(),
            name: "The Film".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: Some(MigrationUserData {
                playback_position_ticks: 0,
                played: true,
                is_favorite: true,
                play_count: 1,
                last_played_date: None,
            }),
        };
        let mut seen = HashSet::new();

        assert_eq!(
            collect_recorded_state_items(vec![item.clone()], &mut seen).len(),
            1
        );
        assert!(collect_recorded_state_items(vec![item], &mut seen).is_empty());
    }

    #[test]
    fn duplicate_state_items_are_removed_before_identity_lookup() {
        let item = MigrationItem {
            id: "emby-1".to_owned(),
            name: "The Film".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: Some(MigrationUserData {
                playback_position_ticks: 0,
                played: true,
                is_favorite: false,
                play_count: 1,
                last_played_date: None,
            }),
        };
        let duplicate = item.clone();
        let mut seen = HashSet::new();

        let unique = collect_recorded_state_items(vec![item, duplicate], &mut seen);

        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].id, "emby-1");
    }

    #[test]
    fn handled_state_items_are_removed_before_identity_lookup() {
        let items = vec![
            migration_test_item("emby-1", "The Film"),
            migration_test_item("emby-2", "Another Film"),
        ];
        let handled = HashSet::from([String::from("emby-1")]);

        let unhandled = retain_unhandled_state_items(items, &handled);

        assert_eq!(
            unhandled
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["emby-2"]
        );
    }

    #[test]
    fn duplicate_media_identity_lookups_are_collapsed() {
        let items = vec![
            migration_test_item("emby-1", "The Film"),
            migration_test_item("emby-2", "The Film"),
        ];

        let lookups = migration_media_identity_lookups(&items);

        assert_eq!(lookups.len(), 1);
    }

    #[test]
    fn person_identity_index_is_needed_only_for_favorite_people() {
        let mut item = MigrationItem {
            id: "emby-person".to_owned(),
            name: "演员甲".to_owned(),
            item_type: "Person".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };

        assert!(is_migratable_person_favorite(&item));

        item.user_data = Some(MigrationUserData {
            playback_position_ticks: 0,
            played: false,
            is_favorite: false,
            play_count: 0,
            last_played_date: None,
        });
        assert!(!is_migratable_person_favorite(&item));

        item.item_type = "Movie".to_owned();
        item.user_data = None;
        assert!(!is_migratable_person_favorite(&item));
    }

    #[test]
    fn enabled_source_folders_map_to_unique_lux_libraries() {
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: false,
            enable_all_folders: false,
            enabled_folders: vec!["emby-movies".to_owned()],
            enable_remote_access: false,
            enable_content_downloading: false,
            primary_image_tag: None,
        };
        let source_folders = vec![MigrationLibraryFolder {
            id: "emby-movies".to_owned(),
            guid: None,
            name: "Movies".to_owned(),
            locations: vec!["/media/movies".to_owned()],
        }];
        let lux_libraries = vec![MigrationLuxLibraryIdentity {
            id: "lux-movies".to_owned(),
            name: "Movies".to_owned(),
            root_paths: vec!["/media/movies".to_owned()],
        }];

        assert_eq!(
            map_enabled_library_ids(&user, Some(&source_folders), &lux_libraries),
            HashSet::from(["lux-movies".to_owned()])
        );

        let lux_libraries = vec![
            MigrationLuxLibraryIdentity {
                id: "lux-other".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/other".to_owned()],
            },
            MigrationLuxLibraryIdentity {
                id: "lux-movies".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/movies".to_owned()],
            },
        ];
        assert_eq!(
            map_enabled_library_ids(&user, Some(&source_folders), &lux_libraries),
            HashSet::from(["lux-movies".to_owned()])
        );
    }

    #[test]
    fn ambiguous_source_folder_mapping_is_unavailable_for_permission_sync() {
        let mut user = migration_test_user("emby-user", "Alice");
        user.enable_all_folders = false;
        user.enabled_folders = vec!["emby-movies".to_owned()];
        let source_folders = vec![MigrationLibraryFolder {
            id: "emby-movies".to_owned(),
            guid: None,
            name: "Movies".to_owned(),
            locations: vec!["/media/movies".to_owned()],
        }];
        let lux_libraries = vec![
            MigrationLuxLibraryIdentity {
                id: "lux-one".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/one".to_owned()],
            },
            MigrationLuxLibraryIdentity {
                id: "lux-two".to_owned(),
                name: "Movies".to_owned(),
                root_paths: vec!["/media/two".to_owned()],
            },
        ];
        assert_eq!(
            map_enabled_library_ids_checked(&user, Some(&source_folders), &lux_libraries),
            None
        );
    }

    #[test]
    fn emby_guid_cross_mount_and_unmatched_folders_map_cleanly() {
        let mut user = migration_test_user("emby-user", "Alice");
        user.enable_all_folders = false;
        user.enabled_folders = vec![
            "A1B2C3D4-E5F6-4789-0ABC-DEF123456789".to_owned(),
            "music-guid-999".to_owned(),
        ];
        let source_folders = vec![
            MigrationLibraryFolder {
                id: "3".to_owned(),
                guid: Some("a1b2c3d4e5f647890abcdef123456789".to_owned()),
                name: "Movies".to_owned(),
                locations: vec!["/data/emby/movies".to_owned()],
            },
            MigrationLibraryFolder {
                id: "9".to_owned(),
                guid: Some("music-guid-999".to_owned()),
                name: "Music".to_owned(),
                locations: vec!["/data/emby/music".to_owned()],
            },
        ];
        let lux_libraries = vec![MigrationLuxLibraryIdentity {
            id: "lux-movies".to_owned(),
            name: "Movies".to_owned(),
            root_paths: vec!["/media/movies".to_owned()],
        }];

        // Unique name matches despite different container mount paths, Emby 4.x Guid
        // matches regardless of dashes/casing, and unmatched Music folder does not abort ACLs.
        assert_eq!(
            map_enabled_library_ids_checked(&user, Some(&source_folders), &lux_libraries),
            Some(HashSet::from(["lux-movies".to_owned()]))
        );
        // Source-side filter still emits Emby ItemId ("3") for ParentId queries.
        assert_eq!(
            source_library_ids_for_user(
                &user,
                Some(&source_folders),
                &lux_libraries,
                &HashSet::from(["lux-movies".to_owned()]),
            ),
            Some(vec!["3".to_owned()])
        );
    }

    #[test]
    fn migration_user_permissions_do_not_promote_emby_admins() {
        let user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: true,
            is_administrator: true,
            enable_all_folders: false,
            enabled_folders: Vec::new(),
            enable_remote_access: true,
            enable_content_downloading: true,
            primary_image_tag: None,
        };

        let update = migration_user_update(&user);

        assert_eq!(update.is_disabled, Some(true));
        assert_eq!(update.can_remote_access, Some(true));
        assert_eq!(update.can_download, Some(true));
        assert_eq!(update.is_admin, None);
        assert_eq!(update.can_manage_server, None);
    }

    #[test]
    fn unchanged_user_profile_skips_the_profile_update() {
        let lux_user = UserRecord {
            id: Uuid::now_v7().into(),
            username_normalized: "alice".to_owned(),
            display_name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            disabled_reason: String::new(),
            disabled_message: String::new(),
            disabled_at: None,
            is_admin: false,
            can_manage_server: false,
            can_remote_access: true,
            can_download: false,
            last_login_at: None,
            last_activity_at: None,
        };
        let source_user = MigrationUser {
            id: "emby-user".to_owned(),
            name: "Alice".to_owned(),
            has_password: false,
            is_disabled: false,
            is_administrator: true,
            enable_all_folders: true,
            enabled_folders: Vec::new(),
            enable_remote_access: true,
            enable_content_downloading: false,
            primary_image_tag: None,
        };
        assert!(!migration_user_profile_changed(&lux_user, &source_user));

        let mut changed_source_user = source_user;
        changed_source_user.enable_content_downloading = true;
        assert!(migration_user_profile_changed(
            &lux_user,
            &changed_source_user
        ));
    }

    fn identity(id: &str, provider_ids: &str) -> StoredMigrationMediaIdentity {
        StoredMigrationMediaIdentity {
            id: id.to_owned(),
            library_id: "library-1".to_owned(),
            item_type: "MOVIE".to_owned(),
            title: "The Film".to_owned(),
            production_year: Some(2024),
            provider_ids_json: Some(provider_ids.to_owned()),
            series_id: None,
            season_number: None,
            episode_number: None,
        }
    }

    #[test]
    fn provider_id_match_is_unique_and_strongest() {
        let item = MigrationItem {
            id: "emby-1".to_owned(),
            name: "Different title".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::from([(String::from("Tmdb"), String::from("42"))]),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };
        let index = MigrationMediaIdentityIndex::new(vec![identity("lux-1", r#"{"tmdb":"42"}"#)]);
        let outcome = match_item(&item, &index);
        assert_eq!(outcome.lux_item_id.as_deref(), Some("lux-1"));
        assert_eq!(outcome.method, "TMDB_ID");
        assert_eq!(outcome.status, "MATCHED");
    }

    #[test]
    fn ambiguous_title_match_is_not_guessed() {
        let item = MigrationItem {
            id: "emby-1".to_owned(),
            name: "The Film".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };
        let index = MigrationMediaIdentityIndex::new(vec![
            identity("lux-1", "{}"),
            identity("lux-2", "{}"),
        ]);
        let outcome = match_item(&item, &index);
        assert_eq!(outcome.lux_item_id, None);
        assert_eq!(outcome.status, "CONFLICT");
    }

    #[test]
    fn selected_library_conflicts_do_not_trigger_unfiltered_fallback() {
        let item = MigrationItem {
            id: "emby-1".to_owned(),
            name: "The Film".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids: BTreeMap::from([(String::from("Tmdb"), String::from("42"))]),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };
        let index = MigrationMediaIdentityIndex::new(vec![
            identity("lux-1", r#"{"tmdb":"42"}"#),
            identity("lux-2", r#"{"tmdb":"42"}"#),
        ]);

        assert_eq!(match_item(&item, &index).status, "CONFLICT");
        assert!(!needs_unfiltered_library_fallback(&item, &index, None));
    }

    #[test]
    fn migration_match_detail_includes_lux_series_context() {
        let item = MigrationItem {
            id: "emby-episode-1".to_owned(),
            name: "第十集".to_owned(),
            item_type: "Episode".to_owned(),
            production_year: Some(1986),
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: Some("emby-series-1".to_owned()),
            season_id: Some("emby-season-2".to_owned()),
            index_number: Some(10),
            parent_index_number: Some(2),
            series_name: Some("西游记".to_owned()),
            user_data: None,
        };
        let identities = vec![
            StoredMigrationMediaIdentity {
                id: "lux-series-1".to_owned(),
                library_id: "library-1".to_owned(),
                item_type: "SERIES".to_owned(),
                title: "西游记".to_owned(),
                production_year: Some(1986),
                provider_ids_json: None,
                series_id: None,
                season_number: None,
                episode_number: None,
            },
            StoredMigrationMediaIdentity {
                id: "lux-episode-1".to_owned(),
                library_id: "library-1".to_owned(),
                item_type: "EPISODE".to_owned(),
                title: "第十集".to_owned(),
                production_year: Some(1986),
                provider_ids_json: None,
                series_id: Some("lux-series-1".to_owned()),
                season_number: Some(2),
                episode_number: Some(10),
            },
        ];
        let outcome = MatchOutcome {
            lux_item_id: Some("lux-episode-1".to_owned()),
            method: "EPISODE_KEY",
            confidence: Some(95),
            status: "MATCHED",
        };

        let detail = migration_item_detail(
            &item,
            &outcome,
            &MigrationMediaIdentityIndex::new(identities),
        );

        assert_eq!(detail["luxTitle"], "第十集");
        assert_eq!(detail["luxSeriesTitle"], "西游记");
        assert_eq!(detail["luxSeasonNumber"], 2);
        assert_eq!(detail["luxEpisodeNumber"], 10);
    }

    #[test]
    fn person_identity_index_groups_provider_and_name_matches_once() {
        let index = MigrationPersonIdentityIndex::new(vec![
            StoredMigrationPersonIdentity {
                id: "person-1".to_owned(),
                display_name: "演员 甲".to_owned(),
                provider: Some("Tmdb".to_owned()),
                provider_id: Some("42".to_owned()),
            },
            StoredMigrationPersonIdentity {
                id: "person-1".to_owned(),
                display_name: "演员 甲".to_owned(),
                provider: Some("Imdb".to_owned()),
                provider_id: Some("nm42".to_owned()),
            },
        ]);

        assert_eq!(
            index
                .by_provider
                .get(&(String::from("tmdb"), String::from("42"))),
            Some(&vec![String::from("person-1")])
        );
        assert_eq!(
            index.by_name.get("演员甲"),
            Some(&vec![String::from("person-1")])
        );
    }

    #[test]
    fn person_identity_lookups_are_deduplicated_and_normalized() {
        let mut first = MigrationItem {
            id: "person-1".to_owned(),
            name: "Actor A".to_owned(),
            item_type: "Person".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::from([("TMDB".to_owned(), "42".to_owned())]),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };
        let second = first.clone();
        first.name = " actor a ".to_owned();

        let lookups = migration_person_identity_lookups(&[first, second]);
        assert_eq!(lookups.len(), 1);
        assert_eq!(lookups[0].normalized_name, "actora");
        assert_eq!(
            lookups[0].provider_ids,
            vec![("tmdb".to_owned(), "42".to_owned())]
        );
    }

    #[test]
    fn recovered_migration_page_keeps_items_and_advances_past_invalid_entries() {
        let page = assemble_recovered_migration_page(
            100,
            4,
            vec![
                (
                    100,
                    migration_page_with_items(&["item-100", "item-101"], 100, 104),
                ),
                (103, migration_page_with_items(&["item-103"], 103, 104)),
            ],
            vec![InvalidMigrationItem {
                user_id: "emby-user".to_owned(),
                start_index: 102,
                range_limit: 1,
                kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
            }],
        );

        assert_eq!(
            page.page
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["item-100", "item-101", "item-103"]
        );
        assert_eq!(page.page.start_index, 100);
        assert_eq!(page.page.next_start_index, None);
        assert_eq!(page.invalid_items.len(), 1);
    }

    #[test]
    fn recovered_migration_page_advances_when_all_requested_items_are_invalid() {
        let page = assemble_recovered_migration_page(
            100,
            4,
            vec![
                (100, empty_migration_page(100)),
                (101, empty_migration_page(101)),
                (102, empty_migration_page(102)),
                (103, empty_migration_page(103)),
            ],
            vec![
                InvalidMigrationItem {
                    user_id: "emby-user".to_owned(),
                    start_index: 100,
                    range_limit: 1,
                    kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
                },
                InvalidMigrationItem {
                    user_id: "emby-user".to_owned(),
                    start_index: 101,
                    range_limit: 1,
                    kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
                },
                InvalidMigrationItem {
                    user_id: "emby-user".to_owned(),
                    start_index: 102,
                    range_limit: 1,
                    kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
                },
                InvalidMigrationItem {
                    user_id: "emby-user".to_owned(),
                    start_index: 103,
                    range_limit: 1,
                    kind: MigrationPageKind::UserState(MigrationUserStateFilter::Played),
                },
            ],
        );

        assert_eq!(page.page.total_record_count, None);
        assert_eq!(page.page.next_start_index, Some(104));
    }

    #[test]
    fn invalid_person_page_becomes_a_skipped_person_favorite_report() {
        let report = invalid_person_favorite_report(&InvalidMigrationItem {
            user_id: "emby-user".to_owned(),
            start_index: 42,
            range_limit: 1,
            kind: MigrationPageKind::PersonFavorites,
        });

        assert_eq!(
            report.emby_person_id,
            "invalid:PERSON_FAVORITES:emby-user:42"
        );
        assert_eq!(report.status, "SKIPPED");
        assert_eq!(report.error.as_deref(), Some("PLUGIN_INVALID_RESPONSE"));
        assert!(report.lux_user_id.is_none());
        assert!(report.lux_person_id.is_none());
    }

    #[test]
    fn invalid_migration_page_ranges_split_until_single_item() {
        assert_eq!(
            split_migration_page_range(27_000, 500),
            Some(((27_000, 250), (27_250, 250)))
        );
        assert_eq!(split_migration_page_range(27_360, 1), None);
    }

    fn migration_page_with_items(
        ids: &[&str],
        start_index: u32,
        total_record_count: u32,
    ) -> MigrationItemPage {
        MigrationItemPage {
            items: ids
                .iter()
                .map(|id| MigrationItem {
                    id: (*id).to_owned(),
                    name: (*id).to_owned(),
                    item_type: "Movie".to_owned(),
                    production_year: None,
                    provider_ids: BTreeMap::new(),
                    parent_id: None,
                    series_id: None,
                    season_id: None,
                    index_number: None,
                    parent_index_number: None,
                    series_name: None,
                    user_data: None,
                })
                .collect(),
            start_index,
            total_record_count: Some(total_record_count),
            next_start_index: Some(start_index + ids.len() as u32),
            history_capability: HistoryCapability::ItemState,
        }
    }

    #[test]
    fn invalid_last_played_date_is_non_fatal() {
        let data = MigrationUserData {
            playback_position_ticks: 10,
            played: true,
            is_favorite: false,
            play_count: 1,
            last_played_date: Some("not-a-date".to_owned()),
        };
        let state = incoming_state(&data).expect("valid numeric state should be accepted");
        assert_eq!(state.last_played_at, None);
        assert_eq!(state.position_ticks, 10);
    }

    #[test]
    fn naive_iso_last_played_date_falls_back_to_utc() {
        let data = MigrationUserData {
            playback_position_ticks: 0,
            played: true,
            is_favorite: false,
            play_count: 1,
            last_played_date: Some("2026-08-21T12:00:00".to_owned()),
        };
        let state = incoming_state(&data).expect("naive ISO timestamp should parse as UTC");
        assert!(state.last_played_at.is_some());
    }

    #[test]
    fn unsplit_truncated_page_keeps_plugin_cursor_and_unknown_total_terminal_stops() {
        let truncated = assemble_recovered_migration_page(
            0,
            500,
            vec![(0, migration_page_with_items(&["a", "b"], 0, 1000))],
            Vec::new(),
        );
        assert_eq!(truncated.page.next_start_index, Some(2));

        let terminal_unknown_total = assemble_recovered_migration_page(
            0,
            500,
            vec![(
                0,
                MigrationItemPage {
                    items: Vec::new(),
                    start_index: 0,
                    total_record_count: None,
                    next_start_index: None,
                    history_capability: HistoryCapability::ItemState,
                },
            )],
            Vec::new(),
        );
        assert_eq!(terminal_unknown_total.page.next_start_index, None);
    }

    #[test]
    fn episode_title_fallback_uses_series_context_and_provider_ids_are_case_insensitive() {
        let index = MigrationMediaIdentityIndex::new(vec![
            StoredMigrationMediaIdentity {
                id: "lux-ep-a".to_owned(),
                library_id: "lib-1".to_owned(),
                item_type: "EPISODE".to_owned(),
                title: "Pilot".to_owned(),
                production_year: None,
                series_id: Some("lux-series-a".to_owned()),
                season_number: Some(1),
                episode_number: Some(1),
                provider_ids_json: None,
            },
            StoredMigrationMediaIdentity {
                id: "lux-ep-b".to_owned(),
                library_id: "lib-1".to_owned(),
                item_type: "EPISODE".to_owned(),
                title: "Pilot".to_owned(),
                production_year: None,
                series_id: Some("lux-series-b".to_owned()),
                season_number: Some(1),
                episode_number: Some(1),
                provider_ids_json: None,
            },
            StoredMigrationMediaIdentity {
                id: "lux-movie-1".to_owned(),
                library_id: "lib-1".to_owned(),
                item_type: "MOVIE".to_owned(),
                title: "The Shawshank Redemption".to_owned(),
                production_year: Some(1994),
                series_id: None,
                season_number: None,
                episode_number: None,
                provider_ids_json: Some(r#"{"imdb":"tt0111161"}"#.to_owned()),
            },
        ]);

        let episode = MigrationItem {
            id: "emby-ep-1".to_owned(),
            name: "Pilot".to_owned(),
            item_type: "Episode".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: Some("emby-series-b".to_owned()),
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(1),
            series_name: None,
            user_data: None,
        };
        assert_eq!(match_item(&episode, &index).status, "CONFLICT");
        let mut series_map = HashMap::new();
        series_map.insert("emby-series-b".to_owned(), "lux-series-b".to_owned());
        let resolved = match_item_with_series_context(&episode, &index, Some(&series_map));
        assert_eq!(resolved.status, "MATCHED");
        assert_eq!(resolved.lux_item_id.as_deref(), Some("lux-ep-b"));

        let localized_episode = MigrationItem {
            id: "emby-ep-localized".to_owned(),
            name: "第 1 集".to_owned(),
            item_type: "Episode".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::new(),
            parent_id: None,
            series_id: Some("emby-series-b".to_owned()),
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(1),
            series_name: Some("Show B".to_owned()),
            user_data: None,
        };
        let localized_match =
            match_item_with_series_context(&localized_episode, &index, Some(&series_map));
        assert_eq!(localized_match.status, "MATCHED");
        assert_eq!(localized_match.method, "EPISODE_KEY");
        assert_eq!(localized_match.lux_item_id.as_deref(), Some("lux-ep-b"));

        let movie = MigrationItem {
            id: "emby-movie-1".to_owned(),
            name: "Different Title".to_owned(),
            item_type: "Movie".to_owned(),
            production_year: None,
            provider_ids: BTreeMap::from([("Imdb".to_owned(), " TT0111161 ".to_owned())]),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            series_name: None,
            user_data: None,
        };
        let movie_match = match_item(&movie, &index);
        assert_eq!(movie_match.status, "MATCHED");
        assert_eq!(movie_match.lux_item_id.as_deref(), Some("lux-movie-1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_job_recovers_failed_and_shutdown_cancelled_jobs_and_resolves_parent_series()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let temp_dir = tempfile::tempdir()?;
        let config_dir = temp_dir.path().join("config");
        write_fake_emby_migration_plugin(&config_dir)?;
        let entrypoint = config_dir.join(format!(
            "plugins/{EMBY_MIGRATION_PLUGIN_ID}/binaries/plugin"
        ));
        fs::write(
            &entrypoint,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  printf '%s\n' "$line" >> migration-calls.jsonl
  case "$method" in
    migration.test)
      result='{"serverName":"Fixture Emby","historyCapability":"ITEM_STATE","supportsFilteredReads":true,"supportsItemIdLookup":true}'
      ;;
    migration.list_users)
      result='{"items":[{"id":"emby-alice","name":"Alice","hasPassword":false,"isDisabled":false,"isAdministrator":false,"enableAllFolders":false,"enabledFolders":["A1B2C3D4-E5F6-4789-0ABC-DEF123456789","music-guid"],"enableRemoteAccess":false,"enableContentDownloading":false,"primaryImageTag":null}],"libraryFolders":[{"id":"3","guid":"a1b2c3d4e5f647890abcdef123456789","name":"TV","locations":["/emby-docker/tv"]},{"id":"9","guid":"music-guid","name":"Music","locations":["/emby-docker/music"]}],"historyCapability":"ITEM_STATE"}'
      ;;
    migration.list_items)
      result='{"items":[{"id":"emby-series-1","name":"Breaking Bad","itemType":"Series","productionYear":2008,"providerIds":{"Tmdb":"1396"},"parentId":null,"seriesId":null,"seasonId":null,"indexNumber":null,"parentIndexNumber":null,"userData":null}],"startIndex":0,"totalRecordCount":1,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
    migration.user_state)
      result='{"items":[{"id":"emby-season-1","name":"第 1 季","itemType":"Season","productionYear":2008,"providerIds":{},"parentId":"emby-series-1","seriesId":"emby-series-1","seasonId":null,"indexNumber":1,"parentIndexNumber":null,"seriesName":"Breaking Bad","userData":{"playbackPositionTicks":0,"played":true,"isFavorite":false,"playCount":1,"lastPlayedDate":null}},{"id":"emby-ep-1","name":"第 1 集","itemType":"Episode","productionYear":2008,"providerIds":{},"parentId":"emby-season-1","seriesId":"emby-series-1","seasonId":"emby-season-1","indexNumber":1,"parentIndexNumber":1,"seriesName":"Breaking Bad","userData":{"playbackPositionTicks":500,"played":false,"isFavorite":true,"playCount":0,"lastPlayedDate":null}}],"startIndex":0,"totalRecordCount":2,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
    migration.person_favorites)
      result='{"items":[{"id":"emby-person-1","name":"Bryan Cranston","itemType":"Person","productionYear":null,"providerIds":{"Imdb":"NM0186505"},"parentId":null,"seriesId":null,"seasonId":null,"indexNumber":null,"parentIndexNumber":null,"userData":null}],"startIndex":0,"totalRecordCount":1,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
    *)
      result='{"items":[],"startIndex":0,"totalRecordCount":0,"nextStartIndex":null,"historyCapability":"ITEM_STATE"}'
      ;;
  esac
  printf '{"id":"%s","result":%s}\n' "$id" "$result"
done
"#,
        )?;
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))?;

        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        })
        .await?;
        let admin_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&admin_id, "admin", "Admin", "hash")
            .await?;

        let tv_library_id = Uuid::now_v7().to_string();
        let series_id = Uuid::now_v7().to_string();
        let season_id = Uuid::now_v7().to_string();
        let episode_id = Uuid::now_v7().to_string();
        let person_id = Uuid::now_v7().to_string();
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, 'TV', 'SERIES')")
            .bind(&tv_library_id)
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, ?, '/lux/tv', '/lux/tv', 1, 1)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&tv_library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, production_year, provider_ids_json,
                identification_status
             ) VALUES (?, ?, 'SERIES', 'Breaking Bad', 'breaking bad', 2008, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&series_id)
        .bind(&tv_library_id)
        .bind(r#"{"tmdb":"1396"}"#)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, series_id, season_number,
                identification_status
             ) VALUES (?, ?, 'SEASON', 'Season 01', 'season 01', ?, 1, 'LOCAL_CONFIRMED')",
        )
        .bind(&season_id)
        .bind(&tv_library_id)
        .bind(&series_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, series_id, season_number,
                episode_number, identification_status
             ) VALUES (?, ?, 'EPISODE', 'Pilot', 'pilot', ?, 1, 1, 'LOCAL_CONFIRMED')",
        )
        .bind(&episode_id)
        .bind(&tv_library_id)
        .bind(&series_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES (?, 'Bryan Cranston', 'Bryan Cranston', 'bryancranston', 'ACTIVE', unixepoch(), unixepoch())",
        )
        .bind(&person_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO person_identities (
                person_id, provider, provider_id, match_method, confidence, evidence_json,
                created_at, updated_at
             ) VALUES (?, 'imdb', 'nm0186505', 'TEST', 100, '{}', unixepoch(), unixepoch())",
        )
        .bind(&person_id)
        .execute(database.pool())
        .await?;

        let plugins = PluginService::new(database.clone(), config_dir.clone());
        plugins.install(EMBY_MIGRATION_PLUGIN_ID).await?;
        plugins
            .update_dynamic_config(
                EMBY_MIGRATION_PLUGIN_ID,
                serde_json::Map::from_iter([
                    ("baseUrl".to_owned(), json!("https://emby.example.invalid/")),
                    ("apiKey".to_owned(), json!("redacted-test-key")),
                    ("allowPrivateNetwork".to_owned(), json!(false)),
                ]),
            )
            .await?;

        let service = EmbyMigrationService::new(database.clone(), plugins, config_dir.clone());
        let job = service
            .create_job(
                &admin_id,
                CreateMigrationRequest {
                    dry_run: false,
                    merge_policy: MigrationMergePolicy::Merge,
                    scope: MigrationScope {
                        user_profile: true,
                        library_access: true,
                        item_state: true,
                        item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
                        person_favorites: true,
                        target_library_ids: Some(vec![tv_library_id.clone()]),
                    },
                    emby_user_ids: vec!["emby-alice".to_owned()],
                },
            )
            .await?;

        // Simulate a failed job and verify resume_job resets it cleanly back to PENDING.
        database
            .update_emby_migration_job_status(&job.id, "FAILED", "ITEMS", Some("transient error"))
            .await?;
        assert!(service.resume_job(&job.id).await?);
        let after_resume = service.get_job(&job.id).await?;
        assert_eq!(after_resume.status, "PENDING");
        assert_eq!(after_resume.error, None);

        // Run the resumed job to completion.
        service.run(&job.id).await?;
        let completed = service.get_job(&job.id).await?;
        assert_eq!(completed.status, "COMPLETED");
        assert_eq!(completed.matched_count, 3);
        assert_eq!(completed.skipped_count, 0);

        // Empty-password auto-created user gets an actionable warning while still linked.
        let user_links = service.list_user_links(&job.id, 0, 10).await?;
        assert_eq!(user_links.len(), 1);
        assert_eq!(user_links[0].status, "AUTO_CREATED");
        assert!(user_links[0].lux_user_id.is_some());
        assert!(
            user_links[0]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("no password"))
        );

        // Both Season and Episode matched via parent Series lookup even with localized titles.
        let matches = service.list_item_matches(&job.id, 0, 10).await?;
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().any(|m| {
            m.emby_item_id == "emby-season-1"
                && m.lux_item_id.as_deref() == Some(season_id.as_str())
                && m.match_method == "EPISODE_KEY"
        }));
        assert!(matches.iter().any(|m| {
            m.emby_item_id == "emby-ep-1"
                && m.lux_item_id.as_deref() == Some(episode_id.as_str())
                && m.match_method == "EPISODE_KEY"
        }));

        // Person favorite matched case-insensitively without sending sourceLibraryIds.
        let people = service.list_person_favorite_records(&job.id, 0, 10).await?;
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].status, "IMPORTED");
        assert_eq!(people[0].lux_person_id.as_deref(), Some(person_id.as_str()));

        let calls = tokio::fs::read_to_string(
            config_dir
                .join("plugins")
                .join(EMBY_MIGRATION_PLUGIN_ID)
                .join("migration-calls.jsonl"),
        )
        .await?;
        assert!(calls.contains("\"method\":\"migration.list_items\""));
        assert!(calls.contains("\"itemIds\":[\"emby-series-1\"]"));
        let state_call = calls
            .lines()
            .find(|line| line.contains("migration.user_state"))
            .expect("user_state call should be recorded");
        assert!(state_call.contains("\"sourceLibraryIds\":[\"3\"]"));
        let person_call = calls
            .lines()
            .find(|line| line.contains("migration.person_favorites"))
            .expect("person_favorites call should be recorded");
        assert!(!person_call.contains("sourceLibraryIds"));
        Ok(())
    }

    #[test]
    fn next_migration_cursor_uses_first_selected_filter_for_next_user() {
        let scope = MigrationScope {
            item_state: true,
            person_favorites: false,
            item_state_filters: Some(vec![MigrationUserStateFilter::Favorite]),
            ..Default::default()
        };
        let cursor = next_migration_cursor(
            &["u1".to_owned(), "u2".to_owned()],
            0,
            MigrationPageKind::UserState(MigrationUserStateFilter::Favorite),
            Some(MigrationUserStateFilter::Favorite),
            None,
            &scope,
        )
        .expect("should advance to next user");
        assert_eq!(cursor.user_id.as_deref(), Some("u2"));
        assert_eq!(
            cursor.state_filter,
            Some(MigrationUserStateFilter::Favorite)
        );
    }
}
