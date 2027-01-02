use super::*;
use crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE;

impl Database {
    pub(crate) async fn find_media_item(
        &self,
        library_id: &str,
        sort_title: &str,
        production_year: Option<i64>,
    ) -> Result<Option<StoredMediaItem>, StorageError> {
        let row = match production_year {
            Some(year) => {
                self.query(
                    "SELECT COALESCE(merged_into_item_id, id) AS id
                     FROM media_items
                     WHERE library_id = ? AND item_type = 'MOVIE'
                       AND sort_title = ? AND production_year = ?
                     ORDER BY CASE WHEN merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                              CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
                     LIMIT 1",
                )
                .bind(library_id)
                .bind(sort_title)
                .bind(year)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query(
                    "SELECT COALESCE(merged_into_item_id, id) AS id
                     FROM media_items
                     WHERE library_id = ? AND item_type = 'MOVIE'
                       AND sort_title = ? AND production_year IS NULL
                     ORDER BY CASE WHEN merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                              CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
                     LIMIT 1",
                )
                .bind(library_id)
                .bind(sort_title)
                .fetch_optional(&self.pool)
                .await
            }
        };
        row.map_err(self.sqlx_err())?
            .map(stored_media_item)
            .transpose()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn movie_metadata_identity_conflict(
        &self,
        item_id: &str,
        sort_title: &str,
        production_year: i64,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>(
            "SELECT conflicting_item.id
             FROM media_items current_item
             JOIN media_items conflicting_item
               ON conflicting_item.library_id = current_item.library_id
              AND conflicting_item.id <> current_item.id
              AND conflicting_item.item_type = 'MOVIE'
              AND conflicting_item.sort_title = ?
              AND conflicting_item.production_year = ?
              AND conflicting_item.removed_at IS NULL
              AND conflicting_item.has_available_source = 1
              AND (
                  current_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS DISTINCT FROM current_item.parent_id
              )
             WHERE current_item.id = ?
               AND current_item.item_type = 'MOVIE'
               AND current_item.removed_at IS NULL
             ORDER BY conflicting_item.id
             LIMIT 1",
        )
        .bind(sort_title)
        .bind(production_year)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn movie_metadata_pending_identity_conflict(
        &self,
        item_id: &str,
        pending_item_ids: &[String],
    ) -> Result<Option<String>, StorageError> {
        if pending_item_ids.is_empty() {
            return Ok(None);
        }
        let placeholders = sql_placeholders(pending_item_ids.len());
        let query = format!(
            "SELECT conflicting_item.id
             FROM media_items current_item
             JOIN media_items conflicting_item
               ON conflicting_item.library_id = current_item.library_id
              AND conflicting_item.id <> current_item.id
              AND conflicting_item.id IN ({placeholders})
              AND conflicting_item.item_type = 'MOVIE'
              AND conflicting_item.removed_at IS NULL
              AND conflicting_item.has_available_source = 1
              AND (
                  current_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS DISTINCT FROM current_item.parent_id
              )
             WHERE current_item.id = ?
               AND current_item.item_type = 'MOVIE'
               AND current_item.removed_at IS NULL
             ORDER BY conflicting_item.id
             LIMIT 1"
        );
        let mut statement = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(query));
        for pending_item_id in pending_item_ids {
            statement = statement.bind(pending_item_id);
        }
        statement
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    /// Batched existence lookup for legacy episode/season/series `identity_key`s, mirroring
    /// `find_media_item_by_identity(...).is_some()` on `self.read_pool()`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn find_legacy_episode_identities_batch(
        &self,
        identity_keys: &[String],
    ) -> Result<HashSet<String>, StorageError> {
        let mut found = HashSet::new();
        if identity_keys.is_empty() {
            return Ok(found);
        }
        let mut unique_keys = identity_keys.to_vec();
        unique_keys.sort_unstable();
        unique_keys.dedup();

        for chunk in unique_keys.chunks(DEFAULT_SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT DISTINCT source_item.identity_key
                 FROM media_items source_item
                 JOIN media_items target_item
                   ON target_item.id = COALESCE(source_item.merged_into_item_id, source_item.id)
                 WHERE source_item.identity_key IN ({placeholders})"
            );
            let mut statement = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(sql));
            for key in chunk {
                statement = statement.bind(key);
            }
            let rows = statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            found.extend(rows);
        }
        Ok(found)
    }

    pub(crate) async fn find_media_item_by_identity(
        &self,
        identity_key: &str,
    ) -> Result<Option<StoredMediaItem>, StorageError> {
        let Some(row) = self
            .query_as::<IdentityLookupRow>(
                "SELECT target_item.id AS id,
                        target_item.merged_into_item_id AS merged_into_item_id
                 FROM media_items source_item
                 JOIN media_items target_item
                   ON target_item.id = COALESCE(source_item.merged_into_item_id, source_item.id)
                 WHERE source_item.identity_key = ?
                 ORDER BY CASE WHEN source_item.merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                          CASE WHEN target_item.removed_at IS NULL THEN 0 ELSE 1 END,
                          target_item.id
                 LIMIT 1",
            )
            .bind(identity_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let mut current_id = row.id;
        let mut next_merged = row.merged_into_item_id;
        let mut visited = HashSet::from([current_id.clone()]);
        for _ in 0..MAX_MERGED_ITEM_RESOLUTION_HOPS {
            let Some(next_id) = next_merged.take() else {
                break;
            };
            if !visited.insert(next_id.clone()) {
                break;
            }
            let Some(next_row) = self
                .query_as::<IdentityLookupRow>(
                    "SELECT id, merged_into_item_id
                     FROM media_items
                     WHERE id = ?
                     LIMIT 1",
                )
                .bind(&next_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            else {
                break;
            };
            current_id = next_row.id;
            next_merged = next_row.merged_into_item_id;
        }
        Ok(Some(StoredMediaItem { id: current_id }))
    }

    pub(crate) async fn find_existing_season_for_series(
        &self,
        series_id: &str,
        season_number: i64,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>(
            "SELECT id
             FROM media_items
             WHERE item_type = 'SEASON'
               AND series_id = ?
               AND season_number = ?
               AND merged_into_item_id IS NULL
             ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
             LIMIT 1",
        )
        .bind(series_id)
        .bind(season_number)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_existing_episode_for_season_from_other_identity(
        &self,
        season_id: &str,
        episode_number: i64,
        incoming_identity_key: &str,
    ) -> Result<Option<String>, StorageError> {
        let rows = self
            .query_as::<ExistingSeasonEpisodeIdentityRow>(
                "SELECT id, identity_key
                 FROM media_items
                 WHERE item_type = 'EPISODE'
                   AND parent_id = ?
                   AND episode_number = ?
                   AND merged_into_item_id IS NULL
                 ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id",
            )
            .bind(season_id)
            .bind(episode_number)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().find_map(|row| {
            (!episode_identities_share_base(row.identity_key.as_deref(), incoming_identity_key))
                .then_some(row.id)
        }))
    }

    pub(crate) async fn adopt_media_item_identity(
        &self,
        item_id: &str,
        identity_key: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let occupied = self
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM media_items
                 WHERE identity_key = ? AND id <> ?",
            )
            .bind(identity_key)
            .bind(item_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if occupied != 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.query(
            "UPDATE media_items
             SET identity_key = ?, removed_at = NULL, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(identity_key)
        .bind(item_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(true)
    }

    pub(crate) async fn repair_episode_hierarchy_identities(
        &self,
        episode_id: &str,
        series_identity: &str,
        season_identity: &str,
        episode_identity: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        let hierarchy = self
            .query_as::<(String, String, String)>(
                "SELECT episode.id, season.id, series.id
                 FROM media_items episode
                 JOIN media_items season
                   ON season.id = episode.parent_id AND season.item_type = 'SEASON'
                 JOIN media_items series
                   ON series.id = episode.series_id AND series.item_type = 'SERIES'
                 WHERE episode.id = ? AND episode.item_type = 'EPISODE'",
            )
            .bind(episode_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((episode_id, season_id, series_id)) = hierarchy else {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        };

        let conflicts = self
            .query_scalar::<i64>(
                "SELECT COUNT(*)
                 FROM media_items
                 WHERE identity_key IN (?, ?, ?)
                   AND id NOT IN (?, ?, ?)",
            )
            .bind(series_identity)
            .bind(season_identity)
            .bind(episode_identity)
            .bind(&series_id)
            .bind(&season_id)
            .bind(&episode_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if conflicts != 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        for (item_id, identity_key) in [
            (&series_id, series_identity),
            (&season_id, season_identity),
            (&episode_id, episode_identity),
        ] {
            self.query(
                "UPDATE media_items
                 SET identity_key = ?, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(identity_key)
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(true)
    }

    /// Role the owning library assigned to one scraper. Unknown scrapers (for
    /// example a provider name that is not a configured plugin) return `None`
    /// so callers can keep their pre-existing permissive behaviour.
    pub(crate) async fn find_item_scraper_role(
        &self,
        item_id: &str,
        scraper_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_as::<ScraperRoleRow>(
            "SELECT library_scrapers.role AS role
             FROM library_scrapers
             JOIN media_items ON media_items.library_id = library_scrapers.library_id
             WHERE media_items.id = ? AND library_scrapers.scraper_id = ?
             LIMIT 1",
        )
        .bind(item_id)
        .bind(scraper_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(|row| row.role))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_metadata(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaMetadata>, StorageError> {
        let mut metadata = self
            .list_media_item_metadata_by_ids(&[item_id.to_owned()])
            .await?;
        Ok(metadata.remove(item_id))
    }

    pub(crate) async fn find_media_item_provider_ids_json(
        &self,
        item_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<Option<String>>(
            "SELECT provider_ids_json
             FROM media_items
             WHERE id = ?
             LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(Option::flatten)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_metadata_with_active_state(
        &self,
        item_id: &str,
    ) -> Result<Option<(StoredMediaMetadata, bool)>, StorageError> {
        let mut rows = self
            .list_media_item_metadata_rows_by_ids(&[item_id.to_owned()])
            .await?;
        let Some(row) = rows.pop() else {
            return Ok(None);
        };
        let is_active = row.is_active != 0;
        Ok(Some((stored_media_metadata(row), is_active)))
    }

    pub(crate) async fn list_media_item_metadata_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaMetadata>, StorageError> {
        let rows = self.list_media_item_metadata_rows_by_ids(item_ids).await?;
        let mut metadata = HashMap::with_capacity(rows.len());
        for row in rows {
            let item_id = row.item_id.clone();
            metadata.insert(item_id, stored_media_metadata(row));
        }
        Ok(metadata)
    }

    pub(crate) async fn list_active_media_item_metadata_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaMetadata>, StorageError> {
        let rows = self.list_media_item_metadata_rows_by_ids(item_ids).await?;
        let mut metadata = HashMap::with_capacity(rows.len());
        for row in rows {
            if row.is_active == 0 {
                continue;
            }
            let item_id = row.item_id.clone();
            metadata.insert(item_id, stored_media_metadata(row));
        }
        Ok(metadata)
    }

    pub(super) async fn list_media_item_metadata_rows_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<MediaMetadataRow>, StorageError> {
        self.fetch_all_by_chunked_ids::<MediaMetadataRow, _>(
            item_ids,
            DEFAULT_SQL_IN_CHUNK_SIZE,
            |placeholders| {
                format!(
                    "SELECT mi.id AS item_id, mi.library_id AS library_id, mi.item_type, mi.title, mi.original_title, mi.overview,
                            mi.production_year, mi.premiere_date, mi.last_air_date, mi.status,
                            mi.original_language, mi.rating, mi.provider_ids_json,
                            mi.metadata_scraper_id, mi.identification_status,
                            mi.metadata_provenance_json, mi.locked_fields_json,
                            cache.json AS nfo_metadata_json, mi.metadata_fingerprint,
                            mi.nfo_collection_reference_key, mi.series_id,
                            collection_reference.movie_provider AS collection_movie_provider,
                            collection_reference.movie_provider_id AS collection_movie_provider_id,
                            collection_reference.collection_provider AS collection_provider,
                            collection_reference.collection_provider_id AS collection_provider_id,
                            mi.season_number, mi.episode_number,
                            series.title AS series_title,
                            series.production_year AS series_production_year,
                            series.provider_ids_json AS series_provider_ids_json,
                            series.metadata_scraper_id AS series_metadata_scraper_id,
                            libraries.scraper_id AS scraper_id,
                            CAST(CASE WHEN mi.removed_at IS NULL AND mi.merged_into_item_id IS NULL
                                 THEN 1 ELSE 0 END AS BIGINT) AS is_active
                     FROM media_items mi
                     LEFT JOIN media_item_nfo_cache cache ON cache.item_id = mi.id
                     LEFT JOIN collection_item_references collection_reference
                       ON collection_reference.item_id = mi.id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     LEFT JOIN libraries ON libraries.id = mi.library_id
                     WHERE mi.id IN ({placeholders})"
                )
            },
        )
        .await
    }

    pub(crate) async fn list_active_media_item_metadata_with_libraries(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (String, StoredMediaMetadata)>, StorageError> {
        let mut metadata = HashMap::with_capacity(item_ids.len());
        for row in self
            .fetch_all_by_chunked_ids::<MediaMetadataRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT mi.id AS item_id, mi.library_id AS library_id,
                                mi.item_type, mi.title, mi.original_title, mi.overview,
                                mi.production_year, mi.premiere_date, mi.last_air_date, mi.status,
                                mi.original_language, mi.rating, mi.provider_ids_json,
                                mi.metadata_scraper_id, mi.identification_status,
                                mi.metadata_provenance_json, mi.locked_fields_json,
                                cache.json AS nfo_metadata_json, mi.metadata_fingerprint,
                                mi.nfo_collection_reference_key, mi.series_id,
                                collection_reference.movie_provider AS collection_movie_provider,
                                collection_reference.movie_provider_id AS collection_movie_provider_id,
                                collection_reference.collection_provider AS collection_provider,
                                collection_reference.collection_provider_id AS collection_provider_id,
                                mi.season_number, mi.episode_number,
                                series.title AS series_title,
                                series.production_year AS series_production_year,
                                series.provider_ids_json AS series_provider_ids_json,
                                series.metadata_scraper_id AS series_metadata_scraper_id,
                                libraries.scraper_id AS scraper_id,
                                CAST(1 AS BIGINT) AS is_active
                         FROM media_items mi
                         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = mi.id
                         JOIN libraries
                           ON libraries.id = mi.library_id AND libraries.is_enabled = 1
                         LEFT JOIN collection_item_references collection_reference
                           ON collection_reference.item_id = mi.id
                         LEFT JOIN media_items series ON series.id = mi.series_id
                         WHERE mi.id IN ({placeholders})
                           AND mi.removed_at IS NULL
                           AND mi.merged_into_item_id IS NULL"
                    )
                },
            )
            .await?
        {
            let item_id = row.item_id.clone();
            let library_id = row.library_id.clone();
            metadata.insert(item_id, (library_id, stored_media_metadata(row)));
        }
        Ok(metadata)
    }

    pub(crate) async fn list_metadata_refresh_item_ids(
        &self,
        item_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let item_type = self
            .query_scalar::<String>(
                "SELECT item_type FROM media_items
             WHERE id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let Some(item_type) = item_type else {
            return Ok(Vec::new());
        };
        let query = match item_type.as_str() {
            "SERIES" => {
                "SELECT id FROM media_items
                 WHERE removed_at IS NULL AND merged_into_item_id IS NULL AND (id = ? OR series_id = ?)
                 ORDER BY CASE item_type WHEN 'SERIES' THEN 0 WHEN 'SEASON' THEN 1 ELSE 2 END,
                          season_number, episode_number, id"
            }
            "SEASON" => {
                "SELECT id FROM media_items
                 WHERE removed_at IS NULL AND merged_into_item_id IS NULL AND (id = ? OR parent_id = ?)
                 ORDER BY CASE item_type WHEN 'SEASON' THEN 0 ELSE 1 END,
                          episode_number, id"
            }
            _ => {
                "SELECT id FROM media_items WHERE id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL"
            }
        };
        let mut query = self.query_scalar::<String>(query).bind(item_id);
        if matches!(item_type.as_str(), "SERIES" | "SEASON") {
            query = query.bind(item_id);
        }
        query.fetch_all(&self.pool).await.map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_image_identity(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredImageIdentity>, StorageError> {
        self.query_as::<ImageIdentityRow>(
            "SELECT mi.item_type, mi.original_language AS item_original_language, mi.provider_ids_json,
                    series.original_language AS series_original_language,
                    series.provider_ids_json AS series_provider_ids_json,
                    COALESCE(series.metadata_scraper_id, l.scraper_id) AS series_scraper_id,
                    mi.season_number, mi.episode_number,
                    COALESCE(mi.metadata_scraper_id, l.scraper_id) AS scraper_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id
             LEFT JOIN media_items series
               ON series.id = COALESCE(mi.series_id, mi.parent_id)
             WHERE mi.id = ? AND mi.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredImageIdentity::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_movie_identity(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMovieIdentity>, StorageError> {
        self.query_as::<MovieIdentityRow>(
            "SELECT mi.library_id, mi.provider_ids_json,
                    COALESCE(mi.metadata_scraper_id, l.scraper_id) AS scraper_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id
             WHERE mi.id = ? AND mi.item_type = 'MOVIE' AND mi.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| {
            row.and_then(|row| {
                let provider =
                    first_provider_id(row.provider_ids_json, None, row.scraper_id.as_deref())?;
                Some(StoredMovieIdentity {
                    library_id: row.library_id,
                    provider_name: provider.0,
                    provider_id: provider.1,
                })
            })
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_recent_library_added_items(
        &self,
        library_id: &str,
        since_unix: i64,
        limit: i64,
    ) -> Result<Vec<StoredRecentLibraryAddedItem>, StorageError> {
        let rows = self
            .query(
                "SELECT mi.id AS item_id,
                        mi.item_type,
                        mi.title,
                        mi.production_year,
                        mi.overview,
                        mi.rating,
                        COALESCE(mi.runtime_ticks, ms.duration_ticks) AS runtime_ticks,
                        mi.provider_ids_json,
                        mi.series_id,
                        series.title AS series_title,
                        series.production_year AS series_production_year,
                        series.overview AS series_overview,
                        series.rating AS series_rating,
                        series.provider_ids_json AS series_provider_ids_json,
                        season.id AS season_id,
                        season.title AS season_title,
                        mi.season_number,
                        mi.episode_number,
                        root.canonical_path AS root_canonical_path,
                        fe.relative_path AS relative_path,
                        ms.container,
                        ms.size,
                        ms.bitrate
                 FROM media_items mi
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 LEFT JOIN media_items season
                   ON season.id = mi.parent_id AND season.item_type = 'SEASON'
                 LEFT JOIN media_sources ms ON ms.id = (
                     SELECT preferred.id
                     FROM media_sources preferred
                     JOIN filesystem_entries preferred_fe
                       ON preferred_fe.id = preferred.filesystem_entry_id
                      AND preferred_fe.is_missing = 0
                     WHERE preferred.item_id = mi.id
                     ORDER BY preferred.is_default DESC, preferred.id ASC
                     LIMIT 1
                 )
                 LEFT JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 LEFT JOIN library_roots root ON root.id = fe.library_root_id
                 WHERE mi.library_id = ?
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL
                   AND mi.item_type IN ('MOVIE', 'EPISODE')
                   AND mi.added_at >= ?
                 ORDER BY mi.added_at DESC, mi.id DESC
                 LIMIT ?",
            )
            .bind(library_id)
            .bind(since_unix)
            .bind(limit.clamp(1, 100))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let item_type: String = row.get("item_type");
                let title: String = row.get("title");
                let item_production_year: Option<i64> = row.get("production_year");
                let series_production_year: Option<i64> = row.get("series_production_year");
                let production_year = item_production_year
                    .filter(|year| *year > 0)
                    .or_else(|| series_production_year.filter(|year| *year > 0));
                let item_overview: Option<String> = row.get("overview");
                let series_overview: Option<String> = row.get("series_overview");
                let overview = item_overview
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| series_overview.filter(|text| !text.trim().is_empty()));
                let item_rating: Option<f64> = row.get("rating");
                let series_rating: Option<f64> = row.get("series_rating");
                let rating = item_rating
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .or_else(|| series_rating.filter(|value| value.is_finite() && *value > 0.0));
                let series_title: Option<String> = row.get("series_title");
                let season_number: Option<i64> = row.get("season_number");
                let episode_number: Option<i64> = row.get("episode_number");
                let display_label = format_notification_media_label(
                    &item_type,
                    &title,
                    item_production_year,
                    series_title.as_deref(),
                    season_number,
                    episode_number,
                );
                StoredRecentLibraryAddedItem {
                    item_id: row.get("item_id"),
                    item_type,
                    title,
                    display_label,
                    production_year,
                    overview,
                    rating,
                    runtime_ticks: row.get("runtime_ticks"),
                    provider_ids_json: row.get("provider_ids_json"),
                    series_id: row.get("series_id"),
                    series_title,
                    series_provider_ids_json: row.get("series_provider_ids_json"),
                    season_id: row.get("season_id"),
                    season_title: row.get("season_title"),
                    season_number,
                    episode_number,
                    root_canonical_path: row.get("root_canonical_path"),
                    relative_path: row.get("relative_path"),
                    container: row.get("container"),
                    size: row.get("size"),
                    bitrate: row.get("bitrate"),
                }
            })
            .collect())
    }

    pub(crate) async fn list_recent_library_removed_titles(
        &self,
        library_id: &str,
        since_unix: i64,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let rows = self
            .query(
                "SELECT mi.item_type, mi.title, mi.production_year,
                        series.title AS series_title, mi.season_number, mi.episode_number
                 FROM media_items mi
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 WHERE mi.library_id = ?
                   AND mi.removed_at IS NOT NULL
                   AND mi.removed_at >= ?
                   AND mi.item_type IN ('MOVIE', 'EPISODE')
                 ORDER BY mi.removed_at DESC, mi.id DESC
                 LIMIT ?",
            )
            .bind(library_id)
            .bind(since_unix)
            .bind(limit.clamp(1, 10))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let item_type: String = row.get("item_type");
                let title: String = row.get("title");
                let production_year: Option<i64> = row.get("production_year");
                let series_title: Option<String> = row.get("series_title");
                let season_number: Option<i64> = row.get("season_number");
                let episode_number: Option<i64> = row.get("episode_number");
                format_notification_media_label(
                    &item_type,
                    &title,
                    production_year,
                    series_title.as_deref(),
                    season_number,
                    episode_number,
                )
            })
            .collect())
    }
}

fn format_notification_media_label(
    item_type: &str,
    title: &str,
    production_year: Option<i64>,
    series_title: Option<&str>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
) -> Option<String> {
    let title = title.trim();
    if title.is_empty() {
        return None;
    }
    if item_type == "EPISODE"
        && let Some(series) = series_title
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        let season = season_number.filter(|n| *n >= 0).map(|n| {
            if n == 0 {
                "特别篇".to_owned()
            } else {
                format!("第{n}季")
            }
        });
        let episode = episode_number
            .filter(|n| *n > 0)
            .map(|n| format!("第{n}集"));
        let position = match (season, episode.as_deref()) {
            (Some(s), Some(e)) => Some(format!("{s} {e}")),
            (Some(s), None) => Some(s),
            (None, Some(e)) => Some(e.to_owned()),
            (None, None) => None,
        };
        let ep_title = (episode.as_deref() != Some(title) && !title.eq_ignore_ascii_case(series))
            .then_some(title.to_owned());
        let parts = [Some(series.to_owned()), position, ep_title]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        return Some(parts.join(" · "));
    }
    if let Some(year) = production_year.filter(|year| *year > 0) {
        let ascii_suffix = format!("({year})");
        let fullwidth_suffix = format!("（{year}）");
        if !title.ends_with(&ascii_suffix) && !title.ends_with(&fullwidth_suffix) {
            return Some(format!("{title}（{year}）"));
        }
    }
    Some(title.to_owned())
}

#[cfg(test)]
mod notification_label_tests {
    use super::format_notification_media_label;

    #[test]
    fn omits_episode_title_when_it_repeats_series_or_episode_number() {
        assert_eq!(
            format_notification_media_label(
                "EPISODE",
                "古乐风华录",
                None,
                Some("古乐风华录"),
                Some(1),
                Some(9),
            ),
            Some("古乐风华录 · 第1季 第9集".to_owned())
        );
        assert_eq!(
            format_notification_media_label(
                "EPISODE",
                "第9集",
                None,
                Some("古乐风华录"),
                Some(1),
                Some(9),
            ),
            Some("古乐风华录 · 第1季 第9集".to_owned())
        );
        assert_eq!(
            format_notification_media_label(
                "EPISODE",
                "show name",
                None,
                Some("Show Name"),
                Some(1),
                Some(2),
            ),
            Some("Show Name · 第1季 第2集".to_owned())
        );
        assert_eq!(
            format_notification_media_label(
                "EPISODE",
                "第二夜",
                None,
                Some("九门"),
                Some(2),
                Some(5),
            ),
            Some("九门 · 第2季 第5集 · 第二夜".to_owned())
        );
    }
}
