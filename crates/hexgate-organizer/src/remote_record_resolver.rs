//! Remote organizer record file resolver & identity verifier
//! (aligned with Go `remote_record_resolver.go`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use hexgate_core::{HexError, Result, StorageDriver, VfsFile, normalize_cloud_path};
use hexgate_db::{FileRow, OrganizerRecordRow, RemoteFileCacheRow, Store};

/// Reports whether a file ID is path-keyed (e.g. Local / WebDAV / OpenList `/Media/...`)
/// rather than an opaque backend ID (e.g. 115 numeric `file_id`).
pub fn is_path_based_file_id(id: &str) -> bool {
    id.trim().starts_with('/')
}

/// Return deduplicated normalized candidate paths from an [`OrganizerRecordRow`]
/// in priority order: `current_path` -> `target_path` -> `original_path`.
pub fn organizer_record_paths(record: &OrganizerRecordRow) -> Vec<String> {
    let candidates = [
        record.current_path.as_str(),
        record.target_path.as_str(),
        record.original_path.as_str(),
    ];
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for raw in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_cloud_path(trimmed);
        if norm != "/" && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    out
}

/// Validate that a remotely located [`VfsFile`] matches the recorded identity
/// (`remote_file_id`, `pick_code`, `sha1`, `file_size`).
pub fn validate_organizer_record_file_identity(
    record: &OrganizerRecordRow,
    file: &VfsFile,
) -> Result<()> {
    if file.id.trim().is_empty() || file.is_dir {
        return Err(HexError::InvalidInput("返回的文件身份无效".into()));
    }

    let expected_id = record.remote_file_id.trim();
    if !expected_id.is_empty()
        && file.id.trim() != expected_id
        && !(is_path_based_file_id(expected_id) && is_path_based_file_id(&file.id))
    {
        return Err(HexError::InvalidInput(format!(
            "file_id 不一致: got {}, want {expected_id}",
            file.id
        )));
    }

    let expected_pc = record.pick_code.trim();
    if !expected_pc.is_empty()
        && !file.pick_code.trim().is_empty()
        && file.pick_code.trim() != expected_pc
        && !(is_path_based_file_id(expected_pc) && is_path_based_file_id(&file.pick_code))
    {
        return Err(HexError::InvalidInput(format!(
            "pickcode 不一致: got {}, want {expected_pc}",
            file.pick_code
        )));
    }

    let expected_sha1 = record.sha1.trim();
    if !expected_sha1.is_empty()
        && !file.sha1.trim().is_empty()
        && !file.sha1.trim().eq_ignore_ascii_case(expected_sha1)
    {
        return Err(HexError::InvalidInput(format!(
            "SHA1 不一致: got {}, want {expected_sha1}",
            file.sha1
        )));
    }

    if record.file_size > 0 && file.size > 0 && file.size != record.file_size {
        return Err(HexError::InvalidInput(format!(
            "文件大小不一致: got {}, want {}",
            file.size, record.file_size
        )));
    }

    Ok(())
}

/// Locate the remote file for an organizer record and verify its identity (`file_id`, `pick_code`, `sha1`, `size`).
///
/// Backward-compatible wrapper around [`resolve_remote_organizer_record_file_with_store`] without DB cache fallback.
pub async fn resolve_remote_organizer_record_file(
    driver: &Arc<dyn StorageDriver>,
    record: &OrganizerRecordRow,
) -> Result<VfsFile> {
    resolve_remote_organizer_record_file_with_store(driver, None, record).await
}

fn vfs_from_remote_cache_row(row: &RemoteFileCacheRow) -> VfsFile {
    VfsFile {
        id: row.file_id.clone(),
        parent_id: row.parent_id.clone(),
        name: row.name.clone(),
        path: normalize_cloud_path(&row.path),
        size: row.size,
        is_dir: row.is_dir,
        pick_code: row.pick_code.clone(),
        sha1: row.sha1.clone(),
        ..Default::default()
    }
}

fn vfs_from_file_row(row: &FileRow) -> VfsFile {
    VfsFile {
        id: row.fid.clone(),
        parent_id: row.cid.clone(),
        name: row.name.clone(),
        path: normalize_cloud_path(&row.path),
        size: row.size,
        is_dir: row.is_dir != 0,
        pick_code: row.pick_code.clone(),
        sha1: row.sha1.clone(),
        ..Default::default()
    }
}

/// Locate the remote file for an organizer record with full `remote_file_id` / `pick_code` DB cache
/// fallback (`Store::get_remote_file_by_remote_id`, `Store::get_remote_file_by_pick_code`,
/// `Store::get_file_by_pick_code`) and strict identity verification (`file_id`, `pick_code`, `sha1`, `size`).
///
/// - Probes `current_path`, `target_path`, `original_path`, AND any relocated paths discovered from
///   `remote_file_cache` / `files` via `remote_file_id` or `pick_code`.
/// - Immediately fails with `HexError::InvalidInput` if a file matches with a mismatched SHA1,
///   size, pickcode, or opaque file ID (preventing destructive moves of the wrong file).
/// - For opaque backends (e.g. 115), if the file moved out of known paths, verifies its cached
///   `parent_id` via driver or returns the identity-verified opaque DB record so reorganize succeeds.
pub async fn resolve_remote_organizer_record_file_with_store(
    driver: &Arc<dyn StorageDriver>,
    store: Option<&Store>,
    record: &OrganizerRecordRow,
) -> Result<VfsFile> {
    let mut paths = organizer_record_paths(record);
    let mut seen_paths: HashSet<String> = paths.iter().cloned().collect();
    let mut cached_candidates: Vec<VfsFile> = Vec::new();

    if let Some(st) = store {
        let acct = driver.account_name();
        let rec_fid = record.remote_file_id.trim();
        if !rec_fid.is_empty() {
            let row = match st.get_remote_file_by_remote_id(acct, rec_fid).await {
                Ok(Some(r)) => Some(r),
                _ if !acct.is_empty() => st
                    .get_remote_file_by_remote_id("", rec_fid)
                    .await
                    .ok()
                    .flatten(),
                _ => None,
            };
            if let Some(r) = row {
                let vf = vfs_from_remote_cache_row(&r);
                if vf.path != "/" && seen_paths.insert(vf.path.clone()) {
                    paths.push(vf.path.clone());
                }
                cached_candidates.push(vf);
            }
        }

        let rec_pc = record.pick_code.trim();
        if !rec_pc.is_empty() {
            if let Ok(Some(r)) = st.get_remote_file_by_pick_code(rec_pc).await {
                let vf = vfs_from_remote_cache_row(&r);
                if vf.path != "/" && seen_paths.insert(vf.path.clone()) {
                    paths.push(vf.path.clone());
                }
                cached_candidates.push(vf);
            }
            if let Ok(Some(f)) = st.get_file_by_pick_code(rec_pc).await {
                let vf = vfs_from_file_row(&f);
                if vf.path != "/" && seen_paths.insert(vf.path.clone()) {
                    paths.push(vf.path.clone());
                }
                cached_candidates.push(vf);
            }
        }
    }

    if paths.is_empty() && cached_candidates.is_empty() {
        return Err(HexError::NotFound(
            "file not found: empty organizer record path".into(),
        ));
    }

    let is_opaque_driver = !driver.kind().is_path_keyed();
    let mut last_err: Option<HexError> = None;

    for path in &paths {
        let parent = Path::new(path)
            .parent()
            .map(|p| normalize_cloud_path(&p.to_string_lossy()))
            .unwrap_or_else(|| "/".to_owned());
        let file_name = Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if file_name.is_empty() {
            continue;
        }

        let dir = match driver.get_dir_by_path(&parent).await {
            Ok(d) => d,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        let found = match driver.search_file_in_dir(&dir.id, file_name).await {
            Ok(Some(f)) => f,
            Ok(None) => {
                // Fallback: if opaque remote_file_id or pick_code is known, scan parent dir entries
                let rec_fid = record.remote_file_id.trim();
                let rec_pc = record.pick_code.trim();
                if is_opaque_driver
                    && (!rec_fid.is_empty() || !rec_pc.is_empty())
                    && let Ok(entries) = driver.list_dir(&dir.id).await
                    && let Some(matched) = entries.into_iter().find(|e| {
                        !e.is_dir
                            && ((!rec_fid.is_empty() && e.id == rec_fid)
                                || (!rec_pc.is_empty() && e.pick_code == rec_pc))
                    })
                {
                    matched
                } else {
                    last_err = Some(HexError::NotFound(format!("file not found: {path}")));
                    continue;
                }
            }
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        // File found at path — identity MUST match!
        validate_organizer_record_file_identity(record, &found)?;
        let mut resolved = found;
        if resolved.path.trim().is_empty() {
            resolved.path = path.clone();
        }
        return Ok(resolved);
    }

    // Fallback via DB-cached `remote_file_id` / `pick_code` records (handles externally moved files)
    for cached in cached_candidates {
        if is_opaque_driver && !cached.parent_id.trim().is_empty() {
            let live_hit = if !cached.name.trim().is_empty() {
                driver
                    .search_file_in_dir(&cached.parent_id, &cached.name)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let live_hit = match live_hit {
                Some(f) => Some(f),
                None => driver
                    .list_dir(&cached.parent_id)
                    .await
                    .ok()
                    .and_then(|entries| {
                        entries.into_iter().find(|e| {
                            !e.is_dir
                                && ((!cached.id.is_empty() && e.id == cached.id)
                                    || (!cached.pick_code.is_empty()
                                        && e.pick_code == cached.pick_code))
                        })
                    }),
            };
            if let Some(mut live) = live_hit {
                validate_organizer_record_file_identity(record, &live)?;
                if live.path.trim().is_empty() && !cached.path.trim().is_empty() {
                    live.path = cached.path;
                }
                return Ok(live);
            }
        }

        // If driver could not list parent dir (or opaque backend ID is trusted), still validate strict identity!
        if !cached.id.trim().is_empty() && !is_path_based_file_id(&cached.id) {
            validate_organizer_record_file_identity(record, &cached)?;
            return Ok(cached);
        }
    }

    Err(last_err.unwrap_or_else(|| {
        HexError::NotFound(format!(
            "file not found in organizer record paths: {}",
            paths.join(", ")
        ))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsKind};
    use std::collections::HashMap;

    struct StaticFileDriver {
        file: Option<VfsFile>,
    }

    #[async_trait]
    impl StorageDriver for StaticFileDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "test115"
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            Ok(VfsFile {
                id: format!("dir:{path}"),
                name: "dir".into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(self.file.clone().into_iter().collect())
        }
        async fn list_flat_tree(&self, _d: &str, _r: &str, _t: Option<u8>) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
            unreachable!()
        }
        async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
            unreachable!()
        }
        async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_files(&self, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
            unreachable!()
        }
        async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
            Ok(vec![])
        }
        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    fn sample_record() -> OrganizerRecordRow {
        OrganizerRecordRow {
            id: 1,
            pipeline_job_id: 0,
            task_index: 0,
            task_name: "t".into(),
            media_type: "movie".into(),
            status: "success".into(),
            original_name: "Demo.mkv".into(),
            original_path: "/Inbox/Demo.mkv".into(),
            current_path: "/Media/Movies/Demo (2020)/Demo (2020).mkv".into(),
            remote_file_id: "fid-100".into(),
            pick_code: "pc100".into(),
            sha1: "AABBCCDD".into(),
            file_size: 2048,
            target_name: "Demo (2020).mkv".into(),
            target_path: "/Media/Movies/Demo (2020)/Demo (2020).mkv".into(),
            tmdb_id: 10,
            tmdb_title: "Demo".into(),
            tmdb_year: 2020,
            season: 0,
            episode: 0,
            quality: String::new(),
            source: String::new(),
            video_codec: String::new(),
            message: String::new(),
            manual_override: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn verifies_sha1_and_size_and_rejects_mismatched_remote_file() {
        let rec = sample_record();

        let ok_drv: Arc<dyn StorageDriver> = Arc::new(StaticFileDriver {
            file: Some(VfsFile {
                id: "fid-100".into(),
                name: "Demo (2020).mkv".into(),
                size: 2048,
                pick_code: "pc100".into(),
                sha1: "aabbccdd".into(),
                ..Default::default()
            }),
        });
        let resolved = resolve_remote_organizer_record_file(&ok_drv, &rec)
            .await
            .unwrap();
        assert_eq!(resolved.id, "fid-100");

        let bad_sha_drv: Arc<dyn StorageDriver> = Arc::new(StaticFileDriver {
            file: Some(VfsFile {
                id: "fid-100".into(),
                name: "Demo (2020).mkv".into(),
                size: 2048,
                pick_code: "pc100".into(),
                sha1: "DEADBEEF".into(),
                ..Default::default()
            }),
        });
        let err = resolve_remote_organizer_record_file(&bad_sha_drv, &rec)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA1"));

        let bad_size_drv: Arc<dyn StorageDriver> = Arc::new(StaticFileDriver {
            file: Some(VfsFile {
                id: "fid-100".into(),
                name: "Demo (2020).mkv".into(),
                size: 9999,
                pick_code: "pc100".into(),
                sha1: "aabbccdd".into(),
                ..Default::default()
            }),
        });
        let err2 = resolve_remote_organizer_record_file(&bad_size_drv, &rec)
            .await
            .unwrap_err();
        assert!(err2.to_string().contains("大小"));
    }

    #[tokio::test]
    async fn resolves_moved_file_via_remote_file_id_and_pick_code_in_store() {
        use hexgate_db::Database;

        struct MovedFileDriver {
            entries_by_dir: HashMap<String, Vec<VfsFile>>,
        }

        #[async_trait]
        impl StorageDriver for MovedFileDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115-main"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                let norm = normalize_cloud_path(path);
                if self.entries_by_dir.contains_key(&norm) {
                    Ok(VfsFile {
                        id: format!("dir:{norm}"),
                        name: "dir".into(),
                        path: norm,
                        is_dir: true,
                        ..Default::default()
                    })
                } else {
                    Err(HexError::NotFound(norm))
                }
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                let key = dir_id.strip_prefix("dir:").unwrap_or(dir_id);
                Ok(self.entries_by_dir.get(key).cloned().unwrap_or_default())
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                unreachable!()
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let rec = sample_record();

        // File was moved externally to `/Archive/Demo.mkv`, so all recorded paths miss!
        let moved_vfs = VfsFile {
            id: "fid-100".into(),
            parent_id: "dir:/Archive".into(),
            name: "Demo.mkv".into(),
            path: "/Archive/Demo.mkv".into(),
            size: 2048,
            pick_code: "pc100".into(),
            sha1: "aabbccdd".into(),
            ..Default::default()
        };
        let mut entries = HashMap::new();
        entries.insert("/Archive".to_owned(), vec![moved_vfs.clone()]);
        let drv: Arc<dyn StorageDriver> = Arc::new(MovedFileDriver {
            entries_by_dir: entries,
        });

        // Without store, stale paths fail with NotFound
        assert!(
            resolve_remote_organizer_record_file(&drv, &rec)
                .await
                .is_err()
        );

        // Case 1: remote_file_cache has the moved file indexed by remote_file_id
        store
            .upsert_remote_file(&RemoteFileCacheRow {
                driver_name: "115-main".into(),
                parent_path: "/Archive".into(),
                path: "/Archive/Demo.mkv".into(),
                file_id: "fid-100".into(),
                parent_id: "dir:/Archive".into(),
                name: "Demo.mkv".into(),
                is_dir: false,
                size: 2048,
                pick_code: "pc100".into(),
                sha1: "aabbccdd".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        let hit1 = resolve_remote_organizer_record_file_with_store(&drv, Some(&store), &rec)
            .await
            .unwrap();
        assert_eq!(hit1.id, "fid-100");
        assert_eq!(hit1.path, "/Archive/Demo.mkv");

        // Case 2: record lacks remote_file_id -> resolves via pick_code in `files` table
        store
            .delete_remote_file_by_path("115-main", "/Archive/Demo.mkv")
            .await
            .unwrap();
        store
            .upsert_file(&FileRow {
                fid: "fid-100".into(),
                cid: "dir:/Archive".into(),
                name: "Demo.mkv".into(),
                path: "/Archive/Demo.mkv".into(),
                size: 2048,
                pick_code: "pc100".into(),
                sha1: "aabbccdd".into(),
                is_dir: 0,
                ..Default::default()
            })
            .await
            .unwrap();

        let mut rec_pc_only = rec.clone();
        rec_pc_only.remote_file_id.clear();
        let hit2 =
            resolve_remote_organizer_record_file_with_store(&drv, Some(&store), &rec_pc_only)
                .await
                .unwrap();
        assert_eq!(hit2.id, "fid-100");
        assert_eq!(hit2.pick_code, "pc100");
    }
}
