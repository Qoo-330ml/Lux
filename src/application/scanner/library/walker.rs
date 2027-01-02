use std::ffi::OsString;

use super::super::names::DirectoryRegularFilesCache;
use super::*;

pub(in crate::application::scanner) struct FileBatchWalker {
    directories: Vec<PathBuf>,
    current: Option<(PathBuf, fs::ReadDir, Option<HashSet<OsString>>)>,
    include_sidecars: bool,
    canonical_root: PathBuf,
    ignore_extra_dirs_under_root: Option<PathBuf>,
    regular_files_cache: Option<DirectoryRegularFilesCache>,
}

/// Resolves a walked link on a blocking thread.
///
/// The containment check canonicalizes the link target and reads its metadata, and a link may
/// point anywhere — including a slow or unreachable network mount — so it must never run inline in
/// the async walk. A link whose check cannot be completed is skipped, exactly like a link whose
/// target cannot be resolved.
async fn link_target_is_allowed(canonical_root: PathBuf, link_path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || {
        followed_symlink_file_is_allowed(&canonical_root, &link_path)
    })
    .await
    .unwrap_or(false)
}

impl FileBatchWalker {
    /// Canonicalizes the root before the walk so symlink containment checks compare like with
    /// like. An unresolvable root keeps its verbatim form, which then simply never matches.
    async fn canonical_root(root: &Path) -> PathBuf {
        fs::canonicalize(root)
            .await
            .unwrap_or_else(|_| root.to_owned())
    }

    pub(in crate::application::scanner) async fn new(root: &Path) -> Self {
        Self {
            directories: vec![root.to_owned()],
            current: None,
            include_sidecars: false,
            canonical_root: Self::canonical_root(root).await,
            ignore_extra_dirs_under_root: None,
            regular_files_cache: None,
        }
    }

    pub(in crate::application::scanner) async fn new_with_sidecars(root: &Path) -> Self {
        Self {
            directories: vec![root.to_owned()],
            current: None,
            include_sidecars: true,
            canonical_root: Self::canonical_root(root).await,
            ignore_extra_dirs_under_root: None,
            regular_files_cache: None,
        }
    }

    pub(in crate::application::scanner) async fn with_canonical_root(
        mut self,
        library_root: &Path,
    ) -> Self {
        self.canonical_root = Self::canonical_root(library_root).await;
        self
    }

    pub(in crate::application::scanner) fn ignoring_extra_directories(
        mut self,
        library_root: PathBuf,
    ) -> Self {
        self.ignore_extra_dirs_under_root = Some(library_root);
        self
    }

    pub(in crate::application::scanner) fn with_regular_files_cache(
        mut self,
        regular_files_cache: DirectoryRegularFilesCache,
    ) -> Self {
        self.regular_files_cache = Some(regular_files_cache);
        self
    }

    pub(in crate::application::scanner) async fn next_batch(
        &mut self,
        batch_size: usize,
    ) -> Result<Option<Vec<PathBuf>>, ScannerError> {
        if batch_size == 0 {
            return Ok(None);
        }
        let mut files = Vec::with_capacity(batch_size);
        while files.len() < batch_size {
            if self.current.is_none() {
                let Some(directory) = self.directories.pop() else {
                    break;
                };
                let entries =
                    fs::read_dir(&directory)
                        .await
                        .map_err(|source| ScannerError::Io {
                            path: directory.clone(),
                            source,
                        })?;
                let regular_files = self.regular_files_cache.is_some().then(HashSet::new);
                self.current = Some((directory, entries, regular_files));
            }

            let mut finished_directory = false;
            {
                let Some((directory, entries, regular_files)) = self.current.as_mut() else {
                    continue;
                };
                match entries.next_entry().await {
                    Ok(Some(entry)) => {
                        let path = entry.path();
                        let file_type =
                            entry.file_type().await.map_err(|source| ScannerError::Io {
                                path: path.clone(),
                                source,
                            })?;
                        if file_type.is_symlink() {
                            let candidate = is_supported_movie_file(&path)
                                || (self.include_sidecars
                                    && is_supported_incremental_sidecar_file(&path));
                            if candidate
                                && link_target_is_allowed(self.canonical_root.clone(), path.clone())
                                    .await
                            {
                                files.push(path);
                            }
                            continue;
                        }
                        if file_type.is_file() {
                            if let Some(regular_files) = regular_files.as_mut() {
                                regular_files.insert(entry.file_name());
                            }
                            if is_supported_movie_file(&path)
                                || (self.include_sidecars
                                    && is_supported_incremental_sidecar_file(&path))
                            {
                                files.push(path);
                            }
                        } else if file_type.is_dir() {
                            let is_ignored_extra = self
                                .ignore_extra_dirs_under_root
                                .as_deref()
                                .and_then(|library_root| path.strip_prefix(library_root).ok())
                                .and_then(Path::to_str)
                                .is_some_and(|relative_dir| {
                                    is_ignored_extra_relative_directory("SERIES", relative_dir)
                                });
                            if !is_ignored_extra {
                                self.directories.push(path);
                            }
                        }
                    }
                    Ok(None) => finished_directory = true,
                    Err(source) => {
                        return Err(ScannerError::Io {
                            path: directory.clone(),
                            source,
                        });
                    }
                }
            }
            if finished_directory {
                let finished = self.current.take();
                if let (Some(cache), Some((finished_dir, _, Some(regular_files)))) =
                    (&self.regular_files_cache, finished)
                {
                    cache
                        .insert_directory_regular_files(finished_dir, regular_files)
                        .await;
                }
            }
        }
        if files.is_empty() {
            Ok(None)
        } else {
            files.sort();
            Ok(Some(files))
        }
    }
}

pub(in crate::application::scanner) fn is_supported_movie_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            SUPPORTED_MOVIE_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

pub(in crate::application::scanner) fn is_supported_sidecar_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("nfo")
                || extension.eq_ignore_ascii_case("jpg")
                || extension.eq_ignore_ascii_case("jpeg")
                || extension.eq_ignore_ascii_case("png")
                || extension.eq_ignore_ascii_case("webp")
                || extension.eq_ignore_ascii_case("edl")
                || extension.eq_ignore_ascii_case("xml")
        })
}

pub(in crate::application::scanner) fn is_strm_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
}

pub(in crate::application::scanner) async fn read_strm_target(
    path: &Path,
) -> Result<StrmTarget, ScannerError> {
    let file = fs::File::open(path)
        .await
        .map_err(|source| ScannerError::Io {
            path: path.to_owned(),
            source,
        })?;
    let mut contents = String::new();
    let bytes_read = file
        .take(u64::try_from(MAX_STRM_TARGET_BYTES.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_string(&mut contents)
        .await
        .map_err(|source| ScannerError::Io {
            path: path.to_owned(),
            source,
        })?;
    if bytes_read > MAX_STRM_TARGET_BYTES {
        return Err(ScannerError::Io {
            path: path.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "STRM target exceeds the size limit",
            ),
        });
    }
    Ok(classify_strm_target(&contents))
}

pub(in crate::application::scanner) fn strm_target_kind_name(target: &StrmTarget) -> &'static str {
    match target.kind {
        StrmTargetKind::Empty => "EMPTY",
        StrmTargetKind::Url => "URL",
        StrmTargetKind::Path => "PATH",
        StrmTargetKind::Smb
        | StrmTargetKind::Ftp
        | StrmTargetKind::Plugin
        | StrmTargetKind::Unsupported => "OPAQUE",
    }
}

pub(in crate::application::scanner) fn is_file_change_only_sidecar(path: &Path) -> bool {
    is_supported_sidecar_file(path)
        || is_external_subtitle_file(path)
        || is_media_info_sidecar_file(path)
}

pub(in crate::application::scanner) fn is_supported_incremental_sidecar_file(path: &Path) -> bool {
    is_file_change_only_sidecar(path)
}

fn is_external_subtitle_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("srt")
                || extension.eq_ignore_ascii_case("ass")
                || extension.eq_ignore_ascii_case("ssa")
                || extension.eq_ignore_ascii_case("vtt")
                || extension.eq_ignore_ascii_case("sub")
                || extension.eq_ignore_ascii_case("sup")
        })
}

fn is_media_info_sidecar_file(path: &Path) -> bool {
    const SUFFIX: &[u8] = b"-mediainfo.json";
    path.file_name()
        .and_then(|file_name| file_name.to_str())
        .is_some_and(|file_name| {
            file_name
                .len()
                .checked_sub(SUFFIX.len())
                .is_some_and(|start| file_name.as_bytes()[start..].eq_ignore_ascii_case(SUFFIX))
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        DirectoryRegularFilesCache, FileBatchWalker, is_supported_incremental_sidecar_file,
        is_supported_movie_file,
    };

    #[test]
    fn movie_file_allowlist_accepts_expanded_containers_case_insensitively() {
        for name in [
            "a.mkv", "a.MKV", "a.mp4", "a.Mp4", "a.strm", "a.ts", "a.TS", "a.m2ts", "a.mov",
            "a.webm", "a.WEBM", "a.avi", "a.asf", "a.wmv", "a.flv",
        ] {
            assert!(
                is_supported_movie_file(Path::new(name)),
                "{name} must be a movie"
            );
        }
    }

    #[test]
    fn movie_file_allowlist_rejects_sidecars_and_unlisted_extensions() {
        for name in [
            "a.nfo",
            "a.jpg",
            "a.srt",
            "a.mpg",
            "a.ogv",
            "a",
            "a.mkv.part",
        ] {
            assert!(
                !is_supported_movie_file(Path::new(name)),
                "{name} must not be a movie"
            );
        }
    }

    #[test]
    fn sidecar_allowlist_matches_case_insensitively_without_false_positives() {
        for name in [
            "movie.NFO",
            "poster.JPG",
            "fanart.jpeg",
            "logo.PNG",
            "thumb.WEBP",
            "clip.EDL",
            "danmaku.XML",
            "sub.SRT",
            "sub.ass",
            "sub.SSA",
            "sub.vtt",
            "sub.sub",
            "sub.SUP",
            "电影-MediaInfo.JSON",
        ] {
            assert!(
                is_supported_incremental_sidecar_file(Path::new(name)),
                "{name} must be a tracked sidecar"
            );
        }
        for name in ["notes.txt", "data.json", "movie.mkv", "README", ".DS_Store"] {
            assert!(
                !is_supported_incremental_sidecar_file(Path::new(name)),
                "{name} must not be a tracked sidecar"
            );
        }
    }

    #[tokio::test]
    async fn walker_with_cache_populates_regular_files_for_sibling_variant_lookup()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let movie_dir = temp_dir.path().join("Movies");
        tokio::fs::create_dir_all(&movie_dir).await?;
        let base = movie_dir.join("ADN-610.mkv");
        let variant = movie_dir.join("ADN-610-C.mp4");
        let sidecar = movie_dir.join("ADN-610.nfo");
        tokio::fs::write(&base, b"base").await?;
        tokio::fs::write(&variant, b"variant").await?;
        tokio::fs::write(&sidecar, b"<movie />").await?;

        let cache = DirectoryRegularFilesCache::default();
        let mut walker = FileBatchWalker::new_with_sidecars(&movie_dir)
            .await
            .with_regular_files_cache(cache.clone());
        let files = walker
            .next_batch(16)
            .await?
            .expect("walker must yield files");
        assert_eq!(files.len(), 3);
        assert!(walker.next_batch(16).await?.is_none());

        assert_eq!(
            cache
                .infer_sibling_movie_variant_suffix(&variant)
                .await
                .as_deref(),
            Some("C")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn walker_with_canonical_root_allows_symlinks_within_library_root_outside_start_subdir()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let temp_dir = tempfile::tempdir()?;
        let library_root = temp_dir.path().join("Library");
        let shared_dir = library_root.join("Shared");
        let sub_dir = library_root.join("Movies/Collection");
        let outside_dir = temp_dir.path().join("Outside");
        tokio::fs::create_dir_all(&shared_dir).await?;
        tokio::fs::create_dir_all(&sub_dir).await?;
        tokio::fs::create_dir_all(&outside_dir).await?;

        let in_root_target = shared_dir.join("Real.2024.mkv");
        let outside_target = outside_dir.join("Escape.2024.mkv");
        tokio::fs::write(&in_root_target, b"in-root").await?;
        tokio::fs::write(&outside_target, b"outside").await?;

        let in_root_link = sub_dir.join("Linked.2024.mkv");
        let outside_link = sub_dir.join("Escape.2024.mkv");
        symlink(&in_root_target, &in_root_link)?;
        symlink(&outside_target, &outside_link)?;

        let mut walker = FileBatchWalker::new_with_sidecars(&sub_dir)
            .await
            .with_canonical_root(&library_root)
            .await;
        let files = walker
            .next_batch(16)
            .await?
            .expect("in-root symlink inside subdirectory must be collected");
        assert_eq!(files, vec![in_root_link]);
        assert!(walker.next_batch(16).await?.is_none());
        Ok(())
    }
}
