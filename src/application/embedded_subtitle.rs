use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{Notify, Semaphore},
    time::timeout,
};

use crate::storage::StoredSubtitleStream;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_048_576;
const DEFAULT_CONCURRENCY: usize = 4;
const DEFAULT_MAX_CACHE_ENTRIES: usize = 64;
const DEFAULT_MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmbeddedSubtitleError {
    InvalidSource,
    UnsupportedFormat,
    Missing,
    Forbidden,
    Limit,
    Timeout,
    Spawn,
    Io,
    ProcessFailed,
}

impl_display_error! {
    EmbeddedSubtitleError {
        Self::InvalidSource => "本地内嵌字幕不可用";
        Self::UnsupportedFormat => "字幕格式不受支持";
        Self::Missing => "字幕媒体不存在";
        Self::Forbidden => "字幕媒体路径不可用";
        Self::Limit => "字幕内容超过大小限制";
        Self::Timeout => "字幕提取超时";
        Self::Spawn | Self::Io | Self::ProcessFailed => "字幕提取失败";
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EmbeddedSubtitleResult {
    pub bytes: Arc<[u8]>,
    pub format: &'static str,
    pub content_type: &'static str,
    pub etag: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct EmbeddedSubtitleCacheKey {
    canonical_path: PathBuf,
    stream_index: i64,
    format: &'static str,
    file_len: u64,
    modified_nanos: Option<i128>,
    inode: Option<u64>,
}

struct CachedSubtitle {
    result: EmbeddedSubtitleResult,
    byte_len: usize,
    last_hit: u64,
}

struct EmbeddedSubtitleCache {
    max_entries: usize,
    max_bytes: usize,
    entries: HashMap<EmbeddedSubtitleCacheKey, CachedSubtitle>,
    order: BTreeMap<u64, EmbeddedSubtitleCacheKey>,
    total_bytes: usize,
    clock: u64,
}

impl EmbeddedSubtitleCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            total_bytes: 0,
            clock: 0,
        }
    }

    fn get(&mut self, key: &EmbeddedSubtitleCacheKey) -> Option<EmbeddedSubtitleResult> {
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&entry.last_hit);
        self.clock = self.clock.wrapping_add(1);
        entry.last_hit = self.clock;
        self.order.insert(self.clock, key.clone());
        Some(entry.result.clone())
    }

    fn insert(&mut self, key: EmbeddedSubtitleCacheKey, result: EmbeddedSubtitleResult) {
        let byte_len = result.bytes.len();
        if self.max_entries == 0 || byte_len > self.max_bytes {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.order.remove(&previous.last_hit);
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_len);
        }
        while self.entries.len() >= self.max_entries
            || self.total_bytes.saturating_add(byte_len) > self.max_bytes
        {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        self.order.insert(clock, key.clone());
        self.entries.insert(
            key,
            CachedSubtitle {
                result,
                byte_len,
                last_hit: clock,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.total_bytes)
    }
}

struct InflightSlot {
    notify: Arc<Notify>,
    outcome: Mutex<Option<Result<EmbeddedSubtitleResult, EmbeddedSubtitleError>>>,
}

impl InflightSlot {
    fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            outcome: Mutex::new(None),
        }
    }

    fn set_outcome(&self, result: Result<EmbeddedSubtitleResult, EmbeddedSubtitleError>) {
        let mut guard = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(result);
    }

    fn get_outcome(&self) -> Option<Result<EmbeddedSubtitleResult, EmbeddedSubtitleError>> {
        self.outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

struct InflightGuard {
    inflight: Arc<Mutex<HashMap<EmbeddedSubtitleCacheKey, Arc<InflightSlot>>>>,
    key: EmbeddedSubtitleCacheKey,
    slot: Arc<InflightSlot>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
            {
                inflight.remove(&self.key);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

#[derive(Clone)]
pub(crate) struct EmbeddedSubtitleService {
    ffmpeg_executable: PathBuf,
    timeout: Duration,
    max_output_bytes: usize,
    permits: Arc<Semaphore>,
    cache: Arc<Mutex<EmbeddedSubtitleCache>>,
    inflight: Arc<Mutex<HashMap<EmbeddedSubtitleCacheKey, Arc<InflightSlot>>>>,
    disabled: bool,
}

impl EmbeddedSubtitleService {
    pub(crate) fn new() -> Self {
        let mut service = Self::with_limits(
            crate::config::ffmpeg_executable_path(),
            DEFAULT_TIMEOUT,
            DEFAULT_MAX_OUTPUT_BYTES,
            DEFAULT_CONCURRENCY,
        );
        // Zero-FFmpeg build: never spawn host `ffmpeg` to extract embedded subtitles.
        service.disabled = true;
        service
    }

    pub(crate) fn with_executable(ffmpeg_executable: PathBuf) -> Self {
        Self::with_limits(
            ffmpeg_executable,
            DEFAULT_TIMEOUT,
            DEFAULT_MAX_OUTPUT_BYTES,
            DEFAULT_CONCURRENCY,
        )
    }

    fn with_limits(
        ffmpeg_executable: PathBuf,
        timeout: Duration,
        max_output_bytes: usize,
        concurrency: usize,
    ) -> Self {
        Self::with_cache_limits(
            ffmpeg_executable,
            timeout,
            max_output_bytes,
            concurrency,
            DEFAULT_MAX_CACHE_ENTRIES,
            DEFAULT_MAX_CACHE_BYTES,
        )
    }

    fn with_cache_limits(
        ffmpeg_executable: PathBuf,
        timeout: Duration,
        max_output_bytes: usize,
        concurrency: usize,
        max_cache_entries: usize,
        max_cache_bytes: usize,
    ) -> Self {
        Self {
            ffmpeg_executable,
            timeout,
            max_output_bytes,
            permits: Arc::new(Semaphore::new(concurrency.max(1))),
            cache: Arc::new(Mutex::new(EmbeddedSubtitleCache::new(
                max_cache_entries,
                max_cache_bytes,
            ))),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            disabled: false,
        }
    }

    pub(crate) async fn extract(
        &self,
        stream: &StoredSubtitleStream,
    ) -> Result<EmbeddedSubtitleResult, EmbeddedSubtitleError> {
        if self.disabled {
            return Err(EmbeddedSubtitleError::InvalidSource);
        }
        let (format, muxer, content_type) = subtitle_format(stream)?;
        if stream.source_kind != "LOCAL_FILE"
            || stream.stream_type != "SUBTITLE"
            || stream.is_external
            || stream.external_path.is_some()
            || stream.stream_index < 0
            || stream.probe_status != "READY"
        {
            return Err(EmbeddedSubtitleError::InvalidSource);
        }
        // Canonicalization, library-root confinement, and stat run before any cache lookup so a
        // removed/moved/confined path can never be served from cached bytes.
        let (path, key) = resolve_local_media_file(
            &stream.root_path,
            &stream.relative_path,
            stream.stream_index,
            format,
        )
        .await?;

        loop {
            if let Some(cached) = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
            {
                return Ok(cached);
            }

            let action = {
                let mut inflight = self
                    .inflight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Re-check cache while holding `inflight` so a leader that finished between the
                // fast check above and acquiring `inflight` is immediately served as a hit.
                if let Some(cached) = self
                    .cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&key)
                {
                    return Ok(cached);
                }
                if let Some(existing) = inflight.get(&key) {
                    let mut notified = Box::pin(Arc::clone(&existing.notify).notified_owned());
                    // Register before releasing `inflight` so `InflightGuard::drop` cannot fire
                    // `notify_waiters()` before this waiter starts listening.
                    notified.as_mut().enable();
                    Err((Arc::clone(existing), notified))
                } else {
                    let slot = Arc::new(InflightSlot::new());
                    inflight.insert(key.clone(), Arc::clone(&slot));
                    Ok(InflightGuard {
                        inflight: Arc::clone(&self.inflight),
                        key: key.clone(),
                        slot,
                    })
                }
            };

            match action {
                Err((slot, notified)) => {
                    notified.await;
                    if let Some(result) = slot.get_outcome() {
                        return result;
                    }
                    // The previous leader was cancelled before producing an outcome; loop to
                    // check the cache or become the new leader.
                }
                Ok(guard) => {
                    let result = self
                        .extract_uncached(&path, stream.stream_index, format, muxer, content_type)
                        .await;
                    if let Ok(extracted) = &result {
                        self.cache
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(key.clone(), extracted.clone());
                    }
                    guard.slot.set_outcome(result.clone());
                    drop(guard);
                    return result;
                }
            }
        }
    }

    async fn extract_uncached(
        &self,
        path: &Path,
        stream_index: i64,
        format: &'static str,
        muxer: &'static str,
        content_type: &'static str,
    ) -> Result<EmbeddedSubtitleResult, EmbeddedSubtitleError> {
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| EmbeddedSubtitleError::Limit)?;
        let mut command = Command::new(&self.ffmpeg_executable);
        let map = format!("0:{stream_index}");
        command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-threads",
                "1",
                "-i",
            ])
            .arg(path)
            .args([
                "-vn",
                "-an",
                "-dn",
                "-map",
                map.as_str(),
                "-c:s",
                "copy",
                "-f",
                muxer,
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| EmbeddedSubtitleError::Spawn)?;
        let mut stdout = child.stdout.take().ok_or(EmbeddedSubtitleError::Spawn)?;
        let Some(mut stderr) = child.stderr.take() else {
            terminate_child(&mut child).await;
            return Err(EmbeddedSubtitleError::Spawn);
        };
        let stderr_task = tokio::spawn(async move {
            let mut buffer = [0_u8; 4096];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
        let result = timeout(self.timeout, async {
            let bytes = read_bounded(&mut stdout, self.max_output_bytes).await?;
            let status = child.wait().await.map_err(|_| EmbeddedSubtitleError::Io)?;
            Ok::<_, EmbeddedSubtitleError>((bytes, status.success()))
        })
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                terminate_child(&mut child).await;
                stderr_task.abort();
                let _ = stderr_task.await;
                return Err(EmbeddedSubtitleError::Timeout);
            }
        };
        stderr_task.abort();
        let _ = stderr_task.await;
        match result {
            Ok((bytes, true)) => {
                let etag = strong_etag(&bytes);
                Ok(EmbeddedSubtitleResult {
                    bytes: Arc::from(bytes),
                    format,
                    content_type,
                    etag,
                })
            }
            Ok((_, false)) => Err(EmbeddedSubtitleError::ProcessFailed),
            Err(error) => {
                terminate_child(&mut child).await;
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn cache_stats(&self) -> (usize, usize) {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stats()
    }

    #[cfg(test)]
    fn inflight_len(&self) -> usize {
        self.inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl Default for EmbeddedSubtitleService {
    fn default() -> Self {
        Self::new()
    }
}

fn subtitle_format(
    stream: &StoredSubtitleStream,
) -> Result<(&'static str, &'static str, &'static str), EmbeddedSubtitleError> {
    match stream
        .codec
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("srt" | "subrip") => Ok(("srt", "srt", "text/plain; charset=utf-8")),
        Some("ass" | "ssa") => Ok(("ass", "ass", "text/x-ass; charset=utf-8")),
        _ => Err(EmbeddedSubtitleError::UnsupportedFormat),
    }
}

fn strong_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut etag = String::with_capacity(2 + digest.len() * 2);
    etag.push('"');
    for byte in digest {
        let _ = write!(&mut etag, "{byte:02x}");
    }
    etag.push('"');
    etag
}

fn metadata_modified_nanos(metadata: &std::fs::Metadata) -> Option<i128> {
    let modified = metadata.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).ok(),
        Err(error) => i128::try_from(error.duration().as_nanos())
            .ok()
            .and_then(i128::checked_neg),
    }
}

#[cfg(unix)]
fn metadata_inode(metadata: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.ino())
}

#[cfg(not(unix))]
fn metadata_inode(_metadata: &std::fs::Metadata) -> Option<u64> {
    None
}

async fn resolve_local_media_file(
    root_path: &str,
    relative_path: &str,
    stream_index: i64,
    format: &'static str,
) -> Result<(PathBuf, EmbeddedSubtitleCacheKey), EmbeddedSubtitleError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(EmbeddedSubtitleError::Forbidden);
    }
    let root_path = root_path.to_owned();
    let relative_path = relative_path.to_owned();
    tokio::task::spawn_blocking(move || {
        let root = std::fs::canonicalize(&root_path).map_err(|_| EmbeddedSubtitleError::Missing)?;
        let path = std::fs::canonicalize(root.join(&relative_path))
            .map_err(|_| EmbeddedSubtitleError::Missing)?;
        if path == root
            || (!path.starts_with(&root)
                && !crate::application::scanner::symlink::path_is_allowed(&root, &path))
        {
            return Err(EmbeddedSubtitleError::Forbidden);
        }
        let metadata = std::fs::metadata(&path).map_err(|_| EmbeddedSubtitleError::Missing)?;
        if !metadata.is_file() {
            return Err(EmbeddedSubtitleError::Forbidden);
        }
        let key = EmbeddedSubtitleCacheKey {
            canonical_path: path.clone(),
            stream_index,
            format,
            file_len: metadata.len(),
            modified_nanos: metadata_modified_nanos(&metadata),
            inode: metadata_inode(&metadata),
        };
        Ok((path, key))
    })
    .await
    .map_err(|_| EmbeddedSubtitleError::Io)?
}

async fn read_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, EmbeddedSubtitleError> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|_| EmbeddedSubtitleError::Io)?;
        if read == 0 {
            return Ok(output);
        }
        if output.len().saturating_add(read) > max_bytes {
            return Err(EmbeddedSubtitleError::Limit);
        }
        output.extend_from_slice(&buffer[..read]);
    }
}

async fn terminate_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

    use crate::storage::StoredSubtitleStream;

    use super::{EmbeddedSubtitleError, EmbeddedSubtitleService};

    fn stream(source_kind: &str, codec: &str) -> StoredSubtitleStream {
        StoredSubtitleStream {
            media_source_id: "source-1".to_owned(),
            item_id: "item-1".to_owned(),
            source_kind: source_kind.to_owned(),
            probe_status: "READY".to_owned(),
            root_path: String::new(),
            relative_path: String::new(),
            stream_index: 2,
            stream_type: "SUBTITLE".to_owned(),
            codec: Some(codec.to_owned()),
            language: Some("eng".to_owned()),
            title: Some("English".to_owned()),
            details_json: None,
            external_path: None,
            is_external: false,
            is_default: false,
            is_forced: false,
        }
    }

    fn executable_script(directory: &std::path::Path, body: &str) -> PathBuf {
        let path = directory.join("ffmpeg");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("fake ffmpeg");
        let mut permissions = fs::metadata(&path).expect("fake metadata").permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&path, permissions).expect("fake permissions");
        path
    }

    fn local_stream(root: &std::path::Path, codec: &str) -> StoredSubtitleStream {
        let mut stream = stream("LOCAL_FILE", codec);
        stream.root_path = root.to_string_lossy().into_owned();
        stream.relative_path = "movie.mkv".to_owned();
        stream
    }

    fn invocation_count(counter_path: &std::path::Path) -> usize {
        fs::read_to_string(counter_path)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn extracts_a_bounded_local_text_subtitle() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("movie.mkv"), b"fixture").expect("movie");
        let ffmpeg = executable_script(
            directory.path(),
            "printf '1\\n00:00:00,000 --> 00:00:01,000\\nHello\\n'",
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(2), 1024, 1);

        let result = service
            .extract(&local_stream(directory.path(), "subrip"))
            .await
            .expect("subtitle");

        assert_eq!(result.format, "srt");
        assert_eq!(result.content_type, "text/plain; charset=utf-8");
        assert_eq!(
            result.bytes.as_ref(),
            b"1\n00:00:00,000 --> 00:00:01,000\nHello\n".as_slice()
        );
        assert!(result.etag.starts_with('"') && result.etag.ends_with('"'));
    }

    #[tokio::test]
    async fn rejects_remote_and_graphic_subtitles_before_starting_ffmpeg() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let marker = directory.path().join("started");
        let ffmpeg = executable_script(directory.path(), &format!("touch '{}'", marker.display()));
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(2), 1024, 1);

        let remote = service
            .extract(&stream("STRM_URL", "subrip"))
            .await
            .expect_err("remote subtitle must be rejected");
        assert_eq!(remote.to_string(), "本地内嵌字幕不可用");
        let graphic = service
            .extract(&local_stream(directory.path(), "hdmv_pgs_subtitle"))
            .await
            .expect_err("graphic subtitle must be rejected");
        assert_eq!(graphic.to_string(), "字幕格式不受支持");
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn rejects_excessive_extracted_output() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("movie.mkv"), b"fixture").expect("movie");
        let ffmpeg = executable_script(
            directory.path(),
            "awk 'BEGIN { for (i = 0; i < 2048; i++) printf \"x\" }'",
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(2), 1024, 1);

        let error = service
            .extract(&local_stream(directory.path(), "ass"))
            .await
            .expect_err("output must be bounded");

        assert_eq!(error.to_string(), "字幕内容超过大小限制");
    }

    #[tokio::test]
    async fn caches_repeat_extractions_and_invalidates_when_file_changes() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("movie.mkv");
        let counter = directory.path().join("calls");
        fs::write(&movie, b"v1").expect("movie v1");
        let ffmpeg = executable_script(
            directory.path(),
            &format!(
                "echo call >> '{}'\nprintf 'sub-for-'\ncat \"$8\"",
                counter.display()
            ),
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(2), 1024, 2);
        let stream = local_stream(directory.path(), "subrip");

        let first = service.extract(&stream).await.expect("first extract");
        let second = service.extract(&stream).await.expect("second extract");
        assert_eq!(first, second);
        assert_eq!(first.bytes.as_ref(), b"sub-for-v1".as_slice());
        assert_eq!(
            invocation_count(&counter),
            1,
            "second request for unchanged media must hit cache"
        );

        // Changing mtime alone (same byte length) invalidates the cache key.
        fs::write(&movie, b"v2").expect("movie v2 same len");
        let bumped = fs::metadata(&movie)
            .expect("metadata")
            .modified()
            .expect("mtime")
            + Duration::from_secs(5);
        fs::OpenOptions::new()
            .write(true)
            .open(&movie)
            .expect("open for mtime")
            .set_modified(bumped)
            .expect("set mtime");
        let mtime_refreshed = service.extract(&stream).await.expect("mtime extract");
        assert_eq!(mtime_refreshed.bytes.as_ref(), b"sub-for-v2".as_slice());
        assert_ne!(mtime_refreshed.etag, first.etag);
        assert_eq!(
            invocation_count(&counter),
            2,
            "mtime update must invalidate cached subtitle"
        );

        // Changing file length also invalidates the cache key immediately.
        fs::write(&movie, b"v3-longer-file").expect("movie v3");
        let third = service.extract(&stream).await.expect("third extract");
        assert_ne!(third.etag, mtime_refreshed.etag);
        assert_eq!(third.bytes.as_ref(), b"sub-for-v3-longer-file".as_slice());
        assert_eq!(
            invocation_count(&counter),
            3,
            "modified file length must trigger a fresh extraction"
        );
    }

    #[tokio::test]
    async fn coalesces_concurrent_requests_to_a_single_ffmpeg_invocation() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("movie.mkv"), b"concurrent").expect("movie");
        let counter = directory.path().join("calls");
        let ffmpeg = executable_script(
            directory.path(),
            &format!(
                "echo call >> '{}'\nsleep 0.15\nprintf 'coalesced subtitle'",
                counter.display()
            ),
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(5), 1024, 4);
        let stream = local_stream(directory.path(), "subrip");

        let (a, b, c) = tokio::join!(
            service.extract(&stream),
            service.extract(&stream),
            service.extract(&stream),
        );
        let a = a.expect("request a");
        let b = b.expect("request b");
        let c = c.expect("request c");
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert_eq!(a.bytes.as_ref(), b"coalesced subtitle".as_slice());
        assert_eq!(
            invocation_count(&counter),
            1,
            "concurrent requests for the same stream must coalesce to one ffmpeg run"
        );
        assert_eq!(service.inflight_len(), 0);
    }

    #[tokio::test]
    async fn evicts_lru_entries_within_byte_budget_and_never_caches_errors() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("a.mkv"), b"a").expect("a");
        fs::write(directory.path().join("b.mkv"), b"b").expect("b");
        fs::write(directory.path().join("c.mkv"), b"c").expect("c");
        let counter = directory.path().join("calls");
        let fail_flag = directory.path().join("fail");
        let ffmpeg = executable_script(
            directory.path(),
            &format!(
                "echo call >> '{}'\nif [ -f '{}' ]; then exit 1; fi\nprintf '0123456789'",
                counter.display(),
                fail_flag.display()
            ),
        );
        // Budget holds two 10-byte entries (20 bytes total).
        let service = EmbeddedSubtitleService::with_cache_limits(
            ffmpeg,
            Duration::from_secs(2),
            1024,
            2,
            10,
            20,
        );
        let mut s_a = local_stream(directory.path(), "subrip");
        s_a.relative_path = "a.mkv".to_owned();
        let mut s_b = local_stream(directory.path(), "subrip");
        s_b.relative_path = "b.mkv".to_owned();
        let mut s_c = local_stream(directory.path(), "subrip");
        s_c.relative_path = "c.mkv".to_owned();

        // Errors must not be cached: removing the fail flag lets the next call succeed.
        fs::write(&fail_flag, b"1").expect("fail flag");
        assert_eq!(
            service.extract(&s_a).await,
            Err(EmbeddedSubtitleError::ProcessFailed)
        );
        assert_eq!(service.cache_stats(), (0, 0));
        fs::remove_file(&fail_flag).expect("clear fail flag");

        service.extract(&s_a).await.expect("extract a");
        service.extract(&s_b).await.expect("extract b");
        assert_eq!(service.cache_stats(), (2, 20));
        // Touch `a` so `b` becomes least recently used.
        service.extract(&s_a).await.expect("hit a");
        assert_eq!(invocation_count(&counter), 3);

        // Extracting `c` (10 bytes) evicts `b` to stay within the 20-byte budget.
        service.extract(&s_c).await.expect("extract c");
        assert_eq!(service.cache_stats(), (2, 20));
        assert_eq!(invocation_count(&counter), 4);

        // `a` stays cached, `b` was evicted and re-extracts.
        service.extract(&s_a).await.expect("a still cached");
        assert_eq!(invocation_count(&counter), 4);
        service.extract(&s_b).await.expect("b re-extracted");
        assert_eq!(invocation_count(&counter), 5);
    }

    #[tokio::test]
    async fn cancelled_leader_releases_inflight_slot_for_waiter() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("movie.mkv"), b"cancel").expect("movie");
        let started = directory.path().join("started");
        let ffmpeg = executable_script(
            directory.path(),
            &format!(
                "if [ ! -f '{}' ]; then\n  touch '{}'\n  sleep 5\nfi\nprintf 'recovered'",
                started.display(),
                started.display()
            ),
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(5), 1024, 2);
        let stream = local_stream(directory.path(), "subrip");

        let leader_service = service.clone();
        let leader_stream = stream.clone();
        let leader = tokio::spawn(async move { leader_service.extract(&leader_stream).await });
        // Wait until the leader has launched ffmpeg and registered the in-flight slot.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !started.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let waiter_service = service.clone();
        let waiter_stream = stream.clone();
        let waiter = tokio::spawn(async move { waiter_service.extract(&waiter_stream).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        let _ = leader.await;

        let recovered = waiter
            .await
            .expect("waiter task")
            .expect("waiter must recover after leader cancellation");
        assert_eq!(recovered.bytes.as_ref(), b"recovered".as_slice());
        assert_eq!(service.inflight_len(), 0);
    }

    #[tokio::test]
    async fn passes_bounded_thread_and_stream_exclusion_flags_to_ffmpeg() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("movie.mkv"), b"fixture").expect("movie");
        let argv_log = directory.path().join("argv.log");
        let ffmpeg = executable_script(
            directory.path(),
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\nprintf '1\\n00:00:00,000 --> 00:00:01,000\\nOk\\n'",
                argv_log.display()
            ),
        );
        let service = EmbeddedSubtitleService::with_limits(ffmpeg, Duration::from_secs(2), 1024, 1);

        let result = service
            .extract(&local_stream(directory.path(), "subrip"))
            .await
            .expect("subtitle");
        assert_eq!(result.format, "srt");

        let logged = fs::read_to_string(&argv_log).expect("recorded argv");
        let args: Vec<&str> = logged.lines().collect();
        let threads_pos = args
            .windows(2)
            .position(|pair| pair == ["-threads", "1"])
            .expect("must pass -threads 1");
        let input_pos = args
            .iter()
            .position(|arg| *arg == "-i")
            .expect("must pass -i");
        let map_pos = args
            .windows(2)
            .position(|pair| pair == ["-map", "0:2"])
            .expect("must map stream index");
        assert!(
            threads_pos < input_pos,
            "-threads 1 must precede -i: {args:?}"
        );
        for flag in ["-vn", "-an", "-dn"] {
            let pos = args
                .iter()
                .position(|arg| *arg == flag)
                .unwrap_or_else(|| panic!("must pass {flag}: {args:?}"));
            assert!(
                pos > input_pos && pos < map_pos,
                "{flag} must appear after -i and before -map: {args:?}"
            );
        }
    }
}
