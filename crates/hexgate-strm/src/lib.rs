//! High-throughput STRM generator, incremental 115 life-event sync, baseline snapshots, and Lux/Emby scan notifier.

pub mod baseline;
pub mod generator;
pub mod incremental;
pub mod notifier;

pub use baseline::{
    decode_baseline_snapshot_bytes, diff_baselines, encode_baseline_snapshot_gzip,
    load_baseline_snapshot, load_baseline_snapshot_with_meta, save_baseline_snapshot,
    BaselineDiff, BaselineFileEntry, BaselineSnapshot, LoadedBaseline, ObservedFile,
};
pub use generator::{
    check_strm_ready, check_strm_ready_with_mode, check_strm_task,
    collect_excluded_nested_roots, effective_redirect_host,
    effective_redirect_host_with_fallback, escape_strm_query_value, render_strm_content,
    render_strm_content_with_options, render_strm_content_with_system_host,
    resolve_effective_task_for_driver, resolve_sidecar_output_path, resolve_strm_output_path,
    write_bytes_atomic, StrmGenerateOptions, StrmGeneratedEntry, StrmGenerator, StrmMissingEntry,
    StrmReadyCheckResult, StrmRunOptions, StrmRunReport, StrmTaskCheckReport,
};
pub use incremental::{
    is_strm_relevant_event_type, normalize_baseline_output_dir, resolve_account_key,
    scoped_baseline_task_key, scoped_baseline_task_key_for_task, AccountSyncTarget,
    IncrementalReport, IncrementalStrmReport, IncrementalSyncer,
};
pub use notifier::{
    emby_path_matches_library, map_and_group_emby_paths, map_emby_path_to_hexgate,
    map_hexgate_path_to_emby, map_strm_path, EmbyStrmChangeBatch, EmbyStrmWatcher,
    EmbyStrmWatcherConfig, EmbyUpdateType, InProcessScanTrigger, MediaServerNotifier,
    StrmIngestHint, EMBY_MEDIA_FOLDERS_CACHE_TTL,
};
