use super::*;
use crate::storage::{
    NewUserAccountPreferences, UserAccountPreferences, UserAccountPreferencesCasResult,
};

impl Database {
    pub(crate) async fn find_user_item_state(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<StoredUserItemState>, StorageError> {
        self.query_as::<UserItemStateRow>(
            "SELECT item_id, position_ticks, is_played, is_favorite, hide_from_resume,
                    play_count, last_played_at, version
             FROM user_item_state WHERE user_id = ? AND item_id = ?",
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(UserItemStateRow::into_state))
        .map_err(self.sqlx_err())
    }

    /// Resolves the accessible media libraries of several users in one bounded batch.
    ///
    /// Mirrors [`Self::list_accessible_library_ids`] per user but reads the whole page at once.
    /// Administrators are resolved by the caller, which knows the administrator flag.
    pub(crate) async fn list_accessible_library_ids_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, StorageError> {
        let mut accessible = user_ids
            .iter()
            .map(|user_id| (user_id.clone(), Vec::new()))
            .collect::<std::collections::HashMap<_, _>>();
        for chunk in user_ids.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT access_user.id AS user_id, media_library.id AS library_id
                 FROM users access_user
                 JOIN libraries media_library
                   ON media_library.is_enabled = 1 AND media_library.system_kind IS NULL
                 WHERE access_user.id IN ({placeholders})
                   AND media_library.deletion_state = 'ACTIVE'
                   AND (access_user.library_access_mode = 'ALL'
                        OR (access_user.library_access_mode = 'SELECTED' AND EXISTS (
                            SELECT 1 FROM user_library_access allowed_library
                            WHERE allowed_library.user_id = access_user.id
                              AND allowed_library.library_id = media_library.id
                              AND allowed_library.can_view = 1
                        )))
                 ORDER BY access_user.id, media_library.name, media_library.id"
            );
            let mut statement = self.query_as::<UserLibraryAccessRow>(sqlx::AssertSqlSafe(query));
            for user_id in chunk {
                statement = statement.bind(user_id);
            }
            for row in statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                if let Some(library_ids) = accessible.get_mut(&row.user_id) {
                    library_ids.push(row.library_id);
                }
            }
        }
        Ok(accessible)
    }

    pub(crate) async fn list_enabled_media_library_ids(&self) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM libraries
             WHERE is_enabled = 1 AND system_kind IS NULL
             ORDER BY name, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_user_person_favorite(
        &self,
        user_id: &str,
        person_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT COALESCE((
                 SELECT is_favorite
                 FROM user_person_state
                 WHERE user_id = ? AND person_id = ?
             ), 0)",
        )
        .bind(user_id)
        .bind(person_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_user_person_favorite(
        &self,
        user_id: &str,
        person_id: &str,
        favorite: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_person_state (user_id, person_id, is_favorite)
             VALUES (?, ?, ?)
             ON CONFLICT(user_id, person_id) DO UPDATE SET
                 is_favorite = excluded.is_favorite,
                 updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(person_id)
        .bind(database_flag(favorite))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn plugin_installation_status(
        &self,
        plugin_id: &str,
    ) -> Result<Option<bool>, StorageError> {
        self.query_scalar("SELECT is_enabled FROM installed_plugins WHERE plugin_id = ?")
            .bind(plugin_id)
            .fetch_optional(&self.pool)
            .await
            .map(|value: Option<i64>| value.map(|value| value != 0))
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_plugin_installation_statuses_by_ids(
        &self,
        plugin_ids: &[String],
    ) -> Result<HashMap<String, bool>, StorageError> {
        let mut statuses = HashMap::with_capacity(plugin_ids.len());
        for chunk in plugin_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT plugin_id, is_enabled
                 FROM installed_plugins
                 WHERE plugin_id IN ({placeholders})"
            );
            let mut statement =
                self.query_as::<PluginInstallationStatusRow>(sqlx::AssertSqlSafe(query));
            for plugin_id in chunk {
                statement = statement.bind(plugin_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                statuses.insert(row.plugin_id, row.is_enabled != 0);
            }
        }
        Ok(statuses)
    }

    pub(crate) async fn is_plugin_installed(&self, plugin_id: &str) -> Result<bool, StorageError> {
        self.plugin_installation_status(plugin_id)
            .await
            .map(|status| status == Some(true))
    }

    pub(crate) async fn has_plugin_installation(
        &self,
        plugin_id: &str,
    ) -> Result<bool, StorageError> {
        self.plugin_installation_status(plugin_id)
            .await
            .map(|status| status.is_some())
    }

    pub(crate) async fn install_plugin(&self, plugin_id: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO installed_plugins (plugin_id, is_enabled)
             VALUES (?, 1)
             ON CONFLICT(plugin_id) DO UPDATE SET
                is_enabled = 1,
                updated_at = unixepoch()",
        )
        .bind(plugin_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_plugin_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE installed_plugins
             SET is_enabled = ?, updated_at = unixepoch()
             WHERE plugin_id = ?",
        )
        .bind(database_flag(enabled))
        .bind(plugin_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_user_item_states(
        &self,
        user_id: &str,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredUserItemState>, StorageError> {
        let mut states = HashMap::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT item_id, position_ticks, is_played, is_favorite, hide_from_resume, play_count,
                        last_played_at, version
                 FROM user_item_state WHERE user_id = ? AND item_id IN ({placeholders})"
            );
            let mut statement = self
                .query_as::<UserItemStateRow>(sqlx::AssertSqlSafe(query))
                .bind(user_id);
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let item_id = row.item_id.clone();
                states.insert(item_id, row.into_state());
            }
        }
        Ok(states)
    }

    pub(crate) async fn resume_settings(&self) -> Result<(i64, i64), StorageError> {
        let values: Vec<(String, String)> = self
            .query_as(
                "SELECT key, value FROM server_settings
             WHERE key IN ('resume_played_percent', 'resume_min_ticks')",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let percent = values
            .iter()
            .find(|(key, _)| key == "resume_played_percent")
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or(90)
            .clamp(1, 100);
        let min_ticks = values
            .iter()
            .find(|(key, _)| key == "resume_min_ticks")
            .and_then(|(_, value)| value.parse().ok())
            .unwrap_or(1_200_000_000)
            .max(0);
        Ok((percent, min_ticks))
    }

    pub(crate) async fn user_played_percent(&self, user_id: &str) -> Result<i64, StorageError> {
        self.query_scalar(
            "SELECT played_percent FROM user_playback_settings
             WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map(|value: Option<i64>| value.unwrap_or(DEFAULT_PLAYED_PERCENT).clamp(1, 100))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn home_resume_settings(
        &self,
        user_id: &str,
    ) -> Result<(i64, i64), StorageError> {
        let (played_percent, minimum_ticks): (Option<i64>, Option<String>) = self
            .query_as(
                "SELECT
                     (SELECT played_percent FROM user_playback_settings WHERE user_id = ?),
                     (SELECT value FROM server_settings WHERE key = 'resume_min_ticks')",
            )
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let played_percent = played_percent
            .unwrap_or(DEFAULT_PLAYED_PERCENT)
            .clamp(1, 100);
        let minimum_ticks = minimum_ticks
            .and_then(|value| value.parse().ok())
            .unwrap_or(1_200_000_000)
            .max(0);
        Ok((played_percent, minimum_ticks))
    }

    pub(crate) async fn force_admin_library_order(&self) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT value FROM server_settings
             WHERE key = 'force_admin_library_order'",
        )
        .fetch_optional(&self.pool)
        .await
        .map(|value: Option<String>| value.as_deref() == Some("1"))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn user_deletion_grace_days(&self) -> Result<i64, StorageError> {
        let value: Option<String> = self
            .query_scalar(
                "SELECT value FROM server_settings
                 WHERE key = 'user_deletion_grace_days'",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(normalize_user_deletion_grace_days(value))
    }

    pub(crate) async fn set_user_deletion_grace_days(&self, days: i64) -> Result<(), StorageError> {
        if !(1..=MAX_USER_DELETION_GRACE_DAYS).contains(&days) {
            return Err(StorageError::Serialization(
                "user deletion grace period is outside the allowed range".to_owned(),
            ));
        }
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('user_deletion_grace_days', ?)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value, updated_at = unixepoch()",
        )
        .bind(days.to_string())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn user_activity_retention_days(&self) -> Result<i64, StorageError> {
        let value: Option<String> = self
            .query_scalar(
                "SELECT value FROM server_settings
                 WHERE key = 'user_activity_retention_days'",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(normalize_user_activity_retention_days(value))
    }

    pub(crate) async fn set_user_activity_retention_days(
        &self,
        days: i64,
    ) -> Result<(), StorageError> {
        if !(1..=MAX_USER_ACTIVITY_RETENTION_DAYS).contains(&days) {
            return Err(StorageError::Serialization(
                "user activity retention period is outside the allowed range".to_owned(),
            ));
        }
        self.query(
            "INSERT INTO server_settings (key, value)
             VALUES ('user_activity_retention_days', ?)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value, updated_at = unixepoch()",
        )
        .bind(days.to_string())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn are_enabled_regular_libraries(
        &self,
        library_ids: &[String],
    ) -> Result<bool, StorageError> {
        if library_ids.len() > 100
            || library_ids
                .iter()
                .enumerate()
                .any(|(index, id)| library_ids[..index].contains(id))
        {
            return Ok(false);
        }
        for library_id in library_ids {
            let enabled: i64 = self
                .query_scalar(
                    "SELECT CASE WHEN EXISTS (
                         SELECT 1 FROM libraries
                         WHERE id = ? AND is_enabled = 1 AND system_kind IS NULL
                     ) THEN 1 ELSE 0 END",
                )
                .bind(library_id)
                .fetch_one(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if enabled == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) async fn user_uses_admin_library_order(
        &self,
        user_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT use_admin_library_order FROM user_library_order_preferences
             WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map(|value: Option<i64>| value.unwrap_or(1) != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn user_content_restrictions(
        &self,
        user_id: &str,
    ) -> Result<Option<UserContentRestrictions>, StorageError> {
        let rows = self
            .query_as::<UserContentRestrictionRow>(
                "SELECT restrictions.rating_system, restrictions.maximum_rating,
                        restrictions.allow_unrated, restrictions.version, restrictions.updated_at,
                        tags.tag_kind, tags.tag
                 FROM user_content_restrictions restrictions
                 LEFT JOIN user_content_restriction_tags tags
                   ON tags.user_id = restrictions.user_id
                 WHERE restrictions.user_id = ?
                 ORDER BY tags.tag_kind, tags.tag",
            )
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };

        let mut allowed_tags = Vec::new();
        let mut blocked_tags = Vec::new();
        for tag_row in &rows {
            match (tag_row.tag_kind.as_deref(), tag_row.tag.as_deref()) {
                (None, None) => {}
                (Some("ALLOW"), Some(tag)) => allowed_tags.push(tag.to_owned()),
                (Some("BLOCK"), Some(tag)) => blocked_tags.push(tag.to_owned()),
                _ => {
                    return Err(StorageError::Serialization(
                        "invalid user content restriction tag row".to_owned(),
                    ));
                }
            }
        }
        allowed_tags.sort_unstable();
        blocked_tags.sort_unstable();

        Ok(Some(UserContentRestrictions {
            rating_system: row.rating_system.clone(),
            maximum_rating: row.maximum_rating.clone(),
            allow_unrated: row.allow_unrated != 0,
            allowed_tags,
            blocked_tags,
            version: row.version,
            updated_at: row.updated_at,
        }))
    }

    // Reads the source and all selected targets from one bounded database snapshot.
    pub(crate) async fn user_permission_copy_snapshots(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, UserPermissionCopySnapshot>, StorageError> {
        if user_ids.is_empty() {
            return Ok(HashMap::new());
        }
        if user_ids.len() > MAX_PERMISSION_COPY_USER_IDS
            || user_ids.iter().collect::<HashSet<_>>().len() != user_ids.len()
        {
            return Err(StorageError::Conflict(
                "user permission copy snapshot request is invalid".to_owned(),
            ));
        }

        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if self.backend() == crate::config::DatabaseBackend::Postgres {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let snapshots = self
            .user_permission_copy_snapshots_in_transaction(user_ids, &mut transaction)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(snapshots)
    }

    async fn user_permission_copy_snapshots_in_transaction(
        &self,
        user_ids: &[String],
        transaction: &mut sqlx::Transaction<'_, Any>,
    ) -> Result<HashMap<String, UserPermissionCopySnapshot>, StorageError> {
        let placeholders = sql_placeholders(user_ids.len());
        let user_sql = format!(
            "SELECT id, library_access_mode, can_download, can_play,
                    max_simultaneous_playbacks, allow_remux,
                    allow_audio_transcode, allow_video_transcode
             FROM users WHERE deleted_at IS NULL AND id IN ({placeholders})"
        );
        let mut user_query = self.query_as::<PermissionCopyUserRow>(sqlx::AssertSqlSafe(user_sql));
        for user_id in user_ids {
            user_query = user_query.bind(user_id);
        }
        let user_rows = user_query
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut snapshots = HashMap::with_capacity(user_rows.len());
        for row in user_rows {
            snapshots.insert(row.id.clone(), row.into_snapshot());
        }

        let library_sql = format!(
            "SELECT access.user_id, access.library_id
             FROM user_library_access access
             INNER JOIN users ON users.id = access.user_id AND users.deleted_at IS NULL
             WHERE access.can_view = 1 AND users.library_access_mode = 'SELECTED'
               AND access.user_id IN ({placeholders})
             ORDER BY access.user_id, access.library_id"
        );
        let mut library_query =
            self.query_as::<UserLibraryAccessRow>(sqlx::AssertSqlSafe(library_sql));
        for user_id in user_ids {
            library_query = library_query.bind(user_id);
        }
        for row in library_query
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        {
            if let Some(snapshot) = snapshots.get_mut(&row.user_id) {
                snapshot.library_ids.push(row.library_id);
            }
        }

        let restrictions_sql = format!(
            "SELECT restrictions.user_id, restrictions.rating_system,
                    restrictions.maximum_rating, restrictions.allow_unrated,
                    restrictions.version, restrictions.updated_at,
                    tags.tag_kind, tags.tag
             FROM user_content_restrictions restrictions
             INNER JOIN users ON users.id = restrictions.user_id AND users.deleted_at IS NULL
             LEFT JOIN user_content_restriction_tags tags
               ON tags.user_id = restrictions.user_id
             WHERE restrictions.user_id IN ({placeholders})
             ORDER BY restrictions.user_id, tags.tag_kind, tags.tag"
        );
        let mut restrictions_query =
            self.query_as::<UserContentRestrictionTagRow>(sqlx::AssertSqlSafe(restrictions_sql));
        for user_id in user_ids {
            restrictions_query = restrictions_query.bind(user_id);
        }
        let mut restrictions_by_user = HashMap::<String, UserContentRestrictions>::new();
        for row in restrictions_query
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        {
            row.merge_into(&mut restrictions_by_user)?;
        }
        for (user_id, restrictions) in restrictions_by_user {
            if let Some(snapshot) = snapshots.get_mut(&user_id) {
                snapshot.content_restrictions = Some(restrictions);
            }
        }

        Ok(snapshots)
    }

    // Writes one target's selected permission groups as a compare-and-swap transaction.
    pub(crate) async fn copy_user_permission_groups(
        &self,
        source_user_id: &str,
        expected_source: &UserPermissionCopySnapshot,
        target_user_id: &str,
        expected_target: &UserPermissionCopySnapshot,
        groups: UserPermissionCopyGroups,
    ) -> Result<UserPermissionCopyResult, StorageError> {
        if groups.is_empty() || source_user_id == target_user_id {
            return Ok(UserPermissionCopyResult::InvalidSnapshot);
        }

        let mut transaction = self.begin_metadata_write_transaction().await?;
        if self.backend() == crate::config::DatabaseBackend::Postgres {
            let mut lock_ids = [source_user_id.to_owned(), target_user_id.to_owned()];
            lock_ids.sort_unstable();
            let lock_sql =
                "SELECT id FROM users WHERE id IN (?, ?) ORDER BY id FOR UPDATE".to_owned();
            let lock_query = self
                .query(sqlx::AssertSqlSafe(lock_sql))
                .bind(&lock_ids[0])
                .bind(&lock_ids[1]);
            lock_query
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let user_ids = vec![source_user_id.to_owned(), target_user_id.to_owned()];
        let mut snapshots = self
            .user_permission_copy_snapshots_in_transaction(&user_ids, &mut transaction)
            .await?;
        let Some(source) = snapshots.remove(source_user_id) else {
            return Ok(UserPermissionCopyResult::UserUnavailable);
        };
        let Some(target) = snapshots.remove(target_user_id) else {
            return Ok(UserPermissionCopyResult::UserUnavailable);
        };
        if !permission_copy_groups_match(&source, expected_source, groups)
            || !permission_copy_groups_match(&target, expected_target, groups)
        {
            return Ok(UserPermissionCopyResult::Conflict);
        }

        if groups.library {
            let library_access_is_valid = match source.library_access_mode.as_str() {
                "ALL" | "NONE" => source.library_ids.is_empty(),
                "SELECTED" => {
                    !source.library_ids.is_empty()
                        && source.library_ids.iter().collect::<HashSet<_>>().len()
                            == source.library_ids.len()
                }
                _ => false,
            };
            if !library_access_is_valid {
                return Ok(UserPermissionCopyResult::InvalidSnapshot);
            }
            if source.library_access_mode == "SELECTED" {
                let mut available = 0_i64;
                for library_chunk in source
                    .library_ids
                    .chunks(PERMISSION_COPY_LIBRARY_QUERY_CHUNK_SIZE)
                {
                    let placeholders = sql_placeholders(library_chunk.len());
                    let library_sql = format!(
                        "SELECT COUNT(*) FROM libraries
                         WHERE id IN ({placeholders}) AND is_enabled = 1
                           AND system_kind IS NULL
                           AND kind IN ('MOVIE', 'SERIES', 'MIXED', 'HOMEVIDEOS')"
                    );
                    let mut library_query =
                        self.query_scalar::<i64>(sqlx::AssertSqlSafe(library_sql));
                    for library_id in library_chunk {
                        library_query = library_query.bind(library_id);
                    }
                    available += library_query
                        .fetch_one(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
                if available != source.library_ids.len() as i64 {
                    return Ok(UserPermissionCopyResult::InvalidSnapshot);
                }
            }

            let updated = self
                .query(
                    "UPDATE users SET library_access_mode = ?, updated_at = unixepoch()
                     WHERE id = ? AND deleted_at IS NULL",
                )
                .bind(&source.library_access_mode)
                .bind(target_user_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if updated.rows_affected() != 1 {
                return Ok(UserPermissionCopyResult::UserUnavailable);
            }
            self.query("DELETE FROM user_library_access WHERE user_id = ?")
                .bind(target_user_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if source.library_access_mode == "SELECTED" {
                for library_id in &source.library_ids {
                    self.query(
                        "INSERT INTO user_library_access (user_id, library_id, can_view)
                         VALUES (?, ?, 1)",
                    )
                    .bind(target_user_id)
                    .bind(library_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                }
            }
        }

        if groups.playback {
            let updated = self
                .query(
                    "UPDATE users
                     SET can_download = ?, can_play = ?, max_simultaneous_playbacks = ?,
                         allow_remux = ?, allow_audio_transcode = ?, allow_video_transcode = ?,
                         updated_at = unixepoch()
                     WHERE id = ? AND deleted_at IS NULL",
                )
                .bind(database_flag(source.can_download))
                .bind(database_flag(source.playback_policy.can_play))
                .bind(source.playback_policy.max_simultaneous_playbacks)
                .bind(database_flag(source.playback_policy.allow_remux))
                .bind(database_flag(source.playback_policy.allow_audio_transcode))
                .bind(database_flag(source.playback_policy.allow_video_transcode))
                .bind(target_user_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if updated.rows_affected() != 1 {
                return Ok(UserPermissionCopyResult::UserUnavailable);
            }
        }

        if groups.content
            && !self
                .copy_user_content_restrictions_in_transaction(
                    target_user_id,
                    target.content_restrictions.as_ref(),
                    source.content_restrictions.as_ref(),
                    &mut transaction,
                )
                .await?
        {
            return Ok(UserPermissionCopyResult::Conflict);
        }

        transaction.commit().await.map_err(self.sqlx_err())?;
        // Both the library access group and the content group change what the target user may see.
        self.access_changes.invalidate_user(target_user_id);
        self.auth_cache().invalidate_users();
        Ok(UserPermissionCopyResult::Updated)
    }

    async fn copy_user_content_restrictions_in_transaction(
        &self,
        target_user_id: &str,
        target: Option<&UserContentRestrictions>,
        source: Option<&UserContentRestrictions>,
        transaction: &mut sqlx::Transaction<'_, Any>,
    ) -> Result<bool, StorageError> {
        match source {
            Some(source) => {
                let next_version = match target {
                    Some(target) => target.version.checked_add(1),
                    None => Some(1),
                }
                .ok_or_else(|| {
                    StorageError::Conflict(
                        "user content restriction version is exhausted".to_owned(),
                    )
                })?;
                let result = if let Some(target) = target {
                    self.query(
                        "UPDATE user_content_restrictions
                         SET rating_system = ?, maximum_rating = ?, allow_unrated = ?,
                             version = ?, updated_at = unixepoch()
                         WHERE user_id = ? AND version = ?",
                    )
                    .bind(&source.rating_system)
                    .bind(&source.maximum_rating)
                    .bind(database_flag(source.allow_unrated))
                    .bind(next_version)
                    .bind(target_user_id)
                    .bind(target.version)
                    .execute(&mut **transaction)
                    .await
                } else {
                    self.query(
                        "INSERT INTO user_content_restrictions (
                            user_id, rating_system, maximum_rating, allow_unrated, version, updated_at
                         )
                         SELECT ?, ?, ?, ?, 1, unixepoch()
                         WHERE EXISTS (
                            SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                         )",
                    )
                    .bind(target_user_id)
                    .bind(&source.rating_system)
                    .bind(&source.maximum_rating)
                    .bind(database_flag(source.allow_unrated))
                    .bind(target_user_id)
                    .execute(&mut **transaction)
                    .await
                }
                .map_err(self.sqlx_err())?;
                if result.rows_affected() != 1 {
                    return Ok(false);
                }

                self.query("DELETE FROM user_content_restriction_tags WHERE user_id = ?")
                    .bind(target_user_id)
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                for (tag_kind, tags) in [
                    ("ALLOW", source.allowed_tags.as_slice()),
                    ("BLOCK", source.blocked_tags.as_slice()),
                ] {
                    for tag in tags {
                        self.query(
                            "INSERT INTO user_content_restriction_tags
                             (user_id, tag_kind, tag) VALUES (?, ?, ?)",
                        )
                        .bind(target_user_id)
                        .bind(tag_kind)
                        .bind(tag)
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                    }
                }
                Ok(true)
            }
            None => {
                let Some(target) = target else {
                    return Ok(true);
                };
                let deleted = self
                    .query(
                        "DELETE FROM user_content_restrictions
                         WHERE user_id = ? AND version = ?",
                    )
                    .bind(target_user_id)
                    .bind(target.version)
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                Ok(deleted.rows_affected() == 1)
            }
        }
    }

    // Keeps the policy version and both tag groups in one CAS transaction.
    pub(crate) async fn compare_and_swap_user_content_restrictions(
        &self,
        user_id: &str,
        expected_version: i64,
        restrictions: NewUserContentRestrictions<'_>,
    ) -> Result<UserContentRestrictionsCasResult, StorageError> {
        if expected_version < 0 {
            return Ok(UserContentRestrictionsCasResult::Conflict);
        }
        let rating_system = restrictions.rating_system.trim();
        if !(1..=64).contains(&rating_system.chars().count()) {
            return Err(StorageError::Conflict(
                "user content restriction rating system is invalid".to_owned(),
            ));
        }
        let maximum_rating = restrictions.maximum_rating.map(str::trim);
        if maximum_rating.is_some_and(|rating| !(1..=64).contains(&rating.chars().count())) {
            return Err(StorageError::Conflict(
                "user content restriction maximum rating is invalid".to_owned(),
            ));
        }
        let allowed_tags = normalize_user_content_restriction_tags(restrictions.allowed_tags)?;
        let blocked_tags = normalize_user_content_restriction_tags(restrictions.blocked_tags)?;

        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if self.backend() == crate::config::DatabaseBackend::Postgres {
            let active_user: Option<String> = self
                .query_scalar("SELECT id FROM users WHERE id = ? AND deleted_at IS NULL FOR UPDATE")
                .bind(user_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if active_user.is_none() {
                transaction.rollback().await.map_err(self.sqlx_err())?;
                return Ok(UserContentRestrictionsCasResult::UserUnavailable);
            }
        }
        let result = if expected_version == 0 {
            self.query(
                "INSERT INTO user_content_restrictions (
                    user_id, rating_system, maximum_rating, allow_unrated, version, updated_at
                 )
                 SELECT ?, ?, ?, ?, 1, unixepoch()
                 WHERE EXISTS (
                    SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                 )
                 ON CONFLICT(user_id) DO NOTHING",
            )
            .bind(user_id)
            .bind(rating_system)
            .bind(maximum_rating)
            .bind(database_flag(restrictions.allow_unrated))
            .bind(user_id)
            .execute(&mut *transaction)
            .await
        } else {
            self.query(
                "UPDATE user_content_restrictions
                 SET rating_system = ?, maximum_rating = ?, allow_unrated = ?,
                     version = version + 1, updated_at = unixepoch()
                 WHERE user_id = ? AND version = ?
                   AND EXISTS (
                       SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                   )",
            )
            .bind(rating_system)
            .bind(maximum_rating)
            .bind(database_flag(restrictions.allow_unrated))
            .bind(user_id)
            .bind(expected_version)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
        }
        .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            let user_available: i64 = self
                .query_scalar(
                    "SELECT CAST(CASE WHEN EXISTS(
                        SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                    ) THEN 1 ELSE 0 END AS BIGINT)",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(if user_available != 0 {
                UserContentRestrictionsCasResult::Conflict
            } else {
                UserContentRestrictionsCasResult::UserUnavailable
            });
        }

        self.query("DELETE FROM user_content_restriction_tags WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        for (tag_kind, tags) in [
            ("ALLOW", allowed_tags.as_slice()),
            ("BLOCK", blocked_tags.as_slice()),
        ] {
            for tag in tags {
                if let Err(source) = self
                    .query(
                        "INSERT INTO user_content_restriction_tags (user_id, tag_kind, tag)
                         VALUES (?, ?, ?)",
                    )
                    .bind(user_id)
                    .bind(tag_kind)
                    .bind(tag)
                    .execute(&mut *transaction)
                    .await
                {
                    Self::rollback_write_transaction(transaction, "write failed").await;
                    return Err(StorageError::Sqlx {
                        path: self.path.clone(),
                        source,
                    });
                }
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        // The new policy changes which items this user may see, so a cached "allowed" answer for
        // the same item is no longer trustworthy.
        self.access_changes.invalidate_user(user_id);
        self.auth_cache().invalidate_users();
        let Some(updated) = self.user_content_restrictions(user_id).await? else {
            return Ok(UserContentRestrictionsCasResult::UserUnavailable);
        };
        Ok(UserContentRestrictionsCasResult::Updated(updated))
    }

    pub(crate) async fn user_account_preferences(
        &self,
        user_id: &str,
    ) -> Result<Option<UserAccountPreferences>, StorageError> {
        let row = self
            .query_as::<UserAccountPreferencesRow>(
                "SELECT theme, accent_color, show_media_libraries,
                        show_continue_watching, audio_language, subtitle_language,
                        auto_play_next_episode, version, updated_at
                 FROM user_account_preferences WHERE user_id = ?",
            )
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let library_order = self.user_library_order(user_id).await?;
        let played_percent = self.user_played_percent(user_id).await?;
        Ok(Some(UserAccountPreferences {
            theme: row.theme,
            accent_color: row.accent_color,
            show_media_libraries: row.show_media_libraries != 0,
            show_continue_watching: row.show_continue_watching != 0,
            audio_language: row.audio_language,
            subtitle_language: row.subtitle_language,
            auto_play_next_episode: row.auto_play_next_episode != 0,
            library_order,
            played_percent,
            version: row.version,
            updated_at: row.updated_at,
        }))
    }

    pub(crate) async fn compare_and_swap_user_account_preferences(
        &self,
        user_id: &str,
        expected_version: i64,
        preferences: NewUserAccountPreferences<'_>,
    ) -> Result<UserAccountPreferencesCasResult, StorageError> {
        if expected_version < 0 {
            return Ok(UserAccountPreferencesCasResult::Conflict);
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let result = if expected_version == 0 {
            self.query(
                "INSERT INTO user_account_preferences (
                    user_id, theme, accent_color, show_media_libraries,
                    show_continue_watching, audio_language, subtitle_language,
                    auto_play_next_episode, version, updated_at
                 )
                 SELECT ?, ?, ?, ?, ?, ?, ?, ?, 1, unixepoch()
                 WHERE EXISTS (
                    SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                 )
                 ON CONFLICT(user_id) DO NOTHING",
            )
            .bind(user_id)
            .bind(preferences.theme)
            .bind(preferences.accent_color)
            .bind(database_flag(preferences.show_media_libraries))
            .bind(database_flag(preferences.show_continue_watching))
            .bind(preferences.audio_language)
            .bind(preferences.subtitle_language)
            .bind(database_flag(preferences.auto_play_next_episode))
            .bind(user_id)
            .execute(&mut *transaction)
            .await
        } else {
            self.query(
                "UPDATE user_account_preferences
                 SET theme = ?, accent_color = ?, show_media_libraries = ?,
                     show_continue_watching = ?, audio_language = ?, subtitle_language = ?,
                     auto_play_next_episode = ?,
                     version = version + 1, updated_at = unixepoch()
                 WHERE user_id = ? AND version = ?
                   AND EXISTS (
                       SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                   )",
            )
            .bind(preferences.theme)
            .bind(preferences.accent_color)
            .bind(database_flag(preferences.show_media_libraries))
            .bind(database_flag(preferences.show_continue_watching))
            .bind(preferences.audio_language)
            .bind(preferences.subtitle_language)
            .bind(database_flag(preferences.auto_play_next_episode))
            .bind(user_id)
            .bind(expected_version)
            .bind(user_id)
            .execute(&mut *transaction)
            .await
        }
        .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            let user_available: i64 = self
                .query_scalar(
                    "SELECT CAST(CASE WHEN EXISTS(
                        SELECT 1 FROM users WHERE id = ? AND deleted_at IS NULL
                    ) THEN 1 ELSE 0 END AS BIGINT)",
                )
                .bind(user_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(if user_available != 0 {
                UserAccountPreferencesCasResult::Conflict
            } else {
                UserAccountPreferencesCasResult::UserUnavailable
            });
        }

        if let Some(played_percent) = preferences.played_percent {
            if let Err(source) = self
                .query(
                    "INSERT INTO user_playback_settings (user_id, played_percent)
                     VALUES (?, ?)
                     ON CONFLICT(user_id) DO UPDATE SET
                         played_percent = excluded.played_percent,
                         updated_at = unixepoch()",
                )
                .bind(user_id)
                .bind(played_percent)
                .execute(&mut *transaction)
                .await
            {
                Self::rollback_write_transaction(transaction, "write failed").await;
                return Err(StorageError::Sqlx {
                    path: self.path.clone(),
                    source,
                });
            }
        }
        if let Some(library_order) = preferences.library_order {
            if let Err(error) = self
                .replace_user_library_order_in_transaction(user_id, library_order, &mut transaction)
                .await
            {
                Self::rollback_write_transaction(transaction, "write failed").await;
                return Err(error);
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        let Some(updated) = self.user_account_preferences(user_id).await? else {
            return Ok(UserAccountPreferencesCasResult::UserUnavailable);
        };
        Ok(UserAccountPreferencesCasResult::Updated(updated))
    }

    pub(crate) async fn set_user_uses_admin_library_order(
        &self,
        user_id: &str,
        enabled: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_library_order_preferences (user_id, use_admin_library_order)
             VALUES (?, ?)
             ON CONFLICT(user_id) DO UPDATE SET
                 use_admin_library_order = excluded.use_admin_library_order,
                 updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(database_flag(enabled))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn admin_user_id(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM users
             WHERE is_admin = 1 AND is_disabled = 0
             ORDER BY created_at, id
             LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn set_user_played_percent(
        &self,
        user_id: &str,
        played_percent: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_playback_settings (user_id, played_percent)
             VALUES (?, ?)
             ON CONFLICT(user_id) DO UPDATE SET
                 played_percent = excluded.played_percent,
                 updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(played_percent)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|source| StorageError::Sqlx {
            path: self.path.clone(),
            source,
        })
    }

    pub(crate) async fn user_library_order(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT library_id FROM user_library_order
             WHERE user_id = ?
             ORDER BY position, library_id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Loads the saved library order of several users in one query per bounded chunk.
    ///
    /// Listing users used to read the order one user at a time, so the query count grew with the
    /// page size.
    pub(crate) async fn user_library_orders(
        &self,
        user_ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, StorageError> {
        let mut orders = std::collections::HashMap::<String, Vec<String>>::new();
        for chunk in user_ids.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT user_id, library_id FROM user_library_order
                 WHERE user_id IN ({placeholders})
                 ORDER BY user_id, position, library_id"
            );
            let mut statement = self.query_as::<UserLibraryOrderRow>(sqlx::AssertSqlSafe(query));
            for user_id in chunk {
                statement = statement.bind(user_id);
            }
            for row in statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                orders.entry(row.user_id).or_default().push(row.library_id);
            }
        }
        Ok(orders)
    }

    /// Loads the "use the administrator order" preference of several users in one bounded batch.
    ///
    /// Users without a preference row keep the single-user default (enabled), so every requested
    /// id is present in the result.
    pub(crate) async fn user_admin_library_order_flags(
        &self,
        user_ids: &[String],
    ) -> Result<std::collections::HashMap<String, bool>, StorageError> {
        let mut flags = std::collections::HashMap::<String, bool>::new();
        for chunk in user_ids.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT user_id, use_admin_library_order FROM user_library_order_preferences
                 WHERE user_id IN ({placeholders})"
            );
            let mut statement =
                self.query_as::<UserAdminLibraryOrderFlagRow>(sqlx::AssertSqlSafe(query));
            for user_id in chunk {
                statement = statement.bind(user_id);
            }
            for row in statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                flags.insert(row.user_id, row.use_admin_library_order != 0);
            }
        }
        for user_id in user_ids {
            flags.entry(user_id.clone()).or_insert(true);
        }
        Ok(flags)
    }

    /// Loads the stored Emby configuration of several users in one bounded batch.
    pub(crate) async fn list_user_emby_configurations(
        &self,
        user_ids: &[String],
    ) -> Result<std::collections::HashMap<String, String>, StorageError> {
        let mut configurations = std::collections::HashMap::<String, String>::new();
        for chunk in user_ids.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT user_id, configuration_json FROM user_emby_configuration
                 WHERE user_id IN ({placeholders})"
            );
            let mut statement =
                self.query_as::<UserEmbyConfigurationRow>(sqlx::AssertSqlSafe(query));
            for user_id in chunk {
                statement = statement.bind(user_id);
            }
            for row in statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                configurations.insert(row.user_id, row.configuration_json);
            }
        }
        Ok(configurations)
    }

    pub(crate) async fn replace_user_library_order(
        &self,
        user_id: &str,
        library_ids: &[String],
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.replace_user_library_order_in_transaction(user_id, library_ids, &mut transaction)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    async fn replace_user_library_order_in_transaction(
        &self,
        user_id: &str,
        library_ids: &[String],
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
    ) -> Result<(), StorageError> {
        self.query("DELETE FROM user_library_order WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        const MAX_ROWS_PER_BATCH: usize = 100;
        for (batch_index, batch) in library_ids.chunks(MAX_ROWS_PER_BATCH).enumerate() {
            let values = std::iter::repeat_n("(?, ?, ?)", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO user_library_order (user_id, library_id, position)
                 VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (offset, library_id) in batch.iter().enumerate() {
                let position = batch_index * MAX_ROWS_PER_BATCH + offset;
                statement = statement.bind(user_id).bind(library_id).bind(
                    i64::try_from(position).map_err(|_| {
                        StorageError::Serialization("媒体库排序位置超出范围".to_owned())
                    })?,
                );
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn uninstall_plugin(&self, plugin_id: &str) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let rows: Vec<(String, String, i64, String)> = self
            .query_as(
                "SELECT library_id, scraper_id, position, role
                 FROM library_scrapers
                 WHERE library_id IN (
                     SELECT DISTINCT library_id FROM library_scrapers WHERE scraper_id = ?
                 )
                 ORDER BY library_id, position, scraper_id",
            )
            .bind(plugin_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut scrapers_by_library = BTreeMap::<String, Vec<(String, String)>>::new();
        for (library_id, scraper_id, _position, role) in rows {
            if scraper_id != plugin_id {
                scrapers_by_library
                    .entry(library_id)
                    .or_default()
                    .push((scraper_id, role));
            } else {
                scrapers_by_library.entry(library_id).or_default();
            }
        }
        let library_ids = scrapers_by_library.keys().cloned().collect::<Vec<_>>();

        const LIBRARY_ID_QUERY_CHUNK_SIZE: usize = 500;
        for library_id_chunk in library_ids.chunks(LIBRARY_ID_QUERY_CHUNK_SIZE) {
            let placeholders = sql_placeholders(library_id_chunk.len());
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM library_scrapers WHERE library_id IN ({placeholders})"
            )));
            for library_id in library_id_chunk {
                query = query.bind(library_id);
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let mut rebuilt_rows = Vec::new();
        let mut primary_by_library = Vec::with_capacity(scrapers_by_library.len());
        for (library_id, scrapers) in scrapers_by_library {
            let primary = scrapers.first().map(|(scraper_id, _)| scraper_id.clone());
            primary_by_library.push((library_id.clone(), primary));
            for (position, (scraper_id, stored_role)) in scrapers.into_iter().enumerate() {
                let role = if position == 0 {
                    "PRIMARY"
                } else if stored_role == "PRIMARY" {
                    "BACKUP"
                } else {
                    stored_role.as_str()
                };
                let position = i64::try_from(position)
                    .map_err(|_| StorageError::Serialization("刮削器位置超出范围".to_owned()))?;
                rebuilt_rows.push((library_id.clone(), scraper_id, position, role.to_owned()));
            }
        }

        const SCRAPER_ROW_INSERT_CHUNK_SIZE: usize = 100;
        for row_chunk in rebuilt_rows.chunks(SCRAPER_ROW_INSERT_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?)", row_chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO library_scrapers (library_id, scraper_id, position, role)
                 VALUES {values}"
            )));
            for (library_id, scraper_id, position, role) in row_chunk {
                query = query
                    .bind(library_id)
                    .bind(scraper_id)
                    .bind(*position)
                    .bind(role);
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        const LIBRARY_UPDATE_CHUNK_SIZE: usize = 100;
        for library_chunk in primary_by_library.chunks(LIBRARY_UPDATE_CHUNK_SIZE) {
            let cases = std::iter::repeat_n("WHEN ? THEN ?", library_chunk.len())
                .collect::<Vec<_>>()
                .join(" ");
            let placeholders = sql_placeholders(library_chunk.len());
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "UPDATE libraries
                 SET scraper_id = CASE id {cases} END, updated_at = unixepoch()
                 WHERE id IN ({placeholders})"
            )));
            for (library_id, primary) in library_chunk {
                query = query.bind(library_id).bind(primary);
            }
            for (library_id, _) in library_chunk {
                query = query.bind(library_id);
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE libraries
             SET chapter_source_id = CASE WHEN chapter_source_id = ? THEN NULL ELSE chapter_source_id END,
                 scraper_id = CASE WHEN scraper_id = ? THEN NULL ELSE scraper_id END,
                 updated_at = unixepoch()
             WHERE chapter_source_id = ? OR scraper_id = ?",
        )
        .bind(plugin_id)
        .bind(plugin_id)
        .bind(plugin_id)
        .bind(plugin_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM installed_plugins WHERE plugin_id = ?")
            .bind(plugin_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }
}
