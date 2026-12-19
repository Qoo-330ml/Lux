use std::collections::{HashMap, HashSet};

use super::*;

impl Database {
    /// Commits all writes produced for one source page atomically.
    ///
    /// A page is deliberately bounded by the service (currently 500 source
    /// records), so a single multi-row statement stays below SQLite's
    /// parameter limit while avoiding one transaction/commit per item.
    pub(crate) async fn commit_emby_migration_item_page(
        &self,
        page: EmbyMigrationItemPageBatch<'_>,
    ) -> Result<(), StorageError> {
        let EmbyMigrationItemPageBatch {
            job_id,
            merge_policy,
            state_fields,
            item_matches,
            states,
            import_records,
            handled_items,
            progress,
        } = page;
        let mut transaction = self.begin_metadata_write_transaction().await?;

        if !item_matches.is_empty() {
            for item_matches in item_matches.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO emby_migration_item_matches (
                     job_id, emby_item_id, emby_item_type, lux_item_id, match_method,
                     confidence, status, detail_json
                 ) VALUES ",
                );
                for index in 0..item_matches.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(" (?, ?, ?, ?, ?, ?, ?, ?)");
                }
                let lux_item_id_changed = sql_is_distinct(
                    "emby_migration_item_matches.lux_item_id",
                    "excluded.lux_item_id",
                );
                let confidence_changed = sql_is_distinct(
                    "emby_migration_item_matches.confidence",
                    "excluded.confidence",
                );
                sql.push_str(&format!(
                    " ON CONFLICT(job_id, emby_item_id) DO UPDATE SET
                     emby_item_type = excluded.emby_item_type,
                     lux_item_id = excluded.lux_item_id,
                     match_method = excluded.match_method,
                     confidence = excluded.confidence,
                     status = excluded.status,
                     detail_json = excluded.detail_json,
                     updated_at = unixepoch()
                 WHERE emby_migration_item_matches.emby_item_type <> excluded.emby_item_type
                    OR {lux_item_id_changed}
                    OR emby_migration_item_matches.match_method <> excluded.match_method
                    OR {confidence_changed}
                    OR emby_migration_item_matches.status <> excluded.status
                    OR emby_migration_item_matches.detail_json <> excluded.detail_json"
                ));
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for item_match in item_matches {
                    query = query
                        .bind(job_id)
                        .bind(&item_match.emby_item_id)
                        .bind(&item_match.emby_item_type)
                        .bind(&item_match.lux_item_id)
                        .bind(&item_match.match_method)
                        .bind(item_match.confidence)
                        .bind(&item_match.status)
                        .bind(&item_match.detail_json);
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }

        let states =
            deduplicate_emby_migration_user_item_states(states, merge_policy, state_fields);
        if !states.is_empty() {
            for states in states.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let (mut position_ticks, mut is_played, mut is_favorite, mut play_count, mut last_played_at) =
                    match merge_policy {
                    "OVERWRITE" => (
                        "excluded.position_ticks",
                        "excluded.is_played",
                        "excluded.is_favorite",
                        "excluded.play_count",
                        "excluded.last_played_at",
                    ),
                    "SKIP" => (
                        "user_item_state.position_ticks",
                        "user_item_state.is_played",
                        "user_item_state.is_favorite",
                        "user_item_state.play_count",
                        "user_item_state.last_played_at",
                    ),
                    _ => (
                        "CASE
                            WHEN excluded.last_played_at IS NOT NULL
                             AND user_item_state.last_played_at IS NULL
                                THEN excluded.position_ticks
                            WHEN excluded.last_played_at IS NOT NULL
                             AND user_item_state.last_played_at IS NOT NULL
                             AND excluded.last_played_at > user_item_state.last_played_at
                                THEN excluded.position_ticks
                            WHEN (excluded.last_played_at = user_item_state.last_played_at
                               OR (excluded.last_played_at IS NULL
                               AND user_item_state.last_played_at IS NULL))
                                THEN CASE WHEN excluded.position_ticks > user_item_state.position_ticks
                                          THEN excluded.position_ticks
                                          ELSE user_item_state.position_ticks END
                            ELSE user_item_state.position_ticks
                         END",
                        "CASE WHEN user_item_state.is_played = 1 OR excluded.is_played = 1
                              THEN 1 ELSE 0 END",
                        "CASE WHEN user_item_state.is_favorite = 1 OR excluded.is_favorite = 1
                              THEN 1 ELSE 0 END",
                        "CASE WHEN excluded.play_count > user_item_state.play_count
                              THEN excluded.play_count ELSE user_item_state.play_count END",
                        "CASE
                            WHEN user_item_state.last_played_at IS NULL
                                THEN excluded.last_played_at
                            WHEN excluded.last_played_at IS NULL
                                THEN user_item_state.last_played_at
                            WHEN excluded.last_played_at > user_item_state.last_played_at
                                THEN excluded.last_played_at
                            ELSE user_item_state.last_played_at
                         END",
                    ),
                };
                if state_fields.position_ticks
                    && !state_fields.last_played_at
                    && merge_policy == "MERGE"
                {
                    position_ticks =
                        "CASE WHEN excluded.position_ticks > user_item_state.position_ticks
                                          THEN excluded.position_ticks
                                          ELSE user_item_state.position_ticks END";
                }
                if !state_fields.position_ticks {
                    position_ticks = "user_item_state.position_ticks";
                }
                if !state_fields.is_played {
                    is_played = "user_item_state.is_played";
                }
                if !state_fields.is_favorite {
                    is_favorite = "user_item_state.is_favorite";
                }
                if !state_fields.play_count {
                    play_count = "user_item_state.play_count";
                }
                if !state_fields.last_played_at {
                    last_played_at = "user_item_state.last_played_at";
                }
                let last_played_changed =
                    sql_is_distinct(last_played_at, "user_item_state.last_played_at");
                let mut changed_fields = Vec::with_capacity(5);
                if state_fields.position_ticks {
                    changed_fields.push(format!(
                        "{position_ticks} != user_item_state.position_ticks"
                    ));
                }
                if state_fields.is_played {
                    changed_fields.push(format!("{is_played} != user_item_state.is_played"));
                }
                if state_fields.is_favorite {
                    changed_fields.push(format!("{is_favorite} != user_item_state.is_favorite"));
                }
                if state_fields.play_count {
                    changed_fields.push(format!("{play_count} != user_item_state.play_count"));
                }
                if state_fields.last_played_at {
                    changed_fields.push(last_played_changed.clone());
                }
                if changed_fields.is_empty() {
                    continue;
                }
                let mut columns = vec!["user_id", "item_id"];
                if state_fields.position_ticks {
                    columns.push("position_ticks");
                }
                if state_fields.is_played {
                    columns.push("is_played");
                }
                if state_fields.is_favorite {
                    columns.push("is_favorite");
                }
                if state_fields.play_count {
                    columns.push("play_count");
                }
                if state_fields.last_played_at {
                    columns.push("last_played_at");
                }
                let values = sql_placeholders(columns.len());
                let mut sql = format!(
                    "INSERT INTO user_item_state ({}) VALUES ",
                    columns.join(", ")
                );
                for index in 0..states.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(&format!(" ({values})"));
                }
                let changed = changed_fields.join("\n                           OR ");
                sql.push_str(&format!(
                    " ON CONFLICT(user_id, item_id) DO UPDATE SET
                     position_ticks = {position_ticks},
                     is_played = {is_played},
                     is_favorite = {is_favorite},
                     play_count = {play_count},
                     last_played_at = {last_played_at},
                     version = user_item_state.version + CASE
                         WHEN {changed}
                         THEN 1 ELSE 0 END"
                ));
                sql.push_str(&format!(" WHERE {changed}"));
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for state in states {
                    query = query.bind(&state.user_id).bind(&state.item_id);
                    if state_fields.position_ticks {
                        query = query.bind(state.position_ticks);
                    }
                    if state_fields.is_played {
                        query = query.bind(if state.is_played { 1_i64 } else { 0_i64 });
                    }
                    if state_fields.is_favorite {
                        query = query.bind(if state.is_favorite { 1_i64 } else { 0_i64 });
                    }
                    if state_fields.play_count {
                        query = query.bind(state.play_count);
                    }
                    if state_fields.last_played_at {
                        query = query.bind(state.last_played_at);
                    }
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }

        if !import_records.is_empty() {
            for import_records in import_records.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO emby_migration_import_records (
                     job_id, emby_user_id, emby_item_id, lux_user_id, lux_item_id,
                     state_hash, status, error
                 ) VALUES ",
                );
                for index in 0..import_records.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(" (?, ?, ?, ?, ?, ?, ?, ?)");
                }
                let error_changed =
                    sql_is_distinct("emby_migration_import_records.error", "excluded.error");
                sql.push_str(&format!(
                    " ON CONFLICT(job_id, emby_user_id, emby_item_id) DO UPDATE SET
                     lux_user_id = excluded.lux_user_id,
                     lux_item_id = excluded.lux_item_id,
                     state_hash = excluded.state_hash,
                     status = excluded.status,
                     error = excluded.error,
                     imported_at = unixepoch()
                 WHERE emby_migration_import_records.lux_user_id <> excluded.lux_user_id
                    OR emby_migration_import_records.lux_item_id <> excluded.lux_item_id
                    OR emby_migration_import_records.state_hash <> excluded.state_hash
                    OR emby_migration_import_records.status <> excluded.status
                    OR {error_changed}"
                ));
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for record in import_records {
                    query = query
                        .bind(job_id)
                        .bind(&record.emby_user_id)
                        .bind(&record.emby_item_id)
                        .bind(&record.lux_user_id)
                        .bind(&record.lux_item_id)
                        .bind(&record.state_hash)
                        .bind(&record.status)
                        .bind(&record.error);
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }

        if !handled_items.is_empty() {
            for handled_items in handled_items.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO emby_migration_handled_items (
                     job_id, emby_user_id, emby_item_id
                 ) VALUES ",
                );
                for index in 0..handled_items.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(" (?, ?, ?)");
                }
                sql.push_str(" ON CONFLICT(job_id, emby_user_id, emby_item_id) DO NOTHING");
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for handled_item in handled_items {
                    query = query
                        .bind(job_id)
                        .bind(&handled_item.emby_user_id)
                        .bind(&handled_item.emby_item_id);
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }

        let result = self
            .query(
                "UPDATE emby_migration_jobs
                 SET cursor_json = ?, processed_count = ?, total_count = ?, matched_count = ?,
                     skipped_count = ?, failed_count = ?, updated_at = unixepoch()
                 WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
            )
            .bind(progress.cursor_json)
            .bind(progress.processed_count)
            .bind(progress.total_count)
            .bind(progress.matched_count)
            .bind(progress.skipped_count)
            .bind(progress.failed_count)
            .bind(progress.id)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
        if result.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "Emby migration job progress could not be updated".to_owned(),
            ));
        }
        transaction.commit().await.map_err(storage_error)
    }

    pub(crate) async fn commit_emby_migration_person_page(
        &self,
        job_id: &str,
        favorites: &[EmbyMigrationPersonFavoriteBatch],
        states: &[EmbyMigrationPersonFavoriteStateBatch],
        progress: &EmbyMigrationJobProgress<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        if !favorites.is_empty() {
            for favorites in favorites.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO emby_migration_person_favorites (
                     job_id, emby_user_id, emby_person_id, emby_person_name,
                     lux_user_id, lux_person_id, provider_ids_json, match_method,
                     confidence, status, state_hash, detail_json, error
                 ) VALUES ",
                );
                for index in 0..favorites.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(" (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
                }
                let lux_user_id_changed = sql_is_distinct(
                    "emby_migration_person_favorites.lux_user_id",
                    "excluded.lux_user_id",
                );
                let lux_person_id_changed = sql_is_distinct(
                    "emby_migration_person_favorites.lux_person_id",
                    "excluded.lux_person_id",
                );
                let confidence_changed = sql_is_distinct(
                    "emby_migration_person_favorites.confidence",
                    "excluded.confidence",
                );
                let error_changed =
                    sql_is_distinct("emby_migration_person_favorites.error", "excluded.error");
                sql.push_str(&format!(
                " ON CONFLICT(job_id, emby_user_id, emby_person_id) DO UPDATE SET
                     emby_person_name = excluded.emby_person_name,
                     lux_user_id = excluded.lux_user_id,
                     lux_person_id = excluded.lux_person_id,
                     provider_ids_json = excluded.provider_ids_json,
                     match_method = excluded.match_method,
                     confidence = excluded.confidence,
                     status = excluded.status,
                     state_hash = excluded.state_hash,
                     detail_json = excluded.detail_json,
                     error = excluded.error,
                     updated_at = unixepoch()
                 WHERE emby_migration_person_favorites.emby_person_name <> excluded.emby_person_name
                    OR {lux_user_id_changed}
                    OR {lux_person_id_changed}
                    OR emby_migration_person_favorites.provider_ids_json <> excluded.provider_ids_json
                    OR emby_migration_person_favorites.match_method <> excluded.match_method
                    OR {confidence_changed}
                    OR emby_migration_person_favorites.status <> excluded.status
                    OR emby_migration_person_favorites.state_hash <> excluded.state_hash
                    OR emby_migration_person_favorites.detail_json <> excluded.detail_json
                    OR {error_changed}"
                ));
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for favorite in favorites {
                    query = query
                        .bind(job_id)
                        .bind(&favorite.emby_user_id)
                        .bind(&favorite.emby_person_id)
                        .bind(&favorite.emby_person_name)
                        .bind(&favorite.lux_user_id)
                        .bind(&favorite.lux_person_id)
                        .bind(&favorite.provider_ids_json)
                        .bind(&favorite.match_method)
                        .bind(favorite.confidence)
                        .bind(&favorite.status)
                        .bind(&favorite.state_hash)
                        .bind(&favorite.detail_json)
                        .bind(&favorite.error);
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }
        let states = deduplicate_emby_migration_person_favorite_states(states);
        if !states.is_empty() {
            for states in states.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
                let mut sql = String::from(
                    "INSERT INTO user_person_state (user_id, person_id, is_favorite) VALUES ",
                );
                for index in 0..states.len() {
                    if index > 0 {
                        sql.push(',');
                    }
                    sql.push_str(" (?, ?, 1)");
                }
                sql.push_str(
                    " ON CONFLICT(user_id, person_id) DO UPDATE SET
                     is_favorite = excluded.is_favorite,
                     updated_at = unixepoch()
                 WHERE user_person_state.is_favorite <> excluded.is_favorite",
                );
                let mut query = self.query(sqlx::AssertSqlSafe(sql));
                for state in states {
                    query = query.bind(&state.user_id).bind(&state.person_id);
                }
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            }
        }
        let result = self
            .query(
                "UPDATE emby_migration_jobs
                 SET cursor_json = ?, processed_count = ?, total_count = ?, matched_count = ?,
                     skipped_count = ?, failed_count = ?, updated_at = unixepoch()
                 WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
            )
            .bind(progress.cursor_json)
            .bind(progress.processed_count)
            .bind(progress.total_count)
            .bind(progress.matched_count)
            .bind(progress.skipped_count)
            .bind(progress.failed_count)
            .bind(progress.id)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
        if result.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "Emby migration job progress could not be updated".to_owned(),
            ));
        }
        transaction.commit().await.map_err(storage_error)
    }

    pub(crate) async fn list_emby_migration_import_records(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredEmbyMigrationImportRecord>, StorageError> {
        self.query_as::<EmbyMigrationImportRecordRow>(
            "SELECT job_id, emby_user_id, emby_item_id, lux_user_id, lux_item_id,
                    state_hash, status, error
             FROM emby_migration_import_records
             WHERE job_id = ?
             ORDER BY emby_user_id, emby_item_id
             LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredEmbyMigrationImportRecord::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_emby_migration_handled_item_ids(
        &self,
        job_id: &str,
        emby_user_id: &str,
        item_ids: &[String],
    ) -> Result<Vec<String>, StorageError> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(item_ids.len());
        let query = format!(
            "SELECT emby_item_id
             FROM emby_migration_handled_items
             WHERE job_id = ? AND emby_user_id = ?
               AND emby_item_id IN ({placeholders})"
        );
        let mut query = self.query_scalar::<String>(sqlx::AssertSqlSafe(query));
        query = query.bind(job_id).bind(emby_user_id);
        for item_id in item_ids {
            query = query.bind(item_id);
        }
        query.fetch_all(self.pool()).await.map_err(storage_error)
    }

    pub(crate) async fn list_emby_migration_imported_library_ids(
        &self,
        job_id: &str,
        emby_user_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT DISTINCT media_items.library_id
             FROM emby_migration_import_records
             JOIN media_items ON media_items.id = emby_migration_import_records.lux_item_id
             WHERE emby_migration_import_records.job_id = ?
               AND emby_migration_import_records.emby_user_id = ?
               AND emby_migration_import_records.status = 'IMPORTED'
               AND media_items.removed_at IS NULL
             ORDER BY media_items.library_id",
        )
        .bind(job_id)
        .bind(emby_user_id)
        .fetch_all(self.pool())
        .await
        .map_err(storage_error)
    }

    #[cfg(test)]
    pub(crate) async fn find_user_item_state_for_migration(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<StoredUserItemState>, StorageError> {
        self.query_as::<MigrationUserItemStateRow>(
            "SELECT position_ticks, is_played, is_favorite, hide_from_resume, play_count,
                    last_played_at, version
             FROM user_item_state WHERE user_id = ? AND item_id = ?",
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(self.pool())
        .await
        .map(|row| row.map(StoredUserItemState::from))
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn upsert_imported_user_item_state(
        &self,
        state: &NewImportedUserItemState<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_item_state (
                 user_id, item_id, position_ticks, is_played, is_favorite,
                 play_count, last_played_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 position_ticks = excluded.position_ticks,
                 is_played = excluded.is_played,
                 is_favorite = excluded.is_favorite,
                 play_count = excluded.play_count,
                 last_played_at = excluded.last_played_at,
                 version = user_item_state.version + CASE
                     WHEN position_ticks != excluded.position_ticks
                       OR is_played != excluded.is_played
                       OR is_favorite != excluded.is_favorite
                       OR play_count != excluded.play_count
                       OR COALESCE(last_played_at, -1) != COALESCE(excluded.last_played_at, -1)
                     THEN 1 ELSE 0 END",
        )
        .bind(state.user_id)
        .bind(state.item_id)
        .bind(state.position_ticks)
        .bind(if state.is_played { 1_i64 } else { 0_i64 })
        .bind(if state.is_favorite { 1_i64 } else { 0_i64 })
        .bind(state.play_count)
        .bind(state.last_played_at)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage_error)
    }

    #[cfg(test)]
    pub(crate) async fn merge_imported_user_item_state(
        &self,
        state: &NewImportedUserItemState<'_>,
        merge_policy: &str,
    ) -> Result<(), StorageError> {
        let (position_ticks, is_played, is_favorite, play_count, last_played_at) =
            match merge_policy {
                "OVERWRITE" => (
                    "excluded.position_ticks",
                    "excluded.is_played",
                    "excluded.is_favorite",
                    "excluded.play_count",
                    "excluded.last_played_at",
                ),
                "SKIP" => (
                    "user_item_state.position_ticks",
                    "user_item_state.is_played",
                    "user_item_state.is_favorite",
                    "user_item_state.play_count",
                    "user_item_state.last_played_at",
                ),
                _ => (
                    "CASE
                        WHEN excluded.last_played_at IS NOT NULL
                         AND user_item_state.last_played_at IS NULL
                            THEN excluded.position_ticks
                        WHEN excluded.last_played_at IS NOT NULL
                         AND user_item_state.last_played_at IS NOT NULL
                         AND excluded.last_played_at > user_item_state.last_played_at
                            THEN excluded.position_ticks
                        WHEN (excluded.last_played_at = user_item_state.last_played_at
                           OR (excluded.last_played_at IS NULL
                           AND user_item_state.last_played_at IS NULL))
                            THEN CASE WHEN excluded.position_ticks > user_item_state.position_ticks
                                      THEN excluded.position_ticks
                                      ELSE user_item_state.position_ticks END
                        ELSE user_item_state.position_ticks
                     END",
                    "CASE WHEN user_item_state.is_played = 1 OR excluded.is_played = 1
                          THEN 1 ELSE 0 END",
                    "CASE WHEN user_item_state.is_favorite = 1 OR excluded.is_favorite = 1
                          THEN 1 ELSE 0 END",
                    "CASE WHEN excluded.play_count > user_item_state.play_count
                          THEN excluded.play_count ELSE user_item_state.play_count END",
                    "CASE
                        WHEN user_item_state.last_played_at IS NULL
                            THEN excluded.last_played_at
                        WHEN excluded.last_played_at IS NULL
                            THEN user_item_state.last_played_at
                        WHEN excluded.last_played_at > user_item_state.last_played_at
                            THEN excluded.last_played_at
                        ELSE user_item_state.last_played_at
                     END",
                ),
            };
        let last_played_changed = sql_is_distinct(last_played_at, "user_item_state.last_played_at");
        let query = format!(
            "INSERT INTO user_item_state (
                 user_id, item_id, position_ticks, is_played, is_favorite,
                 play_count, last_played_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
                 position_ticks = {position_ticks},
                 is_played = {is_played},
                 is_favorite = {is_favorite},
                 play_count = {play_count},
                 last_played_at = {last_played_at},
                 version = user_item_state.version + CASE
                     WHEN {position_ticks} != user_item_state.position_ticks
                       OR {is_played} != user_item_state.is_played
                       OR {is_favorite} != user_item_state.is_favorite
                       OR {play_count} != user_item_state.play_count
                       OR {last_played_changed}
                     THEN 1 ELSE 0 END",
        );
        self.query(sqlx::AssertSqlSafe(query))
            .bind(state.user_id)
            .bind(state.item_id)
            .bind(state.position_ticks)
            .bind(if state.is_played { 1_i64 } else { 0_i64 })
            .bind(if state.is_favorite { 1_i64 } else { 0_i64 })
            .bind(state.play_count)
            .bind(state.last_played_at)
            .execute(self.pool())
            .await
            .map(|_| ())
            .map_err(storage_error)
    }

    #[cfg(test)]
    pub(crate) async fn insert_playback_history_event(
        &self,
        event: &StoredPlaybackHistoryEvent,
    ) -> Result<bool, StorageError> {
        self.query(
            "INSERT INTO playback_history_events (
                 id, user_id, item_id, event_type, position_ticks, duration_ticks,
                 occurred_at, source, source_event_key
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(source, source_event_key) DO NOTHING",
        )
        .bind(&event.id)
        .bind(&event.user_id)
        .bind(&event.item_id)
        .bind(&event.event_type)
        .bind(event.position_ticks)
        .bind(event.duration_ticks)
        .bind(event.occurred_at)
        .bind(&event.source)
        .bind(&event.source_event_key)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn list_playback_history_events(
        &self,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredPlaybackHistoryEvent>, StorageError> {
        self.query_as::<PlaybackHistoryEventRow>(
            "SELECT id, user_id, item_id, event_type, position_ticks, duration_ticks,
                    occurred_at, source, source_event_key
             FROM playback_history_events
             WHERE user_id = ?
             ORDER BY occurred_at DESC, id DESC
             LIMIT ? OFFSET ?",
        )
        .bind(user_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredPlaybackHistoryEvent::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_emby_migration_jobs(&self) -> Result<i64, StorageError> {
        self.query_scalar("SELECT COUNT(*) FROM emby_migration_jobs")
            .fetch_one(self.pool())
            .await
            .map_err(storage_error)
    }
}

/// PostgreSQL rejects a multi-row `ON CONFLICT DO UPDATE` when two source
/// records resolve to the same Lux state key. Collapse only the target state
/// writes; source-specific reports and import records stay distinct.
pub(super) fn deduplicate_emby_migration_user_item_states(
    states: &[EmbyMigrationUserItemStateBatch],
    merge_policy: &str,
    state_fields: EmbyMigrationUserItemStateFields,
) -> Vec<EmbyMigrationUserItemStateBatch> {
    let mut deduplicated = Vec::with_capacity(states.len());
    let mut indexes = HashMap::with_capacity(states.len());
    for state in states {
        let key = (state.user_id.clone(), state.item_id.clone());
        let Some(index) = indexes.get(&key).copied() else {
            indexes.insert(key, deduplicated.len());
            deduplicated.push(state.clone());
            continue;
        };

        match merge_policy {
            "OVERWRITE" => deduplicated[index] = state.clone(),
            "SKIP" => {}
            _ => merge_duplicate_user_item_state(&mut deduplicated[index], state, state_fields),
        }
    }
    deduplicated
}

fn merge_duplicate_user_item_state(
    target: &mut EmbyMigrationUserItemStateBatch,
    incoming: &EmbyMigrationUserItemStateBatch,
    state_fields: EmbyMigrationUserItemStateFields,
) {
    if state_fields.position_ticks {
        target.position_ticks = if state_fields.last_played_at {
            match (target.last_played_at, incoming.last_played_at) {
                (None, Some(_)) => incoming.position_ticks,
                (Some(target_at), Some(incoming_at)) if incoming_at > target_at => {
                    incoming.position_ticks
                }
                (Some(target_at), Some(incoming_at)) if incoming_at == target_at => {
                    target.position_ticks.max(incoming.position_ticks)
                }
                (None, None) => target.position_ticks.max(incoming.position_ticks),
                (Some(_), None) | (Some(_), Some(_)) => target.position_ticks,
            }
        } else {
            target.position_ticks.max(incoming.position_ticks)
        };
    }
    if state_fields.is_played {
        target.is_played |= incoming.is_played;
    }
    if state_fields.is_favorite {
        target.is_favorite |= incoming.is_favorite;
    }
    if state_fields.play_count {
        target.play_count = target.play_count.max(incoming.play_count);
    }
    if state_fields.last_played_at {
        target.last_played_at = match (target.last_played_at, incoming.last_played_at) {
            (None, incoming) => incoming,
            (target, None) => target,
            (Some(target_at), Some(incoming_at)) => Some(target_at.max(incoming_at)),
        };
    }
}

pub(super) fn deduplicate_emby_migration_person_favorite_states(
    states: &[EmbyMigrationPersonFavoriteStateBatch],
) -> Vec<EmbyMigrationPersonFavoriteStateBatch> {
    let mut deduplicated = Vec::with_capacity(states.len());
    let mut seen = HashSet::with_capacity(states.len());
    for state in states {
        if seen.insert((state.user_id.clone(), state.person_id.clone())) {
            deduplicated.push(state.clone());
        }
    }
    deduplicated
}
