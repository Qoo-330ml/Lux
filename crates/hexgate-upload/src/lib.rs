//! Upload engine: true concurrent rapid-upload-first queue, single-pass SHA1+eD2k streaming
//! manifest cache, deferred rapid retry queue, async task runtime registry, post-upload hooks,
//! and hot-reloadable directory watcher.

pub mod manifest;
pub mod queue;
pub mod runtime;
pub mod watcher;

pub use manifest::{
    compute_file_hashes_streaming, compute_file_sha1_streaming, is_manifest_file,
    metadata_mtime_unix_nanos, upload_manifest_key, FileHashes, UploadManifest,
    UploadManifestEntry, UploadManifestStore, UPLOAD_MANIFEST_FILE_NAME,
};
pub use queue::{
    is_completed_upload_status, is_retryable_upload_record, ConflictMode, DeferredRapidItem,
    PostUploadEvent, PostUploadHook, RapidUploadProber, UploadFileProgress, UploadFilterRules,
    UploadJobResult, UploadQueue, UploadRetryOptions, UploadRunOptions, UploadTaskFilter,
    UploadTaskProgress, UploadTaskSummary, DEFAULT_RAPID_COOLDOWNS, DEFAULT_TASK_COOLDOWN,
};
pub use runtime::{
    TaskCancelToken, TaskCancelTrigger, TaskHandle, TaskKind, TaskRuntimeRegistry,
    TaskRuntimeSnapshot, TaskStatus,
};
pub use watcher::{
    DirectoryWatcher, UploadWatcherConfig, UploadWatcherController, WatchTriggerBatch,
    DEFAULT_STABILITY_PROBE, DEFAULT_WATCH_DEBOUNCE,
};
