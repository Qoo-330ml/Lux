use super::*;

const SUBTITLE_BATCH_IN_CHUNK_SIZE: usize = 500;
const SUBTITLE_BATCH_UPDATE_CHUNK_SIZE: usize = 120;
const SUBTITLE_BATCH_INSERT_CHUNK_SIZE: usize = 80;

impl Database {
    pub(crate) async fn list_media_sources_for_external_subtitle(
        &self,
        library_root_id: &str,
        relative_directory: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        let directory = relative_directory.trim_matches('/');
        let rows = if directory.is_empty() {
            self.query(
                "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE fe.library_root_id = ? AND fe.is_missing = 0
                   AND mi.removed_at IS NULL
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.relative_path NOT LIKE '%/%'
                 ORDER BY fe.relative_path, ms.id",
            )
            .bind(library_root_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        } else {
            let lower_bound = format!("{directory}/");
            let upper_bound = format!("{directory}0");
            let collation = self.select_sql("BINARY", "\"C\"");
            let sql = format!(
                "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE fe.library_root_id = ? AND fe.is_missing = 0
                   AND mi.removed_at IS NULL
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.relative_path COLLATE {collation} >= ?
                   AND fe.relative_path COLLATE {collation} < ?
                   AND substr(fe.relative_path, length(?) + 1) NOT LIKE '%/%'
                 ORDER BY fe.relative_path, ms.id"
            );
            self.query(sqlx::AssertSqlSafe(sql))
                .bind(library_root_id)
                .bind(&lower_bound)
                .bind(&upper_bound)
                .bind(&lower_bound)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
        };
        Ok(rows
            .into_iter()
            .map(|row| StoredMediaSourcePath {
                source_id: row.get("source_id"),
                item_id: row.get("item_id"),
                probe_status: row.get("probe_status"),
                root_path: row.get("root_path"),
                relative_path: row.get("relative_path"),
            })
            .collect())
    }

    pub(crate) async fn apply_scan_external_subtitle_file_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        tracks: &[StoredSubtitleStream],
    ) -> Result<bool, StorageError> {
        let Some(revision) = change.file_change_revision else {
            return Err(StorageError::Conflict(
                "scan file change is missing its revision".to_owned(),
            ));
        };
        if !matches!(change.change_kind.as_str(), "ADD" | "CHANGE" | "REMOVE") {
            return Err(StorageError::Conflict(
                "invalid scan file change kind".to_owned(),
            ));
        }
        if tracks.iter().any(|track| {
            !track.is_external
                || track.stream_type != "SUBTITLE"
                || track.external_path.as_deref() != Some(change.relative_path.as_str())
        }) {
            return Err(StorageError::Conflict(
                "invalid external subtitle file update".to_owned(),
            ));
        }

        let mut transaction = self.begin_scan_write_transaction().await?;
        let current = self
            .query_scalar::<i64>(
                "SELECT 1 FROM scan_job_file_changes
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'
                 LIMIT 1",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !current {
            return Ok(false);
        }

        if change.change_kind == "REMOVE" {
            let mut seen_sources = HashSet::with_capacity(tracks.len());
            let source_ids = tracks
                .iter()
                .map(|track| track.media_source_id.as_str())
                .filter(|source_id| seen_sources.insert(*source_id))
                .collect::<Vec<_>>();
            for chunk in source_ids.chunks(SUBTITLE_BATCH_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len());
                let sql = format!(
                    "DELETE FROM media_streams
                     WHERE stream_type = 'SUBTITLE'
                       AND is_external = 1
                       AND external_path = ?
                       AND media_source_id IN ({placeholders})"
                );
                let mut statement = self
                    .query_dynamic(sqlx::AssertSqlSafe(sql))
                    .bind(&change.relative_path);
                for source_id in chunk {
                    statement = statement.bind(*source_id);
                }
                statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        } else if !tracks.is_empty() {
            let mut seen_default_sources = HashSet::new();
            let mut clear_default_sources = Vec::new();
            let mut track_order = Vec::with_capacity(tracks.len());
            let mut latest_track_by_source = HashMap::<&str, &StoredSubtitleStream>::new();
            for track in tracks {
                let source_id = track.media_source_id.as_str();
                if track.is_default && seen_default_sources.insert(source_id) {
                    clear_default_sources.push(source_id);
                }
                if !latest_track_by_source.contains_key(source_id) {
                    track_order.push(source_id);
                }
                latest_track_by_source.insert(source_id, track);
            }

            for chunk in clear_default_sources.chunks(SUBTITLE_BATCH_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len());
                let sql = format!(
                    "UPDATE media_streams
                     SET is_default = 0, updated_at = unixepoch()
                     WHERE stream_type = 'SUBTITLE'
                       AND is_external = 1
                       AND media_source_id IN ({placeholders})"
                );
                let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                for source_id in chunk {
                    statement = statement.bind(*source_id);
                }
                statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }

            let mut existing_by_source =
                HashMap::<String, String>::with_capacity(track_order.len());
            for chunk in track_order.chunks(SUBTITLE_BATCH_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len());
                let sql = format!(
                    "SELECT media_source_id, id
                     FROM (
                         SELECT media_source_id, id,
                                ROW_NUMBER() OVER (
                                    PARTITION BY media_source_id
                                    ORDER BY stream_index, id
                                ) AS rn
                         FROM media_streams
                         WHERE stream_type = 'SUBTITLE'
                           AND is_external = 1
                           AND external_path = ?
                           AND media_source_id IN ({placeholders})
                     ) existing
                     WHERE rn = 1"
                );
                let mut statement = self
                    .query_as_dynamic::<(String, String)>(sqlx::AssertSqlSafe(sql))
                    .bind(&change.relative_path);
                for source_id in chunk {
                    statement = statement.bind(*source_id);
                }
                for (source_id, stream_id) in statement
                    .fetch_all(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?
                {
                    existing_by_source.insert(source_id, stream_id);
                }
            }

            let mut to_update = Vec::new();
            let mut to_insert = Vec::new();
            for source_id in track_order {
                let Some(track) = latest_track_by_source.get(source_id).copied() else {
                    continue;
                };
                if let Some(existing_id) = existing_by_source.get(source_id) {
                    to_update.push((existing_id.as_str(), track));
                } else {
                    to_insert.push(track);
                }
            }

            for chunk in to_update.chunks(SUBTITLE_BATCH_UPDATE_CHUNK_SIZE) {
                let values = std::iter::repeat_n(
                    "(?, CAST(? AS TEXT), CAST(? AS TEXT), CAST(? AS TEXT), CAST(? AS BIGINT), CAST(? AS BIGINT))",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
                let sql = format!(
                    "WITH batch(id, codec, language, title, is_default, is_forced) AS (
                         VALUES {values}
                     )
                     UPDATE media_streams
                     SET codec = batch.codec,
                         language = batch.language,
                         title = batch.title,
                         is_default = batch.is_default,
                         is_forced = batch.is_forced,
                         updated_at = unixepoch()
                     FROM batch
                     WHERE media_streams.id = batch.id"
                );
                let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                for (existing_id, track) in chunk {
                    statement = statement
                        .bind(*existing_id)
                        .bind(&track.codec)
                        .bind(&track.language)
                        .bind(&track.title)
                        .bind(database_flag(track.is_default))
                        .bind(database_flag(track.is_forced));
                }
                statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }

            if !to_insert.is_empty() {
                let mut max_index_by_source =
                    HashMap::<String, i64>::with_capacity(to_insert.len());
                for chunk in to_insert.chunks(SUBTITLE_BATCH_IN_CHUNK_SIZE) {
                    let placeholders = sql_placeholders(chunk.len());
                    let sql = format!(
                        "SELECT media_source_id, COALESCE(MAX(stream_index), -1) AS max_index
                         FROM media_streams
                         WHERE media_source_id IN ({placeholders})
                         GROUP BY media_source_id"
                    );
                    let mut statement =
                        self.query_as_dynamic::<(String, i64)>(sqlx::AssertSqlSafe(sql));
                    for track in chunk {
                        statement = statement.bind(&track.media_source_id);
                    }
                    for (source_id, max_index) in statement
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                    {
                        max_index_by_source.insert(source_id, max_index);
                    }
                }
                for chunk in to_insert.chunks(SUBTITLE_BATCH_INSERT_CHUNK_SIZE) {
                    let values = std::iter::repeat_n(
                        "(?, ?, ?, 'SUBTITLE', ?, ?, ?, NULL, ?, 1, ?, ?)",
                        chunk.len(),
                    )
                    .collect::<Vec<_>>()
                    .join(", ");
                    let sql = format!(
                        "INSERT INTO media_streams (
                             id, media_source_id, stream_index, stream_type, codec,
                             language, title, details_json, external_path,
                             is_external, is_default, is_forced
                         ) VALUES {values}"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for track in chunk {
                        let stream_index = max_index_by_source
                            .get(&track.media_source_id)
                            .copied()
                            .unwrap_or(-1)
                            .saturating_add(1);
                        statement = statement
                            .bind(Uuid::now_v7().to_string())
                            .bind(&track.media_source_id)
                            .bind(stream_index)
                            .bind(&track.codec)
                            .bind(&track.language)
                            .bind(&track.title)
                            .bind(&change.relative_path)
                            .bind(database_flag(track.is_default))
                            .bind(database_flag(track.is_forced));
                    }
                    statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
            }
        }

        let completed = self
            .query(
                "UPDATE scan_job_file_changes
                 SET processing_state = 'DONE', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if !completed {
            return Ok(false);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn find_external_subtitle(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        stream_index: i64,
    ) -> Result<Option<StoredExternalSubtitle>, StorageError> {
        let row = if let Some(media_source_id) = media_source_id {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, mt.external_path,
                        mt.language, mt.title, lr.canonical_path AS root_path
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE ms.id = ? AND mi.id = ? AND mt.stream_index = ?
                   AND mt.stream_type = 'SUBTITLE' AND mt.external_path IS NOT NULL
                   AND fe.is_missing = 0
                 LIMIT 1",
            )
            .bind(media_source_id)
            .bind(item_id)
            .bind(stream_index)
            .fetch_optional(&self.pool)
            .await
        } else {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, mt.external_path,
                        mt.language, mt.title, lr.canonical_path AS root_path
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ? AND mt.stream_index = ?
                   AND mt.stream_type = 'SUBTITLE' AND mt.external_path IS NOT NULL
                   AND fe.is_missing = 0
                 ORDER BY ms.is_default DESC, ms.id LIMIT 1",
            )
            .bind(item_id)
            .bind(stream_index)
            .fetch_optional(&self.pool)
            .await
        };
        row.map(|row| {
            row.map(|row| StoredExternalSubtitle {
                media_source_id: row.get("media_source_id"),
                item_id: row.get("item_id"),
                external_path: row.get("external_path"),
                language: row.get("language"),
                title: row.get("title"),
                root_path: row.get("root_path"),
            })
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_subtitle_stream_by_index(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        stream_index: i64,
    ) -> Result<Option<StoredSubtitleStream>, StorageError> {
        let row = if let Some(media_source_id) = media_source_id {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, ms.source_kind, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path,
                        mt.stream_index, mt.stream_type, mt.codec, mt.language, mt.title,
                        mt.details_json, mt.external_path, mt.is_external,
                        mt.is_default, mt.is_forced
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE ms.id = ? AND mi.id = ? AND mi.removed_at IS NULL
                   AND mt.stream_index = ? AND mt.stream_type = 'SUBTITLE'
                   AND fe.is_missing = 0
                 LIMIT 1",
            )
            .bind(media_source_id)
            .bind(item_id)
            .bind(stream_index)
            .fetch_optional(&self.pool)
            .await
        } else {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, ms.source_kind, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path,
                        mt.stream_index, mt.stream_type, mt.codec, mt.language, mt.title,
                        mt.details_json, mt.external_path, mt.is_external,
                        mt.is_default, mt.is_forced
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ? AND mi.removed_at IS NULL
                   AND mt.stream_index = ? AND mt.stream_type = 'SUBTITLE'
                   AND fe.is_missing = 0
                 ORDER BY ms.is_default DESC, ms.id
                 LIMIT 1",
            )
            .bind(item_id)
            .bind(stream_index)
            .fetch_optional(&self.pool)
            .await
        };
        row.map(|row| row.map(stored_subtitle_stream))
            .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn list_subtitle_streams(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredSubtitleStream>, StorageError> {
        let limit = limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE);
        let offset = offset.max(0);
        let rows = if let Some(media_source_id) = media_source_id {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, ms.source_kind, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path,
                        mt.stream_index, mt.stream_type, mt.codec, mt.language, mt.title,
                        mt.details_json, mt.external_path, mt.is_external,
                        mt.is_default, mt.is_forced
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE ms.id = ? AND mi.id = ? AND mi.removed_at IS NULL
                   AND mt.stream_type = 'SUBTITLE' AND fe.is_missing = 0
                 ORDER BY mt.stream_index
                 LIMIT ? OFFSET ?",
            )
            .bind(media_source_id)
            .bind(item_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query(
                "SELECT ms.id AS media_source_id, ms.item_id, ms.source_kind, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path,
                        mt.stream_index, mt.stream_type, mt.codec, mt.language, mt.title,
                        mt.details_json, mt.external_path, mt.is_external,
                        mt.is_default, mt.is_forced
                 FROM media_streams mt
                 JOIN media_sources ms ON ms.id = mt.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ? AND mi.removed_at IS NULL
                   AND mt.stream_type = 'SUBTITLE' AND fe.is_missing = 0
                 ORDER BY ms.is_default DESC, ms.id, mt.stream_index
                 LIMIT ? OFFSET ?",
            )
            .bind(item_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        };
        rows.map(|rows| rows.into_iter().map(stored_subtitle_stream).collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_external_subtitle(
        &self,
        update: ExternalSubtitleUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let exists = self
            .query_scalar::<i64>(
                "SELECT 1 FROM media_streams mt
             JOIN media_sources ms ON ms.id = mt.media_source_id
             WHERE ms.id = ? AND ms.item_id = ? AND mt.stream_index = ?
               AND mt.stream_type = 'SUBTITLE' AND mt.is_external = 1
             LIMIT 1",
            )
            .bind(update.media_source_id)
            .bind(update.item_id)
            .bind(update.stream_index)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !exists {
            return Ok(false);
        }
        if update.is_default {
            self.query(
                "UPDATE media_streams
                 SET is_default = 0, updated_at = unixepoch()
                 WHERE media_source_id = ? AND stream_type = 'SUBTITLE'
                   AND is_external = 1",
            )
            .bind(update.media_source_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE media_streams
             SET title = ?, language = ?, is_default = ?, is_forced = ?,
                 updated_at = unixepoch()
             WHERE media_source_id = ? AND stream_index = ?
               AND stream_type = 'SUBTITLE' AND is_external = 1",
        )
        .bind(update.title)
        .bind(update.language)
        .bind(database_flag(update.is_default))
        .bind(database_flag(update.is_forced))
        .bind(update.media_source_id)
        .bind(update.stream_index)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }
}

fn stored_subtitle_stream(row: sqlx::any::AnyRow) -> StoredSubtitleStream {
    StoredSubtitleStream {
        media_source_id: row.get("media_source_id"),
        item_id: row.get("item_id"),
        source_kind: row.get("source_kind"),
        probe_status: row.get("probe_status"),
        root_path: row.get("root_path"),
        relative_path: row.get("relative_path"),
        stream_index: row.get("stream_index"),
        stream_type: row.get("stream_type"),
        codec: row.get("codec"),
        language: row.get("language"),
        title: row.get("title"),
        details_json: row.get("details_json"),
        external_path: row.get("external_path"),
        is_external: row.get::<i64, _>("is_external") != 0,
        is_default: row.get::<i64, _>("is_default") != 0,
        is_forced: row.get::<i64, _>("is_forced") != 0,
    }
}

#[cfg(test)]
mod subtitles_tests {
    use uuid::Uuid;

    use crate::{
        application::{libraries::LibraryService, scanner::LibraryScanner},
        library::LibraryKind,
        storage::test_database,
    };

    #[tokio::test]
    async fn find_subtitle_stream_by_index_fetches_matching_row_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let (temp_dir, database) = test_database().await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let root_path = temp_dir.path().join("media");
        tokio::fs::create_dir_all(&root_path).await?;
        tokio::fs::write(root_path.join("Subtitle.Single.2025.mkv"), b"fixture").await?;
        libraries
            .add_root(library.id, root_path.to_str().ok_or("utf-8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;
        let source_id: String =
            sqlx::query_scalar("SELECT id FROM media_sources WHERE item_id = ?")
                .bind(&item_id)
                .fetch_one(database.pool())
                .await?;
        for (stream_index, stream_type, codec, language, title) in [
            (0_i64, "VIDEO", "h264", None, None),
            (2_i64, "SUBTITLE", "srt", Some("eng"), Some("English")),
            (3_i64, "SUBTITLE", "ass", Some("zho"), Some("中文")),
        ] {
            sqlx::query(
                "INSERT INTO media_streams
                 (id, media_source_id, stream_index, stream_type, codec, language, title,
                  is_external, is_default, is_forced)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 0, 0, 0)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(&source_id)
            .bind(stream_index)
            .bind(stream_type)
            .bind(codec)
            .bind(language)
            .bind(title)
            .execute(database.pool())
            .await?;
        }

        let found = database
            .find_subtitle_stream_by_index(&item_id, Some(&source_id), 3)
            .await?
            .ok_or("expected subtitle stream 3")?;
        assert_eq!(found.media_source_id, source_id);
        assert_eq!(found.item_id, item_id);
        assert_eq!(found.stream_index, 3);
        assert_eq!(found.codec.as_deref(), Some("ass"));
        assert_eq!(found.language.as_deref(), Some("zho"));
        assert!(!found.is_external);

        let found_without_source = database
            .find_subtitle_stream_by_index(&item_id, None, 2)
            .await?
            .ok_or("expected default-source subtitle stream 2")?;
        assert_eq!(found_without_source.stream_index, 2);
        assert_eq!(found_without_source.codec.as_deref(), Some("srt"));

        // Non-subtitle streams, unknown indexes, and wrong source IDs return None.
        assert!(
            database
                .find_subtitle_stream_by_index(&item_id, Some(&source_id), 0)
                .await?
                .is_none()
        );
        assert!(
            database
                .find_subtitle_stream_by_index(&item_id, Some(&source_id), 99)
                .await?
                .is_none()
        );
        assert!(
            database
                .find_subtitle_stream_by_index(&item_id, Some("other-source"), 3)
                .await?
                .is_none()
        );

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn list_media_sources_for_external_subtitle_uses_byte_order_range_and_batches_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::{StoredScanJobPath, StoredSubtitleStream};

        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('sub-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('sub-root', 'sub-lib', '/media/sub', '/media/sub', 1, 1)",
        )
        .execute(database.pool())
        .await?;

        let fixture_paths = [
            ("root-1", "root.mkv"),
            ("a-1", "A/one.mkv"),
            ("a-2", "A/two.mkv"),
            ("a-nested", "A/Nested/deep.mkv"),
            ("ab-1", "AB/other.mkv"),
            ("wild-1", "wild%_\\/match.mkv"),
            ("wild-false", "wildXX\\/nope.mkv"),
            ("utf8-1", "中文/电影.mkv"),
        ];
        for (idx, (id, rel_path)) in fixture_paths.iter().enumerate() {
            let item_id = format!("item-{id}");
            let entry_id = format!("fe-{id}");
            let source_id = format!("src-{id}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'sub-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(&item_id)
            .bind(id)
            .bind(id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES (?, 'sub-root', ?, 'FILE', 100, ?, 'gen-1', 0)",
            )
            .bind(&entry_id)
            .bind(rel_path)
            .bind(1_700_000_000_i64 + idx as i64)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (
                     id, item_id, filesystem_entry_id, source_kind, is_default, probe_status
                 ) VALUES (?, ?, ?, 'LOCAL_FILE', 1, 'COMPLETED')",
            )
            .bind(&source_id)
            .bind(&item_id)
            .bind(&entry_id)
            .execute(database.pool())
            .await?;
        }

        let root_paths: Vec<String> = database
            .list_media_sources_for_external_subtitle("sub-root", "")
            .await?
            .into_iter()
            .map(|source| source.relative_path)
            .collect();
        assert_eq!(root_paths, vec!["root.mkv"]);

        let dir_a_paths: Vec<String> = database
            .list_media_sources_for_external_subtitle("sub-root", "A")
            .await?
            .into_iter()
            .map(|source| source.relative_path)
            .collect();
        assert_eq!(dir_a_paths, vec!["A/one.mkv", "A/two.mkv"]);

        let wild_paths: Vec<String> = database
            .list_media_sources_for_external_subtitle("sub-root", "wild%_\\")
            .await?
            .into_iter()
            .map(|source| source.relative_path)
            .collect();
        assert_eq!(wild_paths, vec!["wild%_\\/match.mkv"]);

        let utf8_paths: Vec<String> = database
            .list_media_sources_for_external_subtitle("sub-root", "中文")
            .await?
            .into_iter()
            .map(|source| source.relative_path)
            .collect();
        assert_eq!(utf8_paths, vec!["中文/电影.mkv"]);

        // Seed a scan job + running file change and verify batched ADD / CHANGE / REMOVE.
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
             VALUES ('sub-job', 'sub-lib', 'INCREMENTAL_SCAN', 'RUNNING', 'gen-1')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_job_file_changes (
                 job_id, library_root_id, relative_path, change_kind, processing_state, revision
             ) VALUES ('sub-job', 'sub-root', 'A/shared.srt', 'ADD', 'RUNNING', 1)",
        )
        .execute(database.pool())
        .await?;

        let make_track =
            |source_id: &str, item_id: &str, lang: &str, is_default: bool| StoredSubtitleStream {
                media_source_id: source_id.to_owned(),
                item_id: item_id.to_owned(),
                source_kind: "LOCAL_FILE".to_owned(),
                probe_status: "COMPLETED".to_owned(),
                root_path: "/media/sub".to_owned(),
                relative_path: "A/one.mkv".to_owned(),
                stream_index: 0,
                stream_type: "SUBTITLE".to_owned(),
                codec: Some("srt".to_owned()),
                language: Some(lang.to_owned()),
                title: Some(lang.to_owned()),
                details_json: None,
                external_path: Some("A/shared.srt".to_owned()),
                is_external: true,
                is_default,
                is_forced: false,
            };

        let add_change = StoredScanJobPath {
            library_root_id: "sub-root".to_owned(),
            relative_path: "A/shared.srt".to_owned(),
            change_kind: "ADD".to_owned(),
            file_change_revision: Some(1),
        };
        assert!(
            database
                .apply_scan_external_subtitle_file_change(
                    "sub-job",
                    &add_change,
                    &[
                        make_track("src-a-1", "item-a-1", "eng", true),
                        make_track("src-a-2", "item-a-2", "eng", false),
                    ],
                )
                .await?
        );
        let inserted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_streams
             WHERE external_path = 'A/shared.srt' AND is_external = 1",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(inserted, 2);

        // Re-arm change as CHANGE updating existing src-a-1 and inserting new src-ab-1.
        sqlx::query(
            "UPDATE scan_job_file_changes
             SET change_kind = 'CHANGE', processing_state = 'RUNNING', revision = 2
             WHERE job_id = 'sub-job' AND relative_path = 'A/shared.srt'",
        )
        .execute(database.pool())
        .await?;
        let update_change = StoredScanJobPath {
            library_root_id: "sub-root".to_owned(),
            relative_path: "A/shared.srt".to_owned(),
            change_kind: "CHANGE".to_owned(),
            file_change_revision: Some(2),
        };
        assert!(
            database
                .apply_scan_external_subtitle_file_change(
                    "sub-job",
                    &update_change,
                    &[
                        make_track("src-a-1", "item-a-1", "zho", false),
                        make_track("src-ab-1", "item-ab-1", "jpn", true),
                    ],
                )
                .await?
        );
        let updated_lang: String = sqlx::query_scalar(
            "SELECT language FROM media_streams
             WHERE media_source_id = 'src-a-1' AND external_path = 'A/shared.srt'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(updated_lang, "zho");

        // Re-arm change as REMOVE across all three sources.
        sqlx::query(
            "UPDATE scan_job_file_changes
             SET change_kind = 'REMOVE', processing_state = 'RUNNING', revision = 3
             WHERE job_id = 'sub-job' AND relative_path = 'A/shared.srt'",
        )
        .execute(database.pool())
        .await?;
        let remove_change = StoredScanJobPath {
            library_root_id: "sub-root".to_owned(),
            relative_path: "A/shared.srt".to_owned(),
            change_kind: "REMOVE".to_owned(),
            file_change_revision: Some(3),
        };
        assert!(
            database
                .apply_scan_external_subtitle_file_change(
                    "sub-job",
                    &remove_change,
                    &[
                        make_track("src-a-1", "item-a-1", "zho", false),
                        make_track("src-a-2", "item-a-2", "eng", false),
                        make_track("src-ab-1", "item-ab-1", "jpn", true),
                    ],
                )
                .await?
        );
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_streams WHERE external_path = 'A/shared.srt'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(remaining, 0);

        database.close().await;
        Ok(())
    }
}
