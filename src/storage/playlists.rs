use super::*;

/// Deterministic synthetic Emby library ID used for the virtual `"播放列表"` (`playlists`) view.
/// Never persisted in `libraries`; mirrors `GLOBAL_COLLECTION_LIBRARY_ID`.
pub(crate) const GLOBAL_PLAYLIST_LIBRARY_ID: &str = "00000000-0000-7000-8000-000000000539";

/// Hard upper bound on entries in a single playlist so reads, ACL filtering, and transactional
/// re-indexing stay bounded on both SQLite and PostgreSQL.
pub(crate) const PLAYLIST_MAX_ITEMS: usize = 2_000;

const PLAYLIST_INSERT_CHUNK_SIZE: usize = 500;
const PLAYLIST_DELETE_CHUNK_SIZE: usize = 500;

#[derive(Clone, Debug)]
pub(crate) struct StoredPlaylist {
    pub(crate) id: String,
    pub(crate) owner_user_id: String,
    pub(crate) name: String,
    pub(crate) sort_name: String,
    pub(crate) overview: Option<String>,
    pub(crate) media_type: String,
    pub(crate) is_public: bool,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredPlaylistEntry {
    pub(crate) id: String,
    pub(crate) media_item_id: String,
}

pub(crate) struct NewPlaylist {
    pub(crate) owner_user_id: String,
    pub(crate) name: String,
    pub(crate) sort_name: String,
    pub(crate) overview: Option<String>,
    pub(crate) media_type: String,
    pub(crate) is_public: bool,
}

pub(crate) struct PlaylistUpdate {
    pub(crate) name: Option<String>,
    pub(crate) sort_name: Option<String>,
    pub(crate) overview: Option<Option<String>>,
    pub(crate) is_public: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlaylistAppendResult {
    NotFound,
    LimitExceeded,
    Appended,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlaylistMoveResult {
    PlaylistNotFound,
    EntryNotFound,
    Moved,
}

#[derive(sqlx::FromRow)]
struct PlaylistRow {
    id: String,
    owner_user_id: String,
    name: String,
    sort_name: String,
    overview: Option<String>,
    media_type: String,
    is_public: i64,
    created_at: i64,
    updated_at: i64,
}

impl PlaylistRow {
    fn into_stored(self) -> StoredPlaylist {
        StoredPlaylist {
            id: self.id,
            owner_user_id: self.owner_user_id,
            name: self.name,
            sort_name: self.sort_name,
            overview: self.overview,
            media_type: self.media_type,
            is_public: self.is_public != 0,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct PlaylistEntryRow {
    id: String,
    media_item_id: String,
    position: i64,
}

impl PlaylistEntryRow {
    fn into_stored(self) -> StoredPlaylistEntry {
        StoredPlaylistEntry {
            id: self.id,
            media_item_id: self.media_item_id,
        }
    }
}

impl Database {
    async fn insert_playlist_items_chunked(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        playlist_id: &str,
        media_item_ids: &[String],
        start_position: i64,
        added_at: i64,
    ) -> Result<(), StorageError> {
        let mut next_position = start_position;
        for chunk in media_item_ids.chunks(PLAYLIST_INSERT_CHUNK_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values_clause = std::iter::repeat_n("(?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO playlist_items (id, playlist_id, media_item_id, position, added_at)
                 VALUES {values_clause}"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for media_item_id in chunk {
                let entry_id = Uuid::now_v7().to_string();
                statement = statement
                    .bind(entry_id)
                    .bind(playlist_id)
                    .bind(media_item_id)
                    .bind(next_position)
                    .bind(added_at);
                next_position = next_position.saturating_add(1);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    async fn renumber_playlist_entries_in_tx(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        playlist_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "WITH renumbered AS (
                 SELECT id,
                        ROW_NUMBER() OVER (ORDER BY position ASC, id ASC) - 1 AS new_position
                 FROM playlist_items
                 WHERE playlist_id = ?
             )
             UPDATE playlist_items
             SET position = (SELECT r.new_position FROM renumbered r WHERE r.id = playlist_items.id)
             WHERE playlist_id = ?
               AND EXISTS (
                   SELECT 1 FROM renumbered r
                   WHERE r.id = playlist_items.id
                     AND r.new_position <> playlist_items.position
               )",
        )
        .bind(playlist_id)
        .bind(playlist_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn count_visible_playlists(
        &self,
        user_id: &str,
        is_admin: bool,
    ) -> Result<i64, StorageError> {
        if is_admin {
            self.query_scalar::<i64>("SELECT COUNT(*) FROM playlists")
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        } else {
            self.query_scalar::<i64>(
                "SELECT COUNT(*) FROM playlists WHERE owner_user_id = ? OR is_public = 1",
            )
            .bind(user_id)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())
        }
    }

    pub(crate) async fn list_visible_playlists_page(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredPlaylist>, i64), StorageError> {
        let offset = offset.max(0);
        let limit = limit.clamp(1, 200);
        let total = self.count_visible_playlists(user_id, is_admin).await?;
        let rows = if is_admin {
            self.query_as::<PlaylistRow>(
                "SELECT id, owner_user_id, name, sort_name, overview, media_type,
                        is_public, created_at, updated_at
                 FROM playlists
                 ORDER BY sort_name ASC, id ASC
                 LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        } else {
            self.query_as::<PlaylistRow>(
                "SELECT id, owner_user_id, name, sort_name, overview, media_type,
                        is_public, created_at, updated_at
                 FROM playlists
                 WHERE owner_user_id = ? OR is_public = 1
                 ORDER BY sort_name ASC, id ASC
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        };
        Ok((
            rows.into_iter().map(PlaylistRow::into_stored).collect(),
            total,
        ))
    }

    pub(crate) async fn find_playlist_by_id(
        &self,
        playlist_id: &str,
    ) -> Result<Option<StoredPlaylist>, StorageError> {
        self.query_as::<PlaylistRow>(
            "SELECT id, owner_user_id, name, sort_name, overview, media_type,
                    is_public, created_at, updated_at
             FROM playlists
             WHERE id = ?",
        )
        .bind(playlist_id)
        .fetch_optional(self.read_pool())
        .await
        .map(|row| row.map(PlaylistRow::into_stored))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_playlist_entries(
        &self,
        playlist_id: &str,
    ) -> Result<Vec<StoredPlaylistEntry>, StorageError> {
        let rows = self
            .query_as::<PlaylistEntryRow>(
                "SELECT id, media_item_id, position
                 FROM playlist_items
                 WHERE playlist_id = ?
                 ORDER BY position ASC, id ASC
                 LIMIT ?",
            )
            .bind(playlist_id)
            .bind(PLAYLIST_MAX_ITEMS as i64)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(PlaylistEntryRow::into_stored)
            .collect())
    }

    pub(crate) async fn create_playlist_with_items(
        &self,
        input: NewPlaylist,
        media_item_ids: &[String],
    ) -> Result<StoredPlaylist, StorageError> {
        let now = current_unix_timestamp();
        let id = Uuid::now_v7().to_string();
        let is_public_int = if input.is_public { 1i64 } else { 0i64 };
        let mut transaction = self.begin_immediate_write_transaction().await?;
        self.query(
            "INSERT INTO playlists (
                 id, owner_user_id, name, sort_name, overview, media_type,
                 is_public, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&input.owner_user_id)
        .bind(&input.name)
        .bind(&input.sort_name)
        .bind(input.overview.as_deref())
        .bind(&input.media_type)
        .bind(is_public_int)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;

        let bounded_count = media_item_ids.len().min(PLAYLIST_MAX_ITEMS);
        self.insert_playlist_items_chunked(
            &mut transaction,
            &id,
            &media_item_ids[..bounded_count],
            0,
            now,
        )
        .await?;

        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(StoredPlaylist {
            id,
            owner_user_id: input.owner_user_id,
            name: input.name,
            sort_name: input.sort_name,
            overview: input.overview,
            media_type: input.media_type,
            is_public: input.is_public,
            created_at: now,
            updated_at: now,
        })
    }

    pub(crate) async fn update_playlist_metadata(
        &self,
        playlist_id: &str,
        update: PlaylistUpdate,
    ) -> Result<bool, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let Some(existing) = self
            .query_as::<PlaylistRow>(
                "SELECT id, owner_user_id, name, sort_name, overview, media_type,
                        is_public, created_at, updated_at
                 FROM playlists
                 WHERE id = ?",
            )
            .bind(playlist_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(false);
        };
        let next_name = update.name.unwrap_or(existing.name);
        let next_sort_name = update.sort_name.unwrap_or(existing.sort_name);
        let next_overview = update.overview.unwrap_or(existing.overview);
        let next_is_public = match update.is_public {
            Some(true) => 1i64,
            Some(false) => 0i64,
            None => existing.is_public,
        };
        self.query(
            "UPDATE playlists
             SET name = ?, sort_name = ?, overview = ?, is_public = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&next_name)
        .bind(&next_sort_name)
        .bind(next_overview.as_deref())
        .bind(next_is_public)
        .bind(now)
        .bind(playlist_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let deleted = self
            .query("DELETE FROM playlists WHERE id = ?")
            .bind(playlist_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(deleted > 0)
    }

    pub(crate) async fn append_playlist_items(
        &self,
        playlist_id: &str,
        media_item_ids: &[String],
    ) -> Result<PlaylistAppendResult, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let exists = self
            .query_scalar::<i64>("SELECT COUNT(*) FROM playlists WHERE id = ?")
            .bind(playlist_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if exists == 0 {
            return Ok(PlaylistAppendResult::NotFound);
        }
        if media_item_ids.is_empty() {
            return Ok(PlaylistAppendResult::Appended);
        }
        let current_count = self
            .query_scalar::<i64>("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = ?")
            .bind(playlist_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let current_count_usize = usize::try_from(current_count.max(0)).unwrap_or(usize::MAX);
        if current_count_usize.saturating_add(media_item_ids.len()) > PLAYLIST_MAX_ITEMS {
            return Ok(PlaylistAppendResult::LimitExceeded);
        }
        let next_start = self
            .query_scalar::<i64>(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_items WHERE playlist_id = ?",
            )
            .bind(playlist_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.insert_playlist_items_chunked(
            &mut transaction,
            playlist_id,
            media_item_ids,
            next_start,
            now,
        )
        .await?;
        self.query("UPDATE playlists SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(playlist_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(PlaylistAppendResult::Appended)
    }

    pub(crate) async fn remove_playlist_entries(
        &self,
        playlist_id: &str,
        entry_ids: &[String],
    ) -> Result<bool, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let exists = self
            .query_scalar::<i64>("SELECT COUNT(*) FROM playlists WHERE id = ?")
            .bind(playlist_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if exists == 0 {
            return Ok(false);
        }
        if entry_ids.is_empty() {
            return Ok(true);
        }
        let mut unique_ids: Vec<&str> = entry_ids.iter().map(String::as_str).collect();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        let mut removed_total = 0_u64;
        for chunk in unique_ids.chunks(PLAYLIST_DELETE_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "DELETE FROM playlist_items
                 WHERE playlist_id = ?
                   AND id IN ({placeholders})"
            );
            let mut statement = self
                .query_dynamic(sqlx::AssertSqlSafe(sql))
                .bind(playlist_id);
            for entry_id in chunk {
                statement = statement.bind(*entry_id);
            }
            let deleted = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            removed_total = removed_total.saturating_add(deleted);
        }
        if removed_total > 0 {
            self.renumber_playlist_entries_in_tx(&mut transaction, playlist_id)
                .await?;
            self.query("UPDATE playlists SET updated_at = ? WHERE id = ?")
                .bind(now)
                .bind(playlist_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn move_playlist_entry(
        &self,
        playlist_id: &str,
        entry_or_media_id: &str,
        new_index: usize,
    ) -> Result<PlaylistMoveResult, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let exists = self
            .query_scalar::<i64>("SELECT COUNT(*) FROM playlists WHERE id = ?")
            .bind(playlist_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if exists == 0 {
            return Ok(PlaylistMoveResult::PlaylistNotFound);
        }
        let entries = self
            .query_as::<PlaylistEntryRow>(
                "SELECT id, media_item_id, position
                 FROM playlist_items
                 WHERE playlist_id = ?
                 ORDER BY position ASC, id ASC",
            )
            .bind(playlist_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some(current_idx) = entries
            .iter()
            .position(|entry| entry.id == entry_or_media_id)
            .or_else(|| {
                entries
                    .iter()
                    .position(|entry| entry.media_item_id == entry_or_media_id)
            })
        else {
            return Ok(PlaylistMoveResult::EntryNotFound);
        };
        let target_idx = new_index.min(entries.len().saturating_sub(1));
        if current_idx != target_idx {
            let is_contiguous = entries
                .iter()
                .enumerate()
                .all(|(idx, entry)| entry.position == idx as i64);
            if !is_contiguous {
                // Heal any gaps left by `ON DELETE CASCADE` so the 2-statement range shift below
                // operates on exact contiguous 0..N positions without violating `position >= 0`.
                self.renumber_playlist_entries_in_tx(&mut transaction, playlist_id)
                    .await?;
            }
            let moved_id = &entries[current_idx].id;
            let from_pos = current_idx as i64;
            let to_pos = target_idx as i64;
            // `playlist_items` has a non-unique index on `(playlist_id, position, id)` and
            // `CHECK (position >= 0)`, so shifting the affected range by +1/-1 and then placing
            // the moved row is collision-free and preserves `position >= 0` at every step.
            if to_pos < from_pos {
                self.query(
                    "UPDATE playlist_items
                     SET position = position + 1
                     WHERE playlist_id = ?
                       AND position >= ?
                       AND position < ?",
                )
                .bind(playlist_id)
                .bind(to_pos)
                .bind(from_pos)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            } else {
                self.query(
                    "UPDATE playlist_items
                     SET position = position - 1
                     WHERE playlist_id = ?
                       AND position > ?
                       AND position <= ?",
                )
                .bind(playlist_id)
                .bind(from_pos)
                .bind(to_pos)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query("UPDATE playlist_items SET position = ? WHERE id = ? AND playlist_id = ?")
                .bind(to_pos)
                .bind(moved_id)
                .bind(playlist_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("UPDATE playlists SET updated_at = ? WHERE id = ?")
                .bind(now)
                .bind(playlist_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(PlaylistMoveResult::Moved)
    }

    /// Expands a container media item (`SERIES`, `SEASON`, or non-global `BOX_SET`) into ordered
    /// playable leaf item IDs (`MOVIE`, `EPISODE`, `VIDEO`) bounded by `limit`.
    /// Callers MUST verify library ACL and content restrictions on the returned IDs.
    pub(crate) async fn list_container_playable_item_ids(
        &self,
        container_id: &str,
        container_type: &str,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let limit = limit.clamp(1, PLAYLIST_MAX_ITEMS as i64);
        match container_type {
            "SERIES" => self
                .query_scalar::<String>(
                    "SELECT id
                     FROM media_items
                     WHERE series_id = ?
                       AND item_type = 'EPISODE'
                       AND removed_at IS NULL
                       AND has_available_source = 1
                     ORDER BY COALESCE(season_number, 0) ASC,
                              COALESCE(episode_number, 0) ASC,
                              sort_title ASC,
                              id ASC
                     LIMIT ?",
                )
                .bind(container_id)
                .bind(limit)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err()),
            "SEASON" => self
                .query_scalar::<String>(
                    "SELECT id
                     FROM media_items
                     WHERE parent_id = ?
                       AND item_type = 'EPISODE'
                       AND removed_at IS NULL
                       AND has_available_source = 1
                     ORDER BY COALESCE(episode_number, 0) ASC,
                              sort_title ASC,
                              id ASC
                     LIMIT ?",
                )
                .bind(container_id)
                .bind(limit)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err()),
            "BOX_SET" => self
                .query_scalar::<String>(
                    "SELECT ci.item_id
                     FROM collection_items ci
                     JOIN media_items m ON m.id = ci.item_id
                     WHERE ci.collection_id = ?
                       AND m.removed_at IS NULL
                       AND m.has_available_source = 1
                       AND m.item_type IN ('MOVIE', 'EPISODE', 'VIDEO')
                     ORDER BY ci.sort_order ASC, m.sort_title ASC, m.id ASC
                     LIMIT ?",
                )
                .bind(container_id)
                .bind(limit)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err()),
            _ => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn batched_playlist_writes_stay_bounded_and_preserve_ordering()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .insert_user("pl-u", "pl-u", "Playlist User", "hash", false, true)
            .await?;
        database
            .query("INSERT INTO libraries (id, name, kind, is_enabled) VALUES ('pl-lib', 'Movies', 'MOVIE', 1)")
            .execute(database.pool())
            .await?;

        let mut item_ids = Vec::with_capacity(620);
        for i in 0..620_usize {
            let id = format!("pl-item-{i:04}");
            database
                .query(
                    "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status, has_available_source)
                     VALUES (?, 'pl-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
                )
                .bind(&id)
                .bind(format!("Movie {i:04}"))
                .bind(format!("movie {i:04}"))
                .execute(database.pool())
                .await?;
            item_ids.push(id);
        }

        // Create with 550 items -> 2 chunked INSERTs (500 + 50) + 1 playlist INSERT = 3 statements.
        database.reset_query_count();
        let created = database
            .create_playlist_with_items(
                NewPlaylist {
                    owner_user_id: "pl-u".to_owned(),
                    name: "Big List".to_owned(),
                    sort_name: "big list".to_owned(),
                    overview: None,
                    media_type: "Video".to_owned(),
                    is_public: false,
                },
                &item_ids[..550],
            )
            .await?;
        assert!(
            database.query_count() <= 5,
            "create_playlist_with_items must batch inserts, got {} queries",
            database.query_count()
        );

        // Append 70 more items -> 1 chunked INSERT.
        database.reset_query_count();
        let appended = database
            .append_playlist_items(&created.id, &item_ids[550..])
            .await?;
        assert_eq!(appended, PlaylistAppendResult::Appended);
        assert!(
            database.query_count() <= 6,
            "append_playlist_items must batch inserts, got {} queries",
            database.query_count()
        );

        let entries = database.list_playlist_entries(&created.id).await?;
        assert_eq!(entries.len(), 620);
        assert_eq!(entries[0].media_item_id, "pl-item-0000");
        assert_eq!(entries[619].media_item_id, "pl-item-0619");

        // Move last entry to index 0 (2-statement range shift).
        database.reset_query_count();
        let moved_up = database
            .move_playlist_entry(&created.id, &entries[619].id, 0)
            .await?;
        assert_eq!(moved_up, PlaylistMoveResult::Moved);
        assert!(
            database.query_count() <= 6,
            "move_playlist_entry up must use range shift, got {} queries",
            database.query_count()
        );
        let after_up = database.list_playlist_entries(&created.id).await?;
        assert_eq!(after_up[0].media_item_id, "pl-item-0619");
        assert_eq!(after_up[1].media_item_id, "pl-item-0000");

        // Move index 0 down to index 10.
        database.reset_query_count();
        let moved_down = database
            .move_playlist_entry(&created.id, &after_up[0].id, 10)
            .await?;
        assert_eq!(moved_down, PlaylistMoveResult::Moved);
        assert!(
            database.query_count() <= 6,
            "move_playlist_entry down must use range shift, got {} queries",
            database.query_count()
        );
        let after_down = database.list_playlist_entries(&created.id).await?;
        assert_eq!(after_down[10].media_item_id, "pl-item-0619");
        assert_eq!(after_down[0].media_item_id, "pl-item-0000");

        // Cascade-delete an item to introduce a gap, then move across the gap safely.
        database
            .query("DELETE FROM media_items WHERE id = 'pl-item-0002'")
            .execute(database.pool())
            .await?;
        let after_cascade = database.list_playlist_entries(&created.id).await?;
        assert_eq!(after_cascade.len(), 619);
        assert_eq!(
            database
                .move_playlist_entry(&created.id, &after_cascade[5].id, 1)
                .await?,
            PlaylistMoveResult::Moved
        );
        let after_gap_move = database.list_playlist_entries(&created.id).await?;
        assert_eq!(after_gap_move[1].id, after_cascade[5].id);

        // Chunked DELETE of 520 entries + 1-statement renumber.
        let to_remove: Vec<String> = after_gap_move[..520]
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        database.reset_query_count();
        assert!(
            database
                .remove_playlist_entries(&created.id, &to_remove)
                .await?
        );
        assert!(
            database.query_count() <= 6,
            "remove_playlist_entries must chunk deletes + single renumber, got {} queries",
            database.query_count()
        );
        let remaining = database.list_playlist_entries(&created.id).await?;
        assert_eq!(remaining.len(), 99);
        assert_eq!(remaining[0].id, after_gap_move[520].id);

        Ok(())
    }
}
