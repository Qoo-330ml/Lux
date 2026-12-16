use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPluginKvEntry {
    pub(crate) key: String,
    pub(crate) value_json: String,
    pub(crate) value_bytes: i64,
    pub(crate) updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPluginKvMeta {
    pub(crate) key: String,
    pub(crate) value_bytes: i64,
    pub(crate) updated_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PluginKvSetOutcome {
    Stored { bytes: usize },
    QuotaExceeded,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredPluginHostItem {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) item_type: String,
    pub(crate) title: String,
    pub(crate) original_title: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) parent_id: Option<String>,
    pub(crate) series_id: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) rating: Option<f64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) added_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPluginHostMediaSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

#[derive(sqlx::FromRow)]
struct PluginHostMediaSourceRow {
    source_id: String,
    item_id: String,
    root_path: String,
    relative_path: String,
}

#[derive(FromRow)]
struct PluginKvEntryRow {
    key: String,
    value_json: String,
    value_bytes: i64,
    updated_at: i64,
}

#[derive(FromRow)]
struct PluginKvMetaRow {
    key: String,
    value_bytes: i64,
    updated_at: i64,
}

#[derive(FromRow)]
struct PluginHostItemRow {
    id: String,
    library_id: String,
    item_type: String,
    title: String,
    original_title: Option<String>,
    production_year: Option<i64>,
    parent_id: Option<String>,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    runtime_ticks: Option<i64>,
    rating: Option<f64>,
    provider_ids_json: Option<String>,
    added_at: i64,
}

impl From<PluginHostItemRow> for StoredPluginHostItem {
    fn from(row: PluginHostItemRow) -> Self {
        Self {
            id: row.id,
            library_id: row.library_id,
            item_type: row.item_type,
            title: row.title,
            original_title: row.original_title,
            production_year: row.production_year,
            parent_id: row.parent_id,
            series_id: row.series_id,
            season_number: row.season_number,
            episode_number: row.episode_number,
            runtime_ticks: row.runtime_ticks,
            rating: row.rating,
            provider_ids_json: row.provider_ids_json,
            added_at: row.added_at,
        }
    }
}

fn parse_granted_host_api_json(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

impl Database {
    pub(crate) async fn install_plugin_with_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO installed_plugins (plugin_id, is_enabled, granted_host_api_json)
             VALUES (?, ?, '[]')
             ON CONFLICT(plugin_id) DO UPDATE SET
                is_enabled = excluded.is_enabled,
                updated_at = unixepoch()",
        )
        .bind(plugin_id)
        .bind(database_flag(enabled))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn plugin_granted_host_api(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let raw: Option<String> = self
            .query_scalar("SELECT granted_host_api_json FROM installed_plugins WHERE plugin_id = ?")
            .bind(plugin_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(raw
            .as_deref()
            .map(parse_granted_host_api_json)
            .unwrap_or_default())
    }

    pub(crate) async fn set_plugin_enabled_with_grants(
        &self,
        plugin_id: &str,
        enabled: bool,
        granted_host_api: Option<&[String]>,
    ) -> Result<bool, StorageError> {
        if let Some(grants) = granted_host_api {
            let encoded = serde_json::to_string(grants).unwrap_or_else(|_| "[]".to_owned());
            self.query(
                "UPDATE installed_plugins
                 SET is_enabled = ?, granted_host_api_json = ?, updated_at = unixepoch()
                 WHERE plugin_id = ?",
            )
            .bind(database_flag(enabled))
            .bind(encoded)
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(self.sqlx_err())
        } else {
            self.set_plugin_enabled(plugin_id, enabled).await
        }
    }

    pub(crate) async fn plugin_kv_get(
        &self,
        plugin_id: &str,
        key: &str,
    ) -> Result<Option<StoredPluginKvEntry>, StorageError> {
        let row: Option<PluginKvEntryRow> = self
            .query_as(
                "SELECT key, value_json, value_bytes, updated_at
                 FROM plugin_kv
                 WHERE plugin_id = ? AND key = ?",
            )
            .bind(plugin_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row.map(|row| StoredPluginKvEntry {
            key: row.key,
            value_json: row.value_json,
            value_bytes: row.value_bytes,
            updated_at: row.updated_at,
        }))
    }

    pub(crate) async fn plugin_kv_set(
        &self,
        plugin_id: &str,
        key: &str,
        value_json: &str,
        max_total_bytes: usize,
    ) -> Result<PluginKvSetOutcome, StorageError> {
        let value_bytes = value_json.len();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let other_bytes: i64 = self
            .query_scalar(
                "SELECT COALESCE(SUM(value_bytes), 0)
                 FROM plugin_kv
                 WHERE plugin_id = ? AND key <> ?",
            )
            .bind(plugin_id)
            .bind(key)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let other_bytes = usize::try_from(other_bytes.max(0)).unwrap_or(usize::MAX);
        if other_bytes.saturating_add(value_bytes) > max_total_bytes {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(PluginKvSetOutcome::QuotaExceeded);
        }
        self.query(
            "INSERT INTO plugin_kv (plugin_id, key, value_json, value_bytes, updated_at)
             VALUES (?, ?, ?, ?, unixepoch())
             ON CONFLICT(plugin_id, key) DO UPDATE SET
                value_json = excluded.value_json,
                value_bytes = excluded.value_bytes,
                updated_at = unixepoch()",
        )
        .bind(plugin_id)
        .bind(key)
        .bind(value_json)
        .bind(value_bytes as i64)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(PluginKvSetOutcome::Stored { bytes: value_bytes })
    }

    pub(crate) async fn plugin_kv_delete(
        &self,
        plugin_id: &str,
        key: &str,
    ) -> Result<bool, StorageError> {
        self.query("DELETE FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_all_plugin_kv(&self, plugin_id: &str) -> Result<(), StorageError> {
        self.query("DELETE FROM plugin_kv WHERE plugin_id = ?")
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn plugin_kv_list(
        &self,
        plugin_id: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<StoredPluginKvMeta>, Option<String>), StorageError> {
        let limit = limit.clamp(1, 100);
        let fetch_limit = (limit + 1) as i64;
        let escaped_prefix = prefix.map(|value| {
            let escaped = value
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("{escaped}%")
        });

        let mut sql = String::from(
            "SELECT key, value_bytes, updated_at
             FROM plugin_kv
             WHERE plugin_id = ?",
        );
        if escaped_prefix.is_some() {
            sql.push_str(" AND key LIKE ? ESCAPE '\\'");
        }
        if cursor.is_some() {
            sql.push_str(" AND key > ?");
        }
        sql.push_str(" ORDER BY key ASC LIMIT ?");

        let mut query = self
            .query_as::<PluginKvMetaRow>(sqlx::AssertSqlSafe(sql))
            .bind(plugin_id);
        if let Some(pattern) = escaped_prefix {
            query = query.bind(pattern);
        }
        if let Some(cursor) = cursor {
            query = query.bind(cursor);
        }
        let mut rows = query
            .bind(fetch_limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        let next_cursor = if has_more {
            rows.last().map(|row| row.key.clone())
        } else {
            None
        };
        let entries = rows
            .into_iter()
            .map(|row| StoredPluginKvMeta {
                key: row.key,
                value_bytes: row.value_bytes,
                updated_at: row.updated_at,
            })
            .collect();
        Ok((entries, next_cursor))
    }

    /// Projected read-only media item lookup for Host API (`catalog.read`).
    ///
    /// Deliberately excludes physical filesystem paths, library roots, and upstream STRM URLs.
    pub(crate) async fn plugin_host_get_item(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredPluginHostItem>, StorageError> {
        let row: Option<PluginHostItemRow> = self
            .query_as(
                "SELECT mi.id, mi.library_id, mi.item_type, mi.title, mi.original_title,
                        mi.production_year, mi.parent_id, mi.series_id, mi.season_number,
                        mi.episode_number, mi.runtime_ticks, mi.rating, mi.provider_ids_json,
                        mi.added_at
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ?
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row.map(Into::into))
    }

    /// Projected read-only media item listing for Host API (`catalog.read`).
    pub(crate) async fn plugin_host_list_items(
        &self,
        library_id: Option<&str>,
        item_type: Option<&str>,
        parent_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredPluginHostItem>, i64), StorageError> {
        let offset = offset.max(0);
        let limit = limit.clamp(1, 100);
        let mut where_clause = String::from(
            "FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.removed_at IS NULL
               AND mi.merged_into_item_id IS NULL",
        );
        if library_id.is_some() {
            where_clause.push_str(" AND mi.library_id = ?");
        }
        if item_type.is_some() {
            where_clause.push_str(" AND mi.item_type = ?");
        }
        if parent_id.is_some() {
            where_clause.push_str(" AND mi.parent_id = ?");
        }

        let count_sql = format!("SELECT COUNT(*) {where_clause}");
        let mut count_query = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_sql));
        if let Some(library_id) = library_id {
            count_query = count_query.bind(library_id);
        }
        if let Some(item_type) = item_type {
            count_query = count_query.bind(item_type);
        }
        if let Some(parent_id) = parent_id {
            count_query = count_query.bind(parent_id);
        }
        let total = count_query
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let list_sql = format!(
            "SELECT mi.id, mi.library_id, mi.item_type, mi.title, mi.original_title,
                    mi.production_year, mi.parent_id, mi.series_id, mi.season_number,
                    mi.episode_number, mi.runtime_ticks, mi.rating, mi.provider_ids_json,
                    mi.added_at
             {where_clause}
             ORDER BY mi.added_at DESC, mi.id ASC
             LIMIT ? OFFSET ?"
        );
        let mut list_query = self.query_as::<PluginHostItemRow>(sqlx::AssertSqlSafe(list_sql));
        if let Some(library_id) = library_id {
            list_query = list_query.bind(library_id);
        }
        if let Some(item_type) = item_type {
            list_query = list_query.bind(item_type);
        }
        if let Some(parent_id) = parent_id {
            list_query = list_query.bind(parent_id);
        }
        let rows = list_query
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        Ok((rows.into_iter().map(Into::into).collect(), total))
    }

    /// Resolves the primary non-missing media source of an active item for host-controlled sidecar
    /// or chapter writes. Paths returned here stay strictly inside the host and are never sent to
    /// external plugins.
    pub(crate) async fn plugin_host_primary_media_source(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredPluginHostMediaSource>, StorageError> {
        let row: Option<PluginHostMediaSourceRow> = self
            .query_as(
                "SELECT ms.id AS source_id, ms.item_id,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ?
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL
                   AND fe.is_missing = 0
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                 ORDER BY ms.is_default DESC, ms.id ASC
                 LIMIT 1",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row.map(|row| StoredPluginHostMediaSource {
            source_id: row.source_id,
            item_id: row.item_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
        }))
    }

    pub(crate) async fn plugin_host_media_source_for_item(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<Option<StoredPluginHostMediaSource>, StorageError> {
        let Some(media_source_id) = media_source_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return self.plugin_host_primary_media_source(item_id).await;
        };
        let row: Option<PluginHostMediaSourceRow> = self
            .query_as(
                "SELECT ms.id AS source_id, ms.item_id,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ?
                   AND ms.id = ?
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL
                   AND fe.is_missing = 0
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                 LIMIT 1",
            )
            .bind(item_id)
            .bind(media_source_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row.map(|row| StoredPluginHostMediaSource {
            source_id: row.source_id,
            item_id: row.item_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
        }))
    }

    pub(crate) async fn plugin_host_user_and_item_exist(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<bool, StorageError> {
        let user_exists = self
            .query_scalar::<i64>("SELECT 1 FROM users WHERE id = ? LIMIT 1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !user_exists {
            return Ok(false);
        }
        let item_exists = self
            .query_scalar::<i64>(
                "SELECT 1
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ?
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL
                 LIMIT 1",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        Ok(item_exists)
    }

    pub(crate) async fn plugin_host_update_user_playback_progress(
        &self,
        user_id: &str,
        item_id: &str,
        position_ticks: i64,
        played: Option<bool>,
    ) -> Result<(bool, i64), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        match played {
            Some(is_played) => {
                self.query(
                    "INSERT INTO user_item_state (
                        user_id, item_id, is_played, position_ticks, play_count, last_played_at
                     ) VALUES (
                        ?, ?, ?, ?,
                        CASE WHEN ? = 1 THEN 1 ELSE 0 END,
                        unixepoch()
                     )
                     ON CONFLICT(user_id, item_id) DO UPDATE SET
                        is_played = excluded.is_played,
                        position_ticks = excluded.position_ticks,
                        play_count = CASE
                            WHEN excluded.is_played = 1 AND user_item_state.is_played = 0
                            THEN user_item_state.play_count + 1
                            ELSE user_item_state.play_count
                        END,
                        last_played_at = unixepoch(),
                        version = user_item_state.version + 1",
                )
                .bind(user_id)
                .bind(item_id)
                .bind(database_flag(is_played))
                .bind(position_ticks)
                .bind(database_flag(is_played))
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            None => {
                self.query(
                    "INSERT INTO user_item_state (
                        user_id, item_id, position_ticks, last_played_at
                     ) VALUES (?, ?, ?, unixepoch())
                     ON CONFLICT(user_id, item_id) DO UPDATE SET
                        position_ticks = excluded.position_ticks,
                        last_played_at = unixepoch(),
                        version = user_item_state.version + CASE
                            WHEN excluded.position_ticks != user_item_state.position_ticks THEN 1
                            ELSE 0
                        END",
                )
                .bind(user_id)
                .bind(item_id)
                .bind(position_ticks)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        }
        self.refresh_user_series_next_for_item_in(&mut transaction, user_id, item_id)
            .await?;
        let state_row = self
            .query(
                "SELECT is_played, position_ticks
                 FROM user_item_state
                 WHERE user_id = ? AND item_id = ?",
            )
            .bind(user_id)
            .bind(item_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok((
            state_row.get::<i64, _>("is_played") != 0,
            state_row.get::<i64, _>("position_ticks"),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn plugin_host_upsert_external_subtitle(
        &self,
        media_source_id: &str,
        relative_path: &str,
        codec: &str,
        language: Option<&str>,
        title: Option<&str>,
        is_default: bool,
        is_forced: bool,
    ) -> Result<i64, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if is_default {
            self.query(
                "UPDATE media_streams
                 SET is_default = 0, updated_at = unixepoch()
                 WHERE media_source_id = ? AND stream_type = 'SUBTITLE'
                   AND is_external = 1",
            )
            .bind(media_source_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        let existing = self
            .query(
                "SELECT id, stream_index FROM media_streams
                 WHERE media_source_id = ? AND stream_type = 'SUBTITLE'
                   AND is_external = 1 AND external_path = ?
                 ORDER BY stream_index LIMIT 1",
            )
            .bind(media_source_id)
            .bind(relative_path)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let stream_index = if let Some(existing) = existing {
            let stream_index: i64 = existing.get("stream_index");
            self.query(
                "UPDATE media_streams
                 SET codec = ?, language = ?, title = ?,
                     is_default = ?, is_forced = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(codec)
            .bind(language)
            .bind(title)
            .bind(database_flag(is_default))
            .bind(database_flag(is_forced))
            .bind(existing.get::<String, _>("id"))
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            stream_index
        } else {
            let stream_index = self
                .query_scalar::<i64>(
                    "SELECT COALESCE(MAX(stream_index), -1) + 1
                     FROM media_streams WHERE media_source_id = ?",
                )
                .bind(media_source_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO media_streams (
                     id, media_source_id, stream_index, stream_type, codec,
                     language, title, details_json, external_path,
                     is_external, is_default, is_forced
                 ) VALUES (?, ?, ?, 'SUBTITLE', ?, ?, ?, NULL, ?, 1, ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(media_source_id)
            .bind(stream_index)
            .bind(codec)
            .bind(language)
            .bind(title)
            .bind(relative_path)
            .bind(database_flag(is_default))
            .bind(database_flag(is_forced))
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            stream_index
        };
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(stream_index)
    }

    pub(crate) async fn plugin_host_update_item_rating(
        &self,
        item_id: &str,
        rating: f64,
        rating_source: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE media_items
             SET rating = ?, rating_source = ?
             WHERE id = ?
               AND removed_at IS NULL
               AND merged_into_item_id IS NULL",
        )
        .bind(rating)
        .bind(rating_source)
        .bind(item_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }
}
