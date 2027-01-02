use super::*;

impl EmbyMigrationService {
    pub fn new(
        database: Database,
        plugins: crate::application::plugins::PluginService,
        config_dir: PathBuf,
    ) -> Self {
        Self {
            database,
            user_store: Arc::new(OnceLock::new()),
            plugin: EmbyMigrationPluginClient::new(plugins),
            config_dir,
            execution: Arc::new(MigrationExecutionGate::default()),
            cancellations: CancelRegistry::new(),
        }
    }

    fn user_store(&self) -> Result<&UserStore, UserStoreError> {
        if let Some(store) = self.user_store.get() {
            return Ok(store);
        }
        let store = UserStore::new(self.database.clone())?;
        let _ = self.user_store.set(store);
        self.user_store.get().ok_or_else(|| {
            UserStoreError::from(crate::auth::password::PasswordError::Hash(
                "user store is unavailable".to_owned(),
            ))
        })
    }

    pub async fn create_job(
        &self,
        created_by_user_id: &str,
        request: CreateMigrationRequest,
    ) -> Result<MigrationJobView, EmbyMigrationServiceError> {
        let emby_user_ids = normalize_selected_user_ids(&request.emby_user_ids)?;
        let scope = normalize_migration_scope(request.scope)?;
        let _creation_guard = self.execution.creation.lock().await;
        if self.database.has_active_emby_migration_job().await? {
            return Err(EmbyMigrationServiceError::AlreadyActive);
        }
        self.validate_target_libraries(&scope).await?;
        let scope_json =
            serde_json::to_string(&scope).map_err(|_| EmbyMigrationServiceError::InvalidState)?;
        let emby_user_ids_json = serde_json::to_string(&emby_user_ids)
            .map_err(|_| EmbyMigrationServiceError::InvalidState)?;
        let source = self.plugin.configured_source().await?;
        let source_url = source.validate()?;
        let source_base_url = source_url.to_string();
        let source_label = source_url
            .host_str()
            .ok_or(MigrationInputError::InvalidSourceUrl)?
            .to_owned();
        if source_label.chars().count() > MAX_LABEL_LENGTH {
            return Err(MigrationInputError::InvalidSourceUrl.into());
        }
        let job_id = Uuid::now_v7().to_string();
        let secret_ref = format!("emby-migration/{job_id}.json");
        self.write_secret(&secret_ref, &source).await?;
        let source = StoredEmbyMigrationSource {
            source_base_url: source_base_url.clone(),
            secret_ref: secret_ref.clone(),
            source_label: source_label.clone(),
            history_capability: "ITEM_STATE".to_owned(),
        };
        if let Err(error) = self.database.upsert_emby_migration_source(&source).await {
            let _ = self.remove_secret(&secret_ref).await;
            return Err(error.into());
        }
        if let Err(error) = self
            .database
            .insert_emby_migration_job(&NewEmbyMigrationJob {
                id: &job_id,
                created_by_user_id,
                source_label: &source_label,
                source_base_url: &source_base_url,
                secret_ref: &secret_ref,
                dry_run: request.dry_run,
                merge_policy: merge_policy_name(request.merge_policy),
                scope_json: &scope_json,
                emby_user_ids_json: &emby_user_ids_json,
            })
            .await
        {
            let _ = self.remove_secret(&secret_ref).await;
            return Err(error.into());
        }
        self.get_job(&job_id).await
    }

    pub(super) async fn validate_target_libraries(
        &self,
        scope: &MigrationScope,
    ) -> Result<(), EmbyMigrationServiceError> {
        let Some(target_library_ids) = scope.target_library_ids.as_ref() else {
            return Ok(());
        };
        let enabled_library_ids = self
            .database
            .list_enabled_library_ids()
            .await?
            .into_iter()
            .collect::<HashSet<_>>();
        if target_library_ids
            .iter()
            .all(|library_id| enabled_library_ids.contains(library_id))
        {
            Ok(())
        } else {
            Err(MigrationInputError::InvalidIdentifier.into())
        }
    }

    pub async fn get_job(
        &self,
        job_id: &str,
    ) -> Result<MigrationJobView, EmbyMigrationServiceError> {
        self.database
            .find_emby_migration_job(job_id)
            .await?
            .map(MigrationJobView::from)
            .ok_or(EmbyMigrationServiceError::NotFound)
    }

    pub async fn list_jobs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<MigrationJobView>, EmbyMigrationServiceError> {
        let limit = limit.clamp(1, MAX_JOB_PAGE_SIZE);
        Ok(self
            .database
            .list_emby_migration_jobs(offset.max(0), limit)
            .await?
            .into_iter()
            .map(MigrationJobView::from)
            .collect())
    }

    pub async fn list_job_page(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<MigrationJobPageView, EmbyMigrationServiceError> {
        let jobs = self.list_jobs(offset, limit).await?;
        let total = self.count_jobs().await?;
        Ok(MigrationJobPageView { jobs, total })
    }

    pub async fn count_jobs(&self) -> Result<i64, EmbyMigrationServiceError> {
        Ok(self.database.count_emby_migration_jobs().await?)
    }

    pub async fn list_user_links(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<MigrationUserLinkView>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_emby_migration_user_links(
                job_id,
                offset.max(0),
                limit.clamp(1, MAX_JOB_PAGE_SIZE),
            )
            .await?
            .into_iter()
            .map(MigrationUserLinkView::from)
            .collect())
    }

    pub async fn list_item_matches(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<MigrationItemMatchView>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_emby_migration_item_matches(
                job_id,
                offset.max(0),
                limit.clamp(1, MAX_JOB_PAGE_SIZE),
            )
            .await?
            .into_iter()
            .map(MigrationItemMatchView::from)
            .collect())
    }

    pub async fn list_import_records(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<MigrationImportRecordView>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_emby_migration_import_records(
                job_id,
                offset.max(0),
                limit.clamp(1, MAX_JOB_PAGE_SIZE),
            )
            .await?
            .into_iter()
            .map(MigrationImportRecordView::from)
            .collect())
    }

    pub async fn list_person_favorite_records(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<MigrationPersonFavoriteView>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_emby_migration_person_favorites(
                job_id,
                offset.max(0),
                limit.clamp(1, MAX_JOB_PAGE_SIZE),
            )
            .await?
            .into_iter()
            .map(MigrationPersonFavoriteView::from)
            .collect())
    }

    pub async fn list_playback_history(
        &self,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<PlaybackHistoryEventView>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_playback_history_events(user_id, offset.max(0), limit.clamp(1, MAX_JOB_PAGE_SIZE))
            .await?
            .into_iter()
            .map(PlaybackHistoryEventView::from)
            .collect())
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<bool, EmbyMigrationServiceError> {
        let requested = self.database.request_emby_migration_cancel(job_id).await?;
        if requested {
            self.cancellations.cancel(job_id);
        }
        Ok(requested)
    }

    pub async fn resume_job(&self, job_id: &str) -> Result<bool, EmbyMigrationServiceError> {
        let _creation_guard = self.execution.creation.lock().await;
        let job = self
            .database
            .find_emby_migration_job(job_id)
            .await?
            .ok_or(EmbyMigrationServiceError::NotFound)?;
        let resumable_shutdown_cancel =
            job.status == "CANCELLED" && job.error.as_deref() == Some("SERVER_SHUTDOWN");
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING" | "FAILED")
            && !resumable_shutdown_cancel
        {
            return Err(EmbyMigrationServiceError::InvalidState);
        }
        if matches!(job.status.as_str(), "FAILED" | "CANCELLED") {
            if self.database.has_active_emby_migration_job().await? {
                return Err(EmbyMigrationServiceError::AlreadyActive);
            }
            let resumed = self
                .database
                .resume_emby_migration_job(job_id, &job.phase)
                .await?;
            if !resumed {
                return Err(EmbyMigrationServiceError::InvalidState);
            }
        }
        Ok(true)
    }

    pub async fn test_connection(
        &self,
    ) -> Result<MigrationConnectionInfo, EmbyMigrationServiceError> {
        let source = self.plugin.configured_source().await?;
        Ok(self.plugin.test_connection(&source).await?)
    }

    pub async fn list_source_users(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<MigrationSourceUserPageView, EmbyMigrationServiceError> {
        self.list_source_users_filtered(offset, limit, None).await
    }

    pub async fn list_source_users_filtered(
        &self,
        offset: i64,
        limit: i64,
        search: Option<&str>,
    ) -> Result<MigrationSourceUserPageView, EmbyMigrationServiceError> {
        let source = self.plugin.configured_source().await?;
        let offset = offset.max(0);
        let limit = limit.clamp(1, MAX_JOB_PAGE_SIZE);
        let page = self
            .plugin
            .list_users_page(&source, offset, limit, search)
            .await?;
        Ok(project_source_user_page(page, offset, limit, search))
    }

    pub async fn authenticate_pending_user(
        &self,
        username: &str,
        password: &str,
    ) -> Result<bool, EmbyMigrationServiceError> {
        let Some(binding) = self
            .database
            .find_emby_migration_user_binding_by_username(username)
            .await?
        else {
            return Ok(false);
        };
        let secret_ref = if let Some(secret_ref) = binding.secret_ref.clone() {
            secret_ref
        } else {
            self.database
                .find_emby_migration_source(&binding.source_base_url)
                .await?
                .ok_or(EmbyMigrationServiceError::InvalidState)?
                .secret_ref
        };
        let path = self.config_dir.join("plugin-secrets").join(secret_ref);
        let contents = fs::read(path).await?;
        let source: EmbyMigrationSource = serde_json::from_slice(&contents)
            .map_err(|_| EmbyMigrationServiceError::InvalidState)?;
        let authenticated = self
            .plugin
            .authenticate_user(&source, username, password)
            .await?;
        if !authenticated.authenticated
            || authenticated.user_id.as_deref() != Some(binding.emby_user_id.as_str())
        {
            return Ok(false);
        }
        let user_store = self.user_store()?;
        user_store
            .update_user(
                &binding.lux_user_id,
                UserUpdate {
                    password: Some(password),
                    ..UserUpdate::default()
                },
            )
            .await?
            .ok_or(EmbyMigrationServiceError::NotFound)?;
        self.database
            .mark_emby_migration_password_ready(&binding.lux_user_id)
            .await?;
        Ok(true)
    }

    pub fn spawn(self: Arc<Self>, job_id: String) {
        tokio::spawn(async move {
            if !self.execution.claim(&job_id).await {
                return;
            }
            let cancel_guard = self.cancellations.register(job_id.clone());
            let run_service = self.clone();
            let run_job_id = job_id.clone();
            let panic_service = self.clone();
            let panic_job_id = job_id.clone();
            run_supervised_job(
                "emby_migration",
                &job_id,
                async move {
                    let _runner_guard = run_service.execution.runner.lock().await;
                    let result = run_service.run(&run_job_id).await;
                    drop(_runner_guard);
                    if let Err(error) = result {
                        let error_message = error.to_string();
                        run_service
                            .record_spawned_failure(&run_job_id, &error_message)
                            .await;
                        tracing::error!(job_id = %run_job_id, %error, "Emby migration job stopped");
                    }
                },
                move |_reason| async move {
                    panic_service
                        .record_spawned_failure(&panic_job_id, "Emby migration worker panicked")
                        .await;
                },
            )
            .await;
            drop(cancel_guard);
            self.execution.release(&job_id).await;
        });
    }

    async fn record_spawned_failure(&self, job_id: &str, error_message: &str) {
        let phase = match self.database.find_emby_migration_job(job_id).await {
            Ok(Some(job)) => job.phase,
            Ok(None) => "UNKNOWN".to_owned(),
            Err(status_error) => {
                tracing::error!(
                    job_id,
                    error = %status_error,
                    "could not read Emby migration phase after job failure"
                );
                "UNKNOWN".to_owned()
            }
        };
        if let Err(status_error) = self.fail_job(job_id, &phase, error_message).await {
            tracing::error!(
                job_id,
                phase = %phase,
                error = %status_error,
                "could not mark failed Emby migration job"
            );
        }
    }

    pub(super) async fn write_secret(
        &self,
        secret_ref: &str,
        source: &EmbyMigrationSource,
    ) -> Result<(), EmbyMigrationServiceError> {
        let directory = self.config_dir.join(SECRET_DIRECTORY);
        fs::create_dir_all(&directory).await?;
        let relative_path = PathBuf::from(secret_ref);
        let path = self.config_dir.join("plugin-secrets").join(&relative_path);
        let temporary = path.with_extension(format!("tmp-{}", Uuid::now_v7()));
        let contents = serde_json::to_vec(&json!({
            "baseUrl": source.base_url,
            "apiKey": source.api_key,
            "allowPrivateNetwork": source.allow_private_network,
        }))
        .map_err(|_| EmbyMigrationServiceError::InvalidState)?;
        let mut file = fs::File::create(&temporary).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = file.metadata().await?.permissions();
            permissions.set_mode(0o600);
            fs::set_permissions(&temporary, permissions).await?;
        }
        file.write_all(&contents).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&temporary, &path).await?;
        Ok(())
    }

    pub(super) async fn remove_secret(&self, secret_ref: &str) -> Result<(), std::io::Error> {
        let path = self.config_dir.join("plugin-secrets").join(secret_ref);
        match fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn run(&self, job_id: &str) -> Result<(), EmbyMigrationServiceError> {
        let run_started = Instant::now();
        let mut source_rpc_calls = 0_u64;
        let mut source_rate_limited_rpc_calls = 0_u64;
        let mut database_transactions = 0_u64;
        let mut peak_source_page_records = 0_usize;
        let mut candidate_query_ms = 0_u128;
        let mut database_write_ms = 0_u128;
        let mut prefetched_source_pages = 0_u64;
        let mut consumed_prefetched_source_pages = 0_u64;
        let mut source_read_ms = 0_u128;
        let Some(job) = self.database.find_emby_migration_job(job_id).await? else {
            return Err(EmbyMigrationServiceError::NotFound);
        };
        if matches!(job.status.as_str(), "COMPLETED" | "CANCELLED") {
            return Ok(());
        }
        let source = self.read_source(&job).await?;
        let scope = migration_scope_from_json(&job.scope_json);
        let state_fields = state_fields_for_migration(&scope);
        let requested_state_fields =
            requested_fields_for_state_filters(scope.selected_item_state_filters());
        let requested_user_fields = user_fields_for_migration(&scope);
        let testing_started = Instant::now();
        self.database
            .update_emby_migration_job_status(job_id, "RUNNING", "TESTING", None)
            .await?;
        let connection =
            match retry_rate_limited_source_call(|| self.plugin.test_connection(&source)).await {
                Ok(result) => {
                    source_rpc_calls += result.attempts;
                    source_rate_limited_rpc_calls += result.rate_limited_responses;
                    result.value
                }
                Err(error) => {
                    tracing::warn!(
                        job_id = %job_id,
                        phase = "TESTING",
                        source_rpc_attempts = error.attempts,
                        source_rate_limited_rpc_calls = error.rate_limited_responses,
                        "Emby migration source call failed after bounded retries"
                    );
                    self.fail_job(job_id, "TESTING", &error.error.to_string())
                        .await?;
                    return Err(error.error.into());
                }
            };
        self.database
            .upsert_emby_migration_source(&StoredEmbyMigrationSource {
                source_base_url: job.source_base_url.clone(),
                secret_ref: job.secret_ref.clone(),
                source_label: job.source_label.clone(),
                history_capability: history_capability_name(connection.history_capability)
                    .to_owned(),
            })
            .await?;
        self.database
            .update_emby_migration_job_history_capability(
                job_id,
                history_capability_name(connection.history_capability),
            )
            .await?;
        let testing_ms = testing_started.elapsed().as_millis();
        if self.is_cancelled(job_id).await? {
            return self.cancelled(job_id, "TESTING").await;
        }

        let users_started = Instant::now();
        self.database
            .update_emby_migration_job_status(job_id, "RUNNING", "USERS", None)
            .await?;
        let selected_user_ids = selected_migration_user_ids(&job.emby_user_ids_json)?;
        let selected_user_ids_for_source = connection
            .supports_filtered_reads
            .then_some(selected_user_ids.as_slice());
        let requested_user_fields_for_source = connection
            .supports_filtered_reads
            .then_some(requested_user_fields.as_slice());
        let user_page = match retry_rate_limited_source_call(|| {
            self.plugin.list_users_filtered_with_fields(
                &source,
                selected_user_ids_for_source,
                requested_user_fields_for_source,
            )
        })
        .await
        {
            Ok(result) => {
                source_rpc_calls += result.attempts;
                source_rate_limited_rpc_calls += result.rate_limited_responses;
                result.value
            }
            Err(error) => {
                tracing::warn!(
                    job_id = %job_id,
                    phase = "USERS",
                    source_rpc_attempts = error.attempts,
                    source_rate_limited_rpc_calls = error.rate_limited_responses,
                    "Emby migration source call failed after bounded retries"
                );
                self.fail_job(job_id, "USERS", &error.error.to_string())
                    .await?;
                return Err(error.error.into());
            }
        };
        let library_folders = user_page.library_folders;
        let users = match select_migration_users(user_page.items, &job.emby_user_ids_json) {
            Ok(users) => users,
            Err(error) => {
                self.fail_job(
                    job_id,
                    "USERS",
                    "selected Emby users are no longer available",
                )
                .await?;
                return Err(error);
            }
        };
        let user_store = self.user_store()?;
        let mut source_usernames = users
            .iter()
            .filter_map(|user| {
                let name = user.name.trim();
                (!name.is_empty()).then(|| name.to_lowercase())
            })
            .collect::<Vec<_>>();
        source_usernames.sort_unstable();
        source_usernames.dedup();
        let mut lux_users_by_username = if job.dry_run {
            HashMap::new()
        } else {
            user_store
                .list_by_normalized_usernames(&source_usernames)
                .await?
                .into_iter()
                .map(|user| (user.username_normalized.clone(), user))
                .collect::<HashMap<_, _>>()
        };
        let mut user_links = Vec::with_capacity(users.len());
        let mut user_links_reports = Vec::with_capacity(users.len());
        let mut pending_user_bindings = Vec::with_capacity(MAX_MIGRATION_USER_BINDING_BATCH_SIZE);
        for user in &users {
            if self.is_cancelled(job_id).await? {
                self.flush_user_bindings(&mut pending_user_bindings, &mut database_write_ms)
                    .await?;
                return self.cancelled(job_id, "USERS").await;
            }
            let write_started = Instant::now();
            let prepared = self
                .prepare_user(
                    user_store,
                    &mut lux_users_by_username,
                    &job,
                    user,
                    scope.user_profile,
                )
                .await?;
            database_write_ms += write_started.elapsed().as_millis();
            user_links.push((
                user.clone(),
                prepared.link.lux_user_id.clone(),
                prepared.link.status == "AUTO_CREATED",
            ));
            user_links_reports.push(prepared.link);
            if let Some(binding) = prepared.binding {
                pending_user_bindings.push(binding);
                if pending_user_bindings.len() >= MAX_MIGRATION_USER_BINDING_BATCH_SIZE {
                    self.flush_user_bindings(&mut pending_user_bindings, &mut database_write_ms)
                        .await?;
                }
            }
        }
        self.flush_user_bindings(&mut pending_user_bindings, &mut database_write_ms)
            .await?;
        let write_started = Instant::now();
        self.database
            .upsert_emby_migration_user_links_batch(&user_links_reports)
            .await?;
        database_write_ms += write_started.elapsed().as_millis();
        let users_ms = users_started.elapsed().as_millis();

        let items_started = Instant::now();
        self.database
            .update_emby_migration_job_status(job_id, "RUNNING", "ITEMS", None)
            .await?;
        let target_library_ids = scope
            .target_library_ids
            .as_ref()
            .map(|ids| ids.iter().cloned().collect::<HashSet<_>>());
        let target_library_filter = target_library_ids.as_ref().map(|ids| {
            let mut ids = ids.iter().cloned().collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        });
        // New jobs normally carry an explicit target whitelist.  Legacy jobs
        // may omit it; for those, a restricted source user can still be
        // safely narrowed to the Lux libraries that their source folders map
        // to.  Users with access to all source folders keep the legacy
        // unfiltered request when no explicit whitelist exists, because an
        // incomplete folder mapping must not hide a valid item.
        let source_filtering_enabled = migration_source_filtering_enabled(
            connection.supports_filtered_reads,
            &scope,
            target_library_ids.as_ref(),
            &users,
        );
        let lux_library_identities = if (scope.library_access || scope.item_state)
            && library_folders.is_some()
            && (users.iter().any(|user| !user.enable_all_folders) || source_filtering_enabled)
        {
            Some(self.load_library_identities().await?)
        } else {
            None
        };
        // The library identity load already reads enabled library rows. Reuse
        // those IDs instead of issuing a second identical query.
        let enabled_library_ids = if let Some(libraries) = lux_library_identities.as_deref() {
            Some(libraries.iter().map(|library| library.id.clone()).collect())
        } else if let Some(target_library_ids) = target_library_ids.as_ref() {
            // Target IDs have already been validated against enabled libraries when the job
            // was created.  Reusing that whitelist avoids a second enabled-library scan for
            // migrations that are explicitly scoped to selected targets.
            Some(target_library_ids.iter().cloned().collect())
        } else if scope.library_access || scope.item_state {
            Some(self.database.list_enabled_library_ids().await?)
        } else {
            None
        };
        let enabled_library_id_set = enabled_library_ids
            .as_ref()
            .map(|ids| ids.iter().cloned().collect::<HashSet<_>>());
        // Resolve each source virtual folder once per migration.  The old
        // per-user path normalized every folder and Lux root repeatedly when
        // calculating both the ACL plan and the source-side filter.
        let source_library_mappings = library_folders.as_deref().map(|source_folders| {
            precompute_source_library_mappings(
                source_folders,
                lux_library_identities.as_deref().unwrap_or_default(),
            )
        });
        let mut processed = job.processed_count;
        let mut matched = job.matched_count;
        let mut skipped = job.skipped_count;
        let mut failed = job.failed_count;
        let mut total = job.total_count.max(users.len() as i64);
        let mut media_identity_cache = MigrationMediaIdentityCache::new(
            MAX_MEDIA_IDENTITY_CACHE_ENTRIES,
            MAX_MEDIA_IDENTITY_CACHE_IDENTITIES,
        );
        let mut media_identity_cache_hits = 0_u64;
        let mut person_identity_cache = MigrationPersonIdentityCache::new(
            MAX_PERSON_IDENTITY_CACHE_ENTRIES,
            MAX_PERSON_IDENTITY_CACHE_IDENTITIES,
        );
        let mut person_identity_cache_hits = 0_u64;
        let mut emby_to_lux_series_ids = HashMap::<String, String>::new();
        let user_ids = user_links
            .iter()
            .map(|(user, _, _)| user.id.clone())
            .collect::<Vec<_>>();
        let resume_cursor = MigrationResumeCursor::parse(&job.cursor_json);
        let resume_user_index = resume_cursor.as_ref().and_then(|cursor| {
            cursor
                .user_id
                .as_deref()
                .and_then(|user_id| user_ids.iter().position(|id| id == user_id))
        });
        for (user_index, (user, lux_user_id, is_auto_created)) in user_links.into_iter().enumerate()
        {
            if resume_user_index.is_some_and(|resume_index| user_index < resume_index) {
                continue;
            }
            // A new job starts with an empty handled-item table, and the in-memory set below
            // already de-duplicates overlapping PLAYED/FAVORITE/RESUMABLE pages.  Only a
            // resumed/partially processed user needs the durable lookup that protects against
            // source pagination changing between attempts.
            let lookup_handled_items = should_lookup_handled_items(
                resume_cursor.as_ref(),
                job.processed_count,
                resume_user_index,
                user_index,
            );
            let library_access_plan = if scope.library_access || scope.item_state {
                if user.enable_all_folders {
                    LibraryAccessPlan::Exact(
                        enabled_library_ids
                            .as_deref()
                            .unwrap_or_default()
                            .iter()
                            .cloned()
                            .collect(),
                    )
                } else if let Some(source_library_mappings) = source_library_mappings.as_deref() {
                    match map_enabled_library_ids_checked_with_mappings(
                        &user,
                        source_library_mappings,
                    ) {
                        Some(ids) => LibraryAccessPlan::Exact(ids),
                        None => LibraryAccessPlan::Unavailable,
                    }
                } else {
                    LibraryAccessPlan::Derived
                }
            } else {
                LibraryAccessPlan::Disabled
            };
            let library_access_plan =
                restrict_library_access_plan(library_access_plan, target_library_ids.as_ref());
            let source_library_ids = if source_filtering_enabled
                && (target_library_ids.is_some() || !user.enable_all_folders)
            {
                target_library_ids
                    .as_ref()
                    .or(enabled_library_id_set.as_ref())
                    .and_then(|selected_library_ids| {
                        source_library_filter_for_user(
                            &user,
                            source_library_mappings.as_deref()?,
                            selected_library_ids,
                        )
                    })
            } else {
                None
            };
            let mut seen_emby_item_ids = HashSet::new();
            let mut unresolved_emby_series_ids = HashSet::new();
            let source_state_scope_has_candidates = source_filter_has_candidates(
                source_filtering_enabled,
                source_library_ids.as_deref(),
            );
            if scope.item_state && source_state_scope_has_candidates {
                for state_filter in scope.selected_item_state_filters().iter().copied() {
                    if let Some(cursor) = resume_cursor.as_ref() {
                        if cursor.user_id.as_deref() == Some(user.id.as_str()) {
                            if cursor.is_person_favorites() {
                                break;
                            }
                            if cursor.kind.as_deref() == Some("USER_STATE") {
                                let cursor_filter_index = cursor.state_filter.and_then(|filter| {
                                    scope
                                        .selected_item_state_filters()
                                        .iter()
                                        .position(|candidate| *candidate == filter)
                                });
                                let filter_index = scope
                                    .selected_item_state_filters()
                                    .iter()
                                    .position(|candidate| *candidate == state_filter)
                                    .unwrap_or_default();
                                if cursor_filter_index.is_some_and(|index| filter_index < index) {
                                    continue;
                                }
                            }
                        }
                    }
                    let filter_base = processed;
                    let mut filter_total_recorded = false;
                    let mut start_index = resume_cursor
                        .as_ref()
                        .filter(|cursor| {
                            cursor.user_id.as_deref() == Some(user.id.as_str())
                                && cursor.is_state(state_filter)
                        })
                        .map(|cursor| cursor.start_index)
                        .unwrap_or_default();
                    let mut prefetched_page: Option<MigrationPagePrefetch> = None;
                    loop {
                        if self.is_cancelled(job_id).await? {
                            drop(prefetched_page.take());
                            return self.cancelled(job_id, "ITEMS").await;
                        }
                        let recovered_page = if let Some(prefetched_page) = prefetched_page.take() {
                            consumed_prefetched_source_pages += 1;
                            prefetched_page.join().await?
                        } else {
                            self.recover_migration_page(
                                &source,
                                &user.id,
                                start_index,
                                500,
                                MigrationPageKind::UserState(state_filter),
                                MigrationSourceFilter {
                                    library_ids: source_library_ids.as_deref(),
                                    enabled: source_filtering_enabled,
                                    state_fields: Some(requested_state_fields.as_slice()),
                                },
                            )
                            .await?
                        };
                        source_rpc_calls += recovered_page.source_rpc_calls;
                        source_rate_limited_rpc_calls +=
                            recovered_page.source_rate_limited_rpc_calls;
                        source_read_ms += recovered_page.source_read_ms;
                        if !recovered_page.invalid_items.is_empty() {
                            let invalid_item_count = recovered_page
                                .invalid_items
                                .iter()
                                .map(|invalid| i64::from(invalid.range_limit))
                                .sum::<i64>();
                            processed += invalid_item_count;
                            failed += invalid_item_count;
                            tracing::warn!(
                                job_id = %job_id,
                                user_id = %user.id,
                                start_index,
                                invalid_items = invalid_item_count,
                                "skipping invalid Emby migration items and continuing"
                            );
                        }
                        let page = recovered_page.page;
                        let next_prefetched_page = should_prefetch_source_page(
                            recovered_page.source_rate_limited_rpc_calls,
                        )
                        .then(|| {
                            page.next_start_index
                                .filter(|next_start_index| *next_start_index > start_index)
                                .map(|next_start_index| {
                                    self.prefetch_migration_page(
                                        &source,
                                        &user.id,
                                        next_start_index,
                                        MigrationPageKind::UserState(state_filter),
                                        MigrationSourceFilter {
                                            library_ids: source_library_ids.as_deref(),
                                            enabled: source_filtering_enabled,
                                            state_fields: Some(requested_state_fields.as_slice()),
                                        },
                                    )
                                })
                        })
                        .flatten();
                        prefetched_source_pages += u64::from(next_prefetched_page.is_some());
                        peak_source_page_records = peak_source_page_records.max(page.items.len());
                        // Deduplicate before querying Lux.  The same source item commonly
                        // appears in more than one state-filter page; querying identities first
                        // would repeat the exact same provider/title lookup before the duplicate
                        // is discarded.
                        let mut state_items =
                            collect_recorded_state_items(page.items, &mut seen_emby_item_ids);
                        if !filter_total_recorded {
                            if let Some(page_total) = page.total_record_count {
                                total = total.max(filter_base + page_total as i64);
                                filter_total_recorded = true;
                            }
                        }
                        let mut item_matches = Vec::with_capacity(
                            state_items.len() + recovered_page.invalid_items.len(),
                        );
                        let mut states = Vec::new();
                        let mut import_records = Vec::new();
                        let mut page_item_ids = state_items
                            .iter()
                            .map(|item| item.id.clone())
                            .collect::<Vec<_>>();
                        page_item_ids.sort_unstable();
                        page_item_ids.dedup();
                        let already_handled_item_ids = if lookup_handled_items {
                            self.database
                                .list_emby_migration_handled_item_ids(
                                    job_id,
                                    &user.id,
                                    &page_item_ids,
                                )
                                .await?
                                .into_iter()
                                .collect::<HashSet<_>>()
                        } else {
                            HashSet::new()
                        };
                        // A resumed page may contain records that were committed before the
                        // previous attempt stopped.  Remove them before candidate lookup so a
                        // retry does not re-read Lux identities for work that will be skipped.
                        state_items =
                            retain_unhandled_state_items(state_items, &already_handled_item_ids);
                        let identity_indexes = if !state_items.is_empty() {
                            self.resolve_missing_series_context(
                                &source,
                                &user.id,
                                &state_items,
                                connection.supports_item_id_lookup,
                                target_library_filter.as_deref(),
                                &mut emby_to_lux_series_ids,
                                &mut unresolved_emby_series_ids,
                                &mut media_identity_cache,
                                &mut media_identity_cache_hits,
                                &mut source_rpc_calls,
                                &mut source_rate_limited_rpc_calls,
                                &mut source_read_ms,
                                &mut candidate_query_ms,
                            )
                            .await?;
                            let candidate_started = Instant::now();
                            let identity_indexes = Some(
                                self.load_media_identity_index_cached(
                                    &state_items,
                                    Some(&emby_to_lux_series_ids),
                                    target_library_filter.as_deref(),
                                    &mut media_identity_cache,
                                    &mut media_identity_cache_hits,
                                )
                                .await?,
                            );
                            candidate_query_ms += candidate_started.elapsed().as_millis();
                            identity_indexes
                        } else {
                            None
                        };
                        let mut handled_items = Vec::new();
                        for invalid in &recovered_page.invalid_items {
                            item_matches.push(EmbyMigrationItemMatchBatch {
                                emby_item_id: invalid_item_report_id(invalid),
                                emby_item_type: "UNKNOWN".to_owned(),
                                lux_item_id: None,
                                match_method: "UNMATCHED".to_owned(),
                                confidence: None,
                                status: "SKIPPED".to_owned(),
                                detail_json: invalid_item_report_detail(invalid),
                            });
                        }
                        for item in state_items {
                            let Some(user_data) = item.user_data.as_ref() else {
                                continue;
                            };
                            let Some(identity_indexes) = identity_indexes.as_ref() else {
                                continue;
                            };
                            handled_items.push(EmbyMigrationHandledItemBatch {
                                emby_user_id: user.id.clone(),
                                emby_item_id: item.id.clone(),
                            });
                            processed += 1;
                            let primary_outcome = match_item_with_series_context(
                                &item,
                                &identity_indexes.selected,
                                Some(&emby_to_lux_series_ids),
                            );
                            let (outcome, detail_index) = if primary_outcome.status == "UNMATCHED"
                                && let Some(fallback_index) =
                                    identity_indexes.excluded_fallback.as_ref()
                            {
                                let fallback_outcome = match_item_with_series_context(
                                    &item,
                                    fallback_index,
                                    Some(&emby_to_lux_series_ids),
                                );
                                if fallback_outcome.lux_item_id.is_some() {
                                    (fallback_outcome, fallback_index)
                                } else {
                                    (primary_outcome, &identity_indexes.selected)
                                }
                            } else {
                                (primary_outcome, &identity_indexes.selected)
                            };
                            if let Some(lux_item_id) = outcome.lux_item_id.as_deref() {
                                if item.item_type == "Series" {
                                    emby_to_lux_series_ids
                                        .insert(item.id.clone(), lux_item_id.to_owned());
                                } else if let Some(emby_series_id) = item.series_id.as_deref()
                                    && let Some(lux_series_id) = detail_index
                                        .by_id
                                        .get(lux_item_id)
                                        .and_then(|idx| detail_index.identities.get(*idx))
                                        .and_then(|identity| identity.series_id.as_deref())
                                {
                                    emby_to_lux_series_ids
                                        .entry(emby_series_id.to_owned())
                                        .or_insert_with(|| lux_series_id.to_owned());
                                }
                            }
                            let target_library_id = outcome
                                .lux_item_id
                                .as_deref()
                                .and_then(|item_id| detail_index.library_id(item_id));
                            let mut detail = migration_item_detail(&item, &outcome, detail_index);
                            let target_library_allowed = target_library_is_selected(
                                target_library_ids.as_ref(),
                                target_library_id.as_deref(),
                            );
                            let source_library_allowed =
                                library_access_plan.allows(target_library_id.as_deref());
                            let status = if outcome.lux_item_id.is_some() && !target_library_allowed
                            {
                                detail["migrationSkipReason"] = json!("TARGET_LIBRARY_EXCLUDED");
                                "SKIPPED"
                            } else if outcome.lux_item_id.is_some() && !source_library_allowed {
                                detail["migrationSkipReason"] =
                                    json!("SOURCE_LIBRARY_ACCESS_DENIED");
                                "SKIPPED"
                            } else {
                                outcome.status
                            };
                            let detail_json =
                                serde_json::to_string(&detail).unwrap_or_else(|_| "{}".to_owned());
                            item_matches.push(EmbyMigrationItemMatchBatch {
                                emby_item_id: item.id.clone(),
                                emby_item_type: item.item_type.clone(),
                                lux_item_id: outcome.lux_item_id.clone(),
                                match_method: outcome.method.to_owned(),
                                confidence: outcome.confidence,
                                status: status.to_owned(),
                                detail_json,
                            });
                            let Some(lux_item_id) = outcome.lux_item_id else {
                                skipped += 1;
                                continue;
                            };
                            if !target_library_allowed || !source_library_allowed {
                                skipped += 1;
                                continue;
                            }
                            if job.dry_run {
                                matched += 1;
                                continue;
                            }
                            let Some(lux_user_id) = lux_user_id.as_deref() else {
                                skipped += 1;
                                continue;
                            };
                            matched += 1;
                            let incoming = incoming_state(user_data)?;
                            states.push(EmbyMigrationUserItemStateBatch {
                                user_id: lux_user_id.to_owned(),
                                item_id: lux_item_id.clone(),
                                position_ticks: incoming.position_ticks,
                                is_played: incoming.is_played,
                                is_favorite: incoming.is_favorite,
                                play_count: incoming.play_count,
                                last_played_at: incoming.last_played_at,
                            });
                            let state_hash = hex_selected_item_state(&incoming, state_fields)?;
                            import_records.push(EmbyMigrationImportRecordBatch {
                                emby_user_id: user.id.clone(),
                                emby_item_id: item.id.clone(),
                                lux_user_id: lux_user_id.to_owned(),
                                lux_item_id,
                                state_hash,
                                status: "IMPORTED".to_owned(),
                                error: None,
                            });
                        }
                        let next_cursor = next_migration_cursor(
                            &user_ids,
                            user_index,
                            MigrationPageKind::UserState(state_filter),
                            Some(state_filter),
                            page.next_start_index,
                            &scope,
                        );
                        let cursor_json = migration_cursor_json(next_cursor);
                        let write_started = Instant::now();
                        self.database
                            .commit_emby_migration_item_page(EmbyMigrationItemPageBatch {
                                job_id,
                                merge_policy: &job.merge_policy,
                                state_fields,
                                item_matches: &item_matches,
                                states: &states,
                                import_records: &import_records,
                                handled_items: &handled_items,
                                progress: EmbyMigrationJobProgress {
                                    id: job_id,
                                    cursor_json: &cursor_json,
                                    processed_count: processed,
                                    total_count: total,
                                    matched_count: matched,
                                    skipped_count: skipped,
                                    failed_count: failed,
                                },
                            })
                            .await?;
                        database_write_ms += write_started.elapsed().as_millis();
                        database_transactions += 1;
                        let Some(next_start_index) = page.next_start_index else {
                            break;
                        };
                        if next_start_index <= start_index {
                            break;
                        }
                        start_index = next_start_index;
                        prefetched_page = next_prefetched_page;
                    }
                }
            }
            if !job.dry_run && scope.library_access {
                if let Some(lux_user_id) = lux_user_id.as_deref() {
                    let write_started = Instant::now();
                    match &library_access_plan {
                        LibraryAccessPlan::Exact(allowed_library_ids) => {
                            if user.enable_all_folders && target_library_ids.is_none() {
                                self.database
                                    .replace_user_library_access_mode(lux_user_id, "ALL", &[])
                                    .await?;
                            } else if !user.enable_all_folders
                                && (target_library_ids.is_none() || is_auto_created)
                            {
                                // Restricted users must stay in SELECTED mode even when they
                                // have zero allowed libraries; never fall back to ALL.
                                let mut allowed = enabled_library_ids
                                    .as_deref()
                                    .unwrap_or_default()
                                    .iter()
                                    .filter(|library_id| {
                                        target_library_is_selected(
                                            target_library_ids.as_ref(),
                                            Some(library_id),
                                        ) && allowed_library_ids.contains(*library_id)
                                    })
                                    .cloned()
                                    .collect::<Vec<_>>();
                                allowed.sort_unstable();
                                allowed.dedup();
                                self.database
                                    .replace_user_library_access_mode(
                                        lux_user_id,
                                        "SELECTED",
                                        &allowed,
                                    )
                                    .await?;
                            } else {
                                let library_updates = enabled_library_ids
                                    .as_deref()
                                    .unwrap_or_default()
                                    .iter()
                                    .filter(|library_id| {
                                        target_library_is_selected(
                                            target_library_ids.as_ref(),
                                            Some(library_id),
                                        )
                                    })
                                    .map(|library_id| {
                                        (
                                            library_id.clone(),
                                            allowed_library_ids.contains(library_id),
                                        )
                                    })
                                    .collect::<Vec<_>>();
                                self.database
                                    .set_user_library_access_batch(lux_user_id, &library_updates)
                                    .await?;
                                // Guard against set_user_library_access_batch flipping a restricted
                                // user with zero viewable libraries back to ALL.
                                if !user.enable_all_folders
                                    && self
                                        .database
                                        .user_library_access_mode(lux_user_id)
                                        .await?
                                        .as_deref()
                                        == Some("ALL")
                                {
                                    self.database
                                        .replace_user_library_access_mode(
                                            lux_user_id,
                                            "SELECTED",
                                            &[],
                                        )
                                        .await?;
                                }
                            }
                        }
                        LibraryAccessPlan::Derived => {
                            let imported_library_ids = self
                                .database
                                .list_emby_migration_imported_library_ids(job_id, &user.id)
                                .await?;
                            let library_updates = imported_library_ids
                                .into_iter()
                                .filter(|library_id| {
                                    target_library_is_selected(
                                        target_library_ids.as_ref(),
                                        Some(library_id),
                                    )
                                })
                                .map(|library_id| (library_id, true))
                                .collect::<Vec<_>>();
                            if library_updates.is_empty()
                                && is_auto_created
                                && !user.enable_all_folders
                            {
                                self.database
                                    .replace_user_library_access_mode(lux_user_id, "SELECTED", &[])
                                    .await?;
                            } else {
                                self.database
                                    .set_user_library_access_batch(lux_user_id, &library_updates)
                                    .await?;
                            }
                        }
                        LibraryAccessPlan::Unavailable => {
                            if is_auto_created && !user.enable_all_folders {
                                self.database
                                    .replace_user_library_access_mode(lux_user_id, "SELECTED", &[])
                                    .await?;
                            }
                        }
                        LibraryAccessPlan::Disabled => {}
                    }
                    database_write_ms += write_started.elapsed().as_millis();
                }
            }

            if scope.person_favorites {
                let person_filter_base = processed;
                let mut person_total_recorded = false;
                let mut start_index = resume_cursor
                    .as_ref()
                    .filter(|cursor| {
                        cursor.user_id.as_deref() == Some(user.id.as_str())
                            && cursor.is_person_favorites()
                    })
                    .map(|cursor| cursor.start_index)
                    .unwrap_or_default();
                let mut prefetched_page: Option<MigrationPagePrefetch> = None;
                loop {
                    if self.is_cancelled(job_id).await? {
                        drop(prefetched_page.take());
                        return self.cancelled(job_id, "ITEMS").await;
                    }
                    let recovered_page = if let Some(prefetched_page) = prefetched_page.take() {
                        consumed_prefetched_source_pages += 1;
                        prefetched_page.join().await?
                    } else {
                        self.recover_migration_page(
                            &source,
                            &user.id,
                            start_index,
                            500,
                            MigrationPageKind::PersonFavorites,
                            MigrationSourceFilter::disabled(),
                        )
                        .await?
                    };
                    source_rpc_calls += recovered_page.source_rpc_calls;
                    source_rate_limited_rpc_calls += recovered_page.source_rate_limited_rpc_calls;
                    source_read_ms += recovered_page.source_read_ms;
                    if !recovered_page.invalid_items.is_empty() {
                        let invalid_item_count = recovered_page
                            .invalid_items
                            .iter()
                            .map(|invalid| i64::from(invalid.range_limit))
                            .sum::<i64>();
                        processed += invalid_item_count;
                        failed += invalid_item_count;
                        tracing::warn!(
                            job_id = %job_id,
                            user_id = %user.id,
                            start_index,
                            invalid_items = invalid_item_count,
                            "skipping invalid Emby migration items and continuing"
                        );
                    }
                    let page = recovered_page.page;
                    let next_prefetched_page =
                        should_prefetch_source_page(recovered_page.source_rate_limited_rpc_calls)
                            .then(|| {
                                page.next_start_index
                                    .filter(|next_start_index| *next_start_index > start_index)
                                    .map(|next_start_index| {
                                        self.prefetch_migration_page(
                                            &source,
                                            &user.id,
                                            next_start_index,
                                            MigrationPageKind::PersonFavorites,
                                            MigrationSourceFilter::disabled(),
                                        )
                                    })
                            })
                            .flatten();
                    prefetched_source_pages += u64::from(next_prefetched_page.is_some());
                    peak_source_page_records = peak_source_page_records.max(page.items.len());
                    if !person_total_recorded {
                        if let Some(page_total) = page.total_record_count {
                            total = total.max(person_filter_base + page_total as i64);
                            person_total_recorded = true;
                        }
                    }
                    let mut favorites = Vec::with_capacity(page.items.len());
                    let mut favorite_states = Vec::new();
                    favorites.extend(
                        recovered_page
                            .invalid_items
                            .iter()
                            .map(invalid_person_favorite_report),
                    );
                    let people = page
                        .items
                        .into_iter()
                        .filter(is_migratable_person_favorite)
                        .collect::<Vec<_>>();
                    let person_identity_index = if people.is_empty() {
                        MigrationPersonIdentityIndex::new(Vec::new())
                    } else {
                        let lookups = migration_person_identity_lookups(&people);
                        let cache_key = MigrationPersonIdentityCacheKey { lookups };
                        if let Some(index) = person_identity_cache.get(&cache_key) {
                            person_identity_cache_hits += 1;
                            index.clone()
                        } else {
                            let candidate_started = Instant::now();
                            let identities = self
                                .database
                                .list_migration_person_identity_candidates(&cache_key.lookups)
                                .await?;
                            candidate_query_ms += candidate_started.elapsed().as_millis();
                            let index = MigrationPersonIdentityIndex::new(identities);
                            person_identity_cache.insert(cache_key, index.clone());
                            index
                        }
                    };
                    for person in people {
                        let user_data = person.user_data.clone().unwrap_or(MigrationUserData {
                            playback_position_ticks: 0,
                            played: false,
                            is_favorite: true,
                            play_count: 0,
                            last_played_date: None,
                        });
                        processed += 1;
                        let outcome = self.match_person(&person, &person_identity_index);
                        let provider_ids_json = serde_json::to_string(&person.provider_ids)
                            .unwrap_or_else(|_| "{}".to_owned());
                        let detail_json = serde_json::to_string(&json!({
                            "sourceName": person.name,
                            "sourceType": "Person",
                            "providerIds": person.provider_ids,
                            "matchMethod": outcome.method,
                        }))
                        .unwrap_or_else(|_| "{}".to_owned());
                        let state_hash = hex_user_data_sha256(&user_data)?;
                        let mut status = outcome.status;
                        let mut error = None;
                        if outcome.lux_person_id.is_some() {
                            if !job.dry_run {
                                if let Some(lux_user_id) = lux_user_id.as_deref() {
                                    if migration_merge_policy(&job.merge_policy)
                                        == MigrationMergePolicy::Skip
                                    {
                                        status = "SKIPPED";
                                        skipped += 1;
                                    } else {
                                        let Some(lux_person_id) = outcome.lux_person_id.as_deref()
                                        else {
                                            return Err(EmbyMigrationServiceError::InvalidState);
                                        };
                                        favorite_states.push(
                                            EmbyMigrationPersonFavoriteStateBatch {
                                                user_id: lux_user_id.to_owned(),
                                                person_id: lux_person_id.to_owned(),
                                            },
                                        );
                                        status = "IMPORTED";
                                        matched += 1;
                                    }
                                } else {
                                    status = "SKIPPED";
                                    error = Some("no Lux user mapping".to_owned());
                                    skipped += 1;
                                }
                            } else {
                                matched += 1;
                            }
                        } else {
                            skipped += 1;
                        }
                        favorites.push(EmbyMigrationPersonFavoriteBatch {
                            emby_user_id: user.id.clone(),
                            emby_person_id: person.id.clone(),
                            emby_person_name: person.name.clone(),
                            lux_user_id: lux_user_id.clone(),
                            lux_person_id: outcome.lux_person_id.clone(),
                            provider_ids_json,
                            match_method: outcome.method.to_owned(),
                            confidence: outcome.confidence,
                            status: status.to_owned(),
                            state_hash,
                            detail_json,
                            error,
                        });
                    }
                    let next_cursor = next_migration_cursor(
                        &user_ids,
                        user_index,
                        MigrationPageKind::PersonFavorites,
                        None,
                        page.next_start_index,
                        &scope,
                    );
                    let cursor_json = migration_cursor_json(next_cursor);
                    let write_started = Instant::now();
                    self.database
                        .commit_emby_migration_person_page(
                            job_id,
                            &favorites,
                            &favorite_states,
                            &EmbyMigrationJobProgress {
                                id: job_id,
                                cursor_json: &cursor_json,
                                processed_count: processed,
                                total_count: total,
                                matched_count: matched,
                                skipped_count: skipped,
                                failed_count: failed,
                            },
                        )
                        .await?;
                    database_write_ms += write_started.elapsed().as_millis();
                    database_transactions += 1;
                    let Some(next_start_index) = page.next_start_index else {
                        break;
                    };
                    if next_start_index <= start_index {
                        break;
                    }
                    start_index = next_start_index;
                    prefetched_page = next_prefetched_page;
                }
            }
        }
        let items_ms = items_started.elapsed().as_millis();
        let finalizing_started = Instant::now();
        self.database
            .update_emby_migration_job_status(job_id, "RUNNING", "FINALIZING", None)
            .await?;
        if !job.dry_run && scope.item_state && matched > 0 {
            self.database.rebuild_user_series_next().await?;
        }
        self.database
            .update_emby_migration_job_progress(&EmbyMigrationJobProgress {
                id: job_id,
                cursor_json: "{}",
                processed_count: processed,
                total_count: total,
                matched_count: matched,
                skipped_count: skipped,
                failed_count: failed,
            })
            .await?;
        self.database
            .update_emby_migration_job_status(job_id, "COMPLETED", "FINALIZING", None)
            .await?;
        if job.dry_run {
            let secret_path = self.config_dir.join("plugin-secrets").join(&job.secret_ref);
            let _ = fs::remove_file(secret_path).await;
        }
        let finalizing_ms = finalizing_started.elapsed().as_millis();
        tracing::info!(
            job_id = %job_id,
            source_rpc_calls,
            source_rate_limited_rpc_calls,
            database_transactions,
            peak_source_page_records,
            testing_ms,
            users_ms,
            items_ms,
            finalizing_ms,
            candidate_query_ms,
            media_identity_cache_hits,
            person_identity_cache_hits,
            database_write_ms,
            prefetched_source_pages,
            consumed_prefetched_source_pages,
            source_read_ms,
            processed,
            matched,
            skipped,
            failed,
            elapsed_ms = run_started.elapsed().as_millis(),
            "Emby migration completed with bounded page batching"
        );
        Ok(())
    }

    pub(super) async fn read_source(
        &self,
        job: &StoredEmbyMigrationJob,
    ) -> Result<EmbyMigrationSource, EmbyMigrationServiceError> {
        let path = self.config_dir.join("plugin-secrets").join(&job.secret_ref);
        let contents = fs::read(path).await?;
        serde_json::from_slice(&contents).map_err(|_| EmbyMigrationServiceError::InvalidState)
    }

    pub(super) async fn prepare_user(
        &self,
        user_store: &UserStore,
        lux_users_by_username: &mut HashMap<String, UserRecord>,
        job: &StoredEmbyMigrationJob,
        source_user: &MigrationUser,
        sync_profile: bool,
    ) -> Result<PreparedMigrationUser, EmbyMigrationServiceError> {
        let source_user_name = source_user.name.trim();
        if source_user_name.is_empty() {
            return Ok(PreparedMigrationUser {
                link: StoredEmbyMigrationUserLink {
                    job_id: job.id.clone(),
                    emby_user_id: source_user.id.clone(),
                    emby_username: source_user.name.clone(),
                    lux_user_id: None,
                    status: "SKIPPED".to_owned(),
                    error: Some("empty Emby username".to_owned()),
                },
                binding: None,
            });
        }
        if job.dry_run {
            return Ok(PreparedMigrationUser {
                link: StoredEmbyMigrationUserLink {
                    job_id: job.id.clone(),
                    emby_user_id: source_user.id.clone(),
                    emby_username: source_user_name.to_owned(),
                    lux_user_id: None,
                    status: "SKIPPED".to_owned(),
                    error: Some("DRY_RUN".to_owned()),
                },
                binding: None,
            });
        }
        if source_user_name.chars().count() > 128 {
            return Err(UserStoreError::InvalidUsername.into());
        }
        let source_user_name_normalized = source_user_name.to_lowercase();
        let existing = lux_users_by_username
            .get(&source_user_name_normalized)
            .cloned();
        if !sync_profile {
            let Some(existing) = existing else {
                return Ok(PreparedMigrationUser {
                    link: StoredEmbyMigrationUserLink {
                        job_id: job.id.clone(),
                        emby_user_id: source_user.id.clone(),
                        emby_username: source_user_name.to_owned(),
                        lux_user_id: None,
                        status: "SKIPPED".to_owned(),
                        error: Some(
                            "Lux user does not exist and user profile migration is disabled"
                                .to_owned(),
                        ),
                    },
                    binding: None,
                });
            };
            return Ok(PreparedMigrationUser {
                link: StoredEmbyMigrationUserLink {
                    job_id: job.id.clone(),
                    emby_user_id: source_user.id.clone(),
                    emby_username: source_user_name.to_owned(),
                    lux_user_id: Some(existing.id.to_string()),
                    status: "LINKED".to_owned(),
                    error: None,
                },
                binding: None,
            });
        }
        let (lux_user, status) = match existing {
            Some(user) => (user, "LINKED"),
            None => {
                let placeholder = Uuid::now_v7().to_string();
                let user = user_store
                    .create_user(source_user_name, source_user_name, &placeholder, false)
                    .await?;
                (user, "AUTO_CREATED")
            }
        };
        let lux_user = if migration_user_profile_changed(&lux_user, source_user) {
            user_store
                .update_user(&lux_user.id.to_string(), migration_user_update(source_user))
                .await?
                .ok_or(EmbyMigrationServiceError::NotFound)?
        } else {
            lux_user
        };
        lux_users_by_username.insert(source_user_name_normalized, lux_user.clone());
        let binding = StoredEmbyMigrationUserBinding {
            lux_user_id: lux_user.id.to_string(),
            source_base_url: job.source_base_url.clone(),
            secret_ref: Some(job.secret_ref.clone()),
            emby_user_id: source_user.id.clone(),
            emby_username: source_user_name.to_owned(),
            password_pending: status == "AUTO_CREATED"
                && source_user.has_password
                && !source_user.is_disabled,
        };
        let link_warning = (status == "AUTO_CREATED" && !source_user.has_password)
            .then(|| "Emby user has no password; admin password reset required".to_owned());
        Ok(PreparedMigrationUser {
            link: StoredEmbyMigrationUserLink {
                job_id: job.id.clone(),
                emby_user_id: source_user.id.clone(),
                emby_username: source_user_name.to_owned(),
                lux_user_id: Some(lux_user.id.to_string()),
                status: status.to_owned(),
                error: link_warning,
            },
            binding: Some(binding),
        })
    }

    pub(super) async fn flush_user_bindings(
        &self,
        bindings: &mut Vec<StoredEmbyMigrationUserBinding>,
        database_write_ms: &mut u128,
    ) -> Result<(), EmbyMigrationServiceError> {
        if bindings.is_empty() {
            return Ok(());
        }
        let write_started = Instant::now();
        self.database
            .upsert_emby_migration_user_bindings_batch(bindings)
            .await?;
        *database_write_ms += write_started.elapsed().as_millis();
        bindings.clear();
        Ok(())
    }

    pub(super) async fn load_library_identities(
        &self,
    ) -> Result<Vec<MigrationLuxLibraryIdentity>, EmbyMigrationServiceError> {
        Ok(self
            .database
            .list_enabled_library_identities()
            .await?
            .into_iter()
            .map(|library| MigrationLuxLibraryIdentity {
                id: library.id,
                name: library.name,
                root_paths: library.root_paths,
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resolve_missing_series_context(
        &self,
        source: &EmbyMigrationSource,
        user_id: &str,
        state_items: &[MigrationItem],
        supports_item_id_lookup: bool,
        target_library_filter: Option<&[String]>,
        emby_to_lux_series_ids: &mut HashMap<String, String>,
        unresolved_emby_series_ids: &mut HashSet<String>,
        cache: &mut MigrationMediaIdentityCache,
        cache_hits: &mut u64,
        source_rpc_calls: &mut u64,
        source_rate_limited_rpc_calls: &mut u64,
        source_read_ms: &mut u128,
        candidate_query_ms: &mut u128,
    ) -> Result<(), EmbyMigrationServiceError> {
        let mut missing_series_ids = Vec::new();
        let mut seen_missing = HashSet::new();
        let mut fallback_series_names = HashMap::<String, String>::new();

        for item in state_items {
            if !matches!(item.item_type.as_str(), "Season" | "Episode") {
                continue;
            }
            let Some(emby_series_id) = item
                .series_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            if emby_to_lux_series_ids.contains_key(emby_series_id)
                || unresolved_emby_series_ids.contains(emby_series_id)
            {
                continue;
            }
            if seen_missing.insert(emby_series_id.to_owned()) {
                missing_series_ids.push(emby_series_id.to_owned());
            }
            if let Some(series_name) = item
                .series_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                fallback_series_names
                    .entry(emby_series_id.to_owned())
                    .or_insert_with(|| series_name.to_owned());
            }
        }
        if missing_series_ids.is_empty() {
            return Ok(());
        }

        // Reuse Series items that are already present in the current page before issuing RPCs.
        let mut series_items = Vec::new();
        let mut covered_series_ids = HashSet::new();
        for item in state_items {
            if item.item_type == "Series" && seen_missing.contains(&item.id) {
                covered_series_ids.insert(item.id.clone());
                series_items.push(item.clone());
            }
        }

        let rpc_lookup_ids = missing_series_ids
            .iter()
            .filter(|series_id| !covered_series_ids.contains(*series_id))
            .cloned()
            .collect::<Vec<_>>();
        if supports_item_id_lookup && !rpc_lookup_ids.is_empty() {
            for chunk in rpc_lookup_ids.chunks(MAX_LOOKUP_ITEM_IDS) {
                let read_started = Instant::now();
                match retry_rate_limited_source_call(|| {
                    self.plugin.list_items_by_ids(source, user_id, chunk)
                })
                .await
                {
                    Ok(result) => {
                        *source_rpc_calls += result.attempts;
                        *source_rate_limited_rpc_calls += result.rate_limited_responses;
                        *source_read_ms += read_started.elapsed().as_millis();
                        for fetched in result.value.items {
                            if fetched.item_type == "Series"
                                && covered_series_ids.insert(fetched.id.clone())
                            {
                                series_items.push(fetched);
                            }
                        }
                    }
                    Err(error) => {
                        *source_rpc_calls += error.attempts;
                        *source_rate_limited_rpc_calls += error.rate_limited_responses;
                        *source_read_ms += read_started.elapsed().as_millis();
                        tracing::warn!(
                            user_id,
                            error = %error.error,
                            "Emby parent series lookup failed; falling back to series name matching"
                        );
                        break;
                    }
                }
            }
        }

        // Any missing series still without full metadata can fall back to unique title matching
        // using `SeriesName` provided on the Season/Episode item.
        for emby_series_id in &missing_series_ids {
            if covered_series_ids.contains(emby_series_id) {
                continue;
            }
            if let Some(series_name) = fallback_series_names.get(emby_series_id) {
                series_items.push(MigrationItem {
                    id: emby_series_id.clone(),
                    name: series_name.clone(),
                    item_type: "Series".to_owned(),
                    production_year: None,
                    provider_ids: BTreeMap::new(),
                    parent_id: None,
                    series_id: None,
                    season_id: None,
                    index_number: None,
                    parent_index_number: None,
                    series_name: None,
                    user_data: None,
                });
            }
        }

        if !series_items.is_empty() {
            let candidate_started = Instant::now();
            let lookups = migration_media_identity_lookups(&series_items);
            let indexes = self
                .load_media_identity_index_with_lookups(
                    &series_items,
                    &lookups,
                    None,
                    target_library_filter,
                    cache,
                    cache_hits,
                )
                .await?;
            *candidate_query_ms += candidate_started.elapsed().as_millis();

            for series_item in &series_items {
                let primary = match_item(series_item, &indexes.selected);
                let matched_id = if let Some(id) = primary.lux_item_id {
                    Some(id)
                } else if primary.status == "UNMATCHED"
                    && let Some(fallback_index) = indexes.excluded_fallback.as_ref()
                {
                    match_item(series_item, fallback_index).lux_item_id
                } else {
                    None
                };
                if let Some(lux_series_id) = matched_id {
                    emby_to_lux_series_ids.insert(series_item.id.clone(), lux_series_id);
                }
            }
        }

        for emby_series_id in missing_series_ids {
            if !emby_to_lux_series_ids.contains_key(&emby_series_id) {
                unresolved_emby_series_ids.insert(emby_series_id);
            }
        }
        Ok(())
    }

    pub(super) async fn load_media_identity_index_with_lookups(
        &self,
        items: &[MigrationItem],
        lookups: &[MigrationMediaIdentityLookup],
        emby_to_lux_series_ids: Option<&HashMap<String, String>>,
        target_library_filter: Option<&[String]>,
        cache: &mut MigrationMediaIdentityCache,
        cache_hits: &mut u64,
    ) -> Result<MigrationPageIdentityIndexes, EmbyMigrationServiceError> {
        let filter_key = target_library_filter.map(ToOwned::to_owned);
        let mut selected_identities = Vec::new();
        let mut seen_selected_ids = HashSet::new();
        let mut missing_lookups = Vec::new();

        for lookup in lookups {
            let item_key = MigrationMediaItemCacheKey {
                lookup: lookup.clone(),
                target_library_ids: filter_key.clone(),
            };
            if let Some(cached) = cache.get_item(&item_key) {
                *cache_hits += 1;
                for identity in cached {
                    if seen_selected_ids.insert(identity.id.clone()) {
                        selected_identities.push(identity.clone());
                    }
                }
            } else {
                missing_lookups.push(lookup.clone());
            }
        }

        if !missing_lookups.is_empty() {
            let fetched = self
                .database
                .list_migration_media_identity_candidates_filtered(
                    &missing_lookups,
                    target_library_filter,
                )
                .await?;
            let fetched_index = MigrationMediaIdentityIndex::new(fetched.clone());
            for lookup in &missing_lookups {
                let mut matched_for_lookup = Vec::new();
                let mut seen_for_lookup = HashSet::new();
                for (provider, provider_id) in &lookup.provider_ids {
                    let normalized = provider_id.trim().to_ascii_lowercase();
                    if let Some(indices) = fetched_index.by_provider.get(&(
                        lookup.item_type.clone(),
                        provider.trim().to_ascii_lowercase(),
                        normalized,
                    )) {
                        for idx in indices {
                            if seen_for_lookup.insert(*idx) {
                                matched_for_lookup.push(fetched_index.identities[*idx].clone());
                            }
                        }
                    }
                }
                if let Some(series_id) = lookup.series_id.as_deref() {
                    if lookup.item_type == "EPISODE"
                        && let (Some(season_number), Some(episode_number)) =
                            (lookup.season_number, lookup.episode_number)
                        && let Some(indices) = fetched_index.by_series_episode.get(&(
                            series_id.to_owned(),
                            season_number,
                            episode_number,
                        ))
                    {
                        for idx in indices {
                            if seen_for_lookup.insert(*idx) {
                                matched_for_lookup.push(fetched_index.identities[*idx].clone());
                            }
                        }
                    } else if lookup.item_type == "SEASON"
                        && let Some(season_number) = lookup.season_number
                        && let Some(indices) = fetched_index
                            .by_series_season
                            .get(&(series_id.to_owned(), season_number))
                    {
                        for idx in indices {
                            if seen_for_lookup.insert(*idx) {
                                matched_for_lookup.push(fetched_index.identities[*idx].clone());
                            }
                        }
                    }
                }
                let normalized_title = normalize_title(&lookup.title);
                if !normalized_title.is_empty()
                    && let Some(indices) = fetched_index
                        .by_title
                        .get(&(lookup.item_type.clone(), normalized_title))
                {
                    for idx in indices {
                        if seen_for_lookup.insert(*idx) {
                            matched_for_lookup.push(fetched_index.identities[*idx].clone());
                        }
                    }
                }
                cache.insert_item(
                    MigrationMediaItemCacheKey {
                        lookup: lookup.clone(),
                        target_library_ids: filter_key.clone(),
                    },
                    matched_for_lookup,
                );
            }
            for identity in fetched {
                if seen_selected_ids.insert(identity.id.clone()) {
                    selected_identities.push(identity);
                }
            }
        }

        let selected = MigrationMediaIdentityIndex::new(selected_identities);
        // Keep the explicit TARGET_LIBRARY_EXCLUDED report isolated in its own
        // index so candidates from excluded libraries can never pollute unique
        // matches inside the selected whitelist.
        let excluded_fallback = if target_library_filter.is_some() {
            let fallback_items = items
                .iter()
                .filter(|item| {
                    needs_unfiltered_library_fallback(item, &selected, emby_to_lux_series_ids)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !fallback_items.is_empty() {
                let fallback_lookups = migration_media_identity_lookups_with_series_context(
                    &fallback_items,
                    emby_to_lux_series_ids,
                );
                let fallback_identities = self
                    .database
                    .list_migration_media_identity_candidates(&fallback_lookups)
                    .await?;
                if fallback_identities.is_empty() {
                    None
                } else {
                    Some(MigrationMediaIdentityIndex::new(fallback_identities))
                }
            } else {
                None
            }
        } else {
            None
        };

        Ok(MigrationPageIdentityIndexes {
            selected,
            excluded_fallback,
        })
    }

    pub(super) async fn load_media_identity_index_cached(
        &self,
        items: &[MigrationItem],
        emby_to_lux_series_ids: Option<&HashMap<String, String>>,
        target_library_filter: Option<&[String]>,
        cache: &mut MigrationMediaIdentityCache,
        cache_hits: &mut u64,
    ) -> Result<MigrationPageIdentityIndexes, EmbyMigrationServiceError> {
        let lookups =
            migration_media_identity_lookups_with_series_context(items, emby_to_lux_series_ids);
        self.load_media_identity_index_with_lookups(
            items,
            &lookups,
            emby_to_lux_series_ids,
            target_library_filter,
            cache,
            cache_hits,
        )
        .await
    }

    pub(super) fn prefetch_migration_page(
        &self,
        source: &EmbyMigrationSource,
        user_id: &str,
        start_index: u32,
        kind: MigrationPageKind,
        source_filter: MigrationSourceFilter<'_>,
    ) -> MigrationPagePrefetch {
        let service = self.clone();
        let source = source.clone();
        let user_id = user_id.to_owned();
        let library_ids = source_filter.library_ids.map(ToOwned::to_owned);
        let state_fields = source_filter.state_fields.map(ToOwned::to_owned);
        let enabled = source_filter.enabled;
        MigrationPagePrefetch::new(tokio::spawn(async move {
            service
                .recover_migration_page(
                    &source,
                    &user_id,
                    start_index,
                    500,
                    kind,
                    MigrationSourceFilter {
                        library_ids: library_ids.as_deref(),
                        enabled,
                        state_fields: state_fields.as_deref(),
                    },
                )
                .await
        }))
    }

    pub(super) async fn recover_migration_page(
        &self,
        source: &EmbyMigrationSource,
        user_id: &str,
        start_index: u32,
        limit: u32,
        kind: MigrationPageKind,
        source_filter: MigrationSourceFilter<'_>,
    ) -> Result<RecoveredMigrationPage, EmbyMigrationServiceError> {
        let read_started = Instant::now();
        let mut pending_ranges = vec![(start_index, limit)];
        let mut pages = Vec::new();
        let mut invalid_items = Vec::new();
        let mut source_rpc_calls = 0_u64;
        let mut source_rate_limited_rpc_calls = 0_u64;

        while let Some((range_start, range_limit)) = pending_ranges.pop() {
            if source_rpc_calls >= MAX_MIGRATION_PAGE_RECOVERY_RPCS {
                invalid_items.push(InvalidMigrationItem {
                    user_id: user_id.to_owned(),
                    start_index: range_start,
                    range_limit,
                    kind,
                });
                invalid_items.extend(pending_ranges.drain(..).map(|(start_index, range_limit)| {
                    InvalidMigrationItem {
                        user_id: user_id.to_owned(),
                        start_index,
                        range_limit,
                        kind,
                    }
                }));
                break;
            }
            let remaining_rpc_budget = MAX_MIGRATION_PAGE_RECOVERY_RPCS
                .saturating_sub(source_rpc_calls)
                .saturating_sub(1);
            let max_retries =
                remaining_rpc_budget.min(u64::from(MAX_SOURCE_RATE_LIMIT_RETRIES)) as u32;
            let mut operation = || async {
                match kind {
                    MigrationPageKind::UserState(state_filter) => {
                        self.plugin
                            .user_state_filtered(
                                source,
                                user_id,
                                range_start,
                                range_limit,
                                state_filter,
                                source_filter,
                            )
                            .await
                    }
                    MigrationPageKind::PersonFavorites => {
                        self.plugin
                            .person_favorites_filtered(
                                source,
                                user_id,
                                range_start,
                                range_limit,
                                source_filter,
                            )
                            .await
                    }
                }
            };
            let result =
                retry_rate_limited_source_call_with_limit(&mut operation, max_retries).await;
            match result {
                Ok(result) => {
                    source_rpc_calls += result.attempts;
                    source_rate_limited_rpc_calls += result.rate_limited_responses;
                    pages.push((range_start, result.value));
                }
                Err(result) if is_invalid_migration_response(&result.error) && range_limit > 1 => {
                    source_rpc_calls += result.attempts;
                    source_rate_limited_rpc_calls += result.rate_limited_responses;
                    if let Some(((left_start, left_limit), (right_start, right_limit))) =
                        split_migration_page_range(range_start, range_limit)
                    {
                        pending_ranges.push((right_start, right_limit));
                        pending_ranges.push((left_start, left_limit));
                    }
                }
                Err(result) if is_invalid_migration_response(&result.error) => {
                    source_rpc_calls += result.attempts;
                    source_rate_limited_rpc_calls += result.rate_limited_responses;
                    invalid_items.push(InvalidMigrationItem {
                        user_id: user_id.to_owned(),
                        start_index: range_start,
                        range_limit,
                        kind,
                    });
                    pages.push((range_start, empty_migration_page(range_start)));
                }
                Err(result) => {
                    tracing::warn!(
                        user_id,
                        start_index = range_start,
                        source_rpc_attempts = result.attempts,
                        source_rate_limited_rpc_calls = result.rate_limited_responses,
                        "Emby migration page failed after bounded retries"
                    );
                    return Err(result.error.into());
                }
            }
        }

        let mut recovered =
            assemble_recovered_migration_page(start_index, limit, pages, invalid_items);
        recovered.source_rpc_calls = source_rpc_calls;
        recovered.source_rate_limited_rpc_calls = source_rate_limited_rpc_calls;
        recovered.source_read_ms = read_started.elapsed().as_millis();
        Ok(recovered)
    }

    pub(super) fn match_person(
        &self,
        person: &MigrationItem,
        index: &MigrationPersonIdentityIndex,
    ) -> PersonMatchOutcome {
        let mut provider_matches = Vec::<(String, bool)>::new();
        for (source_key, source_value) in &person.provider_ids {
            let provider = normalize_person_provider(source_key);
            let normalized_value = source_value.trim().to_ascii_lowercase();
            if normalized_value.is_empty() {
                continue;
            }
            if let Some(targets) = index.by_provider.get(&(provider.clone(), normalized_value)) {
                for target in targets {
                    provider_matches.push((target.clone(), provider.eq_ignore_ascii_case("tmdb")));
                }
            }
        }
        provider_matches.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        provider_matches.dedup_by(|left, right| {
            if left.0 == right.0 {
                left.1 |= right.1;
                true
            } else {
                false
            }
        });
        if provider_matches.len() == 1 {
            let (lux_person_id, is_tmdb) = provider_matches[0].clone();
            return PersonMatchOutcome {
                lux_person_id: Some(lux_person_id),
                method: if is_tmdb { "TMDB_ID" } else { "PROVIDER_ID" },
                confidence: Some(100),
                status: "MATCHED",
            };
        }
        if provider_matches.len() > 1 {
            return PersonMatchOutcome {
                lux_person_id: None,
                method: "CONFLICT",
                confidence: None,
                status: "CONFLICT",
            };
        }

        let normalized_name = normalize_person_name(&person.name);
        if normalized_name.is_empty() {
            return PersonMatchOutcome::unmatched();
        }
        let Some(matches) = index.by_name.get(&normalized_name) else {
            return PersonMatchOutcome::unmatched();
        };
        if matches.len() == 1 {
            return PersonMatchOutcome {
                lux_person_id: Some(matches[0].clone()),
                method: "NAME",
                confidence: Some(90),
                status: "MATCHED",
            };
        }
        if matches.len() > 1 {
            return PersonMatchOutcome {
                lux_person_id: None,
                method: "CONFLICT",
                confidence: None,
                status: "CONFLICT",
            };
        }
        PersonMatchOutcome::unmatched()
    }

    pub(super) async fn is_cancelled(
        &self,
        job_id: &str,
    ) -> Result<bool, EmbyMigrationServiceError> {
        if self.cancellations.is_cancelled(job_id) {
            return Ok(true);
        }
        Ok(self
            .database
            .emby_migration_cancel_requested(job_id)
            .await?)
    }

    pub(super) async fn cancelled(
        &self,
        job_id: &str,
        phase: &str,
    ) -> Result<(), EmbyMigrationServiceError> {
        if let Ok(Some(job)) = self.database.find_emby_migration_job(job_id).await
            && job.dry_run
        {
            let secret_path = self.config_dir.join("plugin-secrets").join(&job.secret_ref);
            let _ = fs::remove_file(secret_path).await;
        }
        self.database
            .update_emby_migration_job_status(job_id, "CANCELLED", phase, None)
            .await?;
        Ok(())
    }

    pub(super) async fn fail_job(
        &self,
        job_id: &str,
        phase: &str,
        error: &str,
    ) -> Result<(), EmbyMigrationServiceError> {
        self.database
            .update_emby_migration_job_status(job_id, "FAILED", phase, Some(error))
            .await?;
        Ok(())
    }
}

pub(super) fn needs_unfiltered_library_fallback(
    item: &MigrationItem,
    selected_index: &MigrationMediaIdentityIndex,
    emby_to_lux_series_ids: Option<&HashMap<String, String>>,
) -> bool {
    // A conflict is already a definitive result. Re-reading excluded
    // libraries cannot make it safe to guess a single target and only adds
    // another full candidate query for the same lookup.
    match_item_with_series_context(item, selected_index, emby_to_lux_series_ids).status
        == "UNMATCHED"
}
