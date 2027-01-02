pub mod chat_transfer;
pub mod coplay;
pub mod crypto;
pub mod debug;
pub mod driver;
pub mod guest_cleanup;
pub mod instant_transfer;
pub mod open_api;
pub mod oss;
pub mod pool;
pub mod sdk;

pub use chat_transfer::{
    CHAT_BATCH_MAX_FOLDERS, CHAT_BATCH_MAX_NODES, CHAT_PMSG_BASE_URL, CHAT_SEND_LIMIT_CODE,
    ChatCancelToken, ChatReceiveParts, ChatSendResult, ChatTransferClient, ChatTransferProgress,
    ChatTransferRequest, ChatTransferResult, is_chat_send_limit_error, normalize_chat_contact_id,
    split_chat_batch_entries,
};
pub use coplay::{CoPlayFileOperator, CoPlayManager, CoPlaySession, CoPlayStats};
pub use debug::{
    DEBUG_115_RING_CAPACITY, Debug115Event, Debug115EventHook, clear_debug_115_events,
    is_debug_115_enabled, list_debug_115_events, record_debug_115_event, sanitize_debug_115_text,
    sanitize_debug_115_url, set_debug_115_enabled, set_debug_115_event_hook,
};
pub use driver::Driver115;
pub use guest_cleanup::{
    GUEST_CLEANUP_IDLE_INTERVAL, GUEST_CLEANUP_NEAR_WATERMARK_MARGIN_PCT,
    GuestCleanupAccountReport, GuestCleanupConfig, GuestCleanupOperator, GuestCleanupPollTracker,
    GuestCleanupReport, GuestCleanupService, GuestFileLedger, GuestFileRecord,
    is_safe_cleanup_dir_path, select_oldest_files_to_delete,
};
pub use instant_transfer::{
    GuestAccountSpec, GuestRoutingTable, InstantTransferAdapter, InstantTransferManager,
    InstantTransferOptions, InstantTransferResult, InstantTransferStats, RapidTransferOutcome,
    sha1_range_from_download_url,
};
pub use open_api::{
    Open115AccountInfo, Open115Client, Open115QrResult, Open115QrStatus, Open115TokenRefreshHook,
    Open115TokenSnapshot, OpenDeviceCodeSession, OpenTokenBundle, OpenUserInfo, OpenVideoPlayInfo,
    derive_code_challenge, generate_code_verifier, is_open_token_expired_code,
};
pub use oss::{
    API_UPLOAD_INFO_V2, CALLBACK_203_RETRY_DELAYS, DynamicOssEndpointCache, OssCredentials,
    OssUploadParams, OssUploadResult, OssUploader, ResolvedOssEndpoint, is_oss_203_error,
    is_oss_auth_expired_error, is_oss_callback_failed, match_uploaded_cloud_file,
    normalize_oss_endpoint, parse_oss_callback_body, parse_upload_endpoint_json,
    recover_oss_203_upload,
};
pub use pool::{
    DirectCacheEntry, DisabledAccountEvent, LAST_ISSUED_PROTECTION_TTL, PlaybackRouteContext,
    PlaybackRouteDecision, PlaybackRoutePlan, Pool115, PoolAccountSummary, PoolCacheStats,
    PoolConfig, PoolEntryConfig, PoolGuestCleanupTarget, SWR_WINDOW_RATIO_PCT,
    account_binding_fingerprint, cookie_binding_fingerprint, direct_cache_key,
    is_within_swr_window, open115_binding_fingerprint, strip_115_terminal_suffix,
};
pub use sdk::{
    AccountInfo, ApiEndpoints, CookieFailureHook, Credential,
    ERRNO_POINTS_SIGN_UNSUPPORTED_TERMINAL, IndexInfo, LoginDeviceInfo, OfflineTaskItem,
    OfflineTaskListResponse, P115Client, Pan115Client, QRCodeSession, QRCodeStatus, RecycleBinItem,
    ShareSendInfo, ShareSendOptions, ShareSnapItem, ShareSnapPage, UserInfo,
    clear_global_cookie_failure_hook, is_deterministic_cookie_failure_code,
    is_points_sign_unsupported_terminal_error, parse_sso_ent_from_cookie,
    set_global_cookie_failure_hook,
};
