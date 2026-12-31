//! Typed database models for Hexgate.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct PathPickCodeRow {
    pub id: i64,
    pub path: String,
    pub pick_code: String,
    pub binding_generation: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct RemoteFileCacheRow {
    pub id: i64,
    pub driver_name: String,
    pub parent_path: String,
    pub path: String,
    pub file_id: String,
    pub parent_id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: i64,
    pub modified_at: i64,
    pub pick_code: String,
    pub sha1: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct BindingGenerationRow {
    pub scope_key: String,
    pub generation: i64,
    pub account_fingerprint: String,
    pub root_path: String,
    pub last_bump_reason: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StrmTaskRecordRow {
    pub id: i64,
    pub task_name: String,
    pub binding_generation: i64,
    pub status: String,
    pub total_files: i64,
    pub processed_files: i64,
    pub error_message: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StrmLifeEventStateRow {
    pub account_key: String,
    pub binding_generation: i64,
    pub cursor: String,
    pub init_mode: String,
    pub last_poll_at: Option<String>,
    pub last_event_at: Option<String>,
    pub last_error: String,
    pub consecutive_failures: i64,
    pub events_processed_total: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StrmIncrementalBaselineRow {
    pub task_key: String,
    pub account_key: String,
    pub root_path: String,
    pub output_dir: String,
    pub binding_generation: i64,
    pub cursor: String,
    pub root_cid: String,
    pub last_full_sync_at: String,
    pub snapshot_gzip: Option<Vec<u8>>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UploadRecordRow {
    pub id: i64,
    pub task_name: String,
    pub driver_name: String,
    pub binding_generation: i64,
    pub file_name: String,
    pub file_path: String,
    pub remote_path: String,
    pub file_size: i64,
    pub sha1: String,
    pub ed2k: String,
    pub status: String,
    pub upload_type: String,
    pub message: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct OrganizerRecordRow {
    pub id: i64,
    pub pipeline_job_id: i64,
    pub task_index: i64,
    pub task_name: String,
    pub media_type: String,
    pub status: String,
    pub original_name: String,
    pub original_path: String,
    pub current_path: String,
    pub remote_file_id: String,
    pub pick_code: String,
    pub sha1: String,
    pub file_size: i64,
    pub target_name: String,
    pub target_path: String,
    pub tmdb_id: i64,
    pub tmdb_title: String,
    pub tmdb_year: i64,
    pub season: i64,
    pub episode: i64,
    pub quality: String,
    pub source: String,
    pub video_codec: String,
    pub message: String,
    pub manual_override: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct OrganizerCorrectionRow {
    pub id: i64,
    pub normalized_title: String,
    pub media_year: i64,
    pub media_type: String,
    pub bad_tmdb_id: i64,
    pub corrected_tmdb_id: i64,
    pub corrected_title: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MediaItemRow {
    pub id: i64,
    pub kind: String,
    pub tmdb_id: i64,
    pub imdb_id: String,
    pub douban_id: String,
    pub title: String,
    pub original_title: String,
    pub year: i64,
    pub status: String,
    pub release_date: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Persisted classification metadata for a media item (`media_items` columns merged with
/// subscription L1 identity metadata in `user_preferences`), used as a resilient offline
/// fallback when live TMDB `get_by_id` lookup fails for a locked media context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItemCategoryMeta {
    pub media_item_id: i64,
    pub tmdb_id: i64,
    pub imdb_id: String,
    pub title: String,
    pub original_title: String,
    pub year: Option<i32>,
    pub original_language: String,
    pub origin_countries: Vec<String>,
    pub genre_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SubscriptionRow {
    pub id: i64,
    pub media_item_id: i64,
    pub status: String,
    pub selection_mode: String,
    pub rule_set_id: Option<i64>,
    pub seasons_json: String,
    pub follow_future: bool,
    pub target_storage_id: String,
    pub playback_storage_id: String,
    pub organizer_task_index: Option<i64>,
    pub strm_task_indexes_json: String,
    pub upgrade_enabled: bool,
    pub source_ids_json: String,
    pub downloader_id: String,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SubscriptionWantedItemRow {
    pub id: i64,
    pub subscription_id: i64,
    pub media_item_id: i64,
    pub kind: String,
    pub season_number: i64,
    pub episode_number: i64,
    pub in_scope: bool,
    pub air_date: String,
    pub status: String,
    pub search_attempts: i64,
    pub current_file_path: String,
    pub current_storage_id: String,
    pub active_info_hash: String,
    pub emby_synced: bool,
    pub grabbed_at: Option<String>,
    pub fulfilled_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct DownloadEpisodeClaimRow {
    pub id: i64,
    pub scope_key: String,
    pub episode: i64,
    pub subscription_id: i64,
    pub task_id: String,
    pub source_type: String,
    pub owner: String,
    pub status: String,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MediaSegmentRow {
    pub id: i64,
    pub item_id: String,
    pub segment_type: String,
    pub series_id: String,
    pub series_key: String,
    pub series_name: String,
    pub episode_name: String,
    pub imdb_id: String,
    pub tmdb_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub source: String,
    pub confidence: f64,
    pub status: String,
    pub anomaly_reason: String,
    pub checked_at: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EmbyUserAccountRow {
    pub id: i64,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub display_name: String,
    pub email: String,
    pub role: String,
    pub enabled: bool,
    pub expires_at: Option<String>,
    pub never_expires: bool,
    pub ip_threshold: i64,
    pub granules: i64,
    pub invite_quota: i64,
    pub checkin_streak: i64,
    pub last_checkin_date: String,
    pub account_name: String,
    pub account_user_id: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct HexPoolPublishedFileRow {
    pub id: i64,
    pub driver_name: String,
    pub sha1: String,
    pub file_size: i64,
    pub file_name: String,
    pub file_path: String,
    pub pick_code: String,
    pub media_type: String,
    pub tmdb_id: i64,
    pub tmdb_title: String,
    pub tmdb_year: i64,
    pub season: i64,
    pub episode: i64,
    pub quality: String,
    pub source: String,
    pub video_codec: String,
    pub publish_origin: String,
    pub enabled: bool,
    pub user_disabled: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct HexPoolPublishedKeyRow {
    pub id: i64,
    pub driver_name: String,
    pub sha1: String,
    pub enabled: bool,
    pub user_disabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PendingDeletionRow {
    pub id: i64,
    pub source: String,
    pub driver_name: String,
    pub remote_file_id: String,
    pub remote_path: String,
    pub local_path: String,
    pub size_bytes: i64,
    pub reason: String,
    pub status: String,
    pub purge_after: String,
    pub error_message: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SystemLogEntry {
    pub level: String,
    pub category: String,
    pub message: String,
    pub metadata: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiRequestLogEntry {
    pub event_type: String,
    pub category: String,
    pub method: String,
    pub url: String,
    pub status_code: i64,
    pub driver_type: String,
    pub account_name: String,
    pub duration_ms: i64,
    pub is_success: bool,
    pub error_msg: String,
    pub request_size: i64,
    pub response_size: i64,
    pub client_ip: String,
    pub extra: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MediaPipelineJobRow {
    pub id: i64,
    pub correlation_id: String,
    pub identity_mode: String,
    pub origin: String,
    pub subscription_id: i64,
    pub media_request_id: i64,
    pub media_type: String,
    pub tmdb_id: i64,
    pub canonical_title: String,
    pub original_title: String,
    pub media_year: i64,
    pub season_number: Option<i64>,
    pub start_episode_number: i64,
    pub total_episode_count: i64,
    pub organizer_task_index: i64,
    pub strm_task_indexes_json: String,
    pub auto_organize: bool,
    pub auto_generate_strm: bool,
    pub overwrite_existing: bool,
    pub snapshot_id: i64,
    pub stage: String,
    pub status: String,
    pub error_code: String,
    pub error_message: String,
    pub attempts: i64,
    pub last_attempt_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
#[serde(default)]
pub struct DownloadEpisodePlanRow {
    pub id: i64,
    pub plan_key: String,
    pub subscription_id: Option<i64>,
    pub attempt_id: Option<i64>,
    pub pipeline_job_id: Option<i64>,
    pub organizer_record_id: Option<i64>,
    pub tmdb_id: i64,
    pub media_type: String,
    pub media_title: String,
    pub file_index: i64,
    pub file_path: String,
    pub file_size: i64,
    pub source_season: i64,
    pub source_episode: i64,
    pub library_season: i64,
    pub library_episode: i64,
    pub canonical_season: i64,
    pub canonical_episode: i64,
    pub selected: bool,
    pub organize_status: String,
    pub target_path: String,
    pub split_package_detected: bool,
    pub split_package_reason: String,
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SubscriptionRuleSetRow {
    pub id: i64,
    pub name: String,
    pub is_default: bool,
    pub priority: i64,
    pub match_rules_json: String,
    pub spec_json: String,
    pub upgrade_enabled: bool,
    pub upgrade_ladder_json: String,
    pub cutoff_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SmartSubscriptionMemoryRow {
    pub id: i64,
    pub watchable_languages_json: String,
    pub defaults_json: String,
    pub habits_json: String,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UserPreferenceRow {
    pub id: i64,
    pub user_key: String,
    pub pref_key: String,
    pub value_json: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct CustomPtAdapterRow {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub package_json: String,
    pub previous_package_json: String,
    pub previous_version: String,
    pub settings_json: String,
    pub created_at: String,
    pub updated_at: String,
}

// =============================================================================
// Extended Models & Query/Page Types (Go Full Parity)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SchemaMigrationRow {
    pub id: i64,
    pub version: i64,
    pub name: String,
    pub batch: i64,
    pub applied_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct FileRow {
    pub fid: String,
    pub cid: String,
    pub name: String,
    pub path: String,
    pub size: i64,
    pub pick_code: String,
    pub sha1: String,
    pub is_dir: i64,
    #[sqlx(rename = "type")]
    pub file_type: i64,
    pub mod_time: i64,
    pub create_time: i64,
    pub thumb_url: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct RemoteDirCacheRow {
    pub id: i64,
    pub driver_name: String,
    pub driver_type: String,
    pub path: String,
    pub folder_id: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct RemoteFolderCacheRow {
    pub id: i64,
    pub driver_name: String,
    pub driver_type: String,
    pub parent_path: String,
    pub path: String,
    pub folder_id: String,
    pub name: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct RemoteFileDirCacheRow {
    pub id: i64,
    pub driver_name: String,
    pub path: String,
    pub folder_id: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct TransferLogRow {
    pub id: i64,
    pub path: String,
    pub src: String,
    pub dst: String,
    pub status: String,
    pub size: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransferLogQuery {
    pub path: Option<String>,
    pub status: Option<String>,
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UploadRecordQuery {
    pub task_name: Option<String>,
    pub driver_name: Option<String>,
    pub status: Option<String>,
    pub exclude_status: Option<String>,
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct ShareTransferSnapshotRow {
    pub id: i64,
    pub pipeline_job_id: i64,
    pub share_code: String,
    pub receive_code: String,
    pub save_path: String,
    pub task_index: i64,
    pub top_level_json: String,
    pub files_json: String,
    pub status: String,
    pub skipped_count: i64,
    pub pending_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct ShareTransferOriginalNameRow {
    pub id: i64,
    pub original_name: String,
    pub normalized_name: String,
    pub original_path: String,
    pub share_code: String,
    pub save_path: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct OrganizerRecordMetaRow {
    pub record_id: i64,
    pub identity_confidence: String,
    pub review_reason: String,
    pub ambiguous_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrganizerRecordQuery {
    pub status: Option<String>,
    pub exclude_statuses: Vec<String>,
    pub task_index: Option<i64>,
    pub media_type: Option<String>,
    pub tmdb_id: Option<i64>,
    pub search: Option<String>,
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizerRecordWithMeta {
    #[serde(flatten)]
    pub record: OrganizerRecordRow,
    pub identity_confidence: String,
    pub review_reason: String,
    pub ambiguous_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct EmbyPathCacheRow {
    pub id: i64,
    pub item_id: String,
    pub path_115: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct EmbyShadowEpisodeRow {
    pub id: i64,
    pub item_id: String,
    pub series_id: String,
    pub series_name: String,
    pub tmdb_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub path: String,
    pub emby_date_created: Option<String>,
    pub emby_date_last_saved: Option<String>,
    pub seen_at: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct EmbyShadowSyncStateRow {
    pub id: i64,
    pub name: String,
    pub last_synced: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct EmbyRiskEventRow {
    pub id: i64,
    pub rule_type: String,
    pub action: String,
    pub result: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub session_id: String,
    pub item_id: String,
    pub media: String,
    pub source: String,
    pub driver: String,
    pub ip: String,
    pub network: String,
    pub location: String,
    pub client: String,
    pub device: String,
    pub active_count: i64,
    pub threshold: i64,
    pub message: String,
    pub details: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyRiskEventQuery {
    pub user: Option<String>,
    pub rule_type: Option<String>,
    pub result: Option<String>,
    pub action: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct EmbyPlaybackSessionRow {
    pub id: i64,
    pub session_id: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub item_id: String,
    pub media: String,
    pub source: String,
    pub driver: String,
    pub ip: String,
    pub network: String,
    pub location: String,
    pub client: String,
    pub device: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_seconds: i64,
    pub last_progress_percent: f64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyPlaybackSessionQuery {
    pub user: Option<String>,
    pub media: Option<String>,
    pub client: Option<String>,
    pub ip: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub active_only: bool,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct PlaybackDailyStatRow {
    pub date: String,
    pub count: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaybackStatEvent {
    /// RFC3339 timestamp of playback start; defaults to now (UTC) when None/empty.
    pub at: Option<String>,
    pub source: String,
    pub session_id: String,
    pub user_id: String,
    pub item_id: String,
    pub media_key: String,
    pub client_ip: String,
    /// Optional dedupe TTL in seconds; defaults to 900 (15 minutes).
    pub ttl_seconds: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct MediaSeasonIntroMarkRow {
    pub id: i64,
    pub series_key: String,
    pub series_name: String,
    pub tmdb_id: i64,
    pub season_number: i64,
    pub from_episode: i64,
    pub intro_start_ms: i64,
    pub intro_end_ms: i64,
    pub note: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SegmentSourceCircuitStateRow {
    pub source: String,
    pub category: String,
    pub consecutive_failures: i64,
    pub open_until: Option<String>,
    pub last_error: String,
    pub last_status_code: i64,
    pub last_failure_at: Option<String>,
    pub last_success_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SegmentBackfillQueueRow {
    pub item_id: String,
    pub series_id: String,
    pub series_key: String,
    pub series_name: String,
    pub episode_name: String,
    pub imdb_id: String,
    pub tmdb_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub reason: String,
    pub priority: i64,
    pub status: String,
    pub attempts: i64,
    pub next_retry_at: String,
    pub last_error: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaSegmentQuery {
    pub status: Option<String>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaSegmentStats {
    pub total_segments: i64,
    pub ok_count: i64,
    pub missing_count: i64,
    pub anomaly_count: i64,
    pub manual_marks: i64,
    pub pending_queue: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct MediaSeasonRow {
    pub id: i64,
    pub media_item_id: i64,
    pub season_number: i64,
    pub name: String,
    pub air_date: String,
    pub episode_count: i64,
    pub episodes_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct ResourceCandidateRow {
    pub id: i64,
    pub fingerprint: String,
    pub source_instance_id: String,
    pub source_kind: String,
    pub provider: String,
    pub category: String,
    pub external_id: String,
    pub title: String,
    pub subtitle: String,
    pub compact_search_text: String,
    pub detail_url: String,
    pub download_url: String,
    pub receive_code: String,
    pub sha1: String,
    pub ed2k: String,
    pub info_hash: String,
    pub imdb_id: String,
    pub douban_id: String,
    pub tmdb_id: i64,
    pub size_bytes: i64,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub download_factor: Option<f64>,
    pub hit_and_run: Option<bool>,
    pub requires_unlock: bool,
    pub unlock_cost: i64,
    pub published_at: Option<String>,
    pub observed_at: String,
    pub parsed_json: String,
    pub parse_version: i64,
    pub last_seen_at: String,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaCandidateFilter {
    pub tmdb_id: i64,
    pub imdb_id: String,
    pub douban_id: String,
    pub titles: Vec<String>,
    pub now_iso: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionAttemptRow {
    pub id: i64,
    pub subscription_id: i64,
    pub candidate_id: Option<i64>,
    pub candidate_fingerprint: String,
    pub units_json: String,
    pub delivery_method: String,
    pub owned_by_hexgate: bool,
    pub target_storage_id: String,
    pub downloader_id: String,
    pub info_hash: String,
    pub offline_task_id: String,
    pub save_path: String,
    pub selected_files_json: String,
    pub stage_local_path: String,
    pub remote_path: String,
    pub pipeline_job_id: Option<i64>,
    pub status: String,
    pub replaced_attempt_id: Option<i64>,
    pub last_downloaded_bytes: i64,
    pub stalled_since: Option<String>,
    pub upload_retry_count: i64,
    pub next_upload_retry: Option<String>,
    pub quality_json: String,
    pub failure_reason: String,
    pub blacklisted: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionActivityRow {
    pub id: i64,
    pub subscription_id: i64,
    pub wanted_item_id: Option<i64>,
    pub event_type: String,
    pub dedupe_key: String,
    pub repeat_count: i64,
    pub summary: String,
    pub details_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionNoticeRow {
    pub id: i64,
    pub dedupe_key: String,
    pub scope: String,
    pub severity: String,
    pub status: String,
    pub target_id: String,
    pub payload_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionShareListCacheRow {
    pub share_code: String,
    pub provider: String,
    pub status: String,
    pub share_title: String,
    pub entries_gzip: Option<Vec<u8>>,
    pub expires_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionShareSkipRow {
    pub id: i64,
    pub subscription_id: i64,
    pub share_code: String,
    pub checked_units_json: String,
    pub hit_count: i64,
    pub expires_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct SubscriptionScheduleObligationRow {
    pub id: i64,
    pub subscription_id: i64,
    pub media_item_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
    pub episode_name: String,
    pub air_date: String,
    pub air_at: Option<String>,
    pub previous_air_date: String,
    pub previous_air_at: Option<String>,
    pub platform: String,
    pub confidence: String,
    pub status: String,
    pub rescheduled_count: i64,
    pub reschedule_history_json: String,
    pub last_rescheduled_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScheduleRescheduleEvent {
    pub old_air_date: String,
    pub new_air_date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_air_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_air_at: Option<String>,
    pub detected_at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct MovieSearchScheduleRow {
    pub id: i64,
    pub subscription_id: i64,
    pub media_item_id: i64,
    pub release_date: String,
    pub previous_release_date: String,
    pub phase: String,
    pub grace_days: i64,
    pub next_search_at: Option<String>,
    pub last_searched_at: Option<String>,
    pub search_count: i64,
    pub rescheduled_count: i64,
    pub last_rescheduled_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloadEpisodeClaimInput {
    pub scope_key: String,
    pub episode: i64,
    pub subscription_id: i64,
    pub wanted_item_id: Option<i64>,
    pub attempt_id: Option<i64>,
    pub task_id: String,
    pub source_type: String,
    pub owner: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeClaimConflict {
    pub scope_key: String,
    pub episode: i64,
    pub holder: Option<DownloadEpisodeClaimRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct HexPoolTransferLogRow {
    pub id: i64,
    pub direction: String,
    pub sha1: String,
    pub file_name: String,
    pub peer_node_id: String,
    pub status: String,
    pub fallback_used: String,
    pub latency_ms: i64,
    pub error_message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolPublishedStats {
    pub enabled_count: i64,
    pub user_disabled_count: i64,
    pub total_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolStatusDbStats {
    pub published_total: i64,
    pub published_enabled_raw: i64,
    pub published_enabled: i64,
    pub user_disabled_count: i64,
    pub assist_logs: i64,
    pub receive_logs: i64,
    pub today_assists: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct PaymentEventRow {
    pub id: i64,
    pub order_id: String,
    pub event_type: String,
    pub actor: String,
    pub message: String,
    pub payload_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct ApiRequestLogRow {
    pub id: i64,
    pub event_type: String,
    pub category: String,
    pub method: String,
    pub url: String,
    pub status_code: i64,
    pub driver_type: String,
    pub account_name: String,
    pub duration: i64,
    pub is_success: bool,
    pub error_msg: String,
    pub request_size: i64,
    pub response_size: i64,
    pub client_ip: String,
    pub extra: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApiRequestLogQuery {
    pub event_type: Option<String>,
    pub category: Option<String>,
    pub driver_type: Option<String>,
    pub account_name: Option<String>,
    pub is_success: Option<bool>,
    pub search: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub limit: Option<i64>,
    pub page: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApiRequestLogStats {
    pub event_type: String,
    pub category: String,
    pub total_count: i64,
    pub success_count: i64,
    pub fail_count: i64,
    pub success_rate: f64,
    pub avg_duration: i64,
    pub max_duration: i64,
    pub min_duration: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct ApiRequestLogHourlyCount {
    pub hour: String,
    pub count: i64,
    pub event_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct LogAnomalyThrottleRow {
    pub id: i64,
    pub fingerprint: String,
    pub category: String,
    pub sample_title: String,
    pub suppressed_count: i64,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub last_notified_at: String,
    pub cooldown_until: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnomalyThrottleDecision {
    pub allow: bool,
    pub suppressed_before: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemLogQuery {
    pub level: Option<String>,
    pub category: Option<String>,
    pub search: Option<String>,
    pub days: Option<i64>,
    pub after_id: Option<i64>,
    pub limit: Option<i64>,
    pub page: Option<i64>,
    pub include_total: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemLogItem {
    pub id: i64,
    pub time: String,
    pub level: String,
    pub category: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub metadata: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemLogPage {
    pub entries: Vec<SystemLogItem>,
    pub total: i64,
    pub page: i64,
    pub total_pages: i64,
    pub latest_id: i64,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_counts: Option<std::collections::HashMap<String, i64>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanupReport {
    pub system_logs: u64,
    pub api_request_logs: u64,
    pub transfer_logs: u64,
    pub upload_records: u64,
    pub strm_task_records: u64,
    pub strm_life_event_processed: u64,
    pub ip_location_cache: u64,
    pub path_pickcode: u64,
    pub emby_path_cache: u64,
    pub resource_candidates: u64,
    pub subscription_activities: u64,
    pub hexpool_transfer_logs: u64,
    pub emby_playback_sessions: u64,
    pub emby_risk_events: u64,
    pub total_deleted: u64,
    #[serde(default)]
    pub failed_tables: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

// =============================================================================
// Emby Virtual Catalog & Media Requests (ADR-058)
// =============================================================================

pub const DEFAULT_MEDIA_REQUEST_GROUP_ID: &str = "__default__";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VirtualCatalogSettings {
    /// Master switch. Disabled by default so existing Emby compatibility contracts are untouched.
    pub enabled: bool,
    /// Hard timeout in milliseconds for external TMDB search enrichment before falling back to local results.
    pub search_timeout_ms: u64,
    /// Maximum virtual items appended per Emby search request.
    pub max_virtual_results: usize,
    /// Title badge mode: `"none"` | `"prefix"` | `"suffix"`.
    pub title_badge_mode: String,
    /// Optional custom badge text (defaults to `"[未入库]"`).
    pub title_badge_text: String,
    /// Movie `LocationType` wire mode: `"virtual"` (Emby spec) | `"filesystem_empty"` (client compat).
    pub movie_location_mode: String,
    /// Include unfulfilled user media requests in Emby `/Users/{id}/FavoriteItems`.
    pub show_requests_in_favorites: bool,
    /// Automatically copy user favorites onto the real Lux item once fulfilled.
    pub auto_migrate_favorite_on_fulfill: bool,
    /// Cooldown days after a request is explicitly rejected before the same user can re-request it.
    pub rejected_cooldown_days: i64,
    /// Whether to include TMDB Season 0 (Specials) in virtual series seasons list.
    pub include_specials: bool,
}

impl Default for VirtualCatalogSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            search_timeout_ms: 1500,
            max_virtual_results: 10,
            title_badge_mode: "none".to_owned(),
            title_badge_text: "[未入库]".to_owned(),
            movie_location_mode: "virtual".to_owned(),
            show_requests_in_favorites: true,
            auto_migrate_favorite_on_fulfill: true,
            rejected_cooldown_days: 7,
            include_specials: false,
        }
    }
}

impl VirtualCatalogSettings {
    pub fn normalized(mut self) -> Self {
        self.search_timeout_ms = self.search_timeout_ms.clamp(300, 5000);
        self.max_virtual_results = self.max_virtual_results.clamp(1, 30);
        self.title_badge_mode = match self.title_badge_mode.trim().to_ascii_lowercase().as_str() {
            "prefix" => "prefix".to_owned(),
            "suffix" => "suffix".to_owned(),
            _ => "none".to_owned(),
        };
        let badge = self.title_badge_text.trim();
        self.title_badge_text = if badge.is_empty() {
            "[未入库]".to_owned()
        } else {
            badge.chars().take(24).collect()
        };
        self.movie_location_mode = match self
            .movie_location_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "filesystem_empty" => "filesystem_empty".to_owned(),
            _ => "virtual".to_owned(),
        };
        self.rejected_cooldown_days = self.rejected_cooldown_days.clamp(0, 365);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct MediaRequestRow {
    pub id: i64,
    pub kind: String,
    pub tmdb_id: i64,
    pub douban_id: String,
    pub title: String,
    pub original_title: String,
    pub year: i64,
    pub poster_path: String,
    pub backdrop_path: String,
    pub requested_seasons_json: String,
    pub status: String,
    pub subscription_id: Option<i64>,
    pub requester_count: i64,
    pub first_requester_user_id: String,
    pub first_requester_name: String,
    pub reviewed_by: String,
    pub reviewed_at: Option<String>,
    pub review_note: String,
    pub fulfilled_lux_item_id: String,
    pub fulfilled_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, FromRow)]
pub struct MediaRequestVoteRow {
    pub id: i64,
    pub request_id: i64,
    pub lux_user_id: String,
    pub lux_username: String,
    pub requested_seasons_json: String,
    pub source_channel: String,
    pub source_client: String,
    pub granules_charged: i64,
    pub granules_refunded: i64,
    pub favorite_migrated: i64,
    pub notified_fulfilled_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MediaRequestGroupPolicyRow {
    pub group_id: String,
    /// `"disabled"` | `"view_only"` | `"request_review"` | `"auto_approve"`
    pub mode: String,
    pub max_pending_requests: i64,
    pub max_requests_per_day: i64,
    pub max_requests_per_week: i64,
    pub granules_cost_movie: i64,
    pub granules_cost_series: i64,
    pub default_rule_set_id: Option<i64>,
    pub updated_at: String,
}

impl Default for MediaRequestGroupPolicyRow {
    fn default() -> Self {
        Self {
            group_id: DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned(),
            mode: "request_review".to_owned(),
            max_pending_requests: 5,
            max_requests_per_day: 3,
            max_requests_per_week: 10,
            granules_cost_movie: 0,
            granules_cost_series: 0,
            default_rule_set_id: None,
            updated_at: String::new(),
        }
    }
}

impl MediaRequestGroupPolicyRow {
    pub fn normalized(mut self) -> Self {
        self.group_id = if self.group_id.trim().is_empty() {
            DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned()
        } else {
            self.group_id.trim().to_owned()
        };
        self.mode = match self.mode.trim().to_ascii_lowercase().as_str() {
            "disabled" => "disabled".to_owned(),
            "view_only" => "view_only".to_owned(),
            "auto_approve" => "auto_approve".to_owned(),
            _ => "request_review".to_owned(),
        };
        self.max_pending_requests = self.max_pending_requests.clamp(0, 1000);
        self.max_requests_per_day = self.max_requests_per_day.clamp(0, 500);
        self.max_requests_per_week = self.max_requests_per_week.clamp(0, 2000);
        self.granules_cost_movie = self.granules_cost_movie.clamp(0, 1_000_000);
        self.granules_cost_series = self.granules_cost_series.clamp(0, 1_000_000);
        self.default_rule_set_id = self.default_rule_set_id.filter(|&id| id > 0);
        self
    }

    pub fn mode_rank(&self) -> u8 {
        match self.mode.as_str() {
            "auto_approve" => 3,
            "request_review" => 2,
            "view_only" => 1,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_episode_plan_row_deserializes_minimal_frontend_episode_plan_item() {
        let minimal_json = r#"{
            "file_index": 2,
            "file_path": "/Show/Season 1/Show.S01E03.1080p.mkv",
            "file_size": 1073741824,
            "source_season": 1,
            "source_episode": 3,
            "library_season": 1,
            "library_episode": 3,
            "canonical_season": 1,
            "canonical_episode": 3,
            "selected": true,
            "content_kind": "episode",
            "episode_part_num": 1,
            "variant_label": "1080p",
            "air_date": "2026-01-15",
            "archive_target": "season"
        }"#;

        let row: DownloadEpisodePlanRow = serde_json::from_str(minimal_json)
            .expect("partial frontend EpisodePlanItem JSON must deserialize cleanly");
        assert_eq!(row.id, 0);
        assert_eq!(row.plan_key, "");
        assert_eq!(row.subscription_id, None);
        assert_eq!(row.attempt_id, None);
        assert_eq!(row.pipeline_job_id, None);
        assert_eq!(row.organizer_record_id, None);
        assert_eq!(row.tmdb_id, 0);
        assert_eq!(row.media_type, "");
        assert_eq!(row.media_title, "");
        assert_eq!(row.file_index, 2);
        assert_eq!(row.file_path, "/Show/Season 1/Show.S01E03.1080p.mkv");
        assert_eq!(row.file_size, 1_073_741_824);
        assert_eq!(row.source_season, 1);
        assert_eq!(row.source_episode, 3);
        assert_eq!(row.library_season, 1);
        assert_eq!(row.library_episode, 3);
        assert_eq!(row.canonical_season, 1);
        assert_eq!(row.canonical_episode, 3);
        assert!(row.selected);
        assert_eq!(row.organize_status, "");
        assert_eq!(row.target_path, "");
        assert!(!row.split_package_detected);
        assert_eq!(row.split_package_reason, "");
        assert_eq!(row.note, "");
        assert_eq!(row.created_at, "");
        assert_eq!(row.updated_at, "");
    }
}
