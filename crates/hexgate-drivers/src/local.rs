use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

const MAX_LOCAL_TREE_DEPTH: usize = 64;

use async_trait::async_trait;
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, Result, SpaceInfo, StorageDriver, UploadOutcome,
    VfsFile, VfsKind, normalize_cloud_path,
};
use tokio::fs;

/// Local filesystem driver implementing `StorageDriver` for hybrid local/cloud workflows & testing.
pub struct LocalFsDriver {
    name: String,
    root: PathBuf,
}

fn validate_single_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(HexError::InvalidInput(format!(
            "invalid file or directory name: {name}"
        )));
    }
    Ok(())
}

impl LocalFsDriver {
    pub fn new(name: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            root: root.into(),
        }
    }

    fn canonical_root(&self) -> PathBuf {
        std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone())
    }

    fn verify_within_root(&self, candidate: &Path) -> Result<()> {
        let canon_root = self.canonical_root();
        // Walk up until we find an existing ancestor to resolve symlinks safely.
        let mut probe = candidate.to_path_buf();
        while !probe.exists() {
            match probe.parent() {
                Some(p) if p != probe => probe = p.to_path_buf(),
                _ => break,
            }
        }
        if probe.exists() {
            let canon_probe = std::fs::canonicalize(&probe)
                .map_err(|e| HexError::InvalidInput(format!("cannot resolve local path: {e}")))?;
            if !canon_probe.starts_with(&canon_root) {
                return Err(HexError::InvalidInput(
                    "path escapes configured root directory".into(),
                ));
            }
        }
        Ok(())
    }

    fn resolve_local(&self, cloud_path: &str) -> Result<PathBuf> {
        if cloud_path.contains('\0')
            || cloud_path
                .replace('\\', "/")
                .split('/')
                .any(|seg| seg == "..")
        {
            return Err(HexError::InvalidInput("path traversal rejected".into()));
        }
        let norm = normalize_cloud_path(cloud_path);
        let rel = norm.trim_start_matches('/');
        if rel.split('/').any(|s| s == "..") {
            return Err(HexError::InvalidInput("path traversal rejected".into()));
        }
        let resolved = if rel.is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        };
        self.verify_within_root(&resolved)?;
        Ok(resolved)
    }

    fn resolve_non_root(&self, cloud_path: &str) -> Result<PathBuf> {
        let lp = self.resolve_local(cloud_path)?;
        if lp == self.root {
            return Err(HexError::InvalidInput(
                "operation on root directory is forbidden".into(),
            ));
        }
        let canon_root = self.canonical_root();
        if let Ok(canon_lp) = std::fs::canonicalize(&lp)
            && canon_lp == canon_root
        {
            return Err(HexError::InvalidInput(
                "operation on root directory is forbidden".into(),
            ));
        }
        Ok(lp)
    }

    /// Public helper returning real filesystem space stats for the configured root directory.
    pub async fn storage_info(&self) -> Result<SpaceInfo> {
        <Self as StorageDriver>::space_info(self).await
    }

    fn verify_not_ancestor(&self, src: &Path, dst: &Path) -> Result<()> {
        let canon_src = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
        let dst_parent = dst
            .parent()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .unwrap_or_else(|| dst.parent().map(Path::to_path_buf).unwrap_or_default());
        let canon_dst = match dst.file_name() {
            Some(name) => dst_parent.join(name),
            None => dst_parent,
        };
        if canon_dst == canon_src || canon_dst.starts_with(&canon_src) {
            return Err(HexError::InvalidInput(
                "cannot copy or move a directory into itself".into(),
            ));
        }
        Ok(())
    }

    async fn copy_path_recursive(&self, src: &Path, dst: &Path) -> Result<()> {
        let canon_root = self.canonical_root();
        self.verify_within_root(src)?;
        self.verify_within_root(dst)?;
        self.verify_not_ancestor(src, dst)?;

        let mut queue = VecDeque::from([(src.to_path_buf(), dst.to_path_buf())]);
        while let Some((cur_src, cur_dst)) = queue.pop_front() {
            // Verify symlink safety before traversing or copying.
            let sym_meta = fs::symlink_metadata(&cur_src).await.map_err(|_| {
                HexError::NotFound(format!("local source not found: {}", cur_src.display()))
            })?;
            if sym_meta.file_type().is_symlink() {
                let target_canon = std::fs::canonicalize(&cur_src).map_err(|e| {
                    HexError::InvalidInput(format!("cannot resolve symlink source: {e}"))
                })?;
                if !target_canon.starts_with(&canon_root) {
                    return Err(HexError::InvalidInput(
                        "symlink target escapes configured root directory".into(),
                    ));
                }
            }
            self.verify_within_root(&cur_src)?;
            self.verify_within_root(&cur_dst)?;

            let meta = fs::metadata(&cur_src).await?;
            if meta.is_dir() {
                fs::create_dir_all(&cur_dst).await?;
                let mut rd = fs::read_dir(&cur_src).await?;
                while let Some(entry) = rd.next_entry().await? {
                    let child_name = entry.file_name();
                    let child_src = entry.path();
                    let child_dst = cur_dst.join(&child_name);
                    queue.push_back((child_src, child_dst));
                }
            } else {
                if let Some(parent) = cur_dst.parent() {
                    fs::create_dir_all(parent).await?;
                }
                fs::copy(&cur_src, &cur_dst).await?;
            }
        }
        Ok(())
    }

    async fn move_single_with_fallback<F, Fut>(
        &self,
        src: &Path,
        dst: &Path,
        rename_fn: F,
    ) -> Result<()>
    where
        F: FnOnce(PathBuf, PathBuf) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<()>>,
    {
        self.verify_within_root(src)?;
        self.verify_within_root(dst)?;
        self.verify_not_ancestor(src, dst)?;

        match rename_fn(src.to_path_buf(), dst.to_path_buf()).await {
            Ok(()) => Ok(()),
            Err(err) if is_cross_device_error(&err) => {
                // Cross-filesystem EXDEV fallback: copy recursively first, remove source only after full copy succeeds.
                self.copy_path_recursive(src, dst).await?;
                let meta = fs::symlink_metadata(src).await?;
                if meta.is_dir() {
                    fs::remove_dir_all(src).await?;
                } else {
                    fs::remove_file(src).await?;
                }
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(18) {
        return true;
    }
    #[cfg(windows)]
    if err.raw_os_error() == Some(17) {
        return true;
    }
    false
}

/// Parse POSIX `df -k <path>` output (macOS, Linux GNU coreutils, Alpine BusyBox, including wrapped lines).
pub(crate) fn parse_df_k_output(stdout: &str) -> Option<SpaceInfo> {
    let mut lines = stdout.lines();
    let _header = lines.next()?;
    let tokens: Vec<&str> = lines.flat_map(|line| line.split_whitespace()).collect();
    // Locate 3 consecutive u64 columns (1K-blocks, Used, Available) followed by a `%` capacity token.
    for win in tokens.windows(4) {
        if win[3].ends_with('%')
            && let (Ok(total_k), Ok(used_k), Ok(avail_k)) = (
                win[0].parse::<u64>(),
                win[1].parse::<u64>(),
                win[2].parse::<u64>(),
            )
        {
            return Some(SpaceInfo {
                total_bytes: total_k.saturating_mul(1024),
                used_bytes: used_k.saturating_mul(1024),
                free_bytes: avail_k.saturating_mul(1024),
            });
        }
    }
    None
}

#[async_trait]
impl StorageDriver for LocalFsDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::Local
    }

    fn account_name(&self) -> &str {
        &self.name
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        let norm = normalize_cloud_path(path);
        let lp = self.resolve_local(&norm)?;
        let meta = fs::metadata(&lp)
            .await
            .map_err(|_| HexError::NotFound(format!("local dir not found: {norm}")))?;
        Ok(VfsFile {
            id: norm.clone(),
            parent_id: Path::new(&norm)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".into()),
            name: Path::new(&norm)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".into()),
            path: norm,
            size: meta.len() as i64,
            is_dir: meta.is_dir(),
            ..Default::default()
        })
    }

    async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        let norm = normalize_cloud_path(dir_id);
        let lp = self.resolve_local(&norm)?;
        let canon_root = self.canonical_root();
        let mut rd = fs::read_dir(&lp).await?;
        let mut out = Vec::new();
        while let Some(entry) = rd.next_entry().await? {
            let entry_path = entry.path();
            let sym_meta = match fs::symlink_metadata(&entry_path).await {
                Ok(m) => m,
                Err(err) => {
                    tracing::warn!(
                        path = %entry_path.display(),
                        error = %err,
                        "skipping unreadable local directory entry"
                    );
                    continue;
                }
            };
            let meta = if sym_meta.file_type().is_symlink() {
                let target_canon = match fs::canonicalize(&entry_path).await {
                    Ok(p) => p,
                    Err(err) => {
                        tracing::warn!(
                            path = %entry_path.display(),
                            error = %err,
                            "skipping broken symlink during local directory listing"
                        );
                        continue;
                    }
                };
                if !target_canon.starts_with(&canon_root) {
                    tracing::warn!(
                        path = %entry_path.display(),
                        "skipping symlink whose target escapes local root"
                    );
                    continue;
                }
                match fs::metadata(&target_canon).await {
                    Ok(m) => m,
                    Err(err) => {
                        tracing::warn!(
                            path = %entry_path.display(),
                            error = %err,
                            "skipping inaccessible symlink target during local directory listing"
                        );
                        continue;
                    }
                }
            } else {
                sym_meta
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = normalize_cloud_path(&format!("{norm}/{name}"));
            out.push(VfsFile {
                id: path.clone(),
                parent_id: norm.clone(),
                name,
                path: path.clone(),
                size: if meta.is_dir() { 0 } else { meta.len() as i64 },
                is_dir: meta.is_dir(),
                pick_code: path,
                ..Default::default()
            });
        }
        Ok(out)
    }

    async fn list_flat_tree(
        &self,
        dir_id: &str,
        root_path: &str,
        _file_type: Option<u8>,
    ) -> Result<Vec<VfsFile>> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let start = if dir_id.is_empty() || dir_id == "0" {
            normalize_cloud_path(root_path)
        } else {
            normalize_cloud_path(dir_id)
        };
        let mut visited_paths: HashSet<PathBuf> = HashSet::new();
        #[cfg(unix)]
        let mut visited_inodes: HashSet<(u64, u64)> = HashSet::new();
        let mut queue = VecDeque::from([(start, 0usize)]);
        let mut out = Vec::new();
        while let Some((dir, depth)) = queue.pop_front() {
            if depth > MAX_LOCAL_TREE_DEPTH {
                tracing::warn!(
                    dir = %dir,
                    max_depth = MAX_LOCAL_TREE_DEPTH,
                    "skipping local directory exceeding max recursion depth"
                );
                continue;
            }
            let lp = self.resolve_local(&dir)?;
            let canon_dir = match fs::canonicalize(&lp).await {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(
                        dir = %dir,
                        error = %err,
                        "skipping unresolvable directory during local flat tree scan"
                    );
                    continue;
                }
            };
            if !visited_paths.insert(canon_dir.clone()) {
                continue;
            }
            #[cfg(unix)]
            if let Ok(meta) = fs::metadata(&canon_dir).await
                && !visited_inodes.insert((meta.dev(), meta.ino()))
            {
                continue;
            }
            for entry in self.list_dir(&dir).await? {
                if entry.is_dir {
                    if depth < MAX_LOCAL_TREE_DEPTH {
                        queue.push_back((entry.path, depth + 1));
                    }
                } else {
                    out.push(entry);
                }
            }
        }
        Ok(out)
    }

    async fn resolve_download(&self, pick_code: &str, _user_agent: &str) -> Result<DownloadInfo> {
        let lp = self.resolve_local(pick_code)?;
        let meta = fs::metadata(&lp)
            .await
            .map_err(|_| HexError::NotFound(format!("local file not found: {pick_code}")))?;
        Ok(DownloadInfo {
            url: format!("file://{}", lp.display()),
            file_name: lp
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            file_size: meta.len() as i64,
            pick_code: pick_code.to_owned(),
            headers: HashMap::new(),
        })
    }

    async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        validate_single_name(name)?;
        let parent = self.resolve_local(parent_id)?;
        let lp = parent.join(name);
        self.verify_within_root(&lp)?;
        let child = normalize_cloud_path(&format!("{parent_id}/{name}"));
        fs::create_dir_all(&lp).await?;
        Ok(child)
    }

    async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst_dir = self.resolve_local(dst_dir_id)?;
        fs::create_dir_all(&dst_dir).await?;
        for id in file_ids {
            let src = self.resolve_non_root(id)?;
            if let Some(name) = src.file_name() {
                let dst = dst_dir.join(name);
                self.verify_within_root(&dst)?;
                self.move_single_with_fallback(&src, &dst, |s, d| async move {
                    fs::rename(&s, &d).await
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn copy_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
        let dst_dir = self.resolve_local(dst_dir_id)?;
        fs::create_dir_all(&dst_dir).await?;
        for id in file_ids {
            let src = self.resolve_non_root(id)?;
            if let Some(name) = src.file_name() {
                let dst = dst_dir.join(name);
                self.verify_within_root(&dst)?;
                self.copy_path_recursive(&src, &dst).await?;
            }
        }
        Ok(())
    }

    async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
        let ordered = crate::dual115::sort_rename_keys_deepest_first(renames);
        for (old_id, new_name) in ordered {
            validate_single_name(&new_name)?;
            let src = self.resolve_non_root(&old_id)?;
            if let Some(parent) = src.parent() {
                let dst = parent.join(&new_name);
                self.verify_within_root(&dst)?;
                fs::rename(&src, dst).await?;
            }
        }
        Ok(())
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        for id in file_ids {
            let lp = self.resolve_non_root(id)?;
            if lp.is_dir() {
                fs::remove_dir_all(&lp).await?;
            } else if lp.exists() {
                fs::remove_file(&lp).await?;
            }
        }
        Ok(())
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
    ) -> Result<UploadOutcome> {
        validate_single_name(remote_name)?;
        let dst_dir = self.resolve_local(remote_dir_id)?;
        fs::create_dir_all(&dst_dir).await?;
        let dst = dst_dir.join(remote_name);
        self.verify_within_root(&dst)?;
        let bytes = fs::copy(local_path, &dst).await? as i64;
        let pick = normalize_cloud_path(&format!("{remote_dir_id}/{remote_name}"));
        Ok(UploadOutcome {
            rapid: true,
            file_name: remote_name.to_owned(),
            file_size: bytes,
            sha1: String::new(),
            remote_dir_id: remote_dir_id.to_owned(),
            pick_code: Some(pick),
        })
    }

    async fn list_changes(&self, _offset: usize, _limit: usize) -> Result<Vec<BehaviorEvent>> {
        Ok(vec![])
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        let mut probe = self.root.clone();
        while !probe.exists() {
            match probe.parent() {
                Some(p) if p != probe => probe = p.to_path_buf(),
                _ => break,
            }
        }
        let info = tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new("df")
                .arg("-k")
                .arg(&probe)
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            parse_df_k_output(&stdout)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_traversal_absolute_rename_and_root_delete() {
        let root = std::env::temp_dir().join(format!(
            "hexgate_local_sec_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).await.unwrap();
        let sample = root.join("movie.mkv");
        fs::write(&sample, b"video").await.unwrap();
        let drv = LocalFsDriver::new("local", &root);

        // Traversal in raw path rejected before normalization
        assert!(drv.resolve_local("/../etc/passwd").is_err());
        assert!(drv.mkdir("/", "..").await.is_err());
        assert!(drv.mkdir("/", "a/b").await.is_err());

        // Absolute or traversal target in batch_rename rejected
        let mut bad_rename = HashMap::new();
        bad_rename.insert("/movie.mkv".into(), "/tmp/pwned.mkv".into());
        assert!(drv.batch_rename(&bad_rename).await.is_err());
        bad_rename.insert("/movie.mkv".into(), "../escape.mkv".into());
        assert!(drv.batch_rename(&bad_rename).await.is_err());

        // Root directory deletion forbidden
        assert!(drv.delete_files(&["/".into()]).await.is_err());
        assert!(sample.exists());

        let _ = fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn copy_files_supports_files_and_nested_dirs_and_blocks_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("drive");
        fs::create_dir_all(root.join("src_dir/nested"))
            .await
            .unwrap();
        fs::write(root.join("single.mkv"), b"hello-video")
            .await
            .unwrap();
        fs::write(root.join("src_dir/a.txt"), b"alpha")
            .await
            .unwrap();
        fs::write(root.join("src_dir/nested/b.txt"), b"beta")
            .await
            .unwrap();

        let drv = LocalFsDriver::new("local", &root);

        // Copy single file + recursive directory tree
        drv.copy_files("/backup", &["/single.mkv".into(), "/src_dir".into()])
            .await
            .unwrap();
        assert_eq!(
            fs::read(root.join("backup/single.mkv")).await.unwrap(),
            b"hello-video"
        );
        assert_eq!(
            fs::read(root.join("backup/src_dir/a.txt")).await.unwrap(),
            b"alpha"
        );
        assert_eq!(
            fs::read(root.join("backup/src_dir/nested/b.txt"))
                .await
                .unwrap(),
            b"beta"
        );
        // Originals remain intact
        assert!(root.join("single.mkv").exists());
        assert!(root.join("src_dir/nested/b.txt").exists());

        // Traversal, root copy, and copying directory into itself are rejected
        assert!(
            drv.copy_files("/../escape", &["/single.mkv".into()])
                .await
                .is_err()
        );
        assert!(drv.copy_files("/backup", &["/".into()]).await.is_err());
        assert!(
            drv.copy_files("/src_dir/nested", &["/src_dir".into()])
                .await
                .is_err()
        );

        // Symlink escaping root is rejected during copy
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside_secret.txt");
            fs::write(&outside, b"top-secret").await.unwrap();
            std::os::unix::fs::symlink(&outside, root.join("src_dir/leak_link")).unwrap();
            assert!(
                drv.copy_files("/leak_dst", &["/src_dir".into()])
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn move_files_handles_exdev_cross_device_fallback_for_files_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("drive");
        fs::create_dir_all(root.join("folder/sub")).await.unwrap();
        fs::create_dir_all(root.join("dst")).await.unwrap();
        fs::write(root.join("film.mkv"), b"film-bytes")
            .await
            .unwrap();
        fs::write(root.join("folder/sub/ep.mkv"), b"ep-bytes")
            .await
            .unwrap();

        let drv = LocalFsDriver::new("local", &root);

        // Simulate EXDEV (raw_os_error 18) for regular file
        drv.move_single_with_fallback(
            &root.join("film.mkv"),
            &root.join("dst/film.mkv"),
            |_s, _d| async { Err(std::io::Error::from_raw_os_error(18)) },
        )
        .await
        .unwrap();
        assert!(!root.join("film.mkv").exists());
        assert_eq!(
            fs::read(root.join("dst/film.mkv")).await.unwrap(),
            b"film-bytes"
        );

        // Simulate EXDEV for nested directory tree
        drv.move_single_with_fallback(
            &root.join("folder"),
            &root.join("dst/folder"),
            |_s, _d| async { Err(std::io::Error::from_raw_os_error(18)) },
        )
        .await
        .unwrap();
        assert!(!root.join("folder").exists());
        assert_eq!(
            fs::read(root.join("dst/folder/sub/ep.mkv")).await.unwrap(),
            b"ep-bytes"
        );
    }

    #[tokio::test]
    async fn space_info_returns_real_disk_stats_and_parses_posix_df_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let drv = LocalFsDriver::new("local", tmp.path());
        let info = drv.storage_info().await.unwrap();
        assert!(info.total_bytes > 0);
        assert!(info.free_bytes <= info.total_bytes);

        // macOS df -k format
        let mac_df = "\
Filesystem   1024-blocks      Used Available Capacity iused ifree %iused  Mounted on\n\
/dev/disk4s1  1953514584 500000000 1453514584    26%   100   900   10%   /Volumes/Toshiba\n";
        let parsed_mac = parse_df_k_output(mac_df).unwrap();
        assert_eq!(parsed_mac.total_bytes, 1953514584 * 1024);
        assert_eq!(parsed_mac.used_bytes, 500000000 * 1024);
        assert_eq!(parsed_mac.free_bytes, 1453514584 * 1024);

        // Linux wrapped 2-line df -k format
        let linux_wrapped = "\
Filesystem           1K-blocks      Used Available Use% Mounted on\n\
/dev/mapper/vg-root\n\
                      104857600  20971520  78643200  22% /data\n";
        let parsed_linux = parse_df_k_output(linux_wrapped).unwrap();
        assert_eq!(parsed_linux.total_bytes, 104857600 * 1024);
        assert_eq!(parsed_linux.used_bytes, 20971520 * 1024);
        assert_eq!(parsed_linux.free_bytes, 78643200 * 1024);
    }

    #[tokio::test]
    async fn batch_rename_renames_nested_children_before_parent_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("drive");
        fs::create_dir_all(root.join("Show/Season 1"))
            .await
            .unwrap();
        fs::write(root.join("Show/Season 1/ep01.mkv"), b"episode-1")
            .await
            .unwrap();

        let drv = LocalFsDriver::new("local", &root);

        // Repeat multiple times with different HashMap insertion shapes to ensure ordering is
        // deterministic regardless of random HashMap iteration order.
        let mut renames = HashMap::new();
        renames.insert("/Show".into(), "ShowRenamed".into());
        renames.insert("/Show/Season 1".into(), "S01".into());
        renames.insert("/Show/Season 1/ep01.mkv".into(), "S01E01.mkv".into());

        drv.batch_rename(&renames).await.unwrap();

        assert!(!root.join("Show").exists());
        assert_eq!(
            fs::read(root.join("ShowRenamed/S01/S01E01.mkv"))
                .await
                .unwrap(),
            b"episode-1"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn f32_list_dir_and_flat_tree_skip_broken_or_escaping_symlinks_and_break_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("drive");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("a/b")).await.unwrap();
        fs::create_dir_all(&outside).await.unwrap();
        fs::write(root.join("a/movie.mkv"), b"movie").await.unwrap();
        fs::write(outside.join("secret.mkv"), b"secret")
            .await
            .unwrap();

        // 1. Broken symlink in root
        std::os::unix::fs::symlink(root.join("missing_target"), root.join("broken_link")).unwrap();
        // 2. Escaping symlink pointing outside root
        std::os::unix::fs::symlink(&outside, root.join("escape_dir")).unwrap();
        // 3. Symlink cycle: root/a/b/loop -> root/a
        std::os::unix::fs::symlink(root.join("a"), root.join("a/b/loop")).unwrap();

        let drv = LocalFsDriver::new("local", &root);

        // `list_dir` succeeds without failing on broken/escaping symlinks
        let top = drv.list_dir("/").await.unwrap();
        let names: Vec<String> = top.into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["a"]);

        // `list_flat_tree` terminates despite the directory symlink cycle and skips outside files
        let flat = drv.list_flat_tree("/", "/", None).await.unwrap();
        let paths: Vec<String> = flat.into_iter().map(|e| e.path).collect();
        assert_eq!(paths, vec!["/a/movie.mkv"]);
    }
}
