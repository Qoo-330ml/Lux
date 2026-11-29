use std::{
    fmt,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
};
use uuid::Uuid;

/// Configuration for [`write_file_atomically`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AtomicWriteOptions {
    /// Suffix appended to the temporary sibling file name (e.g. `"metadata.tmp"`).
    pub temp_suffix: &'static str,
    /// When true, fails with [`AtomicWriteError::SymlinkTarget`] if the target is a symlink.
    pub reject_symlink_target: bool,
    /// When false, fails with [`AtomicWriteError::AlreadyExists`] if the target already exists.
    pub overwrite: bool,
    /// When true on Unix, restricts the temp file to `0o600` before renaming it into place.
    pub private_mode_0600: bool,
    /// When true, fails if `target` has no explicit parent directory or file name; otherwise falls
    /// back to `.` as parent.
    pub require_parent_and_name: bool,
}

impl Default for AtomicWriteOptions {
    fn default() -> Self {
        Self {
            temp_suffix: "tmp",
            reject_symlink_target: false,
            overwrite: true,
            private_mode_0600: false,
            require_parent_and_name: false,
        }
    }
}

#[derive(Debug)]
pub(crate) enum AtomicWriteError {
    InvalidPath(PathBuf),
    SymlinkTarget(PathBuf),
    AlreadyExists(PathBuf),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl AtomicWriteError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl fmt::Display for AtomicWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(path) => write!(formatter, "invalid target path: {}", path.display()),
            Self::SymlinkTarget(path) => {
                write!(formatter, "target cannot be a symlink: {}", path.display())
            }
            Self::AlreadyExists(path) => {
                write!(formatter, "target already exists: {}", path.display())
            }
            Self::Io { path, source } => {
                write!(
                    formatter,
                    "atomic write failed for {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for AtomicWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidPath(_) | Self::SymlinkTarget(_) | Self::AlreadyExists(_) => None,
        }
    }
}

async fn check_target_preconditions(
    target: &Path,
    options: AtomicWriteOptions,
) -> Result<(), AtomicWriteError> {
    if !options.reject_symlink_target && options.overwrite {
        return Ok(());
    }
    match fs::symlink_metadata(target).await {
        Ok(metadata) if options.reject_symlink_target && metadata.file_type().is_symlink() => {
            Err(AtomicWriteError::SymlinkTarget(target.to_owned()))
        }
        Ok(_) if !options.overwrite => Err(AtomicWriteError::AlreadyExists(target.to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(AtomicWriteError::io(target, source)),
        Ok(_) => Ok(()),
    }
}

/// Writes `bytes` to a unique sibling temporary file, fsyncs the file, atomically renames it to
/// `target`, and fsyncs the parent directory. Cleans up the temporary file on any error.
pub(crate) async fn write_file_atomically(
    target: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
) -> Result<(), AtomicWriteError> {
    let parent = if options.require_parent_and_name {
        let parent = target
            .parent()
            .ok_or_else(|| AtomicWriteError::InvalidPath(target.to_owned()))?;
        let valid_name = target
            .file_name()
            .and_then(|value| value.to_str())
            .is_some();
        if !valid_name {
            return Err(AtomicWriteError::InvalidPath(target.to_owned()));
        }
        parent
    } else {
        target.parent().unwrap_or_else(|| Path::new("."))
    };

    check_target_preconditions(target, options).await?;

    let temporary = parent.join(format!(".lux-{}.{}", Uuid::now_v7(), options.temp_suffix));
    let result = async {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .map_err(|source| AtomicWriteError::io(&temporary, source))?;
        file.write_all(bytes)
            .await
            .map_err(|source| AtomicWriteError::io(&temporary, source))?;
        file.sync_all()
            .await
            .map_err(|source| AtomicWriteError::io(&temporary, source))?;
        drop(file);

        #[cfg(unix)]
        if options.private_mode_0600 {
            fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
                .await
                .map_err(|source| AtomicWriteError::io(&temporary, source))?;
        }

        check_target_preconditions(target, options).await?;

        fs::rename(&temporary, target)
            .await
            .map_err(|source| AtomicWriteError::io(target, source))?;
        let directory = fs::File::open(parent)
            .await
            .map_err(|source| AtomicWriteError::io(parent, source))?;
        directory
            .sync_all()
            .await
            .map_err(|source| AtomicWriteError::io(parent, source))?;
        Ok(())
    }
    .await;

    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::{AtomicWriteError, AtomicWriteOptions, write_file_atomically};

    #[tokio::test]
    async fn writes_replaces_and_honors_no_overwrite_and_private_mode() {
        let dir = tempdir().expect("tempdir");
        let target = dir.path().join("payload.bin");

        write_file_atomically(
            &target,
            b"first",
            AtomicWriteOptions {
                temp_suffix: "test.tmp",
                reject_symlink_target: true,
                overwrite: false,
                private_mode_0600: true,
                require_parent_and_name: true,
            },
        )
        .await
        .expect("initial write");
        assert_eq!(tokio::fs::read(&target).await.expect("read"), b"first");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&target)
                .await
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let err = write_file_atomically(
            &target,
            b"second",
            AtomicWriteOptions {
                overwrite: false,
                ..AtomicWriteOptions::default()
            },
        )
        .await
        .expect_err("must reject overwrite");
        assert!(matches!(err, AtomicWriteError::AlreadyExists(_)));

        write_file_atomically(&target, b"second", AtomicWriteOptions::default())
            .await
            .expect("overwrite");
        assert_eq!(tokio::fs::read(&target).await.expect("read"), b"second");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlink_target_when_enabled() {
        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        tokio::fs::write(&real, b"keep").await.expect("write real");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let err = write_file_atomically(
            &link,
            b"overwrite",
            AtomicWriteOptions {
                reject_symlink_target: true,
                ..AtomicWriteOptions::default()
            },
        )
        .await
        .expect_err("symlink rejected");
        assert!(matches!(err, AtomicWriteError::SymlinkTarget(_)));
        assert_eq!(tokio::fs::read(&real).await.expect("read real"), b"keep");
    }
}
