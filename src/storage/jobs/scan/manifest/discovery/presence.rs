use super::*;
use crate::storage::sql_templates::{
    manifest_presence_readback_template, manifest_seen_paths_insert_template,
};
use std::borrow::Cow;

fn is_manifest_sidecar_path(relative_path: &str) -> bool {
    const MEDIAINFO_SUFFIX: &[u8] = b"-mediainfo.json";
    let path = std::path::Path::new(relative_path);
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("nfo")
                || extension.eq_ignore_ascii_case("jpg")
                || extension.eq_ignore_ascii_case("jpeg")
                || extension.eq_ignore_ascii_case("png")
                || extension.eq_ignore_ascii_case("webp")
                || extension.eq_ignore_ascii_case("srt")
                || extension.eq_ignore_ascii_case("ass")
                || extension.eq_ignore_ascii_case("ssa")
                || extension.eq_ignore_ascii_case("vtt")
                || extension.eq_ignore_ascii_case("sub")
                || extension.eq_ignore_ascii_case("idx")
                || extension.eq_ignore_ascii_case("sup")
                || extension.eq_ignore_ascii_case("xml")
                || extension.eq_ignore_ascii_case("edl")
        })
    {
        return true;
    }
    path.file_name()
        .and_then(|file_name| file_name.to_str())
        .is_some_and(|file_name| {
            file_name
                .len()
                .checked_sub(MEDIAINFO_SUFFIX.len())
                .is_some_and(|start| {
                    file_name.as_bytes()[start..].eq_ignore_ascii_case(MEDIAINFO_SUFFIX)
                })
        })
}

pub(super) struct ManifestPresenceLedgerInput<'input, 'data>
where
    'data: 'input,
{
    pub(super) chunk: &'input NewScanManifestDiscoveryChunk<'data>,
    pub(super) discovery_format_version: i64,
    pub(super) generation: &'input str,
    pub(super) seen_filesystem_entries: &'input [&'data NewScanManifestSeenFilesystemEntry],
    pub(super) file_paths: &'input [&'data str],
    pub(super) indexed_paths: &'input mut Vec<&'data str>,
}

impl Database {
    pub(super) async fn update_manifest_presence_ledger<'input, 'data>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        input: ManifestPresenceLedgerInput<'input, 'data>,
    ) -> Result<(usize, u64), StorageError>
    where
        'data: 'input,
    {
        let ManifestPresenceLedgerInput {
            chunk,
            discovery_format_version,
            generation,
            seen_filesystem_entries,
            file_paths,
            indexed_paths,
        } = input;
        let mut ledger_paths = Vec::new();
        let mut successfully_seen_paths: std::collections::HashSet<Cow<'data, str>> =
            std::collections::HashSet::new();
        if discovery_format_version == 3 && !seen_filesystem_entries.is_empty() {
            for entries in seen_filesystem_entries.chunks(
                super::manifest_seen_filesystem_update_chunk_size(self.backend()),
            ) {
                if entries.is_empty() {
                    continue;
                }
                let updated_count = self
                    .update_manifest_presence_entries(
                        transaction,
                        chunk.library_root_id,
                        generation,
                        entries,
                    )
                    .await?;
                if updated_count == entries.len() {
                    successfully_seen_paths.extend(
                        entries
                            .iter()
                            .map(|entry| Cow::Borrowed(entry.relative_path.as_str())),
                    );
                    continue;
                }

                let template = manifest_presence_readback_template(
                    &self.filesystem_path_templates,
                    self.backend(),
                    entries.len(),
                );
                let mut statement = match template {
                    Ok(sql) => self.query_dynamic(sqlx::AssertSqlSafe(sql)),
                    Err(_) => {
                        let values = std::iter::repeat_n("(?, ?, ?)", entries.len())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let query = format!(
                            "WITH incoming(filesystem_entry_id, relative_path, fingerprint) AS (VALUES {values})
                             SELECT incoming.relative_path
                             FROM incoming
                             JOIN filesystem_entries entry
                               ON entry.id = incoming.filesystem_entry_id
                              AND entry.relative_path = incoming.relative_path
                             WHERE entry.library_root_id = ?
                               AND entry.entry_kind = 'FILE'
                               AND entry.is_missing = 0
                               AND entry.last_seen_generation = ?
                               AND entry.fingerprint = incoming.fingerprint"
                        );
                        self.query_dynamic(sqlx::AssertSqlSafe(query))
                    }
                };
                for entry in entries {
                    statement = statement
                        .bind(&entry.filesystem_entry_id)
                        .bind(&entry.relative_path)
                        .bind(&entry.fingerprint);
                }
                let successful_rows = statement
                    .bind(chunk.library_root_id)
                    .bind(generation)
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                successfully_seen_paths.extend(
                    successful_rows
                        .into_iter()
                        .map(|row| Cow::Owned(row.get::<String, _>("relative_path"))),
                );
            }
        }

        if discovery_format_version == 3 {
            indexed_paths.sort_unstable();
            ledger_paths = file_paths
                .iter()
                .copied()
                .filter(|path| {
                    indexed_paths.binary_search(path).is_err()
                        && !successfully_seen_paths.contains(*path)
                })
                .collect::<Vec<_>>();
        }
        for paths in ledger_paths.chunks(super::manifest_path_query_chunk_size(self.backend())) {
            if paths.is_empty() {
                continue;
            }
            let template = manifest_seen_paths_insert_template(
                &self.filesystem_path_templates,
                self.backend(),
                paths.len(),
            );
            let mut statement = match template {
                Ok(sql) => self.query_dynamic(sqlx::AssertSqlSafe(sql)),
                Err(_) => {
                    let values = std::iter::repeat_n("(?)", paths.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let query = format!(
                        "WITH incoming_seen_paths(relative_path) AS (VALUES {values})
                         INSERT INTO scan_manifest_seen_paths (
                             manifest_id, library_root_id, relative_path
                         )
                         SELECT ?, ?, incoming_seen_paths.relative_path
                         FROM incoming_seen_paths WHERE TRUE
                         ON CONFLICT(manifest_id, library_root_id, relative_path) DO NOTHING"
                    );
                    self.query_dynamic(sqlx::AssertSqlSafe(query))
                }
            };
            for path in paths {
                statement = statement.bind(path);
            }
            statement = statement
                .bind(chunk.manifest_id)
                .bind(chunk.library_root_id);
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let strm_targets_changed = self
            .update_manifest_seen_strm_targets_in_transaction(
                transaction,
                chunk.library_root_id,
                discovery_format_version,
                seen_filesystem_entries,
                &successfully_seen_paths,
            )
            .await?;

        self.record_scan_job_processed_media_items_in_transaction(
            transaction,
            chunk,
            generation,
            file_paths,
        )
        .await?;

        Ok((
            successfully_seen_paths
                .len()
                .saturating_add(ledger_paths.len()),
            strm_targets_changed,
        ))
    }

    async fn update_manifest_seen_strm_targets_in_transaction<'data>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        library_root_id: &str,
        discovery_format_version: i64,
        seen_filesystem_entries: &[&'data NewScanManifestSeenFilesystemEntry],
        successfully_seen_paths: &std::collections::HashSet<Cow<'data, str>>,
    ) -> Result<u64, StorageError> {
        let strm_entries = seen_filesystem_entries
            .iter()
            .copied()
            .filter(|entry| {
                entry.strm_target.is_some()
                    && (discovery_format_version != 3
                        || successfully_seen_paths.contains(entry.relative_path.as_str()))
            })
            .collect::<Vec<_>>();
        if strm_entries.is_empty() {
            return Ok(0);
        }

        let chunk_size = (super::manifest_path_query_chunk_size(self.backend()) / 5).max(1);
        let mut total_changed = 0_u64;
        for chunk in strm_entries.chunks(chunk_size) {
            if discovery_format_version == 3 {
                let values = std::iter::repeat_n(
                    "(CAST(? AS TEXT), CAST(? AS TEXT), CAST(? AS TEXT))",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
                let query = format!(
                    "WITH incoming(filesystem_entry_id, external_url, strm_target_kind) AS (VALUES {values})
                     UPDATE media_sources
                     SET external_url = incoming.external_url,
                         strm_target_kind = incoming.strm_target_kind,
                         updated_at = unixepoch()
                     FROM incoming
                     WHERE media_sources.filesystem_entry_id = incoming.filesystem_entry_id
                       AND media_sources.source_kind = 'STRM_URL'
                       AND (
                           media_sources.external_url IS DISTINCT FROM incoming.external_url
                           OR media_sources.strm_target_kind IS DISTINCT FROM incoming.strm_target_kind
                       )"
                );
                let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
                for entry in chunk {
                    let target = entry.strm_target.as_ref().expect("filtered Some");
                    statement = statement
                        .bind(&entry.filesystem_entry_id)
                        .bind(target.external_url.as_deref())
                        .bind(&target.strm_target_kind);
                }
                total_changed = total_changed.saturating_add(
                    statement
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected(),
                );
            } else {
                let values = std::iter::repeat_n(
                    "(CAST(? AS TEXT), CAST(? AS TEXT), ?, CAST(? AS TEXT), CAST(? AS TEXT))",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
                let query = format!(
                    "WITH incoming(
                         filesystem_entry_id, relative_path, fingerprint,
                         external_url, strm_target_kind
                     ) AS (VALUES {values})
                     UPDATE media_sources
                     SET external_url = incoming.external_url,
                         strm_target_kind = incoming.strm_target_kind,
                         updated_at = unixepoch()
                     FROM incoming
                     WHERE media_sources.filesystem_entry_id = incoming.filesystem_entry_id
                       AND media_sources.source_kind = 'STRM_URL'
                       AND EXISTS (
                           SELECT 1
                           FROM filesystem_entries fe
                           WHERE fe.id = incoming.filesystem_entry_id
                             AND fe.library_root_id = ?
                             AND fe.relative_path = incoming.relative_path
                             AND fe.fingerprint = incoming.fingerprint
                             AND fe.entry_kind = 'FILE'
                             AND fe.is_missing = 0
                       )
                       AND (
                           media_sources.external_url IS DISTINCT FROM incoming.external_url
                           OR media_sources.strm_target_kind IS DISTINCT FROM incoming.strm_target_kind
                       )"
                );
                let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
                for entry in chunk {
                    let target = entry.strm_target.as_ref().expect("filtered Some");
                    statement = statement
                        .bind(&entry.filesystem_entry_id)
                        .bind(&entry.relative_path)
                        .bind(&entry.fingerprint)
                        .bind(target.external_url.as_deref())
                        .bind(&target.strm_target_kind);
                }
                total_changed = total_changed.saturating_add(
                    statement
                        .bind(library_root_id)
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected(),
                );
            }
        }
        Ok(total_changed)
    }

    async fn update_manifest_presence_entries(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        library_root_id: &str,
        generation: &str,
        entries: &[&NewScanManifestSeenFilesystemEntry],
    ) -> Result<usize, StorageError> {
        let values = std::iter::repeat_n(
            "(CAST(? AS TEXT), CAST(? AS TEXT), ?, CAST(? AS BIGINT), CAST(? AS BIGINT), CAST(? AS BIGINT), CAST(? AS BIGINT))",
            entries.len(),
        )
        .collect::<Vec<_>>()
        .join(", ");

        // Single-pass UPDATE ... FROM shared by SQLite 3.51+ and PostgreSQL.
        // Pass 1 handles the common unchanged-stat case by advancing only
        // `last_seen_generation` and clearing `last_seen_change_kind`, avoiding
        // unnecessary writes to `size`/`modified_at`/`device`/`inode` (and avoiding
        // `idx_filesystem_entries_device_inode` index churn).
        let fast_query = format!(
            "WITH incoming(
                 filesystem_entry_id, relative_path, fingerprint, size,
                 modified_at, device, inode
             ) AS (VALUES {values})
             UPDATE filesystem_entries
             SET last_seen_generation = ?,
                 last_seen_change_kind = NULL
             FROM incoming
             WHERE filesystem_entries.id = incoming.filesystem_entry_id
               AND filesystem_entries.library_root_id = ?
               AND filesystem_entries.relative_path = incoming.relative_path
               AND filesystem_entries.fingerprint = incoming.fingerprint
               AND filesystem_entries.entry_kind = 'FILE'
               AND filesystem_entries.is_missing = 0
               AND filesystem_entries.size = incoming.size
               AND filesystem_entries.modified_at = incoming.modified_at
               AND (
                   (filesystem_entries.device IS NULL AND incoming.device IS NULL)
                   OR filesystem_entries.device = incoming.device
               )
               AND (
                   (filesystem_entries.inode IS NULL AND incoming.inode IS NULL)
                   OR filesystem_entries.inode = incoming.inode
               )"
        );
        let mut fast_statement = self.query_dynamic(sqlx::AssertSqlSafe(fast_query));
        for entry in entries {
            fast_statement = fast_statement
                .bind(&entry.filesystem_entry_id)
                .bind(&entry.relative_path)
                .bind(&entry.fingerprint)
                .bind(entry.size)
                .bind(entry.modified_at)
                .bind(entry.device)
                .bind(entry.inode);
        }
        let fast_updated = usize::try_from(
            fast_statement
                .bind(generation)
                .bind(library_root_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected(),
        )
        .unwrap_or(usize::MAX);
        if fast_updated == entries.len() {
            return Ok(fast_updated);
        }

        // Pass 2 runs only when at least one row in the chunk has changed stat metadata
        // (e.g. legacy fingerprint backfill of device/inode) or failed the CAS check.
        // Its predicate is strictly disjoint from pass 1.
        let metadata_query = format!(
            "WITH incoming(
                 filesystem_entry_id, relative_path, fingerprint, size,
                 modified_at, device, inode
             ) AS (VALUES {values})
             UPDATE filesystem_entries
             SET size = incoming.size,
                 modified_at = incoming.modified_at,
                 device = incoming.device,
                 inode = incoming.inode,
                 last_seen_generation = ?,
                 last_seen_change_kind = NULL
             FROM incoming
             WHERE filesystem_entries.id = incoming.filesystem_entry_id
               AND filesystem_entries.library_root_id = ?
               AND filesystem_entries.relative_path = incoming.relative_path
               AND filesystem_entries.fingerprint = incoming.fingerprint
               AND filesystem_entries.entry_kind = 'FILE'
               AND filesystem_entries.is_missing = 0
               AND (
                   filesystem_entries.size <> incoming.size
                   OR filesystem_entries.modified_at <> incoming.modified_at
                   OR (filesystem_entries.device IS NULL AND incoming.device IS NOT NULL)
                   OR (filesystem_entries.device IS NOT NULL AND incoming.device IS NULL)
                   OR filesystem_entries.device <> incoming.device
                   OR (filesystem_entries.inode IS NULL AND incoming.inode IS NOT NULL)
                   OR (filesystem_entries.inode IS NOT NULL AND incoming.inode IS NULL)
                   OR filesystem_entries.inode <> incoming.inode
               )"
        );
        let mut metadata_statement = self.query_dynamic(sqlx::AssertSqlSafe(metadata_query));
        for entry in entries {
            metadata_statement = metadata_statement
                .bind(&entry.filesystem_entry_id)
                .bind(&entry.relative_path)
                .bind(&entry.fingerprint)
                .bind(entry.size)
                .bind(entry.modified_at)
                .bind(entry.device)
                .bind(entry.inode);
        }
        let metadata_updated = usize::try_from(
            metadata_statement
                .bind(generation)
                .bind(library_root_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected(),
        )
        .unwrap_or(usize::MAX);
        Ok(fast_updated.saturating_add(metadata_updated))
    }

    async fn record_scan_job_processed_media_items_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        chunk: &NewScanManifestDiscoveryChunk<'_>,
        generation: &str,
        file_paths: &[&str],
    ) -> Result<(), StorageError> {
        let media_paths = file_paths
            .iter()
            .copied()
            .filter(|path| !is_manifest_sidecar_path(path))
            .collect::<Vec<_>>();
        if media_paths.is_empty() {
            return Ok(());
        }

        let chunk_size = (super::manifest_path_query_chunk_size(self.backend()) / 4).max(1);
        let mut processed_media_count = 0_u64;
        for paths in media_paths.chunks(chunk_size) {
            let values = std::iter::repeat_n("(?)", paths.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH requested_paths(relative_path) AS (VALUES {values})
                 INSERT INTO scan_job_processed_media_items (job_id, media_item_id)
                 SELECT job.id,
                        CASE WHEN item.item_type = 'MOVIE' THEN item.id
                             ELSE item.series_id END
                 FROM requested_paths
                 JOIN scan_jobs job
                   ON job.id = ? AND job.job_type = 'RECONCILE_LIBRARY'
                  AND job.status = 'RUNNING' AND job.cancel_requested = 0
                  AND job.processed_media_count IS NOT NULL
                 JOIN filesystem_entries entry
                   ON entry.library_root_id = ?
                  AND entry.relative_path = requested_paths.relative_path
                  AND entry.last_seen_generation = ? AND entry.is_missing = 0
                 JOIN media_sources source ON source.filesystem_entry_id = entry.id
                 JOIN media_items item ON item.id = source.item_id
                 WHERE item.removed_at IS NULL
                   AND item.item_type IN ('MOVIE', 'EPISODE')
                   AND (item.item_type = 'MOVIE' OR item.series_id IS NOT NULL)
                   AND 1 = 1
                 GROUP BY job.id,
                          CASE WHEN item.item_type = 'MOVIE' THEN item.id
                               ELSE item.series_id END
                 ON CONFLICT(job_id, media_item_id) DO NOTHING"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for path in paths {
                statement = statement.bind(path);
            }
            let inserted = statement
                .bind(chunk.job_id)
                .bind(chunk.library_root_id)
                .bind(generation)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            processed_media_count = processed_media_count
                .checked_add(inserted.rows_affected())
                .ok_or_else(|| {
                    StorageError::Conflict("processed media count overflow".to_owned())
                })?;
        }

        if processed_media_count == 0 {
            return Ok(());
        }
        let processed_media_count = i64::try_from(processed_media_count)
            .map_err(|_| StorageError::Conflict("processed media count overflow".to_owned()))?;
        let updated = self
            .query(
                "UPDATE scan_jobs
                 SET processed_media_count = processed_media_count + ?,
                     updated_at = unixepoch()
                 WHERE id = ? AND job_type = 'RECONCILE_LIBRARY'
                   AND status = 'RUNNING' AND cancel_requested = 0
                   AND processed_media_count IS NOT NULL",
            )
            .bind(processed_media_count)
            .bind(chunk.job_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if updated.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "scan job stopped accepting processed media progress".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_sidecar_filter_excludes_sidecars_and_preserves_media() {
        for sidecar in [
            "Movie/movie.nfo",
            "Movie/poster.JPG",
            "Movie/fanart.jpeg",
            "Movie/logo.png",
            "Movie/thumb.webp",
            "Movie/Movie.en.srt",
            "Movie/Movie.ass",
            "Movie/Movie.SSA",
            "Movie/Movie.vtt",
            "Movie/Movie.sub",
            "Movie/Movie.IDX",
            "Movie/Movie.sup",
            "Movie/danmaku.xml",
            "Movie/Movie.edl",
            "Movie/Movie-MediaInfo.JSON",
        ] {
            assert!(
                is_manifest_sidecar_path(sidecar),
                "{sidecar} must be filtered out before processed media JOIN"
            );
        }
        for media in [
            "Movie/Movie.2024.mkv",
            "Movie/Movie.2024.mp4",
            "Movie/Movie.2024.strm",
            "Show/Season 01/Show.S01E01.ts",
            "Movie/Home.Clip.mov",
            "Movie/meta.json",
        ] {
            assert!(
                !is_manifest_sidecar_path(media),
                "{media} must not be treated as a sidecar"
            );
        }
    }

    #[tokio::test]
    async fn presence_single_pass_update_and_sidecar_skip_avoid_temp_tables_and_sidecar_joins()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('p-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('p-root', 'p-lib', '/media/p', '/media/p', 1, 0)",
            )
            .execute(database.pool())
            .await?;
        let roots = [NewScanManifestRoot {
            library_root_id: "p-root",
        }];
        let manifest = NewScanManifest {
            id: "p-manifest",
            job_id: "p-job",
            library_id: "p-lib",
            roots: &roots,
        };
        database
            .create_full_scan_manifest_job("p-job", "gen-new", false, &manifest, None)
            .await?;
        assert!(database.claim_scan_job("p-job").await?);
        database
            .query("UPDATE scan_jobs SET processed_media_count = 0 WHERE id = 'p-job'")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES ('item-1', 'p-lib', 'MOVIE', 'Alpha', 'alpha', 'LOCAL_CONFIRMED')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     device, inode, fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                 ) VALUES
                     ('fe-movie', 'p-root', 'Alpha.2024.mkv', 'FILE', 100, 200, 7, 11, ?, 'gen-old', 'NEW', 0),
                     ('fe-nfo', 'p-root', 'Alpha.2024.nfo', 'FILE', 50, 200, NULL, NULL, ?, 'gen-old', 'SIDECAR', 0)",
            )
            .bind(vec![1_u8; 32])
            .bind(vec![2_u8; 32])
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
                 VALUES ('src-1', 'item-1', 'LOCAL_FILE', 'fe-movie', 1)",
            )
            .execute(database.pool())
            .await?;

        // Sidecar-only unchanged chunk: single-pass presence UPDATE + zero processed-media JOINs.
        let sidecar_entries = [NewScanManifestEntry {
            relative_path: "Alpha.2024.nfo".to_owned(),
            entry_kind: "FILE".to_owned(),
            size: 50,
            modified_at: 200,
            device: None,
            inode: None,
            fingerprint: vec![2_u8; 32],
            fingerprint_pending: false,
            is_symlink: false,
            resolved_path: None,
        }];
        let sidecar_seen = [NewScanManifestSeenFilesystemEntry {
            filesystem_entry_id: "fe-nfo".to_owned(),
            relative_path: "Alpha.2024.nfo".to_owned(),
            size: 50,
            modified_at: 200,
            device: None,
            inode: None,
            fingerprint: vec![2_u8; 32],
            strm_target: None,
        }];
        let sidecar_chunk = NewScanManifestDiscoveryChunk {
            manifest_id: "p-manifest",
            job_id: "p-job",
            library_root_id: "p-root",
            child_directories: &[],
            entries: &sidecar_entries,
            positive_indexes: &[],
            unchanged_paths: &[],
            seen_filesystem_entries: &sidecar_seen,
            completed_directory: None,
        };
        database.reset_query_count();
        assert_eq!(
            database
                .commit_scan_manifest_discovery_chunk(&sidecar_chunk)
                .await?,
            1
        );
        let sidecar_only_queries = database.query_count();
        let processed_after_sidecar: i64 = database
            .query_scalar("SELECT processed_media_count FROM scan_jobs WHERE id = 'p-job'")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(processed_after_sidecar, 0);

        // Movie chunk with exact stat match takes the fast pass and increments processed_media_count.
        let movie_entries = [NewScanManifestEntry {
            relative_path: "Alpha.2024.mkv".to_owned(),
            entry_kind: "FILE".to_owned(),
            size: 100,
            modified_at: 200,
            device: Some(7),
            inode: Some(11),
            fingerprint: vec![1_u8; 32],
            fingerprint_pending: false,
            is_symlink: false,
            resolved_path: None,
        }];
        let movie_seen = [NewScanManifestSeenFilesystemEntry {
            filesystem_entry_id: "fe-movie".to_owned(),
            relative_path: "Alpha.2024.mkv".to_owned(),
            size: 100,
            modified_at: 200,
            device: Some(7),
            inode: Some(11),
            fingerprint: vec![1_u8; 32],
            strm_target: None,
        }];
        let movie_chunk = NewScanManifestDiscoveryChunk {
            manifest_id: "p-manifest",
            job_id: "p-job",
            library_root_id: "p-root",
            child_directories: &[],
            entries: &movie_entries,
            positive_indexes: &[],
            unchanged_paths: &[],
            seen_filesystem_entries: &movie_seen,
            completed_directory: None,
        };
        database.reset_query_count();
        assert_eq!(
            database
                .commit_scan_manifest_discovery_chunk(&movie_chunk)
                .await?,
            1
        );
        let movie_queries = database.query_count();
        assert!(
            sidecar_only_queries < movie_queries,
            "sidecar-only chunk must skip the processed media JOIN ({sidecar_only_queries} vs {movie_queries})"
        );
        let processed_after_movie: i64 = database
            .query_scalar("SELECT processed_media_count FROM scan_jobs WHERE id = 'p-job'")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(processed_after_movie, 1);

        let movie_state: (String, Option<String>, Option<i64>, Option<i64>) = database
            .query_as(
                "SELECT last_seen_generation, last_seen_change_kind, device, inode
                 FROM filesystem_entries WHERE id = 'fe-movie'",
            )
            .fetch_one(database.pool())
            .await?;
        assert_eq!(movie_state, ("gen-new".to_owned(), None, Some(7), Some(11)));
        Ok(())
    }
}
