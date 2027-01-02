//! Domain services hub: HexPool, MediaSegments, EmbyMonitor, Notification,
//! IpLocation, and Unified FileManager.

pub mod cookiesync;
pub mod emby_client;
pub mod embymonitor;
pub mod filemanager;
pub mod hexpool;
pub mod host_policy;
pub mod iplocation;
pub mod mediasegments;
pub mod notification;
pub mod playbackstate;

use hexgate_db::Store;
use hexgate_drivers::DriverRegistry;
use hexgate_p115::Pool115;

pub use cookiesync::{
    CookieCloudItem, CookieCloudPayload, PtCookieSyncReport, PtSitePreset, builtin_pt_site_catalog,
    decrypt_cookiecloud_payload, encrypt_cookiecloud_payload, fetch_cookiecloud,
    find_pt_preset_by_id, format_cookie_header, format_cookie_header_at, host_matches,
    is_cookie_expired, match_domain_cookies, match_pt_preset_by_host, sync_cookies_to_pt_instances,
};
pub use emby_client::{
    EmbyAuthUser, EmbyClientCache, EmbyEpisodeItem, EmbyHttpClient, EmbyItemDetail,
    EmbyItemDetailMeta, EmbyMediaFolder, EmbyRawSession, EmbyRemoteUser, EmbySeriesItem, EmbyUser,
    StopSessionAttempt, StopSessionResult, extract_primary_image_tag, join_emby_endpoint,
};
pub use embymonitor::{
    ActivePlaybackSession, ActiveSessionSnapshot, DEFAULT_RESERVED_USERNAMES, EmbyInviteRow,
    EmbyMonitorService, EmbyPlaybackSessionRow, EmbyRiskEventRow, EmbyShadowSyncSummary,
    EmbyUserGroupRow, MonitorStatus, PollSessionsSummary, RiskAlert, extract_ip,
    format_episode_display_title, is_reserved_username, match_client_control_violation,
    network_key,
};
pub use filemanager::{
    BRIDGE_COPY_MAX_DEPTH, BridgeCopyResult, CachedDirListing, CrossDriverSearchHit,
    FileManagerService, LocalEntry, LocalFileManager, LocalRoot, P115RapidTransferRequest,
    P115RapidTransferResult, TransferCancelToken, TransferEndpoint, TransferProgress,
    move_local_path_with_exdev_fallback, normalize_storage_id,
};
pub use hexpool::{
    ApplyNodeRequest, ApplyNodeResponse, ApplyStatusRequest, ApplyStatusResponse, AssistLimiter,
    AssistPermit, AssistQuotaSnapshot, BatchDeleteRequest, BatchDeleteResponse, BatchUpsertRequest,
    BatchUpsertResponse, BrowseQuery, ChallengeRequest, ChallengeResponse,
    DEFAULT_MIN_MEDIA_SIZE_BYTES, DEFAULT_WS_MAX_CHALLENGE_CONCURRENCY,
    DEFAULT_WS_READ_IDLE_TIMEOUT_SECS, ExtractedMediaMeta, HEXPOOL_HEADER_SIGNATURE,
    HEXPOOL_HEADER_TIMESTAMP, HEXPOOL_VIDEO_EXTENSIONS, HexPoolGatewayClient, HexPoolPurityFilter,
    HexPoolScanReport, HexPoolService, HexPoolStats, HexPoolStmCandidate, HexPoolStrmCandidate,
    HexPoolTransferLogRow, HexPoolTunnelClient, HexPoolTunnelEventHook, HexPoolTunnelStatusHook,
    MAX_RANGE_BYTES, ReceiveBatchResult, ReceiveItemInput, ReceiveItemOutcome, RegisterNodeRequest,
    RegisterNodeResponse, ResourceItem, ResourceListResponse, ResourceMetadata, WsMessage,
    build_ws_url, compute_webhook_signature, extract_media_metadata, is_recognized_media_file,
    parse_sign_check, sha1_upper_hex, validate_sha1, validate_sign_check, verify_webhook_signature,
    verify_webhook_signature_at,
};
pub use host_policy::{
    DEFAULT_POLICY_CACHE_TTL_SEC, HostPolicyPermit, HostPolicyRegistry, StorageHostPolicy,
};
pub use iplocation::{
    IpLocation, IpLocationInfo, IpLocationService, build_hiofd_security_fields, format_go_location,
    is_private_or_loopback, parse_ip138_html,
};
pub use mediasegments::{
    BackfillRunOutcome, EmbySegmentItem, EmbySegmentsResponse, MediaSegmentBackfillWorker,
    MediaSegmentsService, ResolveSegmentsResult, ResolvedExternalIds, ResolvedSegment,
    SYNTHETIC_CREDITS_DURATION_MS, SeasonIntroMarkRow, SegmentFetchResult, SegmentItemMeta,
    SegmentLookupQuery, SegmentStatusSummary, TICKS_PER_MILLISECOND, inject_emby_chapters,
    inject_emby_items_list_chapters, normalize_imdb_id, normalize_segment_type,
    parse_introdb_segments, parse_theintrodb_v4_segments,
    parse_theintrodb_v4_segments_with_runtime, to_emby_segment_type, validate_segment,
};
pub use notification::{
    ArrivalCoalescer, ArrivalItem, NotificationChannel, NotificationMessage, NotificationService,
    RichNotificationMessage, RichNotificationPayload, TestNotificationRequest,
    TestNotificationResult, WeChatWorkArticle, build_coalesced_arrival_messages,
    canonical_notification_event, decrypt_wechat_work_callback,
    decrypt_wechat_work_callback_with_corp_id, encrypt_wechat_work_callback,
    extract_serverchan3_uid, extract_wechat_work_xml_encrypt, is_notification_event_enabled,
    normalize_arrival_dedupe_key, render_webhook_body, safe_wechat_work_card_description,
    serverchan3_endpoint, verify_wechat_work_signature, wechat_work_to_user,
};
pub use playbackstate::{
    DEFAULT_DETAIL_PREHEAT_DEBOUNCE_MS, DEFAULT_PLAYBACK_LEASE_TTL, PLAYBACK_INFO_REFRESH_COUNT,
    PLAYBACK_INFO_REFRESH_WINDOW, PlaybackStateService, PlaybackStateSnapshot,
    is_playback_reopen_request,
};

#[derive(Clone)]
pub struct ServicesHub {
    pub hexpool: HexPoolService,
    pub segments: MediaSegmentsService,
    pub monitor: EmbyMonitorService,
    pub notifications: NotificationService,
    pub iplocation: IpLocationService,
    pub filemanager: FileManagerService,
    pub playbackstate: PlaybackStateService,
}

impl ServicesHub {
    pub fn new(store: Store, pool115: Pool115, drivers: DriverRegistry) -> Self {
        let iplocation = IpLocationService::new(store.clone());
        let monitor = EmbyMonitorService::new(store.clone()).with_iplocation(iplocation.clone());
        let notifications = NotificationService::new().with_store(store.clone());
        let filemanager =
            FileManagerService::new(drivers, store.clone()).with_pool115(pool115.clone());
        Self {
            hexpool: HexPoolService::new(store.clone(), pool115),
            segments: MediaSegmentsService::new(store.clone()),
            monitor,
            notifications,
            iplocation,
            filemanager,
            playbackstate: PlaybackStateService::new(),
        }
    }
}

#[cfg(test)]
mod stage2e_tests;
#[cfg(test)]
mod wave13_stage1b_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_core::budget::AccountBudgetRegistry;
    use hexgate_db::{Database, HexPoolPublishedFileRow};

    #[tokio::test]
    async fn emby_monitor_risk_groups_invites_and_segments_marks() {
        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        monitor.update_monitor_config(hexgate_core::config::EmbyMonitorConfig {
            enabled: true,
            action: "audit".into(),
            ..Default::default()
        });
        let s1 = ActivePlaybackSession {
            session_id: "s1".into(),
            user_id: "u1".into(),
            user_name: "bob".into(),
            item_id: "m1".into(),
            item_name: "Dune".into(),
            client_ip: "1.1.1.1".into(),
            device_name: "Apple TV".into(),
            client_name: "Infuse".into(),
            ..Default::default()
        };
        assert!(monitor.record_playback(s1, 2).await.unwrap().is_none());

        let s2 = ActivePlaybackSession {
            session_id: "s2".into(),
            user_id: "u1".into(),
            user_name: "bob".into(),
            item_id: "m2".into(),
            item_name: "Oppenheimer".into(),
            client_ip: "2.2.2.2".into(),
            device_name: "iPhone".into(),
            client_name: "VidHub".into(),
            ..Default::default()
        };
        let alert = monitor.record_playback(s2, 2).await.unwrap().unwrap();
        assert_eq!(alert.distinct_ips, 2);
        assert_eq!(monitor.recent_risk_events(10).await.unwrap().len(), 1);
        assert_eq!(monitor.list_playback_sessions(10).await.unwrap().len(), 2);

        // Groups & Invites
        let grp = monitor.create_group("VIP").await.unwrap();
        let inv = monitor
            .create_invite(1, 24, 30, &grp.id, "", "admin", "welcome")
            .await
            .unwrap();
        let new_user = monitor
            .register_with_invite(&inv.code, "charlie")
            .await
            .unwrap();
        assert_eq!(new_user.emby_user_name, "charlie");
        assert!(
            monitor
                .register_with_invite(&inv.code, "dup")
                .await
                .is_err()
        );

        // Season intro marks
        let segs = MediaSegmentsService::new(db.store());
        let mark_id = segs
            .upsert_season_intro_mark(&SeasonIntroMarkRow {
                id: 0,
                series_key: "ser-95396".into(),
                series_name: "Severance".into(),
                tmdb_id: 95396,
                season_number: 2,
                from_episode: 1,
                intro_start_ms: 5000,
                intro_end_ms: 95000,
                note: "S02".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(mark_id > 0);
        let resolved = segs
            .get_or_fetch(&SegmentLookupQuery {
                item_id: "ep-s02e03".into(),
                series_id: "ser-95396".into(),
                series_name: "Severance".into(),
                episode_name: "E03".into(),
                imdb_id: String::new(),
                tmdb_id: 95396,
                season_number: 2,
                episode_number: 3,
            })
            .await
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].start_ms, 5000);
        assert_eq!(resolved[0].end_ms, 95000);

        // HexPool publish + stats + logs
        let hp = HexPoolService::new(db.store(), Pool115::new(AccountBudgetRegistry::new()));
        hp.publish_files(&[HexPoolPublishedFileRow {
            id: 0,
            driver_name: "115".into(),
            sha1: "AABBCC".into(),
            file_size: 1024,
            file_name: "Dune.mkv".into(),
            file_path: "/Movies/Dune.mkv".into(),
            pick_code: "pc1".into(),
            media_type: "movie".into(),
            tmdb_id: 438631,
            tmdb_title: "Dune".into(),
            tmdb_year: 2021,
            season: 0,
            episode: 0,
            quality: "2160p".into(),
            source: "WEB-DL".into(),
            video_codec: "HEVC".into(),
            publish_origin: "strm".into(),
            enabled: true,
            user_disabled: false,
            updated_at: String::new(),
        }])
        .await
        .unwrap();
        hp.record_transfer_log("assist", "AABBCC", "Dune.mkv", "peer-1", "success", 42, "")
            .await
            .unwrap();
        let hp_stats = hp.stats().await.unwrap();
        assert_eq!(hp_stats.published_enabled, 1);
        assert_eq!(hp_stats.assist_logs, 1);
        assert_eq!(hp.browse_published("Dune", 10).await.unwrap().len(), 1);
    }

    #[test]
    fn hexpool_sign_check_and_notification_throttle() {
        assert_eq!(hexpool::parse_sign_check("0-1023").unwrap(), (0, 1023));
        assert!(hexpool::parse_sign_check("100-50").is_err());

        let svc = NotificationService::new();
        assert!(!svc.should_suppress("k1", 60));
        assert!(svc.should_suppress("k1", 60));
        assert!(iplocation::is_private_or_loopback("192.168.1.10"));
        assert!(!iplocation::is_private_or_loopback("8.8.8.8"));
    }
}
