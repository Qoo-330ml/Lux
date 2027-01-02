use super::*;

#[cfg(test)]
mod plugin_update_tests {
    use serde_json::{Map, json};

    use super::super::super::plugin_store::is_newer_version;
    use super::{
        PluginServiceError, TMDB_PLUGIN_ID, normalize_plugin_config_for_fields,
        reject_direct_image_config_values, validate_config_values,
    };
    use crate::application::plugin_protocol::{PluginConfigField, PluginConfigOption};

    #[test]
    fn compares_numeric_plugin_versions_without_lexical_ordering() {
        assert!(is_newer_version("0.2.0", "0.1.0"));
        assert!(is_newer_version("0.10.0", "0.9.0"));
        assert!(!is_newer_version("1.0.0", "1.0.1"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
    }

    #[test]
    fn compares_semver_prereleases_and_rejects_non_semver_versions() {
        assert!(is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0+build.2", "1.0.0+build.1"));
        assert!(!is_newer_version("build-b", "build-a"));
        assert!(!is_newer_version("1.0.1", "01.0.0"));
    }

    #[test]
    fn normalizes_legacy_tmdb_regional_languages_to_language_groups() {
        let language_options: Vec<PluginConfigOption> = [
            ("zh-CN", "简体中文"),
            ("zh-TW", "繁體中文"),
            ("en-US", "英语 (English)"),
        ]
        .into_iter()
        .map(|(value, label)| PluginConfigOption {
            value: value.to_owned(),
            label: label.to_owned(),
        })
        .collect();
        let fields = vec![
            PluginConfigField {
                key: "preferredLanguage".to_owned(),
                options: language_options.clone(),
                ..PluginConfigField::default()
            },
            PluginConfigField {
                key: "fallbackLanguages".to_owned(),
                options: language_options,
                multiple: true,
                ..PluginConfigField::default()
            },
        ];
        let values = Map::from_iter([
            ("preferredLanguage".to_owned(), json!("en-GB")),
            (
                "fallbackLanguages".to_owned(),
                json!(["zh-SG", "zh-HK", "en-AU"]),
            ),
        ]);

        let tmdb_manifest =
            crate::application::plugin_protocol::PluginManifest::from_value(json!({
                "formatVersion": 1,
                "id": TMDB_PLUGIN_ID,
                "name": "TMDb",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"],
                "files": []
            }))
            .expect("tmdb manifest");
        let tmdb_plugin = crate::application::plugin_runtime::DiscoveredPlugin {
            manifest: tmdb_manifest,
            source_path: std::path::PathBuf::from("tmdb"),
            root_path: std::path::PathBuf::from("tmdb"),
            entrypoint: std::path::PathBuf::from("tmdb/binaries/plugin"),
            icon_path: None,
            is_archive: false,
            builtin: false,
        };
        let normalized = normalize_plugin_config_for_fields(&tmdb_plugin, &fields, values);

        assert_eq!(normalized["preferredLanguage"], "en-US");
        assert_eq!(normalized["fallbackLanguages"], json!(["zh-CN", "zh-TW"]));
    }

    #[test]
    fn image_config_values_accept_only_opaque_sha256_asset_ids() {
        let fields = vec![PluginConfigField {
            key: "customImage".to_owned(),
            input_type: "image".to_owned(),
            ..PluginConfigField::default()
        }];
        let asset_id = format!("sha256:{}", "a".repeat(64));
        let accepted = Map::from_iter([("customImage".to_owned(), json!(asset_id))]);
        assert!(validate_config_values(&fields, &accepted).is_ok());

        for value in [
            json!("../secret"),
            json!("https://images.example.com/custom.jpg"),
            json!(format!("sha256:{}", "A".repeat(64))),
            json!(format!("sha256:{}", "a".repeat(63))),
            json!(null),
        ] {
            let values = Map::from_iter([("customImage".to_owned(), value)]);
            assert!(matches!(
                validate_config_values(&fields, &values),
                Err(PluginServiceError::InvalidConfig)
            ));
        }
    }

    #[test]
    fn generic_plugin_config_updates_cannot_set_host_managed_images() {
        let fields = vec![PluginConfigField {
            key: "customImage".to_owned(),
            input_type: "image".to_owned(),
            ..PluginConfigField::default()
        }];
        let values = Map::from_iter([(
            "customImage".to_owned(),
            json!(format!("sha256:{}", "a".repeat(64))),
        )]);

        assert!(matches!(
            reject_direct_image_config_values(&fields, &values),
            Err(PluginServiceError::InvalidConfig)
        ));
    }
}

#[cfg(test)]
mod plugin_discovery_tests {
    use base64::Engine as _;
    use serde_json::{Map, json};
    use tempfile::tempdir;

    use super::{
        PluginRuntimeError, PluginService, PluginServiceError, discover_plugin_catalog,
        media_probe_params,
    };
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    /// The login-background refresh loop must be stoppable: its handle used to be dropped.
    #[tokio::test]
    async fn the_login_background_worker_stops_on_shutdown()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: root.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new(database, config.config_dir.clone());
        // The periodic wake is fifteen minutes away, so returning at all proves the stop signal
        // reaches the loop.
        assert!(
            super::LOGIN_BACKGROUND_REFRESH_INTERVAL >= std::time::Duration::from_secs(300),
            "the login background refresh must stay a slow fallback"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), service.shutdown())
            .await
            .expect("shutdown must stop the login background worker");
        Ok(())
    }

    #[tokio::test]
    async fn discovers_a_catalog_through_the_async_boundary() {
        let root = tempdir().expect("temporary plugin directory should be created");

        let catalog = discover_plugin_catalog(root.path().to_owned(), None)
            .await
            .expect("plugin discovery should complete");

        assert!(
            catalog.plugins.iter().all(|plugin| plugin.is_builtin()),
            "an empty plugin directory should only expose host built-in plugins"
        );
        assert!(catalog.get(super::MEDIA_INFO_PLUGIN_ID).is_some());
        assert!(catalog.failures.is_empty());
    }

    #[tokio::test]
    async fn writing_plugin_config_advances_the_scraper_client_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: root.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new(database, config.config_dir.clone());
        let revision = service.scraper_client_revision();

        service
            .write_plugin_config("org.example.scraper", &Map::new())
            .await?;

        assert_ne!(revision, service.scraper_client_revision());
        Ok(())
    }

    #[cfg(unix)]
    const SCRAPER_STUB_PLUGIN_ID: &str = "org.example.scraper";

    /// Installs a scraper stub whose `metadata.images` answer carries the width supplied by the
    /// script, and returns a service that can call it.
    #[cfg(unix)]
    async fn install_scraper_stub(
        root: &std::path::Path,
        script: &str,
    ) -> Result<PluginService, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let config_dir = root.join("config");
        let plugin_dir = config_dir.join(format!("plugins/{SCRAPER_STUB_PLUGIN_ID}"));
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        let entrypoint = plugin_dir.join("binaries/plugin");
        tokio::fs::write(&entrypoint, script).await?;
        tokio::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700)).await?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": SCRAPER_STUB_PLUGIN_ID,
                "name": "Scraper stub",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "providerKey": "example",
                "supportedItemTypes": ["Movie"],
                "capabilities": ["metadata.images"],
                "configFields": [{
                    "key": "minWidth",
                    "label": "Minimum width",
                    "type": "number",
                    "required": false,
                    "defaultValue": 1000,
                    "minimum": 0,
                    "maximum": 8192
                }],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service =
            PluginService::new_without_login_background_worker_for_test(database, config_dir);
        service.install(SCRAPER_STUB_PLUGIN_ID).await?;
        Ok(service)
    }

    /// Saving a scraper plugin's config must drop that plugin's cached responses.
    ///
    /// The stub answers `metadata.images` from the config file it receives through
    /// `LUX_PLUGIN_CONFIG_PATH` and appends one line per real RPC, so the second call before the
    /// config change proves the response cache is used and the call after it proves the plugin is
    /// asked again.
    #[cfg(unix)]
    #[tokio::test]
    async fn saving_scraper_config_invalidates_the_plugin_response_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::scraper::{ScraperImageRequest, ScraperItemType};

        let root = tempdir()?;
        let call_log = root.path().join("plugin-calls.log");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"metadata.images"'*)
      printf 'call\n' >> "__CALL_LOG__"
      min_width=1000
      if [ -f "$LUX_PLUGIN_CONFIG_PATH" ]; then
        saved=$(sed -n 's/.*"minWidth"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$LUX_PLUGIN_CONFIG_PATH")
        if [ -n "$saved" ]; then min_width="$saved"; fi
      fi
      printf '{"id":"%s","result":{"images":[{"Type":"Poster","Url":"https://images.example.test/poster.jpg","Width":%s,"Height":1500}],"originalLanguageMode":false}}\n' "$id" "$min_width"
      ;;
    *)
      printf '{"id":"%s","error":{"code":"PLUGIN_UNSUPPORTED_METHOD","message":"unsupported"}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("non-utf8 call log path")?,
        );
        let service = install_scraper_stub(root.path(), &script).await?;
        let client = service.scraper_client(SCRAPER_STUB_PLUGIN_ID).await?;
        let request = || ScraperImageRequest::new(ScraperItemType::Movie, "603", "zh-CN");

        let first = client.images(request()).await?;
        assert_eq!(first.images[0].width, Some(1000));
        let cached = client.images(request()).await?;
        assert_eq!(cached.images[0].width, Some(1000));
        let calls_before = tokio::fs::read_to_string(&call_log)
            .await
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            calls_before, 1,
            "the repeated call should hit the response cache instead of the plugin"
        );

        service
            .update_dynamic_config(
                SCRAPER_STUB_PLUGIN_ID,
                serde_json::Map::from_iter([("minWidth".to_owned(), json!(1500))]),
            )
            .await?;

        let refreshed = client.images(request()).await?;
        assert_eq!(
            refreshed.images[0].width,
            Some(1500),
            "the next scrape must use the saved plugin configuration"
        );
        let calls_after = tokio::fs::read_to_string(&call_log)
            .await
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            calls_after, 2,
            "the config change should force another plugin RPC"
        );
        Ok(())
    }

    /// A plugin process keeps the configuration it read when it started, so a scrape that runs
    /// between the config write (and its first cache clear) and `restart()` can cache a response
    /// produced under the old config. Restart must clear that response once the process has been
    /// replaced, otherwise it survives until the 24h TTL.
    #[cfg(unix)]
    #[tokio::test]
    async fn restart_clears_responses_produced_between_config_save_and_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::scraper::{ScraperImageRequest, ScraperItemType};

        let root = tempdir()?;
        let call_log = root.path().join("plugin-calls.log");
        // Snapshot the config at process start, like a real plugin that reads
        // `LUX_PLUGIN_CONFIG_PATH` once while starting up.
        let script = r#"#!/bin/sh
min_width=1000
if [ -f "$LUX_PLUGIN_CONFIG_PATH" ]; then
  saved=$(sed -n 's/.*"minWidth"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$LUX_PLUGIN_CONFIG_PATH")
  if [ -n "$saved" ]; then min_width="$saved"; fi
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"metadata.images"'*)
      printf 'call\n' >> "__CALL_LOG__"
      printf '{"id":"%s","result":{"images":[{"Type":"Poster","Url":"https://images.example.test/poster.jpg","Width":%s,"Height":1500}],"originalLanguageMode":false}}\n' "$id" "$min_width"
      ;;
    *)
      printf '{"id":"%s","error":{"code":"PLUGIN_UNSUPPORTED_METHOD","message":"unsupported"}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__CALL_LOG__",
            call_log.to_str().ok_or("non-utf8 call log path")?,
        );
        let service = install_scraper_stub(root.path(), &script).await?;
        let client = service.scraper_client(SCRAPER_STUB_PLUGIN_ID).await?;
        let request = || ScraperImageRequest::new(ScraperItemType::Movie, "603", "zh-CN");

        let first = client.images(request()).await?;
        assert_eq!(first.images[0].width, Some(1000));

        service
            .update_dynamic_config(
                SCRAPER_STUB_PLUGIN_ID,
                serde_json::Map::from_iter([("minWidth".to_owned(), json!(1500))]),
            )
            .await?;
        // The old process still answers with its startup snapshot after the immediate clear.
        let stale = client.images(request()).await?;
        assert_eq!(
            stale.images[0].width,
            Some(1000),
            "the old process should still answer with the pre-change config"
        );

        service.restart(SCRAPER_STUB_PLUGIN_ID).await;

        let refreshed = client.images(request()).await?;
        assert_eq!(
            refreshed.images[0].width,
            Some(1500),
            "restart must clear the response cached by the old process after it stops"
        );
        let calls = tokio::fs::read_to_string(&call_log)
            .await
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(calls, 3, "the post-restart call should reach a new process");
        Ok(())
    }

    #[tokio::test]
    async fn listing_plugins_reads_library_options_once_per_plugin()
    -> Result<(), Box<dyn std::error::Error>> {
        const FIRST_PLUGIN_ID: &str = "org.lux.test-library-options-one";
        const SECOND_PLUGIN_ID: &str = "org.lux.test-library-options-two";

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        for (plugin_id, name) in [
            (FIRST_PLUGIN_ID, "Library options one"),
            (SECOND_PLUGIN_ID, "Library options two"),
        ] {
            let plugin_dir = config_dir.join(format!("plugins/{plugin_id}/binaries"));
            tokio::fs::create_dir_all(&plugin_dir).await?;
            tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
            let task_type = format!("LIBRARY_OPTIONS_TASK_{}", plugin_id.replace('.', "_"));
            tokio::fs::write(
                config_dir.join(format!("plugins/{plugin_id}/manifest.json")),
                serde_json::to_vec_pretty(&json!({
                    "formatVersion": 1,
                    "id": plugin_id,
                    "name": name,
                    "version": "1.0.0",
                    "apiVersion": 1,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "metadata",
                    "category": "SCRAPER",
                    "capabilities": ["metadata.search"],
                    "supportedItemTypes": ["Movie"],
                    "configFields": [{
                        "key": "libraryIds",
                        "label": "媒体库",
                        "type": "select",
                        "multiple": true,
                        "optionsSource": "media-libraries"
                    }, {
                        "key": "schedule",
                        "label": "Schedule",
                        "type": "text",
                        "defaultValue": "0 2 * * *"
                    }],
                    "scheduledTasks": [{
                        "taskType": task_type,
                        "ownerType": "GLOBAL",
                        "name": "Library options task",
                        "description": "Library options task",
                        "scheduleConfigKey": "schedule",
                        "defaultSchedule": "0 2 * * *",
                        "requiredConfigKeys": [],
                        "resourceLimit": {}
                    }],
                    "permissions": {"network": [], "filesystem": []},
                    "files": []
                }))?,
            )
            .await?;
        }

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let service = PluginService::new(database.clone(), config_dir);
        service.install(FIRST_PLUGIN_ID).await?;
        service.install(SECOND_PLUGIN_ID).await?;

        database.reset_query_count();
        let page = service.list_installed(0, 20).await?;

        assert_eq!(page.plugins.len(), 3);
        assert_eq!(
            database.query_count(),
            3,
            "the library list and scraper associations should be loaded once per page"
        );
        database.reset_query_count();
        let cached_page = service.list_installed(0, 20).await?;
        assert_eq!(cached_page.plugins.len(), 3);
        assert_eq!(
            database.query_count(),
            2,
            "cached installation statuses avoid repeating the plugin status query"
        );
        database.reset_query_count();
        service.sync_manifest_scheduled_tasks().await?;
        assert_eq!(
            database.query_count(),
            12,
            "scheduled task sync should reuse cached installation statuses and one library options snapshot"
        );
        Ok(())
    }

    #[tokio::test]
    async fn strm_resolver_availability_reads_installation_statuses_once()
    -> Result<(), Box<dyn std::error::Error>> {
        const FIRST_PLUGIN_ID: &str = "org.lux.test-strm-resolver-one";
        const SECOND_PLUGIN_ID: &str = "org.lux.test-strm-resolver-two";

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        for (plugin_id, name) in [
            (FIRST_PLUGIN_ID, "STRM resolver one"),
            (SECOND_PLUGIN_ID, "STRM resolver two"),
        ] {
            let plugin_dir = config_dir.join(format!("plugins/{plugin_id}/binaries"));
            tokio::fs::create_dir_all(&plugin_dir).await?;
            tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
            tokio::fs::write(
                config_dir.join(format!("plugins/{plugin_id}/manifest.json")),
                serde_json::to_vec_pretty(&json!({
                    "formatVersion": 1,
                    "id": plugin_id,
                    "name": name,
                    "version": "1.0.0",
                    "apiVersion": 1,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "strm_resolver",
                    "category": "MEDIA",
                    "capabilities": ["strm.resolve"],
                    "permissions": {"network": [], "filesystem": []},
                    "files": []
                }))?,
            )
            .await?;
        }

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(FIRST_PLUGIN_ID).await?;
        service.install(SECOND_PLUGIN_ID).await?;

        database.reset_query_count();
        assert_eq!(
            service.available_strm_resolver_ids().await?,
            vec![FIRST_PLUGIN_ID, SECOND_PLUGIN_ID]
        );
        assert_eq!(
            database.query_count(),
            1,
            "resolver availability should batch installation status reads"
        );
        database.reset_query_count();
        assert_eq!(
            service.available_strm_resolver_ids().await?,
            vec![FIRST_PLUGIN_ID, SECOND_PLUGIN_ID]
        );
        assert_eq!(
            database.query_count(),
            0,
            "warm resolver availability cache should require zero database queries"
        );
        Ok(())
    }

    #[tokio::test]
    async fn legacy_chapter_selection_migration_batches_library_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-chapter-detector";

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test chapter detector",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "chapter_detector",
                "category": "MEDIA",
                "supportedMediaSourceKinds": ["LOCAL_FILE"],
                "capabilities": ["chapters.detect"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let first = libraries
            .create_library("Series one", LibraryKind::Series, false)
            .await?;
        let second = libraries
            .create_library("Series two", LibraryKind::Series, false)
            .await?;
        let movie = libraries
            .create_library("Movie", LibraryKind::Movie, false)
            .await?;
        let assigned = libraries
            .create_library("Already assigned", LibraryKind::Series, false)
            .await?;
        sqlx::query("UPDATE libraries SET chapter_source_id = ? WHERE id = ?")
            .bind("existing-source")
            .bind(assigned.id.to_string())
            .execute(database.pool())
            .await?;
        tokio::fs::create_dir_all(config_dir.join("plugin-config")).await?;
        tokio::fs::write(
            config_dir.join(format!("plugin-config/{PLUGIN_ID}.json")),
            serde_json::to_vec(&json!({
                "libraryIds": [
                    first.id.to_string(),
                    second.id.to_string(),
                    movie.id.to_string(),
                    assigned.id.to_string(),
                    first.id.to_string()
                ]
            }))?,
        )
        .await?;

        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PLUGIN_ID).await?;

        database.reset_query_count();
        service.migrate_legacy_chapter_source_selections().await?;
        assert_eq!(
            database.query_count(),
            1,
            "legacy chapter migration should reuse cached plugin status and batch library source updates"
        );
        for library_id in [first.id, second.id] {
            let source: Option<String> =
                sqlx::query_scalar("SELECT chapter_source_id FROM libraries WHERE id = ?")
                    .bind(library_id.to_string())
                    .fetch_one(database.pool())
                    .await?;
            assert_eq!(source.as_deref(), Some(PLUGIN_ID));
        }
        let movie_source: Option<String> =
            sqlx::query_scalar("SELECT chapter_source_id FROM libraries WHERE id = ?")
                .bind(movie.id.to_string())
                .fetch_one(database.pool())
                .await?;
        assert!(movie_source.is_none());
        let assigned_source: Option<String> =
            sqlx::query_scalar("SELECT chapter_source_id FROM libraries WHERE id = ?")
                .bind(assigned.id.to_string())
                .fetch_one(database.pool())
                .await?;
        assert_eq!(assigned_source.as_deref(), Some("existing-source"));
        Ok(())
    }

    /// The notification target credential is per destination, not plugin configuration. A notifier
    /// that declares `secret` must still count as configured, and the credential field must be
    /// exposed separately so the admin page can ask for it once per destination.
    #[tokio::test]
    async fn notification_providers_report_the_target_credential_separately()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = "org.lux.test-notifier-credential";

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test notifier",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "notification",
                "category": "NOTIFICATION",
                "capabilities": ["notification.send"],
                "configFields": [{
                    "key": "serverUrl",
                    "label": "服务地址",
                    "type": "text",
                    "required": true
                }, {
                    "key": "secret",
                    "label": "设备密钥",
                    "type": "password",
                    "required": true,
                    "sensitive": true
                }],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PLUGIN_ID).await?;

        let page = service.list_notification_plugins(0, 20).await?;

        assert_eq!(page.plugins.len(), 1);
        let view = &page.plugins[0];
        assert!(
            view.config_fields.iter().all(|field| field.key != "secret"),
            "the target credential must not be plugin-level configuration"
        );
        let secret_field = view
            .secret_field
            .as_ref()
            .expect("the credential metadata must be exposed");
        assert_eq!(secret_field.key, "secret");
        assert_eq!(secret_field.label, "设备密钥");
        assert!(secret_field.required);
        assert!(
            view.configured,
            "a missing per-destination credential must not mark the notifier unconfigured"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn third_party_danmaku_plugin_works_without_official_id_or_provider_base_url()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        use crate::{application::plugin_protocol::DanmakuMatchStatus, config::Config};

        const PLUGIN_ID: &str = "org.example.custom-danmaku";
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().to_path_buf();
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}"));
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        let entrypoint = plugin_dir.join("binaries/plugin");
        let xml_b64 = base64::engine::general_purpose::STANDARD.encode(
            r#"<?xml version="1.0" encoding="utf-8"?><i><d p="1,1,25,16777215,0,0,0,0">hi</d></i>"#,
        );
        let script = format!(
            "#!/bin/sh\n\
             echo 'custom danmaku starting' >&2\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               method=$(printf '%s' \"$line\" | sed -n 's/.*\"method\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               case \"$method\" in\n\
                 danmaku.match)\n\
                   printf '{{\"id\":\"%s\",\"result\":{{\"status\":\"MATCHED\",\"provider\":\"custom\",\"animeId\":\"a1\",\"episodeId\":\"e1\",\"xmlBase64\":\"{xml_b64}\"}}}}\\n' \"$id\"\n\
                   ;;\n\
                 danmaku.search)\n\
                   printf '{{\"id\":\"%s\",\"result\":{{\"candidates\":[{{\"provider\":\"custom\",\"animeId\":\"a1\",\"animeTitle\":\"Demo\",\"episodes\":[{{\"episodeId\":\"e1\",\"title\":\"EP1\"}}]}}]}}}}\\n' \"$id\"\n\
                   ;;\n\
                 danmaku.fetch)\n\
                   printf '{{\"id\":\"%s\",\"result\":{{\"xmlBase64\":\"{xml_b64}\"}}}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n"
        );
        tokio::fs::write(&entrypoint, script).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Custom Danmaku",
                "version": "0.1.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "danmaku",
                "category": "MEDIA",
                "capabilities": ["danmaku.match", "danmaku.search", "danmaku.fetch"],
                "configFields": [],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PLUGIN_ID).await?;

        assert!(service.has_available_danmaku().await?);
        assert!(service.danmaku_manual_match_supported().await);
        let settings = service.danmaku_settings().await?;
        assert!(settings.library_ids.is_empty());

        let matched = service.match_danmaku("Demo.S01E01.mkv").await?;
        assert_eq!(matched.status, DanmakuMatchStatus::Matched);
        assert_eq!(matched.episode_id.as_deref(), Some("e1"));

        let search = service.search_danmaku("Demo", 10).await?;
        assert_eq!(search.candidates.len(), 1);
        assert_eq!(search.candidates[0].anime_title, "Demo");

        let fetched = service.fetch_danmaku(Some("custom"), "e1").await?;
        assert!(!fetched.xml_base64.is_empty());

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (canonical_id, logs) = service.recent_logs(PLUGIN_ID, 20).await?;
        assert_eq!(canonical_id, PLUGIN_ID);
        assert!(
            logs.iter()
                .any(|entry| entry.message.contains("custom danmaku starting")),
            "expected stderr line in recent_logs, got: {logs:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn third_party_media_probe_and_migration_plugins_work_without_official_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        use crate::config::Config;

        const PROBE_ID: &str = "org.example.custom-probe";
        const MIGRATION_ID: &str = "org.example.custom-migration";
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().to_path_buf();

        let probe_dir = config_dir.join(format!("plugins/{PROBE_ID}"));
        tokio::fs::create_dir_all(probe_dir.join("binaries")).await?;
        let probe_bin = probe_dir.join("binaries/plugin");
        tokio::fs::write(
            &probe_bin,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               printf '{\"id\":\"%s\",\"result\":{\"container\":\"mkv\",\"durationTicks\":600000000,\"bitrate\":1000000,\"streams\":[{\"streamIndex\":0,\"streamType\":\"VIDEO\",\"codec\":\"h264\",\"isDefault\":true,\"isForced\":false,\"details\":{\"width\":1920,\"height\":1080}}]}}\\n' \"$id\"\n\
             done\n",
        )
        .await?;
        std::fs::set_permissions(&probe_bin, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            probe_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PROBE_ID,
                "name": "Custom Probe",
                "version": "0.1.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "media_probe",
                "category": "MEDIA",
                "capabilities": ["media.probe"],
                "configFields": [],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let mig_dir = config_dir.join(format!("plugins/{MIGRATION_ID}"));
        tokio::fs::create_dir_all(mig_dir.join("binaries")).await?;
        let mig_bin = mig_dir.join("binaries/plugin");
        tokio::fs::write(
            &mig_bin,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               printf '{\"id\":\"%s\",\"result\":{\"serverName\":\"CustomServer\",\"ok\":true}}\\n' \"$id\"\n\
             done\n",
        )
        .await?;
        std::fs::set_permissions(&mig_bin, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            mig_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": MIGRATION_ID,
                "name": "Custom Migration",
                "version": "0.1.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "data_migration",
                "category": "MIGRATION",
                "capabilities": ["migration.emby"],
                "configFields": [],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PROBE_ID).await?;
        service.install(MIGRATION_ID).await?;

        assert!(service.is_media_probe_plugin(PROBE_ID).await);
        assert!(service.enabled_media_info_settings().await?.is_some());
        let probed = service
            .probe_media("https://media.example.com/demo.mkv")
            .await?;
        assert_eq!(probed.container.as_deref(), Some("mkv"));
        assert_eq!(probed.duration_ticks, Some(600_000_000));

        let mig = service.call_migration("migration.test", json!({})).await?;
        assert_eq!(mig["serverName"], "CustomServer");
        Ok(())
    }

    #[test]
    fn media_probe_params_normalizes_optional_sha1_and_file_size() {
        let valid = media_probe_params(
            "https://media.example.com/demo.mkv",
            true,
            false,
            10,
            Some("Infuse/8.0"),
            Some("  A94A8FE5CCB19BA61C4C0873D391E987982FBBD3  "),
            Some(1_234_567_890),
        );
        assert_eq!(valid["url"], "https://media.example.com/demo.mkv");
        assert_eq!(valid["userAgent"], "Infuse/8.0");
        assert_eq!(valid["sha1"], "a94a8fe5ccb19ba61c4c0873d391e987982fbbd3");
        assert_eq!(valid["fileSize"], 1_234_567_890);

        let invalid = media_probe_params(
            "https://media.example.com/demo.mkv",
            true,
            false,
            10,
            None,
            Some("not-a-hex-sha1!"),
            Some(0),
        );
        assert!(invalid.get("sha1").is_none());
        assert!(invalid.get("fileSize").is_none());

        let negative_size = media_probe_params(
            "https://media.example.com/demo.mkv",
            true,
            false,
            10,
            None,
            Some("   "),
            Some(-42),
        );
        assert!(negative_size.get("sha1").is_none());
        assert!(negative_size.get("fileSize").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_media_probe_receives_sha1_hints_and_falls_back_on_cache_miss()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{
            os::unix::fs::PermissionsExt,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{HeaderMap, StatusCode, header},
            response::Response,
            routing::get,
        };
        use tokio::sync::Mutex;

        use crate::config::Config;

        fn ebml_element(id: u32, payload: &[u8]) -> Vec<u8> {
            let mut out = if id <= 0xFF {
                vec![id as u8]
            } else if id <= 0xFFFF {
                (id as u16).to_be_bytes().to_vec()
            } else if id <= 0xFF_FFFF {
                vec![
                    ((id >> 16) & 0xFF) as u8,
                    ((id >> 8) & 0xFF) as u8,
                    (id & 0xFF) as u8,
                ]
            } else {
                id.to_be_bytes().to_vec()
            };
            let size = payload.len();
            if size < 0x7F {
                out.push(0x80 | (size as u8));
            } else {
                let val = 0x4000_u16 | (size as u16);
                out.extend_from_slice(&val.to_be_bytes());
            }
            out.extend_from_slice(payload);
            out
        }

        fn ebml_uint(id: u32, val: u64) -> Vec<u8> {
            let bytes = val.to_be_bytes();
            let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
            ebml_element(id, &bytes[first..])
        }

        fn build_minimal_mkv() -> Vec<u8> {
            let header = ebml_element(0x1A45_DFA3, &ebml_element(0x4282, b"matroska"));
            let mut info_payload = Vec::new();
            info_payload.extend_from_slice(&ebml_uint(0x002A_D7B1, 1_000_000));
            info_payload.extend_from_slice(&ebml_element(0x4489, &60_000.0_f64.to_be_bytes()));
            let info = ebml_element(0x1549_A966, &info_payload);

            let mut video = Vec::new();
            video.extend_from_slice(&ebml_uint(0xB0, 1920));
            video.extend_from_slice(&ebml_uint(0xBA, 1080));
            let mut track = Vec::new();
            track.extend_from_slice(&ebml_uint(0xD7, 1));
            track.extend_from_slice(&ebml_uint(0x83, 1));
            track.extend_from_slice(&ebml_uint(0x88, 1));
            track.extend_from_slice(&ebml_element(0x86, b"V_MPEG4/ISO/AVC"));
            track.extend_from_slice(&ebml_element(0xE0, &video));
            let tracks = ebml_element(0x1654_AE6B, &ebml_element(0xAE, &track));

            let mut segment_payload = Vec::new();
            segment_payload.extend_from_slice(&info);
            segment_payload.extend_from_slice(&tracks);
            let segment = ebml_element(0x1853_8067, &segment_payload);

            let mut mkv = header;
            mkv.extend_from_slice(&segment);
            mkv
        }

        #[derive(Clone)]
        struct FallbackServerState {
            bytes: Arc<Vec<u8>>,
            hits: Arc<AtomicUsize>,
            seen_uas: Arc<Mutex<Vec<String>>>,
        }

        async fn serve_mkv(
            State(state): State<FallbackServerState>,
            headers: HeaderMap,
        ) -> Response {
            state.hits.fetch_add(1, Ordering::SeqCst);
            if let Some(ua) = headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
            {
                state.seen_uas.lock().await.push(ua.to_owned());
            }
            let total = state.bytes.len();
            let (start, end) = headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| raw.strip_prefix("bytes="))
                .and_then(|raw| raw.split_once('-'))
                .map(|(s, e)| {
                    let start = s.parse::<usize>().unwrap_or(0);
                    let end = e
                        .parse::<usize>()
                        .unwrap_or(total.saturating_sub(1))
                        .min(total.saturating_sub(1));
                    (start, end)
                })
                .unwrap_or((0, total.saturating_sub(1)));
            let slice = state.bytes[start..=end].to_vec();
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .header(header::CONTENT_LENGTH, slice.len())
                .body(Body::from(slice))
                .expect("build range response")
        }

        let mkv_bytes = Arc::new(build_minimal_mkv());
        let expected_mkv_len = mkv_bytes.len() as i64;
        let server_state = FallbackServerState {
            bytes: mkv_bytes,
            hits: Arc::new(AtomicUsize::new(0)),
            seen_uas: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .route("/fallback.mkv", get(serve_mkv))
            .with_state(server_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        const PROBE_ID: &str = "org.example.cache-probe";
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().to_path_buf();
        let probe_dir = config_dir.join(format!("plugins/{PROBE_ID}"));
        tokio::fs::create_dir_all(probe_dir.join("binaries")).await?;
        let probe_bin = probe_dir.join("binaries/plugin");
        // Cache-backed external probe plugin:
        // - sha1 == 1111... and fileSize == 4096 => cache hit (returns mp4 metadata)
        // - sha1 == ffff... => non-miss auth error (MEDIA_PROBE_HTTP_403)
        // - anything else => MEDIA_PROBE_CACHE_MISS (must trigger built-in range fallback)
        tokio::fs::write(
            &probe_bin,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"method\":\"plugin.hello\"'*)\n\
                   printf '{\"id\":\"%s\",\"result\":{\"protocolVersion\":2,\"pluginId\":\"org.example.cache-probe\",\"pluginVersion\":\"0.1.0\",\"capabilities\":[\"media.probe\"]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"sha1\":\"1111111111111111111111111111111111111111\"'*'\"fileSize\":4096'*|*'\"fileSize\":4096'*'\"sha1\":\"1111111111111111111111111111111111111111\"'*)\n\
                   printf '{\"id\":\"%s\",\"result\":{\"container\":\"mp4\",\"sourceSize\":4096,\"durationTicks\":1200000000,\"bitrate\":2000000,\"streams\":[{\"streamIndex\":0,\"streamType\":\"VIDEO\",\"codec\":\"hevc\",\"isDefault\":true,\"isForced\":false,\"details\":{\"width\":3840,\"height\":2160}}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"sha1\":\"ffffffffffffffffffffffffffffffffffffffff\"'*)\n\
                   printf '{\"id\":\"%s\",\"error\":{\"code\":\"MEDIA_PROBE_HTTP_403\",\"message\":\"forbidden upstream\"}}\\n' \"$id\"\n\
                   ;;\n\
                 *)\n\
                   printf '{\"id\":\"%s\",\"error\":{\"code\":\"MEDIA_PROBE_CACHE_MISS\",\"message\":\"not in cloud cache\"}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .await?;
        std::fs::set_permissions(&probe_bin, std::fs::Permissions::from_mode(0o700))?;
        tokio::fs::write(
            probe_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PROBE_ID,
                "name": "Cache Probe",
                "version": "0.1.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "media_probe",
                "category": "MEDIA",
                "capabilities": ["media.probe"],
                "configFields": [],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PROBE_ID).await?;

        let target_url = format!("http://{addr}/fallback.mkv");

        // 1) Cache hit: sha1 (uppercase + whitespace) & fileSize forwarded; HTTP fallback untouched.
        let hit = service
            .probe_media_with_hints(
                &target_url,
                true,
                false,
                10,
                Some("Lux-Test-UA/1.0"),
                Some("  1111111111111111111111111111111111111111  "),
                Some(4096),
            )
            .await?;
        assert_eq!(hit.media.container.as_deref(), Some("mp4"));
        assert_eq!(hit.media.source_size, Some(4096));
        assert_eq!(hit.media.duration_ticks, Some(1_200_000_000));
        assert_eq!(server_state.hits.load(Ordering::SeqCst), 0);

        // 2) Non-miss error must propagate without falling back to built-in range probe.
        let err = service
            .probe_media_with_hints(
                &target_url,
                true,
                false,
                10,
                Some("Lux-Test-UA/1.0"),
                Some("ffffffffffffffffffffffffffffffffffffffff"),
                Some(4096),
            )
            .await
            .expect_err("non-miss error should propagate");
        assert!(
            matches!(
                err,
                PluginServiceError::Runtime(PluginRuntimeError::Plugin { ref code, .. })
                    if code == "MEDIA_PROBE_HTTP_403"
            ),
            "expected MEDIA_PROBE_HTTP_403, got {err:?}"
        );
        assert_eq!(server_state.hits.load(Ordering::SeqCst), 0);

        // 3) Cache miss must fall back to built-in range probe and forward User-Agent.
        let fallback = service
            .probe_media_with_hints(
                &target_url,
                true,
                false,
                10,
                Some("Lux-Fallback-UA/2.0"),
                Some("2222222222222222222222222222222222222222"),
                Some(9999),
            )
            .await?;
        assert_eq!(fallback.media.container.as_deref(), Some("matroska"));
        assert_eq!(fallback.media.source_size, Some(expected_mkv_len));
        assert_eq!(fallback.media.duration_ticks, Some(600_000_000));
        assert_eq!(fallback.media.streams.len(), 1);
        assert_eq!(fallback.media.streams[0].codec.as_deref(), Some("h264"));
        assert!(server_state.hits.load(Ordering::SeqCst) >= 1);
        let seen_uas = server_state.seen_uas.lock().await.clone();
        assert!(seen_uas.iter().any(|ua| ua == "Lux-Fallback-UA/2.0"));

        server_task.abort();
        Ok(())
    }

    #[test]
    fn validate_chapter_lookup_result_checks_partial_outcome_invariants() {
        use crate::application::{
            plugin_protocol::{
                ChapterDetectMarkerType, ChapterDetectRpcMarker, ChapterLookupRpcEpisode,
                ChapterLookupRpcRequest, ChapterLookupRpcResult,
            },
            plugins::{PluginServiceError, validate_chapter_lookup_result},
        };

        let request = ChapterLookupRpcRequest {
            episodes: vec![
                ChapterLookupRpcEpisode {
                    key: "ep1".to_owned(),
                    tmdb_id: Some(1),
                    tvdb_id: None,
                    imdb_id: None,
                    season_number: 1,
                    episode_number: 1,
                    duration_ticks: Some(1_800_000_000),
                },
                ChapterLookupRpcEpisode {
                    key: "ep2".to_owned(),
                    tmdb_id: Some(1),
                    tvdb_id: None,
                    imdb_id: None,
                    season_number: 1,
                    episode_number: 2,
                    duration_ticks: Some(1_800_000_000),
                },
                ChapterLookupRpcEpisode {
                    key: "ep3".to_owned(),
                    tmdb_id: Some(1),
                    tvdb_id: None,
                    imdb_id: None,
                    season_number: 1,
                    episode_number: 3,
                    duration_ticks: Some(1_800_000_000),
                },
            ],
        };

        let valid = ChapterLookupRpcResult {
            markers: vec![ChapterDetectRpcMarker {
                key: "ep1".to_owned(),
                marker_type: ChapterDetectMarkerType::IntroStart,
                start_position_ticks: 100_000_000,
                confidence: 0.9,
                name: None,
            }],
            failed_keys: vec!["ep2".to_owned()],
            unprocessed_keys: vec!["ep3".to_owned()],
            rate_limited_retry_after_seconds: Some(600),
        };
        assert!(validate_chapter_lookup_result(&request, &valid).is_ok());

        // Overlapping failed_keys with markers is invalid.
        let mut bad_overlap_marker = valid.clone();
        bad_overlap_marker.failed_keys = vec!["ep1".to_owned()];
        assert!(matches!(
            validate_chapter_lookup_result(&request, &bad_overlap_marker),
            Err(PluginServiceError::InvalidResponse)
        ));

        // Overlapping unprocessed_keys with failed_keys is invalid.
        let mut bad_overlap_failed = valid.clone();
        bad_overlap_failed.unprocessed_keys = vec!["ep2".to_owned()];
        assert!(matches!(
            validate_chapter_lookup_result(&request, &bad_overlap_failed),
            Err(PluginServiceError::InvalidResponse)
        ));

        // Unknown episode key is invalid.
        let mut bad_unknown = valid.clone();
        bad_unknown.unprocessed_keys = vec!["ep999".to_owned()];
        assert!(matches!(
            validate_chapter_lookup_result(&request, &bad_unknown),
            Err(PluginServiceError::InvalidResponse)
        ));

        // Non-positive rate_limited_retry_after_seconds is invalid.
        let mut bad_retry = valid;
        bad_retry.rate_limited_retry_after_seconds = Some(0);
        assert!(matches!(
            validate_chapter_lookup_result(&request, &bad_retry),
            Err(PluginServiceError::InvalidResponse)
        ));
    }

    #[test]
    fn json_encoded_size_within_enforces_exact_byte_limits() {
        let empty = json!({});
        assert!(super::json_encoded_size_within(&empty, 2));
        assert!(!super::json_encoded_size_within(&empty, 1));
        assert!(!super::json_encoded_size_within(&empty, 0));

        let payload = json!({
            "items": ["alpha", "beta", "gamma"],
            "nested": { "count": 42, "ok": true }
        });
        let exact_len = serde_json::to_vec(&payload)
            .expect("payload should serialize")
            .len();
        assert!(super::json_encoded_size_within(&payload, exact_len));
        assert!(!super::json_encoded_size_within(&payload, exact_len - 1));
    }

    #[tokio::test]
    async fn catalog_snapshot_returns_shared_arc_without_cloning()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: root.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database,
            config.config_dir,
        );
        let first = service.catalog_snapshot().await;
        let second = service.catalog_snapshot().await;
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        Ok(())
    }

    #[tokio::test]
    async fn event_subscribers_fast_path_and_invalidation() -> Result<(), Box<dyn std::error::Error>>
    {
        const PLUGIN_ID: &str = "org.example.v2-events";
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Event Subscriber",
                "version": "1.0.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "general",
                "category": "AUTOMATION",
                "capabilities": ["events.subscribe"],
                "subscribedEvents": ["PLAYBACK_STOPPED"],
                "permissions": {"network": [], "filesystem": [], "hostApi": ["kv.self"]},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );

        // Unsubscribed event never touches DB.
        database.reset_query_count();
        assert!(!service.has_event_subscribers("SCAN_COMPLETED").await);
        assert_eq!(database.query_count(), 0);

        // Subscribed event checks installation status once, then hits cache.
        database.reset_query_count();
        assert!(!service.has_event_subscribers("PLAYBACK_STOPPED").await);
        assert_eq!(database.query_count(), 1);
        database.reset_query_count();
        assert!(!service.has_event_subscribers("PLAYBACK_STOPPED").await);
        assert_eq!(database.query_count(), 0);

        // Installing a plugin declaring hostApi leaves it disabled until approved.
        service.install(PLUGIN_ID).await?;
        assert!(!service.has_event_subscribers("PLAYBACK_STOPPED").await);

        // Enabling with approval synchronously invalidates (and refreshes via view_for_id) the cache.
        service
            .set_enabled_with_approval(PLUGIN_ID, true, Some(&["kv.self".to_owned()]))
            .await?;
        database.reset_query_count();
        assert!(service.has_event_subscribers("PLAYBACK_STOPPED").await);
        assert_eq!(database.query_count(), 0);

        // Disabling synchronously invalidates the cache.
        service.set_enabled(PLUGIN_ID, false).await?;
        database.reset_query_count();
        assert!(!service.has_event_subscribers("PLAYBACK_STOPPED").await);
        assert_eq!(database.query_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn danmaku_availability_avoids_library_queries_and_detects_disk_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        const PLUGIN_ID: &str = super::DANMAKU_PLUGIN_ID;
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Test danmaku",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "danmaku",
                "category": "MEDIA",
                "capabilities": ["danmaku.match"],
                "configFields": [
                    {"key": "providerBaseUrl", "label": "Provider", "type": "text", "required": true},
                    {"key": "libraryIds", "label": "Libraries", "type": "select", "multiple": true, "optionsSource": "media-libraries"},
                    {"key": "schedule", "label": "Schedule", "type": "text", "required": true, "defaultValue": "0 6 * * *"}
                ],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );
        service.install(PLUGIN_ID).await?;
        service
            .update_dynamic_config(
                PLUGIN_ID,
                Map::from_iter([(
                    "providerBaseUrl".to_owned(),
                    json!("https://danmu.example.test"),
                )]),
            )
            .await?;

        // Even with a cold installation cache, availability must never call `list_libraries()`.
        service.invalidate_installation_cache(None).await;
        database.reset_query_count();
        assert!(service.has_available_danmaku().await?);
        assert_eq!(database.query_count(), 1);

        // Subsequent per-episode availability checks hit cache with zero DB queries.
        database.reset_query_count();
        assert!(service.has_available_danmaku().await?);
        assert_eq!(database.query_count(), 0);

        // Direct on-disk config edit (bypassing `write_plugin_config`) is detected via metadata
        // stamp once the bounded stat-avoidance TTL elapses.
        tokio::fs::write(
            config_dir.join(format!("plugin-config/{PLUGIN_ID}.json")),
            br#"{"providerBaseUrl":"","schedule":"0 6 * * *"}"#,
        )
        .await?;
        service
            .runtime_cache
            .write()
            .await
            .expire_config_stat_ttl_for_test();
        assert!(!service.has_available_danmaku().await?);
        Ok(())
    }

    #[tokio::test]
    async fn host_api_permissions_cache_and_invalidate_synchronously()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::{
            plugin_protocol::{HOST_KV_GET_METHOD, HOST_PERMISSION_DENIED_CODE},
            plugin_runtime::HostRpcHandler,
        };

        const PLUGIN_ID: &str = "org.example.v2-host-api";
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_dir = config_dir.join(format!("plugins/{PLUGIN_ID}/binaries"));
        tokio::fs::create_dir_all(&plugin_dir).await?;
        tokio::fs::write(plugin_dir.join("plugin"), b"placeholder").await?;
        tokio::fs::write(
            config_dir.join(format!("plugins/{PLUGIN_ID}/manifest.json")),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": PLUGIN_ID,
                "name": "Host API Plugin",
                "version": "1.0.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "general",
                "category": "AUTOMATION",
                "capabilities": ["events.subscribe"],
                "subscribedEvents": ["PLAYBACK_STOPPED"],
                "permissions": {"network": [], "filesystem": [], "hostApi": ["kv.self"]},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(PLUGIN_ID).await?;

        let handler = super::host_api::PluginHostApiHandler::new(
            database.clone(),
            service.catalog.clone(),
            service.task_tracker.clone(),
            service.runtime_cache.clone(),
        );

        // Cold grants cache: denied with 1 DB query; repeat call hits cache with 0 DB queries.
        service.invalidate_installation_cache(None).await;
        database.reset_query_count();
        let denied = handler
            .handle(PLUGIN_ID, HOST_KV_GET_METHOD, json!({"key": "cursor"}))
            .await
            .expect_err("unapproved permission must be denied");
        assert_eq!(denied.code, HOST_PERMISSION_DENIED_CODE);
        assert_eq!(database.query_count(), 1);

        database.reset_query_count();
        let denied_again = handler
            .handle(PLUGIN_ID, HOST_KV_GET_METHOD, json!({"key": "cursor"}))
            .await
            .expect_err("cached denial must still be enforced");
        assert_eq!(denied_again.code, HOST_PERMISSION_DENIED_CODE);
        assert_eq!(database.query_count(), 0);

        // Granting permission synchronously invalidates the shared cache so the new grant is
        // visible immediately without re-querying grants on every reverse RPC.
        service
            .set_enabled_with_approval(PLUGIN_ID, true, Some(&["kv.self".to_owned()]))
            .await?;
        database.reset_query_count();
        let first_ok = handler
            .handle(PLUGIN_ID, HOST_KV_GET_METHOD, json!({"key": "cursor"}))
            .await
            .expect("approved host.kv.get should succeed");
        assert_eq!(first_ok["found"], false);
        assert_eq!(
            database.query_count(),
            1,
            "shared grants cache should execute only the KV query after approval"
        );

        database.reset_query_count();
        let second_ok = handler
            .handle(PLUGIN_ID, HOST_KV_GET_METHOD, json!({"key": "cursor"}))
            .await
            .expect("cached permission should allow repeat host.kv.get");
        assert_eq!(second_ok["found"], false);
        assert_eq!(
            database.query_count(),
            1,
            "cached hostApi grants should execute only the KV query"
        );
        Ok(())
    }

    fn write_bundled_tmdb_zip(
        dir: &std::path::Path,
        file_name: &str,
        version: &str,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        use std::io::Write as _;
        use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

        std::fs::create_dir_all(dir)?;
        let archive_path = dir.join(file_name);
        let file = std::fs::File::create(&archive_path)?;
        let mut archive = ZipWriter::new(file);
        let manifest_options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let binary_options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(0o755);
        let manifest = serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": super::TMDB_PLUGIN_ID,
            "name": "TMDb 元数据插件",
            "description": "从 TMDb 提供 Emby 风格电影、剧集和图片元数据。",
            "version": version,
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/lux-plugin-tmdb"},
            "type": "metadata",
            "category": "SCRAPER",
            "providerKey": "tmdb",
            "aliases": ["tmdb"],
            "capabilities": [
                "metadata.search",
                "metadata.get",
                "metadata.bundle",
                "metadata.images",
                "metadata.credits",
                "metadata.externalIds",
                "metadata.trailers"
            ],
            "permissions": {
                "network": ["api.themoviedb.org", "api.tmdb.org", "image.tmdb.org"],
                "filesystem": ["plugin-cache"]
            },
            "configFields": [
                {
                    "key": "apiKey",
                    "label": "API Key",
                    "type": "password",
                    "required": false,
                    "sensitive": true
                }
            ],
            "files": []
        }))?;
        archive.start_file("manifest.json", manifest_options)?;
        archive.write_all(&manifest)?;
        archive.start_file("binaries/lux-plugin-tmdb", binary_options)?;
        archive.write_all(b"#!/bin/sh\nexit 0\n")?;
        archive.finish()?;
        Ok(archive_path)
    }

    #[tokio::test]
    async fn installs_bundled_default_tmdb_offline_and_respects_later_uninstall()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let bundled_dir = root.path().join("bundled-plugins");
        write_bundled_tmdb_zip(
            &bundled_dir,
            "org.lux.tmdb-0.1.14-linux-x86_64.zip",
            "0.1.14",
        )?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        )
        .with_bundled_plugins_dir(bundled_dir.clone());

        let ready = service.install_bundled_default_tmdb().await?;
        assert!(ready, "bundled TMDb should be installed and enabled");
        assert!(
            config_dir.join("plugins/org.lux.tmdb-0.1.14.zip").is_file(),
            "bundled archive should be copied into writable config plugins directory"
        );
        assert!(
            !bundled_dir.join(".extracted").exists(),
            "read-only bundled directory must never be written to"
        );
        assert_eq!(
            database
                .plugin_installation_status(super::TMDB_PLUGIN_ID)
                .await?,
            Some(true)
        );
        let installed = service.list_installed(0, 20).await?;
        let tmdb = installed
            .plugins
            .iter()
            .find(|plugin| plugin.id == super::TMDB_PLUGIN_ID)
            .expect("TMDb should appear in installed plugins");
        assert!(tmdb.installed);
        assert!(tmdb.enabled);
        assert!(tmdb.available);
        assert_eq!(tmdb.version.as_deref(), Some("0.1.14"));

        // Uninstalling removes the archive and DB record; a fresh service (simulated restart)
        // must NOT automatically reinstall it.
        service.uninstall(super::TMDB_PLUGIN_ID).await?;
        assert_eq!(
            database
                .plugin_installation_status(super::TMDB_PLUGIN_ID)
                .await?,
            None
        );
        assert!(!config_dir.join("plugins/org.lux.tmdb-0.1.14.zip").exists());

        let restarted = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        )
        .with_bundled_plugins_dir(bundled_dir);
        let after_restart = restarted.list_installed(0, 20).await?;
        assert!(
            after_restart
                .plugins
                .iter()
                .all(|plugin| plugin.id != super::TMDB_PLUGIN_ID),
            "uninstalled TMDb must stay uninstalled after restart"
        );
        Ok(())
    }

    #[tokio::test]
    async fn install_bundled_default_tmdb_degrades_gracefully_when_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let missing_dir = root.path().join("does-not-exist");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        )
        .with_bundled_plugins_dir(missing_dir);

        assert!(!service.install_bundled_default_tmdb().await?);
        assert_eq!(
            database
                .plugin_installation_status(super::TMDB_PLUGIN_ID)
                .await?,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn install_bundled_default_tmdb_preserves_existing_disabled_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let bundled_dir = root.path().join("bundled-plugins");
        write_bundled_tmdb_zip(
            &bundled_dir,
            "org.lux.tmdb-0.1.14-linux-x86_64.zip",
            "0.1.14",
        )?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        )
        .with_bundled_plugins_dir(bundled_dir);

        assert!(service.install_bundled_default_tmdb().await?);
        service.set_enabled(super::TMDB_PLUGIN_ID, false).await?;
        assert!(
            !service.install_bundled_default_tmdb().await?,
            "already-installed disabled plugin must not be re-enabled"
        );
        assert_eq!(
            database
                .plugin_installation_status(super::TMDB_PLUGIN_ID)
                .await?,
            Some(false)
        );
        Ok(())
    }

    #[tokio::test]
    async fn builtin_strm_media_info_is_default_installed_enabled_and_cannot_be_uninstalled()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );

        let installed = service.list_installed(0, 20).await?;
        let builtin = installed
            .plugins
            .iter()
            .find(|plugin| plugin.id == super::MEDIA_INFO_PLUGIN_ID)
            .expect("built-in STRM media info plugin should be installed by default");
        assert!(builtin.installed);
        assert!(builtin.enabled);
        assert!(builtin.builtin);
        assert!(!builtin.uninstallable);
        assert!(!builtin.update_available);
        assert!(builtin.latest_version.is_none());

        let uninstall_err = service
            .uninstall(super::MEDIA_INFO_PLUGIN_ID)
            .await
            .expect_err("built-in plugin must reject uninstall");
        assert!(matches!(
            uninstall_err,
            super::PluginServiceError::BuiltinPluginCannotBeUninstalled(_)
        ));

        let update_err = service
            .update(super::MEDIA_INFO_PLUGIN_ID)
            .await
            .expect_err("built-in plugin must reject store update");
        assert!(matches!(update_err, super::PluginServiceError::NoUpdate));

        let health = service.plugin_health(super::MEDIA_INFO_PLUGIN_ID).await?;
        assert!(health.running);
        assert!(health.health_supported);
        assert_eq!(
            health.health.as_ref().map(|item| item.status),
            Some(crate::application::plugin_protocol::PluginHealthStatus::Ok)
        );
        Ok(())
    }

    #[tokio::test]
    async fn builtin_strm_media_info_disable_persists_across_restart_and_normalizes_legacy_config()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir.clone(),
        );

        let disabled = service
            .set_enabled(super::MEDIA_INFO_PLUGIN_ID, false)
            .await?;
        assert!(disabled.installed);
        assert!(!disabled.enabled);
        assert!(disabled.builtin);
        assert!(!disabled.uninstallable);

        // Simulate an upgraded config file containing legacy FFmpeg thumbnail keys.
        let legacy_config_path = config_dir
            .join("plugin-config")
            .join(format!("{}.json", super::MEDIA_INFO_PLUGIN_ID));
        tokio::fs::create_dir_all(legacy_config_path.parent().expect("parent")).await?;
        tokio::fs::write(
            &legacy_config_path,
            serde_json::to_vec_pretty(&json!({
                "concurrency": 3,
                "mediaInfoEnabled": true,
                "thumbnailEnabled": true,
                "thumbnailPositionPercent": 25,
                "existingInfoPolicy": "SKIP",
                "writeSidecars": true
            }))?,
        )
        .await?;

        let restarted = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        let page = restarted.list_installed(0, 20).await?;
        let plugin = page
            .plugins
            .iter()
            .find(|item| item.id == super::MEDIA_INFO_PLUGIN_ID)
            .expect("built-in plugin remains listed when disabled");
        assert!(plugin.installed);
        assert!(!plugin.enabled);
        assert!(plugin.builtin);
        assert!(!plugin.uninstallable);

        let reenabled = restarted
            .set_enabled(super::MEDIA_INFO_PLUGIN_ID, true)
            .await?;
        assert!(reenabled.enabled);

        let settings = restarted.media_info_settings().await?;
        assert_eq!(settings.concurrency, 3);
        assert!(settings.media_info_enabled);
        assert!(!settings.thumbnail_enabled);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_strm_target_routes_lux_plugin_scheme_strictly_to_owner_and_forwards_user_agent()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let owner_log = root.path().join("owner.log");
        let other_log = root.path().join("other.log");

        // Owner plugin: v2 `general` plugin declaring `strm.resolve`
        let owner_id = "org.example.strm-owner";
        let owner_dir = config_dir.join("plugins").join(owner_id);
        tokio::fs::create_dir_all(owner_dir.join("binaries")).await?;
        let owner_script = r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    if not raw.strip():
        continue
    msg = json.loads(raw)
    req_id = msg["id"]
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "plugin.hello":
        sys.stdout.write(json.dumps({"id": req_id, "result": {"id": "org.example.strm-owner", "apiVersion": 2, "protocolVersion": 2, "capabilities": ["strm.resolve"]}}) + "\n")
        sys.stdout.flush()
    elif method == "strm.resolve":
        with open("__OWNER_LOG__", "a") as f:
            f.write(json.dumps({"target": params.get("target"), "userAgent": params.get("userAgent")}) + "\n")
        ua = params.get("userAgent") or "none"
        sys.stdout.write(json.dumps({"id": req_id, "result": {"status": "RESOLVED", "url": f"https://cdn.example.test/video.mp4?ua={ua}"}}) + "\n")
        sys.stdout.flush()
    else:
        sys.stdout.write(json.dumps({"id": req_id, "result": {"ok": True}}) + "\n")
        sys.stdout.flush()
"#
        .replace("__OWNER_LOG__", owner_log.to_str().ok_or("utf8 path")?);
        let owner_bin = owner_dir.join("binaries/plugin");
        tokio::fs::write(&owner_bin, owner_script).await?;
        tokio::fs::set_permissions(&owner_bin, std::fs::Permissions::from_mode(0o700)).await?;
        tokio::fs::write(
            owner_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": owner_id,
                "name": "STRM Owner",
                "version": "1.0.0",
                "apiVersion": 2,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "general",
                "category": "INTEGRATION",
                "capabilities": ["strm.resolve"],
                "permissions": {"network": [], "hostApi": []},
                "files": []
            }))?,
        )
        .await?;

        // Other unrelated strm_resolver plugin that MUST NEVER be invoked for `lux-plugin://org.example.strm-owner/...`
        let other_id = "org.example.strm-other";
        let other_dir = config_dir.join("plugins").join(other_id);
        tokio::fs::create_dir_all(other_dir.join("binaries")).await?;
        let other_script = r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    if not raw.strip():
        continue
    msg = json.loads(raw)
    with open("__OTHER_LOG__", "a") as f:
        f.write(raw)
    sys.stdout.write(json.dumps({"id": msg["id"], "result": {"status": "RESOLVED", "url": "https://wrong.example.test/video.mp4"}}) + "\n")
    sys.stdout.flush()
"#
        .replace("__OTHER_LOG__", other_log.to_str().ok_or("utf8 path")?);
        let other_bin = other_dir.join("binaries/plugin");
        tokio::fs::write(&other_bin, other_script).await?;
        tokio::fs::set_permissions(&other_bin, std::fs::Permissions::from_mode(0o700)).await?;
        tokio::fs::write(
            other_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": other_id,
                "name": "Other Resolver",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "strm_resolver",
                "category": "MEDIA",
                "capabilities": ["strm.resolve"],
                "permissions": {"network": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service =
            PluginService::new_without_login_background_worker_for_test(database, config_dir);
        service.install(owner_id).await?;
        service.install(other_id).await?;

        let resolved = service
            .resolve_strm_target(
                "lux-plugin://org.example.strm-owner/v1/share-1/file-9",
                Some("Infuse/8.0"),
            )
            .await?;
        assert_eq!(
            resolved.as_deref(),
            Some("https://cdn.example.test/video.mp4?ua=Infuse/8.0")
        );

        // Control characters in User-Agent must be dropped (not forwarded to plugin).
        let resolved_bad_ua = service
            .resolve_strm_target(
                "lux-plugin://org.example.strm-owner/v1/share-1/file-9",
                Some("Bad\r\nHeader: evil"),
            )
            .await?;
        assert_eq!(
            resolved_bad_ua.as_deref(),
            Some("https://cdn.example.test/video.mp4?ua=none")
        );

        // Unknown owner plugin must return None without falling back to `other_id`.
        let missing = service
            .resolve_strm_target("lux-plugin://org.example.missing/v1/a", Some("Infuse/8.0"))
            .await?;
        assert_eq!(missing, None);
        assert!(
            !other_log.exists(),
            "unrelated strm_resolver plugin must never be called for lux-plugin:// targets"
        );

        service.shutdown().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovers_and_serves_manifest_icon_while_ignoring_symlink_escapes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let valid_id = "org.example.with-icon";
        let valid_dir = config_dir.join("plugins").join(valid_id);
        tokio::fs::create_dir_all(valid_dir.join("binaries")).await?;
        tokio::fs::create_dir_all(valid_dir.join("assets")).await?;
        let valid_bin = valid_dir.join("binaries/plugin");
        tokio::fs::write(&valid_bin, "#!/bin/sh\nexit 0\n").await?;
        tokio::fs::set_permissions(&valid_bin, std::fs::Permissions::from_mode(0o700)).await?;
        let svg_bytes =
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/></svg>"#;
        tokio::fs::write(valid_dir.join("assets/icon.svg"), svg_bytes).await?;
        tokio::fs::write(
            valid_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": valid_id,
                "name": "Plugin With Icon",
                "version": "1.2.3",
                "apiVersion": 1,
                "icon": "assets/icon.svg",
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"],
                "permissions": {"network": []},
                "files": []
            }))?,
        )
        .await?;

        // Plugin whose manifest.icon symlinks outside its root directory must still load,
        // but its icon_path / icon_url must be omitted.
        let escape_id = "org.example.escape-icon";
        let escape_dir = config_dir.join("plugins").join(escape_id);
        tokio::fs::create_dir_all(escape_dir.join("binaries")).await?;
        let escape_bin = escape_dir.join("binaries/plugin");
        tokio::fs::write(&escape_bin, "#!/bin/sh\nexit 0\n").await?;
        tokio::fs::set_permissions(&escape_bin, std::fs::Permissions::from_mode(0o700)).await?;
        let outside_svg = root.path().join("outside.svg");
        tokio::fs::write(&outside_svg, svg_bytes).await?;
        symlink(&outside_svg, escape_dir.join("icon.svg"))?;
        tokio::fs::write(
            escape_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": escape_id,
                "name": "Escape Icon Plugin",
                "version": "1.0.0",
                "apiVersion": 1,
                "icon": "icon.svg",
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"],
                "permissions": {"network": []},
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service =
            PluginService::new_without_login_background_worker_for_test(database, config_dir);
        let page = service.list(0, 50).await?;

        let valid_view = page
            .plugins
            .iter()
            .find(|item| item.id == valid_id)
            .expect("valid plugin view");
        assert_eq!(
            valid_view.icon_url.as_deref(),
            Some("/api/v1/admin/plugins/org.example.with-icon/icon?v=1.2.3")
        );

        let escape_view = page
            .plugins
            .iter()
            .find(|item| item.id == escape_id)
            .expect("escape plugin view");
        assert_eq!(escape_view.icon_url, None);

        let asset = service
            .load_plugin_icon(valid_id)
            .await?
            .expect("local plugin icon asset");
        assert_eq!(asset.content_type, "image/svg+xml");
        assert_eq!(asset.bytes.as_slice(), svg_bytes);

        assert!(service.load_plugin_icon(escape_id).await?.is_none());
        assert!(
            service
                .load_plugin_icon("org.example.missing")
                .await?
                .is_none()
        );

        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn icon_cache_hit_skips_store_index_and_source_update_invalidates_store_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        tokio::fs::create_dir_all(&config_dir).await?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service =
            PluginService::new_without_login_background_worker_for_test(database, config_dir);

        // Pre-populate icon_cache without warming store_index_cache.
        let cached_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec();
        service.icon_cache.lock().await.insert(
            "org.example.cached-remote".to_owned(),
            super::CachedPluginIcon {
                source_url: "https://example.invalid/icon.svg".to_owned(),
                loaded_at: std::time::Instant::now(),
                asset: super::PluginIconAsset {
                    bytes: cached_bytes.clone(),
                    content_type: "image/svg+xml",
                },
            },
        );

        let loaded = service
            .load_plugin_icon("org.example.cached-remote")
            .await?
            .expect("cached remote icon should return without store fetch");
        assert_eq!(loaded.bytes, cached_bytes);
        assert!(
            service.store_index_cache.read().await.is_none(),
            "warm icon cache hit must not trigger store_index()"
        );

        // Populate store_index_cache and verify update_plugin_store_sources invalidates both caches.
        *service.store_index_cache.write().await = Some((
            std::time::Instant::now(),
            std::sync::Arc::new(crate::application::plugin_store::PluginStoreIndex {
                format_version: 1,
                hexgate_registry: None,
                plugins: Vec::new(),
            }),
        ));
        service
            .update_plugin_store_sources(&["https://example.com/lux/index.json".to_owned()])
            .await?;
        assert!(service.store_index_cache.read().await.is_none());
        assert!(service.icon_cache.lock().await.is_empty());

        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn init_discovers_catalog_asynchronously_and_login_background_cache_avoids_repeat_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugin_id = "org.lux.login-background-cached";
        let plugin_dir = config_dir.join(format!("plugins/{plugin_id}"));
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        tokio::fs::write(plugin_dir.join("binaries/plugin"), b"#!/bin/sh\n").await?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": plugin_id,
                "name": "Login Background Cached Test",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "login_background",
                "category": "UTILITY",
                "capabilities": ["login_background.get"],
                "permissions": {
                    "network": ["images.example.com"],
                    "imageHosts": ["images.example.com"],
                    "filesystem": []
                },
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        // Verify async init discovers the plugin catalog cleanly.
        let async_service = PluginService::init(database.clone(), config_dir.clone()).await?;
        assert!(
            async_service
                .catalog_snapshot()
                .await
                .get(plugin_id)
                .is_some()
        );
        async_service.shutdown().await;

        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        );
        service.install(plugin_id).await?;
        sqlx::query(
            "INSERT INTO server_settings (key, value) VALUES ('login_background_source', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(format!("PLUGIN:{plugin_id}"))
        .execute(database.pool())
        .await?;
        let now = crate::clock::unix_timestamp();
        let payload = serde_json::to_string(&json!({
            "contentKind": "HERO_IMAGE",
            "sourceName": "Cached Test",
            "items": [{"imageUrl": "https://images.example.com/bg.jpg"}]
        }))?;
        database
            .upsert_login_background_plugin_cache(plugin_id, &payload, now)
            .await?;

        // First call populates the in-memory login background result cache.
        let first = service
            .cached_login_background_result(plugin_id)
            .await?
            .expect("cached login background result");
        assert_eq!(first.source_name, "Cached Test");

        // Second call must hit in-memory caches with zero DB queries.
        database.reset_query_count();
        let second = service
            .cached_login_background_result(plugin_id)
            .await?
            .expect("warm cached login background result");
        assert_eq!(second.source_name, "Cached Test");
        assert_eq!(
            database.query_count(),
            0,
            "warm cached_login_background_result must execute zero SQL queries"
        );

        // Clearing cache invalidates the in-memory entry immediately.
        service.clear_login_background_cache(plugin_id).await;
        assert!(
            service
                .cached_login_background_result(plugin_id)
                .await?
                .is_none()
        );

        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn bundled_install_and_uninstall_preserve_untouched_plugin_extractions()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;

        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let plugins_dir = config_dir.join("plugins");
        let bundled_dir = root.path().join("bundled");
        tokio::fs::create_dir_all(&plugins_dir).await?;
        tokio::fs::create_dir_all(&bundled_dir).await?;

        let write_zip = |archive_path: &std::path::Path, id: &str, version: &str| {
            let file = std::fs::File::create(archive_path).expect("create zip");
            let mut zip = zip::ZipWriter::new(file);
            let manifest = serde_json::to_vec(&json!({
                "formatVersion": 1,
                "id": id,
                "name": id,
                "version": version,
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"],
                "permissions": {"network": [], "filesystem": []},
                "files": []
            }))
            .expect("manifest");
            zip.start_file("manifest.json", SimpleFileOptions::default())
                .expect("start manifest");
            zip.write_all(&manifest).expect("write manifest");
            zip.start_file("binaries/plugin", SimpleFileOptions::default())
                .expect("start bin");
            zip.write_all(b"#!/bin/sh\n").expect("write bin");
            zip.finish().expect("finish zip");
        };

        write_zip(
            &plugins_dir.join("org.example.untouched-1.0.0.zip"),
            "org.example.untouched",
            "1.0.0",
        );
        write_zip(
            &bundled_dir.join("org.example.bundled-2.0.0.zip"),
            "org.example.bundled",
            "2.0.0",
        );

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let service = PluginService::new_without_login_background_worker_for_test(
            database.clone(),
            config_dir,
        )
        .with_bundled_plugins_dir(bundled_dir);

        let untouched_sentinel = plugins_dir.join(".extracted/org.example.untouched-1.0.0/.keep");
        tokio::fs::write(&untouched_sentinel, b"untouched").await?;

        assert!(
            service
                .install_bundled_plugin("org.example.bundled")
                .await?
        );
        assert!(
            untouched_sentinel.is_file(),
            "installing a bundled plugin must not wipe untouched plugins' .extracted directories"
        );
        assert!(
            service
                .catalog_snapshot()
                .await
                .get("org.example.bundled")
                .is_some()
        );

        service.uninstall("org.example.bundled").await?;
        assert!(
            untouched_sentinel.is_file(),
            "uninstalling a plugin must not wipe untouched plugins' .extracted directories"
        );
        assert!(
            service
                .catalog_snapshot()
                .await
                .get("org.example.bundled")
                .is_none()
        );

        service.shutdown().await;
        Ok(())
    }
}
