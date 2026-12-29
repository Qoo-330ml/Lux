use super::*;
use crate::storage::sql_templates::manifest_discovery_known_paths_template;
use std::collections::{HashMap, HashSet};

struct ManifestBaselineGenerationSnapshot {
    library_root_id: String,
    generation: String,
    queried_paths: HashSet<String>,
    seen_in_generation_paths: HashSet<String>,
}

tokio::task_local! {
    static MANIFEST_BASELINE_GENERATIONS: ManifestBaselineGenerationSnapshot;
}

pub(super) struct ManifestDiscoveryFilePathCounts<'a> {
    pub(super) file_paths: Vec<&'a str>,
    pub(super) inserted_file_count: usize,
    pub(super) unchanged_file_count: usize,
}

impl Database {
    pub(crate) async fn list_scan_manifest_filesystem_baselines_with_generation(
        &self,
        library_root_id: &str,
        relative_paths: &[String],
        current_generation: &str,
    ) -> Result<
        (
            HashMap<String, StoredScanManifestFilesystemBaseline>,
            HashSet<String>,
        ),
        StorageError,
    > {
        let mut baselines = HashMap::with_capacity(relative_paths.len());
        let mut seen_in_generation = HashSet::new();
        let max_chunk_size = super::manifest_path_query_chunk_size(self.backend());
        for paths in relative_paths.chunks(max_chunk_size) {
            if paths.is_empty() {
                continue;
            }
            let capacity = paths.len().next_power_of_two().min(max_chunk_size);
            let padding_count = capacity.saturating_sub(paths.len());
            let placeholders = crate::storage::repository::sql_placeholders(capacity);
            let query = format!(
                "SELECT id, relative_path, entry_kind, size, modified_at, device, inode,
                        fingerprint, is_missing, last_seen_generation
                 FROM filesystem_entries
                 WHERE library_root_id = ? AND relative_path IN ({placeholders})"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query)).bind(library_root_id);
            for path in paths {
                statement = statement.bind(path);
            }
            for _ in 0..padding_count {
                statement = statement.bind(None::<String>);
            }
            for row in statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                let relative_path: String = row.get("relative_path");
                let last_seen_generation: String = row.get("last_seen_generation");
                if last_seen_generation == current_generation {
                    seen_in_generation.insert(relative_path.clone());
                }
                let baseline = StoredScanManifestFilesystemBaseline {
                    id: row.get("id"),
                    entry_kind: row.get("entry_kind"),
                    size: row.get("size"),
                    modified_at: row.get("modified_at"),
                    device: row.get("device"),
                    inode: row.get("inode"),
                    fingerprint: row.get("fingerprint"),
                    is_missing: row.get::<i64, _>("is_missing") != 0,
                };
                baselines.insert(relative_path, baseline);
            }
        }
        Ok((baselines, seen_in_generation))
    }

    pub(crate) async fn commit_scan_manifest_discovery_chunks_with_baseline_generations(
        &self,
        chunks: &[NewScanManifestDiscoveryChunk<'_>],
        baseline_generations: Option<(&str, &str, HashSet<String>, HashSet<String>)>,
    ) -> Result<ManifestDiscoveryCommitResult, StorageError> {
        match baseline_generations {
            Some((library_root_id, generation, queried_paths, seen_in_generation_paths)) => {
                let snapshot = ManifestBaselineGenerationSnapshot {
                    library_root_id: library_root_id.to_owned(),
                    generation: generation.to_owned(),
                    queried_paths,
                    seen_in_generation_paths,
                };
                MANIFEST_BASELINE_GENERATIONS
                    .scope(snapshot, self.commit_scan_manifest_discovery_chunks(chunks))
                    .await
            }
            None => self.commit_scan_manifest_discovery_chunks(chunks).await,
        }
    }

    pub(super) async fn query_manifest_discovery_file_paths<'a>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        chunk: &NewScanManifestDiscoveryChunk<'_>,
        discovery_format_version: i64,
        generation: &str,
        entries: &[&'a NewScanManifestEntry],
        unchanged_paths: &[&str],
    ) -> Result<ManifestDiscoveryFilePathCounts<'a>, StorageError> {
        let file_paths = entries
            .iter()
            .filter(|entry| entry.entry_kind == "FILE")
            .map(|entry| entry.relative_path.as_str())
            .collect::<Vec<_>>();
        let known_path_started = Instant::now();
        if discovery_format_version == 3
            && let Ok(Some((inserted_file_count, unchanged_file_count))) =
                MANIFEST_BASELINE_GENERATIONS.try_with(|snapshot| {
                    if snapshot.library_root_id != chunk.library_root_id
                        || snapshot.generation != generation
                        || !file_paths
                            .iter()
                            .all(|path| snapshot.queried_paths.contains(*path))
                    {
                        return None;
                    }
                    let inserted_file_count = file_paths
                        .iter()
                        .filter(|path| !snapshot.seen_in_generation_paths.contains(**path))
                        .count();
                    let unchanged_file_count = unchanged_paths
                        .iter()
                        .filter(|path| !snapshot.seen_in_generation_paths.contains(**path))
                        .count();
                    Some((inserted_file_count, unchanged_file_count))
                })
        {
            record_manifest_storage_stage(
                "known_path_query",
                known_path_started,
                file_paths.len().saturating_add(unchanged_paths.len()),
                file_paths.len(),
                0,
            );
            return Ok(ManifestDiscoveryFilePathCounts {
                file_paths,
                inserted_file_count,
                unchanged_file_count,
            });
        }
        let mut known_file_paths = std::collections::HashSet::new();
        let path_chunk_size = super::manifest_path_query_chunk_size(self.backend());
        for paths in file_paths.chunks(path_chunk_size) {
            if paths.is_empty() {
                continue;
            }
            let template = manifest_discovery_known_paths_template(
                &self.filesystem_path_templates,
                self.backend(),
                discovery_format_version,
                paths.len(),
            );
            let is_full_batch = paths.len() == path_chunk_size;
            let mut statement = match template {
                Ok(sql) if is_full_batch => self.query(sqlx::AssertSqlSafe(sql)),
                Ok(sql) => self.query_dynamic(sqlx::AssertSqlSafe(sql)),
                Err(_) => {
                    let query = if discovery_format_version == 3 {
                        let values = std::iter::repeat_n("(?)", paths.len())
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "WITH incoming(relative_path) AS (VALUES {values})
                             SELECT incoming.relative_path FROM incoming
                             WHERE EXISTS (
                                 SELECT 1 FROM filesystem_entries entry
                                   WHERE entry.library_root_id = ?
                                   AND entry.relative_path = incoming.relative_path
                                   AND entry.last_seen_generation = ?
                             )"
                        )
                    } else {
                        let placeholders =
                            crate::storage::repository::sql_placeholders(paths.len());
                        format!(
                            "SELECT DISTINCT relative_path FROM scan_manifest_entries
                             WHERE manifest_id = ? AND library_root_id = ? AND entry_kind = 'FILE'
                               AND relative_path IN ({placeholders})"
                        )
                    };
                    self.query_dynamic(sqlx::AssertSqlSafe(query))
                }
            };
            if discovery_format_version == 3 {
                for path in paths {
                    statement = statement.bind(path);
                }
                statement = statement.bind(chunk.library_root_id).bind(generation);
            } else {
                statement = statement
                    .bind(chunk.manifest_id)
                    .bind(chunk.library_root_id);
                for path in paths {
                    statement = statement.bind(path);
                }
            }
            known_file_paths.extend(
                statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .into_iter()
                    .map(|row| row.get::<String, _>("relative_path")),
            );
        }
        let inserted_file_count = file_paths
            .iter()
            .filter(|path| !known_file_paths.contains(**path))
            .count();
        let unchanged_file_count = unchanged_paths
            .iter()
            .filter(|path| !known_file_paths.contains(**path))
            .count();
        record_manifest_storage_stage(
            "known_path_query",
            known_path_started,
            file_paths.len().saturating_add(unchanged_paths.len()),
            file_paths.len(),
            0,
        );

        Ok(ManifestDiscoveryFilePathCounts {
            file_paths,
            inserted_file_count,
            unchanged_file_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn baseline_generation_snapshot_eliminates_write_tx_known_path_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('g-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('g-root', 'g-lib', '/media/g', '/media/g', 1, 0)",
            )
            .execute(database.pool())
            .await?;
        let roots = [NewScanManifestRoot {
            library_root_id: "g-root",
        }];
        let manifest = NewScanManifest {
            id: "g-manifest",
            job_id: "g-job",
            library_id: "g-lib",
            roots: &roots,
        };
        database
            .create_full_scan_manifest_job("g-job", "gen-current", false, &manifest, None)
            .await?;
        assert!(database.claim_scan_job("g-job").await?);
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     device, inode, fingerprint, last_seen_generation, is_missing
                 ) VALUES
                     ('fe-seen', 'g-root', 'Already.Seen.mkv', 'FILE', 10, 20, 1, 1, ?, 'gen-current', 0),
                     ('fe-old', 'g-root', 'Prior.Gen.mkv', 'FILE', 10, 20, 1, 2, ?, 'gen-old', 0)",
            )
            .bind(vec![1_u8; 32])
            .bind(vec![2_u8; 32])
            .execute(database.pool())
            .await?;

        let paths = vec!["Already.Seen.mkv".to_owned(), "Prior.Gen.mkv".to_owned()];
        let (baselines, seen_in_gen) = database
            .list_scan_manifest_filesystem_baselines_with_generation(
                "g-root",
                &paths,
                "gen-current",
            )
            .await?;
        assert_eq!(baselines.len(), 2);
        assert!(seen_in_gen.contains("Already.Seen.mkv"));
        assert!(!seen_in_gen.contains("Prior.Gen.mkv"));

        let entries = [
            NewScanManifestEntry {
                relative_path: "Already.Seen.mkv".to_owned(),
                entry_kind: "FILE".to_owned(),
                size: 10,
                modified_at: 20,
                device: Some(1),
                inode: Some(1),
                fingerprint: vec![1_u8; 32],
                fingerprint_pending: false,
                is_symlink: false,
                resolved_path: None,
            },
            NewScanManifestEntry {
                relative_path: "Prior.Gen.mkv".to_owned(),
                entry_kind: "FILE".to_owned(),
                size: 10,
                modified_at: 20,
                device: Some(1),
                inode: Some(2),
                fingerprint: vec![2_u8; 32],
                fingerprint_pending: false,
                is_symlink: false,
                resolved_path: None,
            },
        ];
        let unchanged = ["Already.Seen.mkv".to_owned(), "Prior.Gen.mkv".to_owned()];
        let seen_entries = [NewScanManifestSeenFilesystemEntry {
            filesystem_entry_id: "fe-old".to_owned(),
            relative_path: "Prior.Gen.mkv".to_owned(),
            size: 10,
            modified_at: 20,
            device: Some(1),
            inode: Some(2),
            fingerprint: vec![2_u8; 32],
            strm_target: None,
        }];
        let chunk = NewScanManifestDiscoveryChunk {
            manifest_id: "g-manifest",
            job_id: "g-job",
            library_root_id: "g-root",
            child_directories: &[],
            entries: &entries,
            positive_indexes: &[],
            unchanged_paths: &unchanged,
            seen_filesystem_entries: &seen_entries,
            completed_directory: None,
        };
        let queried: HashSet<String> = paths.into_iter().collect();

        database.reset_query_count();
        let with_snapshot = database
            .commit_scan_manifest_discovery_chunks_with_baseline_generations(
                std::slice::from_ref(&chunk),
                Some(("g-root", "gen-current", queried, seen_in_gen)),
            )
            .await?;
        let queries_with_snapshot = database.query_count();
        assert_eq!(
            with_snapshot.observed_file_count, 1,
            "only Prior.Gen.mkv should be newly counted in gen-current"
        );

        let unchanged_count: i64 = database
            .query_scalar("SELECT unchanged_count FROM scan_manifests WHERE id = 'g-manifest'")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(unchanged_count, 1);

        // Fallback without snapshot executes the SQL known_path_query and counts 0 on replay.
        database.reset_query_count();
        let fallback = database
            .commit_scan_manifest_discovery_chunks_with_baseline_generations(
                std::slice::from_ref(&chunk),
                None,
            )
            .await?;
        let queries_without_snapshot = database.query_count();
        assert_eq!(fallback.observed_file_count, 0);
        assert!(
            queries_with_snapshot < queries_without_snapshot,
            "reusing baseline generations must skip the write-tx known-path query ({queries_with_snapshot} vs {queries_without_snapshot})"
        );
        Ok(())
    }
}
