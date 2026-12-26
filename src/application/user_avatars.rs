use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::UNIX_EPOCH,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::ImageFormat;
use tokio::fs;

use crate::domain::ids::UserId;

const USER_AVATAR_DIRECTORY: &str = "user-avatars";
pub const MAX_USER_AVATAR_BYTES: u64 = 5 * 1024 * 1024;
const MAX_AVATAR_METADATA_CACHE_ENTRIES: usize = 4_096;
const AVATAR_MAGIC_SNIFF_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AvatarFileStamp {
    size: u64,
    modified: Option<(u64, u32)>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Clone, Debug)]
struct CachedAvatarMeta {
    stamp: AvatarFileStamp,
    content_type: &'static str,
    etag: String,
}

#[derive(Clone)]
pub struct UserAvatarService {
    directory: PathBuf,
    metadata_cache: Arc<StdMutex<HashMap<UserId, CachedAvatarMeta>>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredUserAvatar {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserAvatarMetadata {
    pub content_type: &'static str,
    pub content_length: u64,
    pub etag: String,
}

pub struct UserAvatarStream {
    pub file: fs::File,
    pub content_type: &'static str,
    pub content_length: u64,
    pub etag: String,
}

impl UserAvatarService {
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            directory: config_dir.join(USER_AVATAR_DIRECTORY),
            metadata_cache: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub async fn store(
        &self,
        user_id: UserId,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<(), UserAvatarError> {
        let size = u64::try_from(bytes.len()).map_err(|_| UserAvatarError::TooLarge {
            size: u64::MAX,
            max: MAX_USER_AVATAR_BYTES,
        })?;
        if size > MAX_USER_AVATAR_BYTES {
            return Err(UserAvatarError::TooLarge {
                size,
                max: MAX_USER_AVATAR_BYTES,
            });
        }
        let bytes = normalize_avatar_bytes(content_type, bytes)?;
        avatar_content_type(content_type, &bytes)?;
        create_private_dir(&self.directory).await?;
        write_atomically(&self.avatar_path(user_id), &bytes).await?;
        self.invalidate_cached_metadata(user_id);
        Ok(())
    }

    /// Reads avatar metadata (`content_type`, `content_length`, and strong `ETag`) without
    /// reading the full file body.
    ///
    /// A warm cache entry serves `HEAD` and conditional `If-None-Match` checks from a single
    /// `lstat`; a cold entry reads only the first 32 bytes to verify the image format magic.
    pub async fn inspect(
        &self,
        user_id: UserId,
    ) -> Result<Option<UserAvatarMetadata>, UserAvatarError> {
        let path = self.avatar_path(user_id);
        let cache = Arc::clone(&self.metadata_cache);
        tokio::task::spawn_blocking(
            move || -> Result<Option<UserAvatarMetadata>, UserAvatarError> {
                let metadata = match std::fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        remove_cached_meta(&cache, user_id);
                        return Ok(None);
                    }
                    Err(source) => return Err(UserAvatarError::io(path, source)),
                };
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(UserAvatarError::InvalidPath(path));
                }
                let stamp = avatar_file_stamp(&metadata);
                if let Some(cached) = lookup_cached_meta(&cache, user_id, stamp) {
                    return Ok(Some(UserAvatarMetadata {
                        content_type: cached.content_type,
                        content_length: stamp.size,
                        etag: cached.etag,
                    }));
                }
                let mut file = open_avatar_file_nofollow(&path)?;
                let file_meta = file
                    .metadata()
                    .map_err(|source| UserAvatarError::io(path.clone(), source))?;
                if !file_meta.is_file() {
                    return Err(UserAvatarError::InvalidPath(path));
                }
                let stamp = avatar_file_stamp(&file_meta);
                let content_type = sniff_avatar_content_type(&mut file, &path)?;
                let etag = avatar_etag(stamp);
                store_cached_meta(
                    &cache,
                    user_id,
                    CachedAvatarMeta {
                        stamp,
                        content_type,
                        etag: etag.clone(),
                    },
                );
                Ok(Some(UserAvatarMetadata {
                    content_type,
                    content_length: stamp.size,
                    etag,
                }))
            },
        )
        .await
        .map_err(|error| {
            UserAvatarError::io(self.avatar_path(user_id), std::io::Error::other(error))
        })?
    }

    /// Opens an avatar file for streaming via `ReaderStream`, combining `O_NOFOLLOW` open,
    /// `fstat`, ETag derivation, and (on cold cache) 32-byte format sniffing into one
    /// `spawn_blocking` call.
    pub async fn open_stream(
        &self,
        user_id: UserId,
    ) -> Result<Option<UserAvatarStream>, UserAvatarError> {
        let path = self.avatar_path(user_id);
        let cache = Arc::clone(&self.metadata_cache);
        tokio::task::spawn_blocking(
            move || -> Result<Option<UserAvatarStream>, UserAvatarError> {
                let mut file = match open_avatar_file_nofollow(&path) {
                    Ok(file) => file,
                    Err(UserAvatarError::Io { source, .. })
                        if source.kind() == std::io::ErrorKind::NotFound =>
                    {
                        remove_cached_meta(&cache, user_id);
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                let metadata = file
                    .metadata()
                    .map_err(|source| UserAvatarError::io(path.clone(), source))?;
                if !metadata.is_file() {
                    return Err(UserAvatarError::InvalidPath(path));
                }
                let stamp = avatar_file_stamp(&metadata);
                let (content_type, etag) =
                    if let Some(cached) = lookup_cached_meta(&cache, user_id, stamp) {
                        (cached.content_type, cached.etag)
                    } else {
                        let content_type = sniff_avatar_content_type(&mut file, &path)?;
                        file.seek(SeekFrom::Start(0))
                            .map_err(|source| UserAvatarError::io(path.clone(), source))?;
                        let etag = avatar_etag(stamp);
                        store_cached_meta(
                            &cache,
                            user_id,
                            CachedAvatarMeta {
                                stamp,
                                content_type,
                                etag: etag.clone(),
                            },
                        );
                        (content_type, etag)
                    };
                Ok(Some(UserAvatarStream {
                    file: fs::File::from_std(file),
                    content_type,
                    content_length: stamp.size,
                    etag,
                }))
            },
        )
        .await
        .map_err(|error| {
            UserAvatarError::io(self.avatar_path(user_id), std::io::Error::other(error))
        })?
    }

    pub async fn load(&self, user_id: UserId) -> Result<Option<StoredUserAvatar>, UserAvatarError> {
        let path = self.avatar_path(user_id);
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(UserAvatarError::io(path, source)),
        };
        if metadata.file_type().is_symlink() {
            return Err(UserAvatarError::InvalidPath(path));
        }
        let bytes = fs::read(&path)
            .await
            .map_err(|source| UserAvatarError::io(path.clone(), source))?;
        let content_type = detected_content_type(&bytes).ok_or(UserAvatarError::InvalidContent)?;
        Ok(Some(StoredUserAvatar {
            bytes,
            content_type,
        }))
    }

    pub async fn remove(&self, user_id: UserId) -> Result<(), UserAvatarError> {
        let path = self.avatar_path(user_id);
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.invalidate_cached_metadata(user_id);
                return Ok(());
            }
            Err(source) => return Err(UserAvatarError::io(path, source)),
        };
        if metadata.file_type().is_symlink() {
            return Err(UserAvatarError::InvalidPath(path));
        }
        fs::remove_file(&path)
            .await
            .map_err(|source| UserAvatarError::io(path, source))?;
        self.invalidate_cached_metadata(user_id);
        Ok(())
    }

    fn invalidate_cached_metadata(&self, user_id: UserId) {
        remove_cached_meta(&self.metadata_cache, user_id);
    }

    fn avatar_path(&self, user_id: UserId) -> PathBuf {
        self.directory.join(user_id.to_string())
    }
}

fn avatar_file_stamp(metadata: &std::fs::Metadata) -> AvatarFileStamp {
    let modified = metadata.modified().ok().and_then(|value| {
        value
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
    });
    AvatarFileStamp {
        size: metadata.len(),
        modified,
        #[cfg(unix)]
        dev: metadata.dev(),
        #[cfg(unix)]
        ino: metadata.ino(),
    }
}

fn avatar_etag(stamp: AvatarFileStamp) -> String {
    let (secs, nanos) = stamp.modified.unwrap_or_default();
    #[cfg(unix)]
    {
        format!("\"{}-{secs}-{nanos}-{}\"", stamp.size, stamp.ino)
    }
    #[cfg(not(unix))]
    {
        format!("\"{}-{secs}-{nanos}\"", stamp.size)
    }
}

fn open_avatar_file_nofollow(path: &Path) -> Result<std::fs::File, UserAvatarError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    options.open(path).map_err(|source| {
        #[cfg(unix)]
        if source.raw_os_error() == Some(libc::ELOOP) {
            return UserAvatarError::InvalidPath(path.to_owned());
        }
        UserAvatarError::io(path.to_owned(), source)
    })
}

fn sniff_avatar_content_type(
    file: &mut std::fs::File,
    path: &Path,
) -> Result<&'static str, UserAvatarError> {
    let mut header = [0u8; AVATAR_MAGIC_SNIFF_BYTES];
    let mut filled = 0;
    while filled < header.len() {
        let read = file
            .read(&mut header[filled..])
            .map_err(|source| UserAvatarError::io(path.to_owned(), source))?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    detected_content_type(&header[..filled]).ok_or(UserAvatarError::InvalidContent)
}

fn lookup_cached_meta(
    cache: &StdMutex<HashMap<UserId, CachedAvatarMeta>>,
    user_id: UserId,
    stamp: AvatarFileStamp,
) -> Option<CachedAvatarMeta> {
    let guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get(&user_id)
        .filter(|entry| entry.stamp == stamp)
        .cloned()
}

fn store_cached_meta(
    cache: &StdMutex<HashMap<UserId, CachedAvatarMeta>>,
    user_id: UserId,
    meta: CachedAvatarMeta,
) {
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.contains_key(&user_id) && guard.len() >= MAX_AVATAR_METADATA_CACHE_ENTRIES {
        guard.clear();
    }
    guard.insert(user_id, meta);
}

fn remove_cached_meta(cache: &StdMutex<HashMap<UserId, CachedAvatarMeta>>, user_id: UserId) {
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.remove(&user_id);
}

fn avatar_content_type(content_type: &str, bytes: &[u8]) -> Result<&'static str, UserAvatarError> {
    let requested = requested_content_type(content_type);
    let detected = detected_content_type(bytes).ok_or(UserAvatarError::InvalidContent)?;
    if !matches!(
        requested,
        "application/octet-stream" | "image/jpeg" | "image/png" | "image/webp"
    ) {
        return Err(UserAvatarError::UnsupportedContentType);
    }
    if requested != "application/octet-stream" && requested != detected {
        return Err(UserAvatarError::InvalidContent);
    }
    Ok(detected)
}

fn requested_content_type(content_type: &str) -> &str {
    content_type
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or_default()
}

fn normalize_avatar_bytes<'a>(
    content_type: &str,
    bytes: &'a [u8],
) -> Result<Cow<'a, [u8]>, UserAvatarError> {
    let requested = requested_content_type(content_type);
    if requested == "application/octet-stream" || detected_content_type(bytes).is_some() {
        return Ok(Cow::Borrowed(bytes));
    }
    if !matches!(requested, "image/jpeg" | "image/png" | "image/webp") {
        return Ok(Cow::Borrowed(bytes));
    }
    let decoded = STANDARD
        .decode(bytes)
        .map_err(|_| UserAvatarError::InvalidContent)?;
    Ok(Cow::Owned(decoded))
}

fn detected_content_type(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Png => Some("image/png"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

async fn create_private_dir(path: &Path) -> Result<(), UserAvatarError> {
    fs::create_dir_all(path)
        .await
        .map_err(|source| UserAvatarError::io(path.to_owned(), source))?;
    #[cfg(unix)]
    fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .await
        .map_err(|source| UserAvatarError::io(path.to_owned(), source))?;
    Ok(())
}

async fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), UserAvatarError> {
    crate::application::fs_atomic::write_file_atomically(
        path,
        bytes,
        crate::application::fs_atomic::AtomicWriteOptions {
            temp_suffix: "avatar.tmp",
            reject_symlink_target: false,
            overwrite: true,
            private_mode_0600: true,
            require_parent_and_name: true,
        },
    )
    .await
    .map_err(|error| match error {
        crate::application::fs_atomic::AtomicWriteError::InvalidPath(path) => {
            UserAvatarError::InvalidPath(path)
        }
        crate::application::fs_atomic::AtomicWriteError::Io { path, source } => {
            UserAvatarError::io(path, source)
        }
        crate::application::fs_atomic::AtomicWriteError::SymlinkTarget(path)
        | crate::application::fs_atomic::AtomicWriteError::AlreadyExists(path) => {
            UserAvatarError::InvalidPath(path)
        }
    })
}

#[derive(Debug)]
pub enum UserAvatarError {
    UnsupportedContentType,
    InvalidContent,
    TooLarge {
        size: u64,
        max: u64,
    },
    InvalidPath(PathBuf),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl UserAvatarError {
    fn io(path: PathBuf, source: std::io::Error) -> Self {
        Self::Io { path, source }
    }
}

impl fmt::Display for UserAvatarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedContentType => {
                formatter.write_str("avatar content type is unsupported")
            }
            Self::InvalidContent => formatter.write_str("avatar content is invalid"),
            Self::TooLarge { size, max } => {
                write!(formatter, "avatar is too large: {size} > {max}")
            }
            Self::InvalidPath(path) => {
                write!(formatter, "avatar path is invalid: {}", path.display())
            }
            Self::Io { path, source } => write!(
                formatter,
                "avatar I/O failed for {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for UserAvatarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::UnsupportedContentType
            | Self::InvalidContent
            | Self::TooLarge { .. }
            | Self::InvalidPath(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use image::{DynamicImage, ImageFormat};
    use tempfile::tempdir;

    use super::{MAX_USER_AVATAR_BYTES, UserAvatarError, UserAvatarService};
    use crate::domain::ids::UserId;

    fn png_bytes() -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(1, 1)
            .write_to(&mut output, ImageFormat::Png)
            .expect("png fixture should encode");
        output.into_inner()
    }

    #[tokio::test]
    async fn stores_and_loads_a_valid_png_for_one_user() {
        let directory = tempdir().expect("temporary directory should be available");
        let service = UserAvatarService::new(directory.path().to_owned());
        let user_id = UserId::new();
        let bytes = png_bytes();

        service
            .store(user_id, "image/png", &bytes)
            .await
            .expect("valid avatar should be stored");

        let avatar = service
            .load(user_id)
            .await
            .expect("avatar should load")
            .expect("stored avatar should exist");
        assert_eq!(avatar.content_type, "image/png");
        assert_eq!(avatar.bytes, bytes);
    }

    #[tokio::test]
    async fn decodes_nextemby_base64_avatar_body_before_storing() {
        let directory = tempdir().expect("temporary directory should be available");
        let service = UserAvatarService::new(directory.path().to_owned());
        let user_id = UserId::new();
        let bytes = png_bytes();
        let encoded = STANDARD.encode(&bytes);

        service
            .store(user_id, "image/png", encoded.as_bytes())
            .await
            .expect("base64 avatar should be stored");

        let avatar = service
            .load(user_id)
            .await
            .expect("avatar should load")
            .expect("stored avatar should exist");
        assert_eq!(avatar.content_type, "image/png");
        assert_eq!(avatar.bytes, bytes);
    }

    #[tokio::test]
    async fn rejects_mismatched_and_oversized_uploads() {
        let directory = tempdir().expect("temporary directory should be available");
        let service = UserAvatarService::new(directory.path().to_owned());
        let user_id = UserId::new();
        let bytes = png_bytes();

        assert!(matches!(
            service.store(user_id, "image/jpeg", &bytes).await,
            Err(UserAvatarError::InvalidContent)
        ));
        assert!(matches!(
            service
                .store(
                    user_id,
                    "image/png",
                    &vec![0; MAX_USER_AVATAR_BYTES as usize + 1]
                )
                .await,
            Err(UserAvatarError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn inspect_and_open_stream_expose_strong_etag_and_stream_exact_bytes() {
        use tokio::io::AsyncReadExt;

        let directory = tempdir().expect("temporary directory should be available");
        let service = UserAvatarService::new(directory.path().to_owned());
        let user_id = UserId::new();
        let png = png_bytes();

        service
            .store(user_id, "image/png", &png)
            .await
            .expect("avatar stored");

        let meta_cold = service
            .inspect(user_id)
            .await
            .expect("inspect cold")
            .expect("avatar meta");
        let meta_warm = service
            .inspect(user_id)
            .await
            .expect("inspect warm")
            .expect("avatar meta");
        assert_eq!(meta_cold, meta_warm);
        assert_eq!(meta_cold.content_type, "image/png");
        assert_eq!(meta_cold.content_length, png.len() as u64);
        assert!(meta_cold.etag.starts_with('"') && meta_cold.etag.ends_with('"'));

        let mut stream = service
            .open_stream(user_id)
            .await
            .expect("open stream")
            .expect("avatar stream");
        assert_eq!(stream.etag, meta_cold.etag);
        assert_eq!(stream.content_length, png.len() as u64);
        let mut streamed_bytes = Vec::new();
        stream
            .file
            .read_to_end(&mut streamed_bytes)
            .await
            .expect("read streamed avatar");
        assert_eq!(streamed_bytes, png);

        // Replacing the avatar changes the ETag and updates cached content type.
        let mut jpeg = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(2, 2)
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .expect("jpeg fixture");
        let jpeg = jpeg.into_inner();
        service
            .store(user_id, "image/jpeg", &jpeg)
            .await
            .expect("store replacement");
        let replaced = service
            .inspect(user_id)
            .await
            .expect("inspect replaced")
            .expect("replaced meta");
        assert_eq!(replaced.content_type, "image/jpeg");
        assert_ne!(replaced.etag, meta_cold.etag);
    }
}
