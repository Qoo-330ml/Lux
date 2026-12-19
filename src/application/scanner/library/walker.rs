use super::*;

pub(in crate::application::scanner) struct FileBatchWalker {
    directories: Vec<PathBuf>,
    current: Option<(PathBuf, fs::ReadDir)>,
    include_sidecars: bool,
    canonical_root: PathBuf,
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
        }
    }

    pub(in crate::application::scanner) async fn new_with_sidecars(root: &Path) -> Self {
        Self {
            directories: vec![root.to_owned()],
            current: None,
            include_sidecars: true,
            canonical_root: Self::canonical_root(root).await,
        }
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
                self.current = Some((directory, entries));
            }

            let Some((directory, entries)) = self.current.as_mut() else {
                continue;
            };
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let path = entry.path();
                    let file_type = entry.file_type().await.map_err(|source| ScannerError::Io {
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
                    if file_type.is_file()
                        && (is_supported_movie_file(&path)
                            || (self.include_sidecars
                                && is_supported_incremental_sidecar_file(&path)))
                    {
                        files.push(path);
                    } else if file_type.is_dir() {
                        self.directories.push(path);
                    }
                }
                Ok(None) => self.current = None,
                Err(source) => {
                    return Err(ScannerError::Io {
                        path: directory.clone(),
                        source,
                    });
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
            let extension = extension.to_ascii_lowercase();
            SUPPORTED_MOVIE_EXTENSIONS.contains(&extension.as_str())
        })
}

pub(in crate::application::scanner) fn is_supported_sidecar_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "nfo" | "jpg" | "jpeg" | "png" | "webp" | "edl" | "xml"
            )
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

pub(super) fn strm_target_kind_name(target: &StrmTarget) -> &'static str {
    match target.kind {
        StrmTargetKind::Empty => "EMPTY",
        StrmTargetKind::Url => "URL",
        StrmTargetKind::Path => "PATH",
        StrmTargetKind::Smb | StrmTargetKind::Ftp | StrmTargetKind::Unsupported => "OPAQUE",
    }
}

pub(in crate::application::scanner) fn is_file_change_only_sidecar(path: &Path) -> bool {
    is_external_subtitle_file(path)
        || is_media_info_sidecar_file(path)
        || path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("xml")
                    || extension.eq_ignore_ascii_case("nfo")
                    || matches!(
                        extension.to_ascii_lowercase().as_str(),
                        "jpg" | "jpeg" | "png" | "webp" | "edl"
                    )
            })
}

pub(in crate::application::scanner) fn is_supported_incremental_sidecar_file(path: &Path) -> bool {
    is_supported_sidecar_file(path) || is_file_change_only_sidecar(path)
}

fn is_external_subtitle_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub" | "sup"
            )
        })
}

fn is_media_info_sidecar_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|file_name| file_name.to_str())
        .is_some_and(|file_name| file_name.to_ascii_lowercase().ends_with("-mediainfo.json"))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::is_supported_movie_file;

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
}
