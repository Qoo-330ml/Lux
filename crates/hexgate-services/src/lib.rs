//! Domain services hub: HexPool, MediaSegments, EmbyMonitor, Notification,
//! IpLocation, Economy, Payment, and Unified FileManager.

pub mod cookiesync;
pub mod economy;
pub mod emby_client;
pub mod embymonitor;
pub mod filemanager;
pub mod hexpool;
pub mod host_policy;
pub mod iplocation;
pub mod mediasegments;
pub mod notification;
pub mod payment;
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
pub use economy::{
    AdjustGranulesRequest, BAN_REASON_EXPIRED_GRACE, CheckinCalendar, CheckinDayStatus,
    CheckinError, CheckinResult, CouponClaimResult, CreateAdminCouponRequest,
    CreateUserRedPacketRequest, DetailedCheckinResult, ECONOMY_SETTINGS_KEY,
    ERR_ALREADY_CHECKED_IN, EconomyService, EconomySettings, EconomyStats, GraceAlertHook,
    GraceAlertUser, GracePassSummary, GraceRunReport, GraceWorker, GraceWorkerStats,
    GraceWorkerStatus, InflationStats, OrderFulfilledPointsResult, OrderRefundedPointsEvent,
    PersonalInviteResult, PointsCouponRow, PointsDiscountQuote, PointsRedeemOrderRow,
    PointsShopItemRow, PortalAuthResult, SelfUnbanResult, UserInviteSummary, WalletTransactionRow,
    WalletTypeBreakdown,
};
pub use emby_client::{
    EmbyAuthUser, EmbyEpisodeItem, EmbyHttpClient, EmbyItemDetail, EmbyItemDetailMeta,
    EmbyMediaFolder, EmbyRawSession, EmbyRemoteUser, EmbySeriesItem, EmbyUser, StopSessionAttempt,
    StopSessionResult, extract_primary_image_tag, join_emby_endpoint,
};
pub use embymonitor::{
    ActivePlaybackSession, ActiveSessionSnapshot, EmbyInviteRow, EmbyMonitorService,
    EmbyPlaybackSessionRow, EmbyRiskEventRow, EmbyShadowSyncSummary, EmbyUserGroupRow,
    MonitorStatus, PollSessionsSummary, RiskAlert, extract_ip, format_episode_display_title,
    match_client_control_violation, network_key,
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
pub use payment::{
    AnomalyOrderItem, CreateOrderFullOutput, CreateOrderFullRequest, CreateOrderRequest,
    CreatePayRequest, CreatePayResponse, DEFAULT_RESERVED_USERNAMES, DailyReconcileRow,
    DiscountPreview, EVENT_ENTITLEMENT_REVOKED, EpayNotifyPayload, MarkPaidOutcome,
    NotifyHandleResult, NotifyPayload, OrderSummary, PaymentAnomalyAlert, PaymentAnomalyHook,
    PaymentOrderRow, PaymentProductRow, PaymentReconciler, PaymentService, PaymentStats,
    ProvisioningPayload, QueryPayResponse, ReconcileAnomalies, ReconcileReport, ReconcileSummary,
    ReconcileTotals, ReconcilerStatus, ReconciliationReport, RefundAnomalyItem,
    RefundGatewayResponse, RefundOrderOutput, RefundOrderRequest, RevokeResult,
    SlidingWindowLimiter, StockDriftItem, XorPayClient, alipay_deeplink, build_epay_pay_url,
    cents_to_yuan, csv_safe_cell, decrypt_provisioning_payload, derive_provisioning_key,
    encrypt_provisioning_payload, generate_order_id, generate_refund_id, inspect_notify_url,
    is_reserved_username, is_valid_plan_new_username, parse_yuan_to_cents, sign_epay_params,
    sign_xorpay_callback, verify_epay_notify_params, verify_epay_signature,
    verify_xorpay_notify_params, verify_xorpay_signature,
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
    pub economy: EconomyService,
    pub payment: PaymentService,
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
        let economy = EconomyService::new(store.clone());
        let payment = PaymentService::new(store.clone())
            .with_notifier(notifications.clone())
            .with_economy(economy.clone());
        Self {
            hexpool: HexPoolService::new(store.clone(), pool115),
            segments: MediaSegmentsService::new(store.clone()),
            monitor,
            notifications,
            iplocation,
            economy,
            payment,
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
    use std::collections::BTreeMap;

    use super::*;
    use hexgate_core::budget::AccountBudgetRegistry;
    use hexgate_db::{Database, HexPoolPublishedFileRow};

    #[tokio::test]
    async fn economy_checkin_shop_coupons_airdrop_and_payment_roundtrip() {
        let db = Database::open_in_memory().await.unwrap();
        let eco = EconomyService::new(db.store());
        eco.ensure_user_account("u-1", "alice").await.unwrap();

        let first = eco.daily_checkin("u-1").await.unwrap();
        assert!(!first.already_checked_in);
        assert!((5..=10).contains(&first.reward_granules));
        assert_eq!(first.balance_after, first.reward_granules);

        let second = eco.daily_checkin("u-1").await.unwrap();
        assert!(second.already_checked_in);
        assert_eq!(second.balance_after, first.reward_granules);

        // Seed shop (6 Go-parity defaults including ip_boost_perm & unban_pack), airdrop granules,
        // redeem renew + ip_boost + invite items with real fulfillment
        assert_eq!(eco.seed_default_shop_items().await.unwrap(), 6);
        let init_bal = first.balance_after;
        assert_eq!(
            eco.admin_airdrop(&["u-1".into()], 1000, "bonus", "admin")
                .await
                .unwrap(),
            1
        );
        let (rdm, bal_after_rdm) = eco
            .redeem_shop_item_by_id("u-1", "shop_renew_7d")
            .await
            .unwrap();
        assert_eq!(rdm.cost_granules, 100);
        assert_eq!(bal_after_rdm, init_bal + 900);
        assert!(rdm.result_summary.contains("+7"));
        let acc_after_renew = eco.ensure_user_account("u-1", "alice").await.unwrap();
        assert!(acc_after_renew.expires_at.is_some());

        let (rdm_ip, bal_after_ip) = eco
            .redeem_shop_item_by_id("u-1", "shop_ip_boost")
            .await
            .unwrap();
        assert_eq!(bal_after_ip, init_bal + 750);
        assert!(rdm_ip.result_summary.contains("+1"));
        let acc_after_ip = eco.ensure_user_account("u-1", "alice").await.unwrap();
        assert_eq!(acc_after_ip.ip_threshold, 1);

        let (rdm_inv, bal_after_inv) = eco
            .redeem_shop_item_by_id("u-1", "shop_invite_1")
            .await
            .unwrap();
        assert_eq!(bal_after_inv, init_bal + 250);
        assert!(rdm_inv.result_summary.contains("INV"));

        // Limited stock & per_user_limit enforcement
        eco.save_shop_item(&PointsShopItemRow {
            id: "shop_limited".into(),
            name: "限量1件".into(),
            description: String::new(),
            item_type: "ip_boost".into(),
            cost_granules: 10,
            duration_days: 0,
            ip_delta: 1,
            group_id: String::new(),
            valid_days: 0,
            stock: 1,
            sold: 0,
            per_user_limit: 1,
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 99,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .unwrap();
        eco.redeem_shop_item_by_id("u-1", "shop_limited")
            .await
            .unwrap();
        assert!(
            eco.redeem_shop_item_by_id("u-1", "shop_limited")
                .await
                .is_err()
        );

        // Atomic coupon claim concurrency: 1-slot coupon raced by 2 users -> exactly 1 succeeds
        let cpn = eco
            .create_coupon("WELCOME50", "新人红包", "admin", "", 50, 1, "hi")
            .await
            .unwrap();
        eco.ensure_user_account("u-2", "bob").await.unwrap();
        let (r1, r2) = tokio::join!(
            eco.claim_coupon("u-1", &cpn.code),
            eco.claim_coupon("u-2", &cpn.code),
        );
        let ok_count = [r1.is_ok(), r2.is_ok()].into_iter().filter(|b| *b).count();
        assert_eq!(ok_count, 1, "only 1 user may claim a 1-slot coupon");

        // Ensure u-1 has enough granules for points discount order below
        eco.admin_airdrop(&["u-1".into()], 600, "topup", "admin")
            .await
            .unwrap();

        let stats = eco.stats().await.unwrap();
        assert_eq!(stats.total_checkins, 1);
        assert_eq!(stats.total_redeems, 4);

        // Payment products, discount preview, authoritative server pricing, query_token, grant & close refund
        let pay = PaymentService::with_config(
            db.store(),
            hexgate_core::PaymentConfig {
                enabled: true,
                refund_enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"unit-test-secret",
        )
        .unwrap();
        assert_eq!(pay.seed_default_products().await.unwrap(), 5);
        // Go authoritative default: 10 pts/CNY, max 25% discount (1500 * 25% = 375 -> 37 pts = 370 cents)
        let disc = pay.preview_discount("prod_month", 500, 100).await.unwrap();
        assert_eq!(disc.original_amount_cents, 1500);
        assert_eq!(disc.points_used, 37);
        assert_eq!(disc.points_discount_cents, 370);
        assert_eq!(disc.payable_cents, 1130);

        // Client attempts to forge amount_cents=1 and points_discount_cents=1499 -> server ignores!
        let ord = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                product_name: "FORGED".into(),
                product_type: "FORGED".into(),
                emby_user_id: "u-1".into(),
                emby_user_name: "alice".into(),
                amount_cents: 1,
                points_used: 500,
                points_discount_cents: 1499,
                provider: "epay".into(),
                pay_type: "alipay".into(),
            })
            .await
            .unwrap();
        assert_eq!(ord.original_amount_cents, 1500);
        assert_eq!(ord.points_used, 37);
        assert_eq!(ord.points_discount_cents, 370);
        assert_eq!(ord.payable_cents, 1130);
        assert!(
            pay.verify_query_token(&ord.order_id, &ord.query_token)
                .await
                .unwrap()
        );
        assert!(
            !pay.verify_query_token(&ord.order_id, "wrong-token")
                .await
                .unwrap()
        );

        assert!(pay.mark_order_paid(&ord.order_id, "TRD001").await.unwrap());
        assert!(!pay.mark_order_paid(&ord.order_id, "TRD001").await.unwrap());
        assert!(pay.grant_order(&ord.order_id).await.unwrap());
        assert!(!pay.grant_order(&ord.order_id).await.unwrap());

        // Close unpaid order refunds held points
        let bal_before_close = eco
            .ensure_user_account("u-1", "alice")
            .await
            .unwrap()
            .granules;
        let ord2 = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_month".into(),
                product_name: String::new(),
                product_type: String::new(),
                emby_user_id: "u-1".into(),
                emby_user_name: "alice".into(),
                amount_cents: 0,
                points_used: 20,
                points_discount_cents: 0,
                provider: "epay".into(),
                pay_type: "alipay".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            eco.ensure_user_account("u-1", "alice")
                .await
                .unwrap()
                .granules,
            bal_before_close - 20
        );
        assert!(pay.close_order(&ord2.order_id).await.unwrap());
        assert_eq!(
            eco.ensure_user_account("u-1", "alice")
                .await
                .unwrap()
                .granules,
            bal_before_close
        );

        let pstats = pay.stats().await.unwrap();
        assert_eq!(pstats.paid_orders, 1);
        assert_eq!(pstats.total_revenue_cents, 1130);
        let csv = pay.export_reconcile_csv().await.unwrap();
        assert!(csv.contains(&ord.order_id));

        // EPay does not support online refund: MUST refuse silent local fake refund!
        assert!(
            pay.refund_order(&ord.order_id, "test refund", "admin")
                .await
                .is_err()
        );
        assert_eq!(
            pay.get_order(&ord.order_id)
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "paid"
        );

        let mut params = BTreeMap::new();
        params.insert("pid".into(), "1001".into());
        params.insert("money".into(), "9.90".into());
        params.insert("out_trade_no".into(), "HX12345".into());
        let sign = sign_epay_params(&params, "topsecret");
        assert!(verify_epay_signature(&params, "topsecret", &sign));
        assert!(!verify_epay_signature(&params, "wrong", &sign));

        let xsign = sign_xorpay_callback("ao1", "ord1", "9.90", "2026-12-25", "sec");
        assert!(verify_xorpay_signature(
            "ao1",
            "ord1",
            "9.90",
            "2026-12-25",
            "sec",
            &xsign
        ));
    }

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

        assert_eq!(parse_yuan_to_cents("15.00").unwrap(), 1500);
        assert_eq!(parse_yuan_to_cents("0.1").unwrap(), 10);
        assert_eq!(parse_yuan_to_cents("42").unwrap(), 4200);
        assert!(parse_yuan_to_cents("-1.00").is_err());
        assert!(parse_yuan_to_cents("1.005").is_err());
    }

    #[tokio::test]
    async fn wave3_payment_underpayment_expiry_and_random_redpacket_refund() {
        let db = Database::open_in_memory().await.unwrap();
        let econ = EconomyService::new(db.store());
        let pay = PaymentService::with_config(
            db.store(),
            hexgate_core::PaymentConfig {
                enabled: true,
                refund_enabled: true,
                ..Default::default()
            },
            None,
            "https://shop.example.com",
            b"wave3-test-secret",
        )
        .unwrap();

        econ.ensure_user_account("u-alice", "Alice").await.unwrap();
        econ.admin_airdrop(&["u-alice".into()], 500, "seed", "admin")
            .await
            .unwrap();
        for u in ["u-c1", "u-c2", "u-c3", "u-c4"] {
            econ.ensure_user_account(u, u).await.unwrap();
        }

        // 1. Random lucky red packet conserves exact total across all 4 claims
        let rp = econ
            .create_coupon_with_options(
                "LUCKY4",
                "Lucky",
                "user",
                "u-alice",
                25,
                4,
                "random",
                Some(24),
                "test lucky",
            )
            .await
            .unwrap();
        assert_eq!(rp.split_mode, "random");
        assert_eq!(rp.total_granules, 100);
        let mut sum = 0i64;
        for u in ["u-c1", "u-c2", "u-c3", "u-c4"] {
            let res = econ.claim_coupon(u, "LUCKY4").await.unwrap();
            assert!(res.reward_granules >= 1);
            sum += res.reward_granules;
        }
        assert_eq!(sum, 100);

        // 2. Expired user red packet refunds remaining granules back to creator
        let exp_rp = econ
            .create_coupon_with_options(
                "EXPRP1",
                "Expired",
                "user",
                "u-alice",
                50,
                2,
                "fixed",
                Some(1),
                "",
            )
            .await
            .unwrap();
        let bal_before_refund = econ
            .ensure_user_account("u-alice", "Alice")
            .await
            .unwrap()
            .granules;
        assert_eq!(bal_before_refund, 300); // 500 - 100 - 100
        sqlx::query("UPDATE points_coupons SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?")
            .bind(&exp_rp.id)
            .execute(db.store().pool())
            .await
            .unwrap();
        assert!(econ.claim_coupon("u-c1", "EXPRP1").await.is_err());
        let refunded = econ.refund_expired_coupons(50).await.unwrap();
        assert_eq!(refunded, 1);
        let bal_after_refund = econ
            .ensure_user_account("u-alice", "Alice")
            .await
            .unwrap()
            .granules;
        assert_eq!(bal_after_refund, 400);

        // 3. Payment underpayment rejection + unpaid order expiry releasing stock & held points
        pay.save_product(&PaymentProductRow {
            id: "prod_limited".into(),
            name: "Limited".into(),
            description: String::new(),
            product_type: "renew".into(),
            price_cents: 1000,
            currency: "CNY".into(),
            duration_days: 30,
            group_id: String::new(),
            library_scope: "all".into(),
            badge: String::new(),
            features_json: "[]".into(),
            enabled: true,
            sort_order: 0,
            stock: 5,
            reserved: 0,
            sold: 0,
            per_user_limit: 0,
        })
        .await
        .unwrap();

        let order = pay
            .create_order(&CreateOrderRequest {
                product_id: "prod_limited".into(),
                emby_user_id: "u-alice".into(),
                emby_user_name: "Alice".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                points_used: 20, // 10 pts/CNY -> 200 cents discount -> payable 800 cents
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(order.payable_cents, 800);
        // Underpayment must be rejected
        assert!(
            pay.mark_order_paid_checked(&order.order_id, "trd-low", Some(799))
                .await
                .is_err()
        );
        // Expire the unpaid order -> closes order, releases reserved stock and refunds 20 held points
        sqlx::query(
            "UPDATE payment_orders SET expires_at = '2020-01-01T00:00:00Z' WHERE order_id = ?",
        )
        .bind(&order.order_id)
        .execute(db.store().pool())
        .await
        .unwrap();
        let expired = pay.expire_unpaid_orders(50).await.unwrap();
        assert_eq!(expired, 1);
        let expired_ord = pay.get_order(&order.order_id).await.unwrap().unwrap();
        assert_eq!(expired_ord.pay_status, "expired");
        let bal_restored = econ
            .ensure_user_account("u-alice", "Alice")
            .await
            .unwrap()
            .granules;
        assert_eq!(bal_restored, 400);
        let (reserved_now,): (i64,) =
            sqlx::query_as("SELECT reserved FROM payment_products WHERE id = 'prod_limited'")
                .fetch_one(db.store().pool())
                .await
                .unwrap();
        assert_eq!(reserved_now, 0);
    }
}
